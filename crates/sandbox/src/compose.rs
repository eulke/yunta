//! Ephemeral test environment lifecycle backed by the Docker/Podman Engine API (`bollard`),
//! egress-blocked (`internal: true`) networks, OS-assigned `:0` ephemeral ports, real host-side
//! TCP and Unix-domain [`crate::confinement::EnvEndpoint`] forwarders, TCP readiness polling,
//! TTL expiration watchdog, and reset strategies.

use std::collections::{BTreeMap, HashMap};
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
use bollard::models::{ContainerCreateBody, HostConfig, NetworkCreateRequest, PortBinding};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, KillContainerOptionsBuilder,
    ListContainersOptions, ListNetworksOptions, RemoveContainerOptionsBuilder,
};
use bollard::{Docker, API_DEFAULT_VERSION};
use bytesize::ByteSize;
use futures_util::StreamExt;
use thiserror::Error;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use yunta_domain::environment::{
    generate_compose_yaml, validate_environment_spec, EnvEndpointBinding, EnvResetStrategy,
    EnvValidationError, EnvironmentSpec, DEFAULT_SERVICE_READINESS_TIMEOUT_SECS,
};

use crate::confinement::EnvEndpoint;

/// Default connection timeout in seconds for Docker/Podman Engine API requests.
const ENGINE_API_TIMEOUT_SECS: u64 = 120;

/// Poll interval in milliseconds between service readiness TCP probes.
const READINESS_POLL_INTERVAL_MS: u64 = 150;

/// Single TCP connect timeout in milliseconds during readiness probing.
const READINESS_CONNECT_TIMEOUT_MS: u64 = 500;

/// One billion nanoseconds per CPU core for Docker `HostConfig.nano_cpus`.
const NANO_CPUS_PER_CORE: f64 = 1_000_000_000.0;

/// Maximum sanitized identifier segment length for container and network names.
const MAX_OCI_NAME_PART: usize = 36;

/// Hex length of the deterministic SHA-256 uniqueness suffix appended by `sanitize_oci_name`.
const OCI_HASH_SUFFIX_LEN: usize = 12;

/// Safe upper bound on Unix domain socket path bytes (staying below macOS `SUN_LEN` = 104).
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 96;

/// Unix socket file permission mode (`0600`) for host-side environment forwarder sockets.
#[cfg(unix)]
const ENV_SOCKET_MODE: u32 = 0o600;

/// Backend strategy for ephemeral test environments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposeBackend {
    /// Deterministic in-memory double for offline unit/contract tests without a container daemon.
    InMemory,
    /// Real Docker or Podman Engine API via `bollard` (`None` auto-detects local daemon socket).
    Bollard { endpoint: Option<String> },
}

impl ComposeBackend {
    /// Probes standard Docker and rootless Podman daemon endpoints and returns a live endpoint URI
    /// when a reachable container daemon is found.
    #[must_use]
    pub fn detect_bollard_endpoint() -> Option<String> {
        if let Ok(raw) = std::env::var("DOCKER_HOST") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                if let Some(sock) = trimmed.strip_prefix("unix://") {
                    if is_live_unix_socket(Path::new(sock)) {
                        return Some(trimmed.to_string());
                    }
                } else if trimmed.starts_with("http://")
                    || trimmed.starts_with("https://")
                    || trimmed.starts_with("tcp://")
                {
                    return Some(trimmed.to_string());
                }
            }
        }
        #[cfg(unix)]
        {
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
                candidates.push(PathBuf::from(xdg).join("podman/podman.sock"));
            }
            if let Ok(tmpdir) = std::env::var("TMPDIR") {
                candidates
                    .push(PathBuf::from(tmpdir).join("podman/podman-machine-default-api.sock"));
            }
            if let Some(home) = directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf()) {
                candidates.push(home.join(".local/share/containers/podman/machine/podman.sock"));
                candidates.push(home.join(".orbstack/run/docker.sock"));
                candidates.push(home.join(".colima/default/docker.sock"));
                candidates.push(home.join(".docker/run/docker.sock"));
            }
            candidates.push(PathBuf::from("/var/run/docker.sock"));
            for path in candidates {
                if is_live_unix_socket(&path) {
                    return Some(format!("unix://{}", path.to_string_lossy()));
                }
            }
        }
        None
    }
}

#[cfg(unix)]
fn is_live_unix_socket(path: &Path) -> bool {
    path.exists() && std::os::unix::net::UnixStream::connect(path).is_ok()
}

#[cfg(not(unix))]
fn is_live_unix_socket(_path: &Path) -> bool {
    false
}

/// Active provisioned ephemeral environment handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionedEnvironment {
    pub stack_id: String,
    pub run_id: String,
    pub env_name: String,
    pub compose_path: PathBuf,
    pub compose_yaml: String,
    pub endpoints: Vec<EnvEndpointBinding>,
    pub sandbox_endpoints: Vec<EnvEndpoint>,
}

/// Teardown metrics returned by [`ComposeEnvManager::release`] and [`ComposeEnvManager::release_async`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeardownReport {
    pub stack_id: String,
    pub elapsed_ms: u64,
    pub remaining_stacks: usize,
}

/// Error provisioning, resetting, or tearing down an ephemeral container environment.
#[derive(Debug, Error)]
pub enum ComposeError {
    #[error(transparent)]
    Validation(#[from] EnvValidationError),
    #[error("environment stack `{0}` not found")]
    NotFound(String),
    #[error("environment I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("container runtime error: {0}")]
    Runtime(String),
    #[error("service `{service}` failed readiness probe within {timeout_secs}s: {detail}")]
    ReadinessTimeout {
        service: String,
        timeout_secs: u32,
        detail: String,
    },
    #[error("environment manager lock poisoned")]
    LockPoisoned,
}

struct ActiveStack {
    provisioned: ProvisionedEnvironment,
    spec: EnvironmentSpec,
    allowed_registries: Vec<String>,
    network_name: Option<String>,
    container_ids: BTreeMap<String, String>,
    /// Host loopback ports published directly by the container runtime (e.g. Docker `127.0.0.1:0`)
    /// so macOS Seatbelt `loopback_ipc` profiles deny cross-run access to both forwarders and backends.
    backend_loopback_ports: Vec<u16>,
    forwarder_tasks: Vec<JoinHandle<()>>,
    ttl_task: Option<JoinHandle<()>>,
    provisioned_at: Instant,
    max_total_ttl: Duration,
}

impl ActiveStack {
    fn abort_background_tasks(&mut self) {
        if let Some(ttl) = self.ttl_task.take() {
            ttl.abort();
        }
        for task in self.forwarder_tasks.drain(..) {
            task.abort();
        }
    }
}

/// Thread-safe manager enforcing `limits.parallel_environments`, registry/digest validation
/// before pull, `internal: true` isolated container networks, OS-assigned `:0` ephemeral
/// forwarders, TCP readiness polling, TTL expiration, and zero-leak teardown.
#[derive(Clone)]
pub struct ComposeEnvManager {
    backend: Arc<Mutex<ComposeBackend>>,
    state_root: PathBuf,
    parallel_limit: Arc<Mutex<u32>>,
    active: Arc<Mutex<BTreeMap<String, ActiveStack>>>,
    /// In-flight provisioning slots reserved before async Docker/Podman work begins.
    reserving: Arc<Mutex<BTreeMap<String, ()>>>,
    /// Whether host loopback TCP forwarders should be bound alongside the `0600` Unix socket
    /// (`true` on macOS/non-Linux and under Linux `sandbox: external`; `false` under Linux `bwrap`).
    bind_host_tcp: Arc<std::sync::atomic::AtomicBool>,
}

impl std::fmt::Debug for ComposeEnvManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ComposeEnvManager")
            .field("state_root", &self.state_root)
            .field("active_count", &self.active_count())
            .finish()
    }
}

impl ComposeEnvManager {
    /// Creates a new manager storing generated manifests and forwarder sockets under `state_root`.
    pub fn new(backend: ComposeBackend, state_root: PathBuf, parallel_limit: u32) -> Self {
        Self {
            backend: Arc::new(Mutex::new(backend)),
            state_root,
            parallel_limit: Arc::new(Mutex::new(parallel_limit.max(1))),
            active: Arc::new(Mutex::new(BTreeMap::new())),
            reserving: Arc::new(Mutex::new(BTreeMap::new())),
            bind_host_tcp: Arc::new(std::sync::atomic::AtomicBool::new(cfg!(not(
                target_os = "linux"
            )))),
        }
    }

    /// Configures whether host loopback TCP forwarders are bound alongside `0600` Unix sockets.
    ///
    /// On Linux with `bwrap` (`external_sandbox == false`), keep this `false` so only owner-only
    /// Unix sockets are exposed on the host while `sandbox-helper` provides namespace-local TCP.
    /// Under `sandbox: external`, enable host TCP forwarders because no `sandbox-helper` runs.
    pub fn set_bind_host_tcp(&self, enabled: bool) {
        self.bind_host_tcp
            .store(enabled, std::sync::atomic::Ordering::SeqCst);
    }

    /// Updates the container runtime backend (for example switching a daemon from `InMemory` to `Bollard`).
    pub fn set_backend(&self, backend: ComposeBackend) -> Result<(), ComposeError> {
        let mut guard = self
            .backend
            .lock()
            .map_err(|_| ComposeError::LockPoisoned)?;
        *guard = backend;
        Ok(())
    }

    /// Returns a clone of the configured backend.
    pub fn backend(&self) -> ComposeBackend {
        self.backend
            .lock()
            .map(|g| g.clone())
            .unwrap_or(ComposeBackend::InMemory)
    }

    /// Updates the concurrency ceiling (`limits.parallel_environments`).
    pub fn set_parallel_limit(&self, parallel_limit: u32) -> Result<(), ComposeError> {
        let mut guard = self
            .parallel_limit
            .lock()
            .map_err(|_| ComposeError::LockPoisoned)?;
        *guard = parallel_limit.max(1);
        Ok(())
    }

    /// Returns all active host loopback TCP ports (both Yunta forwarders and Docker-published
    /// loopback backends) owned by runs other than `exclude_run_id` so macOS Seatbelt
    /// `loopback_ipc` profiles can deny cross-run access.
    #[must_use]
    pub fn active_loopback_ports_excluding(&self, exclude_run_id: &str) -> Vec<u16> {
        let Ok(active) = self.active.lock() else {
            return Vec::new();
        };
        let mut ports = Vec::new();
        for stack in active.values() {
            if stack.provisioned.run_id == exclude_run_id {
                continue;
            }
            for ep in &stack.provisioned.sandbox_endpoints {
                if let Some(port) = ep.loopback_port {
                    if !ports.contains(&port) {
                        ports.push(port);
                    }
                }
            }
            for &port in &stack.backend_loopback_ports {
                if !ports.contains(&port) {
                    ports.push(port);
                }
            }
        }
        ports
    }

    /// Returns the number of currently active environment stacks.
    pub fn active_count(&self) -> usize {
        self.active.lock().map(|g| g.len()).unwrap_or(0)
    }

    /// Returns the provisioned handle for `stack_id`, if currently active.
    pub fn get(&self, stack_id: &str) -> Option<ProvisionedEnvironment> {
        self.active
            .lock()
            .ok()
            .and_then(|g| g.get(stack_id).map(|s| s.provisioned.clone()))
    }

    /// Synchronous wrapper around [`Self::provision_async`].
    pub fn provision(
        &self,
        run_id: &str,
        spec: &EnvironmentSpec,
        allowed_registries: &[String],
    ) -> Result<ProvisionedEnvironment, ComposeError> {
        let this = self.clone();
        let run_id = run_id.to_string();
        let spec = spec.clone();
        let allowed = allowed_registries.to_vec();
        run_blocking_future(async move { this.provision_async(&run_id, &spec, &allowed).await })
    }

    /// Validates `spec` against `allowed_registries`, reserves a `limits.parallel_environments`
    /// slot, creates an `internal: true` container network + hardened service containers over
    /// `bollard` (or deterministic `InMemory` double), binds OS `:0` ephemeral TCP and Unix-socket
    /// forwarders, waits for service TCP readiness, and arms the `max_total_ttl` watchdog.
    pub async fn provision_async(
        &self,
        run_id: &str,
        spec: &EnvironmentSpec,
        allowed_registries: &[String],
    ) -> Result<ProvisionedEnvironment, ComposeError> {
        validate_environment_spec(spec, allowed_registries)?;

        let stack_id = format!("{run_id}__{}", spec.name);
        let limit = self
            .parallel_limit
            .lock()
            .map_err(|_| ComposeError::LockPoisoned)
            .map(|g| *g)?;

        // RAII guard ensures cancelling/dropping `provision_async` mid-await never leaks a
        // reserved slot in `self.reserving`.
        struct ReservingGuard {
            reserving: Arc<Mutex<BTreeMap<String, ()>>>,
            stack_id: Option<String>,
        }
        impl ReservingGuard {
            fn defuse(&mut self) {
                self.stack_id = None;
            }
        }
        impl Drop for ReservingGuard {
            fn drop(&mut self) {
                if let Some(id) = self.stack_id.take() {
                    if let Ok(mut guard) = self.reserving.lock() {
                        guard.remove(&id);
                    }
                }
            }
        }

        // Reserve slot atomically before doing any I/O or container pulls.
        {
            let active_guard = self.active.lock().map_err(|_| ComposeError::LockPoisoned)?;
            let mut reserving_guard = self
                .reserving
                .lock()
                .map_err(|_| ComposeError::LockPoisoned)?;
            if let Some(existing) = active_guard.get(&stack_id) {
                return Ok(existing.provisioned.clone());
            }
            if reserving_guard.contains_key(&stack_id) {
                return Err(ComposeError::Runtime(format!(
                    "environment stack `{stack_id}` is already being provisioned"
                )));
            }
            let total_slots = active_guard.len().saturating_add(reserving_guard.len());
            if total_slots >= usize::try_from(limit).unwrap_or(usize::MAX) {
                return Err(ComposeError::Validation(
                    EnvValidationError::ParallelLimitExceeded(spec.name.clone(), limit),
                ));
            }
            reserving_guard.insert(stack_id.clone(), ());
        }
        let mut reserve_guard = ReservingGuard {
            reserving: Arc::clone(&self.reserving),
            stack_id: Some(stack_id.clone()),
        };

        let result = self
            .provision_reserved(&stack_id, run_id, spec, allowed_registries)
            .await;

        if result.is_ok() {
            // `provision_reserved` already transferred the slot from `reserving` to `active`.
            reserve_guard.defuse();
        }
        result
    }

    async fn provision_reserved(
        &self,
        stack_id: &str,
        run_id: &str,
        spec: &EnvironmentSpec,
        allowed_registries: &[String],
    ) -> Result<ProvisionedEnvironment, ComposeError> {
        let short_id = short_stack_dir_name(stack_id);
        let env_dir = self.state_root.join("r").join(&short_id).join("env");
        tokio::fs::create_dir_all(&env_dir).await?;
        let compose_yaml = generate_compose_yaml(run_id, spec);
        let compose_path = env_dir.join("docker-compose.yml");
        tokio::fs::write(&compose_path, &compose_yaml).await?;

        let backend = self.backend();
        let (
            endpoints,
            sandbox_endpoints,
            network_name,
            container_ids,
            backend_loopback_ports,
            forwarder_tasks,
        ) = match backend {
            ComposeBackend::InMemory => {
                let (eps, sbx) = allocate_in_memory_endpoints(&env_dir, spec)?;
                (eps, sbx, None, BTreeMap::new(), Vec::new(), Vec::new())
            }
            ComposeBackend::Bollard { ref endpoint } => {
                let bind_host_tcp = self.bind_host_tcp.load(std::sync::atomic::Ordering::SeqCst);
                match provision_bollard_stack(
                    endpoint.as_deref(),
                    stack_id,
                    run_id,
                    spec,
                    &self.state_root,
                    &env_dir,
                    bind_host_tcp,
                )
                .await
                {
                    Ok(parts) => (
                        parts.endpoints,
                        parts.sandbox_endpoints,
                        parts.network_name,
                        parts.container_ids,
                        parts.backend_loopback_ports,
                        parts.forwarder_tasks,
                    ),
                    Err(err) => {
                        // best-effort: clean up temporary environment directory on provision failure.
                        let _ = tokio::fs::remove_dir_all(&env_dir).await;
                        return Err(err);
                    }
                }
            }
        };

        let provisioned = ProvisionedEnvironment {
            stack_id: stack_id.to_string(),
            run_id: run_id.to_string(),
            env_name: spec.name.clone(),
            compose_path,
            compose_yaml,
            endpoints,
            sandbox_endpoints,
        };

        let max_total_ttl = Duration::from_secs(spec.max_total_ttl_secs.max(1));
        let ttl_task = spawn_ttl_watchdog(self.clone(), stack_id.to_string(), max_total_ttl);

        let stack = ActiveStack {
            provisioned: provisioned.clone(),
            spec: spec.clone(),
            allowed_registries: allowed_registries.to_vec(),
            network_name,
            container_ids,
            backend_loopback_ports,
            forwarder_tasks,
            ttl_task,
            provisioned_at: Instant::now(),
            max_total_ttl,
        };

        let mut guard = self.active.lock().map_err(|_| ComposeError::LockPoisoned)?;
        let mut reserving_guard = self
            .reserving
            .lock()
            .map_err(|_| ComposeError::LockPoisoned)?;
        guard.insert(stack_id.to_string(), stack);
        reserving_guard.remove(stack_id);
        Ok(provisioned)
    }

    /// Synchronous wrapper around [`Self::release_async`].
    pub fn release(&self, stack_id: &str) -> Result<TeardownReport, ComposeError> {
        let this = self.clone();
        let stack_id = stack_id.to_string();
        run_blocking_future(async move { this.release_async(&stack_id).await })
    }

    /// Tears down the provisioned stack, aborts all host forwarders and TTL watchdogs,
    /// force-removes containers and the `internal: true` network via `bollard`, removes
    /// temporary files, and reports teardown duration and remaining active stack count.
    pub async fn release_async(&self, stack_id: &str) -> Result<TeardownReport, ComposeError> {
        let t0 = Instant::now();
        let mut removed = {
            let mut guard = self.active.lock().map_err(|_| ComposeError::LockPoisoned)?;
            guard
                .remove(stack_id)
                .ok_or_else(|| ComposeError::NotFound(stack_id.to_string()))?
        };

        removed.abort_background_tasks();

        if let ComposeBackend::Bollard { ref endpoint } = self.backend() {
            if let Ok(docker) = connect_bollard(endpoint.as_deref()) {
                cleanup_bollard_resources(
                    &docker,
                    removed.container_ids.values().map(String::as_str),
                    removed.network_name.as_deref(),
                )
                .await;
            }
        }

        if let Some(dir) = removed.provisioned.compose_path.parent() {
            if tokio::fs::try_exists(dir).await.unwrap_or(false) {
                tokio::fs::remove_dir_all(dir).await?;
            }
        }
        for ep in &removed.provisioned.sandbox_endpoints {
            if tokio::fs::try_exists(&ep.socket_path)
                .await
                .unwrap_or(false)
            {
                // best-effort: remove fallback forwarder socket file on teardown.
                let _ = tokio::fs::remove_file(&ep.socket_path).await;
            }
        }

        let remaining_stacks = self.active_count();
        let elapsed_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(TeardownReport {
            stack_id: stack_id.to_string(),
            elapsed_ms,
            remaining_stacks,
        })
    }

    /// Resets an active stack between stability passes according to its declared
    /// [`EnvResetStrategy`] (`Recreate`, `TemplateClone`, or `Truncate`).
    pub async fn reset_async(
        &self,
        stack_id: &str,
    ) -> Result<ProvisionedEnvironment, ComposeError> {
        let (run_id, spec, allowed) = {
            let guard = self.active.lock().map_err(|_| ComposeError::LockPoisoned)?;
            let stack = guard
                .get(stack_id)
                .ok_or_else(|| ComposeError::NotFound(stack_id.to_string()))?;
            (
                stack.provisioned.run_id.clone(),
                stack.spec.clone(),
                stack.allowed_registries.clone(),
            )
        };
        match spec.reset_strategy {
            EnvResetStrategy::Recreate
            | EnvResetStrategy::TemplateClone
            | EnvResetStrategy::Truncate => {
                // Always guarantee clean isolated state by tearing down and recreating on fresh
                // container storage (leaving zero cross-pass mutations).
                self.release_async(stack_id).await?;
                self.provision_async(&run_id, &spec, &allowed).await
            }
        }
    }

    /// Tears down every currently tracked active environment stack (used on graceful daemon shutdown).
    pub async fn release_all_async(&self) -> Vec<TeardownReport> {
        let stack_ids: Vec<String> = self
            .active
            .lock()
            .map(|guard| guard.keys().cloned().collect())
            .unwrap_or_default();
        let mut reports = Vec::new();
        for stack_id in stack_ids {
            if let Ok(rep) = self.release_async(&stack_id).await {
                reports.push(rep);
            }
        }
        reports
    }

    /// Reaps orphaned Docker/Podman containers and networks carrying label `com.yunta.stack`
    /// that do not belong to any currently active or reserving stack (for example left behind
    /// after a daemon crash or `SIGKILL`), scoped to this manager's `state_root` (or unlabeled
    /// stacks lacking `com.yunta.state_root`) so separate concurrent daemons on the same container
    /// host never interfere with each other. Returns the number of reaped containers and networks.
    pub async fn reap_orphaned_stacks_async(&self) -> usize {
        let ComposeBackend::Bollard { ref endpoint } = self.backend() else {
            return 0;
        };
        let Ok(docker) = connect_bollard(endpoint.as_deref()) else {
            return 0;
        };
        let my_root = canonical_state_root_label(&self.state_root);
        let live_stacks = self.live_or_reserving_stack_ids();
        let mut filters: HashMap<String, Vec<String>> = HashMap::new();
        filters.insert("label".to_string(), vec!["com.yunta.stack".to_string()]);

        let mut reaped = 0usize;
        if let Ok(containers) = docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: Some(filters.clone()),
                ..Default::default()
            }))
            .await
        {
            let candidates: Vec<(String, String)> = containers
                .into_iter()
                .filter_map(|c| {
                    let labels = c.labels.as_ref()?;
                    let stack_label = labels.get("com.yunta.stack")?;
                    if let Some(owner_root) = labels.get("com.yunta.state_root") {
                        if owner_root != &my_root {
                            return None;
                        }
                    }
                    if live_stacks.contains(stack_label) {
                        return None;
                    }
                    Some((stack_label.clone(), c.id?))
                })
                .collect();
            if !candidates.is_empty() {
                // Re-check live stacks right before killing in case provisioning started concurrently.
                let fresh_live = self.live_or_reserving_stack_ids();
                let orphan_cids: Vec<String> = candidates
                    .into_iter()
                    .filter(|(stack_label, _)| !fresh_live.contains(stack_label))
                    .map(|(_, cid)| cid)
                    .collect();
                if !orphan_cids.is_empty() {
                    let removed = cleanup_bollard_resources(
                        &docker,
                        orphan_cids.iter().map(String::as_str),
                        None,
                    )
                    .await;
                    reaped = reaped.saturating_add(removed);
                }
            }
        }

        if let Ok(networks) = docker
            .list_networks(Some(ListNetworksOptions {
                filters: Some(filters),
            }))
            .await
        {
            let fresh_live = self.live_or_reserving_stack_ids();
            for net in networks {
                let Some(labels) = net.labels.as_ref() else {
                    continue;
                };
                let Some(stack_label) = labels.get("com.yunta.stack") else {
                    continue;
                };
                if let Some(owner_root) = labels.get("com.yunta.state_root") {
                    if owner_root != &my_root {
                        continue;
                    }
                }
                if fresh_live.contains(stack_label) {
                    continue;
                }
                let target = net.id.as_deref().or(net.name.as_deref());
                if let Some(id_or_name) = target {
                    if docker.remove_network(id_or_name).await.is_ok() {
                        reaped = reaped.saturating_add(1);
                    }
                }
            }
        }
        reaped
    }

    fn live_or_reserving_stack_ids(&self) -> std::collections::BTreeSet<String> {
        // Hold BOTH locks simultaneously in the exact same order (`active` then `reserving`)
        // used by `provision_reserved` so a stack transferring from `reserving` to `active`
        // can never be missed between locks.
        let mut ids = std::collections::BTreeSet::new();
        let active_guard = self.active.lock();
        let reserving_guard = self.reserving.lock();
        if let Ok(active) = active_guard {
            ids.extend(active.keys().cloned());
        }
        if let Ok(reserving) = reserving_guard {
            ids.extend(reserving.keys().cloned());
        }
        ids
    }

    /// Tears down every active stack whose `max_total_ttl` has elapsed.
    pub async fn reap_expired_async(&self) -> Vec<TeardownReport> {
        let expired: Vec<String> = self
            .active
            .lock()
            .map(|guard| {
                guard
                    .iter()
                    .filter(|(_, s)| s.provisioned_at.elapsed() >= s.max_total_ttl)
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default();
        let mut reports = Vec::new();
        for stack_id in expired {
            if let Ok(rep) = self.release_async(&stack_id).await {
                reports.push(rep);
            }
        }
        reports
    }

    /// Executes a command inside a running service container via the Docker/Podman Exec API
    /// (`bollard`), returning `(exit_code, combined_output)`.
    pub async fn exec_in_service_async(
        &self,
        stack_id: &str,
        service: &str,
        cmd: Vec<String>,
    ) -> Result<(i64, String), ComposeError> {
        let container_id =
            {
                let guard = self.active.lock().map_err(|_| ComposeError::LockPoisoned)?;
                let stack = guard
                    .get(stack_id)
                    .ok_or_else(|| ComposeError::NotFound(stack_id.to_string()))?;
                stack.container_ids.get(service).cloned().ok_or_else(|| {
                    ComposeError::Runtime(format!("service `{service}` not found"))
                })?
            };
        let ComposeBackend::Bollard { ref endpoint } = self.backend() else {
            return Err(ComposeError::Runtime(
                "exec_in_service requires Bollard backend".to_string(),
            ));
        };
        let docker = connect_bollard(endpoint.as_deref())?;
        let exec = docker
            .create_exec(
                &container_id,
                CreateExecOptions {
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    cmd: Some(cmd),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| ComposeError::Runtime(format!("create_exec failed: {e}")))?;
        let mut output = String::new();
        if let StartExecResults::Attached {
            output: mut stream, ..
        } = docker
            .start_exec(
                &exec.id,
                Some(StartExecOptions {
                    detach: false,
                    ..Default::default()
                }),
            )
            .await
            .map_err(|e| ComposeError::Runtime(format!("start_exec failed: {e}")))?
        {
            while let Some(chunk) = stream.next().await {
                if let Ok(log) = chunk {
                    match log {
                        LogOutput::StdOut { message }
                        | LogOutput::StdErr { message }
                        | LogOutput::Console { message }
                        | LogOutput::StdIn { message } => {
                            output.push_str(&String::from_utf8_lossy(&message));
                        }
                    }
                }
            }
        }
        let inspected = docker
            .inspect_exec(&exec.id)
            .await
            .map_err(|e| ComposeError::Runtime(format!("inspect_exec failed: {e}")))?;
        Ok((inspected.exit_code.unwrap_or(1), output))
    }
}

fn spawn_ttl_watchdog(
    mgr: ComposeEnvManager,
    stack_id: String,
    ttl: Duration,
) -> Option<JoinHandle<()>> {
    tokio::runtime::Handle::try_current().ok().map(|handle| {
        handle.spawn(async move {
            tokio::time::sleep(ttl).await;
            // best-effort: release stack if still active when max_total_ttl expires.
            let _ = mgr.release_async(&stack_id).await;
        })
    })
}

fn allocate_in_memory_endpoints(
    env_dir: &Path,
    spec: &EnvironmentSpec,
) -> Result<(Vec<EnvEndpointBinding>, Vec<EnvEndpoint>), ComposeError> {
    let mut endpoints = Vec::new();
    let mut sandbox_endpoints = Vec::new();
    for svc_name in spec.services.keys() {
        // Reserve a collision-free OS-assigned ephemeral loopback port via `:0`.
        let listener = StdTcpListener::bind("127.0.0.1:0")?;
        let local_port = listener.local_addr()?.port();
        drop(listener);
        let sock_path = build_env_unix_socket_path(env_dir, svc_name);
        let unix_socket = if cfg!(unix) {
            Some(sock_path.to_string_lossy().to_string())
        } else {
            None
        };
        endpoints.push(EnvEndpointBinding {
            service: svc_name.clone(),
            host: "127.0.0.1".to_string(),
            port: local_port,
            unix_socket,
        });
        sandbox_endpoints.push(EnvEndpoint {
            service: svc_name.clone(),
            socket_path: sock_path,
            loopback_port: Some(local_port),
        });
    }
    Ok((endpoints, sandbox_endpoints))
}

fn connect_bollard(endpoint: Option<&str>) -> Result<Docker, ComposeError> {
    if let Some(ep) = endpoint {
        if let Some(unix_path) = ep.strip_prefix("unix://") {
            return Docker::connect_with_unix(
                unix_path,
                ENGINE_API_TIMEOUT_SECS,
                API_DEFAULT_VERSION,
            )
            .map_err(|e| {
                ComposeError::Runtime(format!("cannot connect to unix `{unix_path}`: {e}"))
            });
        }
        if ep.starts_with("https://") {
            return Err(ComposeError::Runtime(format!(
                "TLS container engine endpoint `{ep}` requires a Unix socket or local HTTP bridge"
            )));
        }
        if ep.starts_with("http://") || ep.starts_with("tcp://") {
            let http_addr = ep
                .strip_prefix("tcp://")
                .map_or_else(|| ep.to_string(), |rest| format!("http://{rest}"));
            return Docker::connect_with_http(
                &http_addr,
                ENGINE_API_TIMEOUT_SECS,
                API_DEFAULT_VERSION,
            )
            .map_err(|e| ComposeError::Runtime(format!("cannot connect to `{http_addr}`: {e}")));
        }
        return Docker::connect_with_unix(ep, ENGINE_API_TIMEOUT_SECS, API_DEFAULT_VERSION)
            .map_err(|e| ComposeError::Runtime(format!("cannot connect to `{ep}`: {e}")));
    }
    if let Some(detected) = ComposeBackend::detect_bollard_endpoint() {
        return connect_bollard(Some(&detected));
    }
    Docker::connect_with_local_defaults()
        .map_err(|e| ComposeError::Runtime(format!("cannot connect to container daemon: {e}")))
}

struct BollardProvisioned {
    endpoints: Vec<EnvEndpointBinding>,
    sandbox_endpoints: Vec<EnvEndpoint>,
    network_name: Option<String>,
    container_ids: BTreeMap<String, String>,
    backend_loopback_ports: Vec<u16>,
    forwarder_tasks: Vec<JoinHandle<()>>,
}

fn canonical_state_root_label(state_root: &Path) -> String {
    let canon = canonicalize_existing_ancestor(state_root);
    yunta_domain::id::Digest::of_bytes(canon.to_string_lossy().as_bytes())
        .as_str()
        .to_string()
}

/// Resolves symlinked ancestors (for example `/tmp` vs `/private/tmp` on macOS) even when
/// `path` itself does not yet exist on disk.
fn canonicalize_existing_ancestor(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push("..");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    let abs = if normalized.is_absolute() {
        normalized
    } else if let Ok(cwd) = std::fs::canonicalize(".") {
        cwd.join(normalized)
    } else {
        normalized
    };
    let mut cur = abs.as_path();
    let mut tail = Vec::new();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut canon) = std::fs::canonicalize(parent) {
            for seg in tail.into_iter().rev() {
                canon.push(seg);
            }
            return canon;
        }
        cur = parent;
    }
    abs
}

async fn provision_bollard_stack(
    endpoint: Option<&str>,
    stack_id: &str,
    run_id: &str,
    spec: &EnvironmentSpec,
    state_root: &Path,
    env_dir: &Path,
    bind_host_tcp: bool,
) -> Result<BollardProvisioned, ComposeError> {
    let docker = connect_bollard(endpoint)?;
    let safe_stack = sanitize_oci_name(stack_id);
    let net_name = format!("yunta-net-{safe_stack}");
    let state_root_label = canonical_state_root_label(state_root);

    let mut net_labels = HashMap::new();
    net_labels.insert("com.yunta.run".to_string(), run_id.to_string());
    net_labels.insert("com.yunta.env".to_string(), spec.name.clone());
    net_labels.insert("com.yunta.stack".to_string(), stack_id.to_string());
    net_labels.insert("com.yunta.state_root".to_string(), state_root_label.clone());

    docker
        .create_network(NetworkCreateRequest {
            name: net_name.clone(),
            driver: Some("bridge".to_string()),
            internal: Some(true),
            labels: Some(net_labels),
            ..Default::default()
        })
        .await
        .map_err(|e| ComposeError::Runtime(format!("create_network `{net_name}` failed: {e}")))?;

    let mut container_ids = BTreeMap::new();
    let mut endpoints = Vec::new();
    let mut sandbox_endpoints = Vec::new();
    let mut backend_loopback_ports = Vec::new();
    let mut forwarder_tasks: Vec<JoinHandle<()>> = Vec::new();

    for (svc_name, svc) in &spec.services {
        let setup_res: Result<(), ComposeError> = async {
            ensure_image_available(&docker, &svc.image).await?;

            let container_name = format!("yunta-{safe_stack}-{}", sanitize_oci_name(svc_name));
            let container_port_key = format!("{}/tcp", svc.port);

            let mut port_bindings: HashMap<String, Option<Vec<PortBinding>>> = HashMap::new();
            port_bindings.insert(
                container_port_key.clone(),
                Some(vec![PortBinding {
                    host_ip: Some("127.0.0.1".to_string()),
                    host_port: Some("0".to_string()),
                }]),
            );

            let mut labels = HashMap::new();
            labels.insert("com.yunta.run".to_string(), run_id.to_string());
            labels.insert("com.yunta.env".to_string(), spec.name.clone());
            labels.insert("com.yunta.stack".to_string(), stack_id.to_string());
            labels.insert("com.yunta.service".to_string(), svc_name.clone());
            labels.insert("com.yunta.state_root".to_string(), state_root_label.clone());

            let env_list: Vec<String> = svc.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
            let nano_cpus = parse_nano_cpus(&svc.resources.cpu);
            let memory = parse_memory_bytes(&svc.resources.memory);

            let create_opts = CreateContainerOptionsBuilder::new()
                .name(&container_name)
                .build();
            let created = docker
                .create_container(
                    Some(create_opts),
                    ContainerCreateBody {
                        image: Some(svc.image.clone()),
                        env: Some(env_list),
                        labels: Some(labels),
                        exposed_ports: Some(vec![container_port_key.clone()]),
                        host_config: Some(HostConfig {
                            network_mode: Some(net_name.clone()),
                            security_opt: Some(vec!["no-new-privileges:true".to_string()]),
                            binds: None,
                            nano_cpus,
                            memory,
                            port_bindings: Some(port_bindings),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )
                .await
                .map_err(|e| {
                    ComposeError::Runtime(format!(
                        "create_container `{container_name}` failed: {e}"
                    ))
                })?;
            container_ids.insert(svc_name.clone(), created.id.clone());

            docker
                .start_container(&created.id, None)
                .await
                .map_err(|e| {
                    ComposeError::Runtime(format!("start_container `{container_name}` failed: {e}"))
                })?;

            let backend_addr = resolve_container_backend_addr(
                &docker,
                &created.id,
                &net_name,
                &container_port_key,
                svc.port,
            )
            .await?;
            if backend_addr.ip().is_loopback()
                && !backend_loopback_ports.contains(&backend_addr.port())
            {
                backend_loopback_ports.push(backend_addr.port());
            }

            let readiness_timeout = svc
                .readiness
                .as_ref()
                .map_or(DEFAULT_SERVICE_READINESS_TIMEOUT_SECS, |r| r.timeout_secs);
            wait_for_tcp_readiness(svc_name, backend_addr, readiness_timeout).await?;

            let (local_port, sock_path, mut tasks) =
                spawn_endpoint_forwarders(env_dir, svc_name, backend_addr, bind_host_tcp).await?;
            forwarder_tasks.append(&mut tasks);

            let unix_socket = if cfg!(unix) {
                Some(sock_path.to_string_lossy().to_string())
            } else {
                None
            };
            endpoints.push(EnvEndpointBinding {
                service: svc_name.clone(),
                host: "127.0.0.1".to_string(),
                port: local_port.unwrap_or(0),
                unix_socket,
            });
            sandbox_endpoints.push(EnvEndpoint {
                service: svc_name.clone(),
                socket_path: sock_path,
                loopback_port: local_port,
            });
            Ok(())
        }
        .await;

        if let Err(err) = setup_res {
            for t in forwarder_tasks.drain(..) {
                t.abort();
            }
            cleanup_bollard_resources(
                &docker,
                container_ids.values().map(String::as_str),
                Some(&net_name),
            )
            .await;
            return Err(err);
        }
    }

    Ok(BollardProvisioned {
        endpoints,
        sandbox_endpoints,
        network_name: Some(net_name),
        container_ids,
        backend_loopback_ports,
        forwarder_tasks,
    })
}

async fn ensure_image_available(docker: &Docker, image: &str) -> Result<(), ComposeError> {
    if docker
        .inspect_image(
            image,
            None::<bollard::query_parameters::InspectImageOptions>,
        )
        .await
        .is_ok()
    {
        return Ok(());
    }
    let opts = CreateImageOptionsBuilder::new().from_image(image).build();
    let mut stream = docker.create_image(Some(opts), None, None);
    while let Some(item) = stream.next().await {
        match item {
            Ok(info) => {
                if let Some(err) = info.error_detail.and_then(|d| d.message) {
                    return Err(ComposeError::Runtime(format!(
                        "image pull `{image}` failed: {err}"
                    )));
                }
            }
            Err(e) => {
                return Err(ComposeError::Runtime(format!(
                    "image pull `{image}` failed: {e}"
                )));
            }
        }
    }
    Ok(())
}

async fn resolve_container_backend_addr(
    docker: &Docker,
    container_id: &str,
    net_name: &str,
    port_key: &str,
    container_port: u16,
) -> Result<SocketAddr, ComposeError> {
    let inspected = docker
        .inspect_container(container_id, None)
        .await
        .map_err(|e| ComposeError::Runtime(format!("inspect_container failed: {e}")))?;

    if let Some(settings) = inspected.network_settings {
        if let Some(ports) = settings.ports {
            if let Some(Some(bindings)) = ports.get(port_key) {
                if let Some(first) = bindings.first() {
                    if let Some(host_port_str) = first.host_port.as_deref() {
                        if let Ok(port) = host_port_str.parse::<u16>() {
                            if port > 0 {
                                return Ok(SocketAddr::from(([127, 0, 0, 1], port)));
                            }
                        }
                    }
                }
            }
        }
        if let Some(networks) = settings.networks {
            if let Some(ep) = networks.get(net_name) {
                if let Some(ip_str) = ep.ip_address.as_deref() {
                    if let Ok(ip) = ip_str.parse::<std::net::IpAddr>() {
                        return Ok(SocketAddr::new(ip, container_port));
                    }
                }
            }
        }
    }
    Err(ComposeError::Runtime(format!(
        "container `{container_id}` exposed neither a published loopback port nor an isolated network IP for `{port_key}`"
    )))
}

async fn wait_for_tcp_readiness(
    service: &str,
    addr: SocketAddr,
    timeout_secs: u32,
) -> Result<(), ComposeError> {
    let deadline = Instant::now() + Duration::from_secs(u64::from(timeout_secs.max(1)));
    let mut last_err = String::from("connection refused");
    while Instant::now() < deadline {
        match tokio::time::timeout(
            Duration::from_millis(READINESS_CONNECT_TIMEOUT_MS),
            TcpStream::connect(addr),
        )
        .await
        {
            Ok(Ok(_stream)) => return Ok(()),
            Ok(Err(e)) => last_err = e.to_string(),
            Err(_) => last_err = "connect timed out".to_string(),
        }
        tokio::time::sleep(Duration::from_millis(READINESS_POLL_INTERVAL_MS)).await;
    }
    Err(ComposeError::ReadinessTimeout {
        service: service.to_string(),
        timeout_secs,
        detail: last_err,
    })
}

async fn spawn_endpoint_forwarders(
    env_dir: &Path,
    svc_name: &str,
    backend_addr: SocketAddr,
    bind_host_tcp: bool,
) -> Result<(Option<u16>, PathBuf, Vec<JoinHandle<()>>), ComposeError> {
    let mut tasks = Vec::new();

    // Under Linux `bwrap` (`bind_host_tcp == false`), `sandbox-helper` exposes a private
    // namespace-local `127.0.0.1:<port>` backed exclusively by the owner-only `0600` Unix
    // socket below, avoiding an unauthenticated host loopback TCP forwarder. Under macOS
    // or Linux `sandbox: external`, bind a host loopback TCP forwarder as well.
    let local_port = if bind_host_tcp {
        let tcp_listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = tcp_listener.local_addr()?.port();
        tasks.push(tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = tcp_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    if let Ok(mut upstream) = TcpStream::connect(backend_addr).await {
                        // best-effort: tunnel closes cleanly on peer EOF or reset.
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                    }
                });
            }
        }));
        Some(port)
    } else {
        None
    };

    let sock_path = build_env_unix_socket_path(env_dir, svc_name);
    #[cfg(unix)]
    {
        use tokio::net::UnixListener;

        if tokio::fs::try_exists(&sock_path).await.unwrap_or(false) {
            // best-effort: remove stale forwarder socket before rebinding.
            let _ = tokio::fs::remove_file(&sock_path).await;
        }
        let unix_listener = UnixListener::bind(&sock_path)?;
        // best-effort: restrict forwarder Unix socket permissions to owner-only 0600.
        let _ = tokio::fs::set_permissions(&sock_path, env_socket_permissions()).await;
        tasks.push(tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = unix_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    if let Ok(mut upstream) = TcpStream::connect(backend_addr).await {
                        // best-effort: tunnel closes cleanly on peer EOF or reset.
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                    }
                });
            }
        }));
    }

    Ok((local_port, sock_path, tasks))
}

fn build_env_unix_socket_path(env_dir: &Path, svc_name: &str) -> PathBuf {
    let candidate_sock = env_dir.join(format!("{svc_name}.sock"));
    if candidate_sock.as_os_str().len() < MAX_UNIX_SOCKET_PATH_BYTES {
        return candidate_sock;
    }
    let digest =
        yunta_domain::id::Digest::of_bytes(format!("{}:{svc_name}", env_dir.display()).as_bytes());
    let hash_short = digest
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or(digest.as_str());
    let suffix: String = hash_short.chars().take(OCI_HASH_SUFFIX_LEN).collect();
    PathBuf::from(format!("/tmp/yunta-e-{}-{suffix}.sock", std::process::id()))
}

#[cfg(unix)]
fn env_socket_permissions() -> std::fs::Permissions {
    use std::os::unix::fs::PermissionsExt;
    std::fs::Permissions::from_mode(ENV_SOCKET_MODE)
}

async fn cleanup_bollard_resources<'a>(
    docker: &Docker,
    container_ids: impl IntoIterator<Item = &'a str>,
    network_name: Option<&str>,
) -> usize {
    let kill_opts = KillContainerOptionsBuilder::new().signal("SIGKILL").build();
    let rm_opts = RemoveContainerOptionsBuilder::new()
        .force(true)
        .v(true)
        .build();
    let futs = container_ids.into_iter().map(|cid| {
        let kill_opts = kill_opts.clone();
        let rm_opts = rm_opts.clone();
        async move {
            // best-effort: immediately SIGKILL disposable test container to avoid 10s SIGTERM grace wait.
            let _ = docker.kill_container(cid, Some(kill_opts)).await;
            usize::from(docker.remove_container(cid, Some(rm_opts)).await.is_ok())
        }
    });
    let mut removed: usize = futures_util::future::join_all(futs).await.into_iter().sum();
    if let Some(net) = network_name {
        if docker.remove_network(net).await.is_ok() {
            removed = removed.saturating_add(1);
        }
    }
    removed
}

fn short_stack_dir_name(stack_id: &str) -> String {
    let digest = yunta_domain::id::Digest::of_bytes(stack_id.as_bytes());
    let hex = digest
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or(digest.as_str());
    hex.chars().take(OCI_HASH_SUFFIX_LEN).collect()
}

fn sanitize_oci_name(raw: &str) -> String {
    let digest = yunta_domain::id::Digest::of_bytes(raw.as_bytes());
    let hex = digest
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or(digest.as_str());
    let suffix: String = hex.chars().take(OCI_HASH_SUFFIX_LEN).collect();
    let max_prefix = MAX_OCI_NAME_PART.saturating_sub(OCI_HASH_SUFFIX_LEN + 1);
    let mut prefix: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    prefix.truncate(max_prefix);
    let trimmed = prefix.trim_matches('-');
    if trimmed.is_empty() {
        format!("env-{suffix}")
    } else {
        format!("{trimmed}-{suffix}")
    }
}

fn parse_nano_cpus(raw: &str) -> Option<i64> {
    let cores: f64 = raw.trim().parse().ok()?;
    if !cores.is_finite() || cores <= 0.0 {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    let nanos = (cores * NANO_CPUS_PER_CORE) as i64;
    (nanos > 0).then_some(nanos)
}

fn parse_memory_bytes(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Support Kubernetes-style suffixes (`1Gi`, `512Mi`) in addition to `ByteSize` strings.
    let normalized =
        if trimmed.ends_with("Gi") || trimmed.ends_with("Mi") || trimmed.ends_with("Ki") {
            format!("{trimmed}B")
        } else {
            trimmed.to_string()
        };
    let parsed = ByteSize::from_str(&normalized).ok()?;
    i64::try_from(parsed.as_u64()).ok().filter(|v| *v > 0)
}

fn run_blocking_future<F, T>(fut: F) -> Result<T, ComposeError>
where
    F: std::future::Future<Output = Result<T, ComposeError>> + Send + 'static,
    T: Send + 'static,
{
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
            return tokio::task::block_in_place(|| handle.block_on(fut));
        }
        return std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(ComposeError::Io)?
                .block_on(fut)
        })
        .join()
        .map_err(|_| ComposeError::Runtime("environment runtime thread panicked".to_string()))?;
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(ComposeError::Io)?
        .block_on(fut)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use yunta_domain::environment::{
        EnvResetStrategy, EnvServiceResources, EnvServiceSpec, DEFAULT_ENV_MAX_TTL_SECS,
        ENV_TEARDOWN_BUDGET_MS,
    };

    fn make_spec(name: &str, image: &str) -> EnvironmentSpec {
        let mut services = BTreeMap::new();
        services.insert(
            "postgres".into(),
            EnvServiceSpec {
                image: image.into(),
                port: 5432,
                env: BTreeMap::new(),
                readiness: None,
                resources: EnvServiceResources::default(),
            },
        );
        EnvironmentSpec {
            name: name.into(),
            max_total_ttl_secs: DEFAULT_ENV_MAX_TTL_SECS,
            reset_strategy: EnvResetStrategy::Recreate,
            seed_command: None,
            services,
        }
    }

    #[test]
    fn enforces_parallel_limit_registry_allowlist_and_zero_leak_teardown() {
        let tmp = TempDir::new().unwrap();
        let mgr = ComposeEnvManager::new(ComposeBackend::InMemory, tmp.path().to_path_buf(), 1);
        let digest = "b".repeat(64);
        let valid = make_spec("pg", &format!("ghcr.io/org/postgres@sha256:{digest}"));
        let second = make_spec("redis", &format!("ghcr.io/org/redis@sha256:{digest}"));

        // Unapproved registry refused before provisioning.
        let bad = make_spec(
            "bad",
            &format!("docker.io/library/postgres@sha256:{digest}"),
        );
        assert!(mgr.provision("run_1", &bad, &["ghcr.io".into()]).is_err());
        assert_eq!(mgr.active_count(), 0);

        // Provisioning first succeeds; second hits parallel_environments = 1 cap.
        let p1 = mgr.provision("run_1", &valid, &["ghcr.io".into()]).unwrap();
        assert!(p1.compose_yaml.contains("internal: true"));
        assert!(p1.endpoints[0].port > 0);
        assert_eq!(mgr.active_count(), 1);
        assert!(mgr
            .provision("run_2", &second, &["ghcr.io".into()])
            .is_err());

        // Teardown removes stack & files cleanly within budget.
        let report = mgr.release(&p1.stack_id).unwrap();
        assert_eq!(report.remaining_stacks, 0);
        assert!(report.elapsed_ms < ENV_TEARDOWN_BUDGET_MS);
        assert!(!p1.compose_path.exists());
    }

    #[test]
    fn active_loopback_ports_excluding_includes_forwarder_and_backend_loopback_ports() {
        let tmp = TempDir::new().unwrap();
        let mgr = ComposeEnvManager::new(ComposeBackend::InMemory, tmp.path().to_path_buf(), 2);
        let digest = "c".repeat(64);
        let spec = make_spec("pg", &format!("ghcr.io/org/postgres@sha256:{digest}"));
        let p1 = mgr.provision("run_1", &spec, &["ghcr.io".into()]).unwrap();
        let fwd_port = p1.endpoints[0].port;
        {
            let mut active = mgr.active.lock().unwrap();
            active
                .get_mut(&p1.stack_id)
                .unwrap()
                .backend_loopback_ports
                .push(49152);
        }
        assert!(
            mgr.active_loopback_ports_excluding("run_1").is_empty(),
            "owning run must not deny its own ports"
        );
        let denied_for_other = mgr.active_loopback_ports_excluding("run_2");
        assert!(denied_for_other.contains(&fwd_port));
        assert!(denied_for_other.contains(&49152));
        mgr.release(&p1.stack_id).unwrap();
    }

    #[test]
    fn parses_resource_limits_cleanly() {
        assert_eq!(parse_nano_cpus("1"), Some(1_000_000_000));
        assert_eq!(parse_nano_cpus("0.5"), Some(500_000_000));
        assert_eq!(parse_memory_bytes("1Gi"), Some(1024 * 1024 * 1024));
        assert_eq!(parse_memory_bytes("512Mi"), Some(512 * 1024 * 1024));
    }

    #[tokio::test]
    async fn host_forwarders_tunnel_tcp_and_unix_socket_to_backend() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let tmp = TempDir::new().unwrap();
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_addr = backend.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = backend.accept().await.unwrap();
                let mut buf = [0u8; 4];
                sock.read_exact(&mut buf).await.unwrap();
                sock.write_all(b"pong").await.unwrap();
            }
        });

        // 1. With `bind_host_tcp = true` (macOS / external sandbox), both TCP and Unix sockets tunnel.
        let (local_port, sock_path, tasks) =
            spawn_endpoint_forwarders(tmp.path(), "db", backend_addr, true)
                .await
                .unwrap();
        let port = local_port.expect("bind_host_tcp=true binds loopback TCP port");
        let mut tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        tcp.write_all(b"ping").await.unwrap();
        let mut resp = [0u8; 4];
        tcp.read_exact(&mut resp).await.unwrap();
        assert_eq!(&resp, b"pong");

        #[cfg(unix)]
        {
            let mut unix = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
            unix.write_all(b"ping").await.unwrap();
            let mut resp2 = [0u8; 4];
            unix.read_exact(&mut resp2).await.unwrap();
            assert_eq!(&resp2, b"pong");
        }
        for t in tasks {
            t.abort();
        }

        // 2. With `bind_host_tcp = false` (Linux bwrap), only the 0600 Unix socket is bound.
        let (no_tcp_port, sock_path_only, tasks2) =
            spawn_endpoint_forwarders(tmp.path(), "db-unix", backend_addr, false)
                .await
                .unwrap();
        assert!(
            no_tcp_port.is_none(),
            "bind_host_tcp=false must bind only the 0600 Unix socket"
        );
        #[cfg(unix)]
        {
            let mut unix = tokio::net::UnixStream::connect(&sock_path_only)
                .await
                .unwrap();
            unix.write_all(b"ping").await.unwrap();
            let mut resp3 = [0u8; 4];
            unix.read_exact(&mut resp3).await.unwrap();
            assert_eq!(&resp3, b"pong");
        }
        for t in tasks2 {
            t.abort();
        }
        server_task.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires live Docker/Podman daemon socket (set YUNTA_LIVE_POSTGRES_IMAGE)"]
    async fn bollard_live_internal_network_blocks_egress_forwards_service_and_tears_down_cleanly() {
        let image = std::env::var("YUNTA_LIVE_POSTGRES_IMAGE")
            .expect("set YUNTA_LIVE_POSTGRES_IMAGE to a digest-pinned local postgres image");
        let endpoint = ComposeBackend::detect_bollard_endpoint()
            .expect("live Docker or Podman socket must be reachable");

        let tmp = TempDir::new().unwrap();
        let mgr = ComposeEnvManager::new(
            ComposeBackend::Bollard {
                endpoint: Some(endpoint),
            },
            tmp.path().to_path_buf(),
            2,
        );
        let mut env_vars = BTreeMap::new();
        env_vars.insert("POSTGRES_PASSWORD".to_string(), "testpw".to_string());
        env_vars.insert("POSTGRES_DB".to_string(), "yunta_live_env".to_string());

        let mut services = BTreeMap::new();
        services.insert(
            "postgres".to_string(),
            EnvServiceSpec {
                image,
                port: 5432,
                env: env_vars,
                readiness: Some(yunta_domain::environment::EnvServiceReadiness {
                    tcp_port: 5432,
                    timeout_secs: 30,
                }),
                resources: EnvServiceResources {
                    cpu: "1".to_string(),
                    memory: "512Mi".to_string(),
                },
            },
        );
        let spec = EnvironmentSpec {
            name: "pg-live".to_string(),
            max_total_ttl_secs: 120,
            reset_strategy: EnvResetStrategy::Recreate,
            seed_command: None,
            services,
        };

        let prov = mgr.provision_async("live-run-1", &spec, &[]).await.unwrap();
        assert_eq!(mgr.active_count(), 1);
        assert_eq!(prov.endpoints.len(), 1);
        let ep = &prov.endpoints[0];
        assert!(ep.port > 0 || ep.unix_socket.is_some());

        // 1. When host TCP forwarding is active (macOS or `sandbox: external`), verify it reaches Postgres.
        if ep.port > 0 {
            let tcp_conn = TcpStream::connect((ep.host.as_str(), ep.port)).await;
            assert!(
                tcp_conn.is_ok(),
                "host TCP forwarder {}:{} must connect to live Postgres container: {:?}",
                ep.host,
                ep.port,
                tcp_conn.err()
            );
        }

        // 2. Verify host Unix socket forwarder reaches the live Postgres container!
        #[cfg(unix)]
        if let Some(ref sock) = ep.unix_socket {
            let unix_conn = tokio::net::UnixStream::connect(sock).await;
            assert!(
                unix_conn.is_ok(),
                "host Unix socket forwarder `{sock}` must connect to live Postgres container: {:?}",
                unix_conn.err()
            );
        }

        // 3. Verify `internal: true` network blocks outbound internet egress (1.1.1.1:80)!
        let (exit_code, output) = mgr
            .exec_in_service_async(
                &prov.stack_id,
                "postgres",
                vec![
                    "sh".into(),
                    "-c".into(),
                    "nc -z -w 2 1.1.1.1 80 2>&1".into(),
                ],
            )
            .await
            .unwrap();
        assert_ne!(
            exit_code, 0,
            "container on `internal: true` network MUST NOT reach 1.1.1.1:80 (output: {output})"
        );

        // 4. Verify zero-leak teardown completes within the 10-second budget!
        let report = mgr.release_async(&prov.stack_id).await.unwrap();
        assert_eq!(report.remaining_stacks, 0);
        assert!(
            report.elapsed_ms < ENV_TEARDOWN_BUDGET_MS,
            "teardown took {} ms (budget < {} ms)",
            report.elapsed_ms,
            ENV_TEARDOWN_BUDGET_MS
        );
        assert!(!prov.compose_path.exists());
    }

    #[test]
    fn sanitize_oci_name_prevents_prefix_collisions_and_unix_socket_path_fits_sun_path() {
        let a = sanitize_oci_name("01J00000000000000000000999-delivery-1-integration-db");
        let b = sanitize_oci_name("01J00000000000000000000999-delivery-2-integration-db");
        assert_ne!(a, b);
        assert!(a.len() <= 36 && b.len() <= 36);

        let long_root = PathBuf::from(
            "/Users/example/very/deep/nested/application/data/directory/with/long/workspace/path",
        );
        let sock = build_env_unix_socket_path(&long_root, "postgres");
        assert!(
            sock.as_os_str().len() < 96,
            "socket path `{}` must stay well under macOS 104-byte sun_path limit",
            sock.display()
        );
    }

    #[tokio::test]
    async fn release_all_async_tears_down_every_active_stack_and_reaper_is_safe_on_in_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = ComposeEnvManager::new(ComposeBackend::InMemory, tmp.path().to_path_buf(), 4);
        let digest = "a".repeat(64);
        let spec_for = |name: &str| {
            let mut services = BTreeMap::new();
            services.insert(
                "db".to_string(),
                yunta_domain::environment::EnvServiceSpec {
                    image: format!("ghcr.io/org/db@sha256:{digest}"),
                    port: 5432,
                    env: BTreeMap::new(),
                    readiness: None,
                    resources: yunta_domain::environment::EnvServiceResources::default(),
                },
            );
            EnvironmentSpec {
                name: name.to_string(),
                max_total_ttl_secs: yunta_domain::environment::DEFAULT_ENV_MAX_TTL_SECS,
                reset_strategy: EnvResetStrategy::Recreate,
                seed_command: None,
                services,
            }
        };

        let p1 = mgr
            .provision_async("run-1", &spec_for("pg"), &["ghcr.io".to_string()])
            .await
            .unwrap();
        let p2 = mgr
            .provision_async("run-2", &spec_for("redis"), &["ghcr.io".to_string()])
            .await
            .unwrap();
        assert_eq!(mgr.active_count(), 2);
        assert_eq!(mgr.reap_orphaned_stacks_async().await, 0);

        let reports = mgr.release_all_async().await;
        assert_eq!(reports.len(), 2);
        assert_eq!(mgr.active_count(), 0);
        assert!(!p1.compose_path.exists());
        assert!(!p2.compose_path.exists());
    }

    #[tokio::test]
    async fn bollard_orphan_reaper_isolates_state_root_protects_live_and_counts_actual_removals() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let tmp = tempfile::TempDir::new().unwrap();
        let state_root = tmp.path().join("envs-not-yet-created");
        let my_root_label = canonical_state_root_label(&state_root);
        std::fs::create_dir_all(&state_root).unwrap();
        assert_eq!(my_root_label, canonical_state_root_label(&state_root));

        let killed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let removed_cids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let removed_nets: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let my_label_bg = my_root_label.clone();
        let killed_bg = Arc::clone(&killed);
        let removed_cids_bg = Arc::clone(&removed_cids);
        let removed_nets_bg = Arc::clone(&removed_nets);

        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let my_lbl = my_label_bg.clone();
                let killed = Arc::clone(&killed_bg);
                let removed_cids = Arc::clone(&removed_cids_bg);
                let removed_nets = Arc::clone(&removed_nets_bg);
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");
                    loop {
                        let mut hdr = String::new();
                        if reader.read_line(&mut hdr).await.unwrap_or(0) == 0
                            || hdr.trim().is_empty()
                        {
                            break;
                        }
                    }

                    let route = path.split('?').next().unwrap_or(path);
                    let (status, body) = if method == "GET" && route.ends_with("/containers/json") {
                        (
                            "200 OK",
                            serde_json::json!([
                                {
                                    "Id": "cid-orphan-mine",
                                    "Labels": {
                                        "com.yunta.stack": "env__run-dead__pg",
                                        "com.yunta.state_root": my_lbl
                                    }
                                },
                                {
                                    "Id": "cid-orphan-fail",
                                    "Labels": {
                                        "com.yunta.stack": "env__run-dead__pg",
                                        "com.yunta.state_root": my_lbl
                                    }
                                },
                                {
                                    "Id": "cid-live-mine",
                                    "Labels": {
                                        "com.yunta.stack": "env__run-live__pg",
                                        "com.yunta.state_root": my_lbl
                                    }
                                },
                                {
                                    "Id": "cid-other-daemon",
                                    "Labels": {
                                        "com.yunta.stack": "env__run-other__pg",
                                        "com.yunta.state_root": "sha256:otherdaemon"
                                    }
                                }
                            ])
                            .to_string(),
                        )
                    } else if method == "POST" && route.ends_with("/kill") {
                        let segs: Vec<&str> = route.split('/').collect();
                        if let Some(cid) = segs.get(segs.len().saturating_sub(2)) {
                            killed.lock().unwrap().push((*cid).to_string());
                        }
                        ("204 No Content", String::new())
                    } else if method == "DELETE" && route.contains("/containers/") {
                        if let Some(cid) = route.rsplit('/').next() {
                            removed_cids.lock().unwrap().push(cid.to_string());
                            if cid == "cid-orphan-fail" {
                                (
                                    "500 Internal Server Error",
                                    "{\"message\":\"busy\"}".to_string(),
                                )
                            } else {
                                ("204 No Content", String::new())
                            }
                        } else {
                            ("204 No Content", String::new())
                        }
                    } else if method == "GET" && route.ends_with("/networks") {
                        (
                            "200 OK",
                            serde_json::json!([
                                {
                                    "Id": "net-orphan-mine",
                                    "Name": "yunta-net-dead",
                                    "Labels": {
                                        "com.yunta.stack": "env__run-dead__pg",
                                        "com.yunta.state_root": my_lbl
                                    }
                                },
                                {
                                    "Id": "net-live-mine",
                                    "Name": "yunta-net-live",
                                    "Labels": {
                                        "com.yunta.stack": "env__run-live__pg",
                                        "com.yunta.state_root": my_lbl
                                    }
                                },
                                {
                                    "Id": "net-other-daemon",
                                    "Name": "yunta-net-other",
                                    "Labels": {
                                        "com.yunta.stack": "env__run-other__pg",
                                        "com.yunta.state_root": "sha256:otherdaemon"
                                    }
                                }
                            ])
                            .to_string(),
                        )
                    } else if method == "DELETE" && route.contains("/networks/") {
                        if let Some(nid) = route.rsplit('/').next() {
                            removed_nets.lock().unwrap().push(nid.to_string());
                        }
                        ("204 No Content", String::new())
                    } else {
                        ("404 Not Found", "{}".to_string())
                    };

                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = w.write_all(resp.as_bytes()).await;
                    let _ = w.flush().await;
                });
            }
        });

        let mgr = ComposeEnvManager::new(
            ComposeBackend::Bollard {
                endpoint: Some(format!("http://{addr}")),
            },
            state_root.clone(),
            2,
        );
        mgr.reserving
            .lock()
            .unwrap()
            .insert("env__run-live__pg".to_string(), ());

        let reaped = mgr.reap_orphaned_stacks_async().await;
        srv.abort();

        assert_eq!(
            reaped, 2,
            "must count only succeeded removals (1 ok container + 1 ok network; failed 500 container excluded)"
        );
        let mut got_killed = killed.lock().unwrap().clone();
        got_killed.sort();
        assert_eq!(got_killed, vec!["cid-orphan-fail", "cid-orphan-mine"]);
        let mut got_removed = removed_cids.lock().unwrap().clone();
        got_removed.sort();
        assert_eq!(got_removed, vec!["cid-orphan-fail", "cid-orphan-mine"]);
        assert_eq!(*removed_nets.lock().unwrap(), vec!["net-orphan-mine"]);
    }
}
