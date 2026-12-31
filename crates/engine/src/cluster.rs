//! Active-Passive Control-Plane leader election (`pg_try_advisory_lock`),
//! failover coordination, and Kubernetes ephemeral environment controller.
//!
//! Live cluster API provisioning via `kube` and typed `k8s-openapi` resources is gated
//! behind the opt-in `k8s` Cargo feature so local solo builds stay lean.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
#[cfg(feature = "k8s")]
use std::time::Duration;
use std::time::Instant;

#[cfg(feature = "k8s")]
use k8s_openapi::api::core::v1::{
    Capabilities, Container, ContainerPort, EnvVar, Namespace, Pod, PodSecurityContext, PodSpec,
    ResourceRequirements, SeccompProfile, SecurityContext, Service, ServicePort, ServiceSpec,
};
#[cfg(feature = "k8s")]
use k8s_openapi::api::networking::v1::{NetworkPolicy, NetworkPolicySpec};
#[cfg(feature = "k8s")]
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
#[cfg(feature = "k8s")]
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
#[cfg(feature = "k8s")]
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
#[cfg(feature = "k8s")]
use kube::api::{Api, DeleteParams, PostParams};
#[cfg(feature = "k8s")]
use kube::Client;
use yunta_domain::cluster::{
    generate_k8s_environment_manifests, K8sEnvironmentManifests, LeaderLease, LeaderRole,
};
#[cfg(feature = "k8s")]
use yunta_domain::environment::DEFAULT_SERVICE_READINESS_TIMEOUT_SECS;
use yunta_domain::environment::{validate_environment_spec, EnvValidationError, EnvironmentSpec};
use yunta_store::postgres::{
    PostgresConfig, PostgresLeaderElector, DEFAULT_LEADER_ADVISORY_LOCK_KEY,
};
use yunta_store::traits::StoreError;

/// Advisory lock key used by Active-Passive Control Plane instances in PostgreSQL.
pub const POSTGRES_LEADER_ADVISORY_LOCK_KEY: i64 = DEFAULT_LEADER_ADVISORY_LOCK_KEY;

/// Canonical PostgreSQL SQL statement acquiring the leader advisory lock without blocking.
pub const POSTGRES_TRY_LEADER_LOCK_SQL: &str = yunta_store::postgres::POSTGRES_TRY_LEADER_LOCK_SQL;

/// Non-root UID assigned to ephemeral Kubernetes environment containers under `PodSecurity: restricted`.
#[cfg(feature = "k8s")]
const K8S_NON_ROOT_UID: i64 = 1000;

/// Poll interval in milliseconds while waiting for an ephemeral Kubernetes `Pod` to report Ready.
#[cfg(feature = "k8s")]
const K8S_POD_READY_POLL_MS: u64 = 250;

/// Shared leader election coordinator supporting both real PostgreSQL
/// `pg_try_advisory_lock` sessions and an in-memory double for offline unit tests.
#[derive(Clone)]
pub struct LeaderElector {
    backend: LeaderElectorBackend,
}

#[derive(Clone)]
enum LeaderElectorBackend {
    InMemory(Arc<Mutex<LeaderElectorState>>),
    Postgres(Arc<PostgresLeaderElector>),
}

impl std::fmt::Debug for LeaderElector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.backend {
            LeaderElectorBackend::InMemory(_) => f.write_str("LeaderElector::InMemory"),
            LeaderElectorBackend::Postgres(_) => f.write_str("LeaderElector::Postgres"),
        }
    }
}

impl Default for LeaderElector {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Default)]
struct LeaderElectorState {
    term: u64,
    active: Option<LeaderLease>,
}

impl LeaderElector {
    /// Creates an in-memory [`LeaderElector`] for offline unit tests without PostgreSQL.
    #[must_use]
    pub fn new() -> Self {
        Self {
            backend: LeaderElectorBackend::InMemory(Arc::new(Mutex::new(
                LeaderElectorState::default(),
            ))),
        }
    }

    /// Creates a real PostgreSQL [`LeaderElector`] executing `pg_try_advisory_lock` on a
    /// dedicated pinned database session.
    #[must_use]
    pub fn postgres(config: PostgresConfig) -> Self {
        Self {
            backend: LeaderElectorBackend::Postgres(Arc::new(PostgresLeaderElector::new(
                config,
                POSTGRES_LEADER_ADVISORY_LOCK_KEY,
            ))),
        }
    }

    /// Creates a real PostgreSQL [`LeaderElector`] using an explicit advisory `lock_key`
    /// (useful for isolating concurrent test suites against one shared Postgres instance).
    #[must_use]
    pub fn postgres_with_key(config: PostgresConfig, lock_key: i64) -> Self {
        Self {
            backend: LeaderElectorBackend::Postgres(Arc::new(PostgresLeaderElector::new(
                config, lock_key,
            ))),
        }
    }

    /// Returns `true` when backed by real PostgreSQL advisory locks.
    #[must_use]
    pub fn is_postgres(&self) -> bool {
        matches!(self.backend, LeaderElectorBackend::Postgres(_))
    }

    /// Attempts non-blocking leader acquisition asynchronously against PostgreSQL
    /// (`SELECT pg_try_advisory_lock($1)`) or the in-memory test coordinator.
    pub async fn try_acquire_async(
        &self,
        leader_id: &str,
        internal_url: &str,
        now_ms: i64,
        lease_ttl_ms: i64,
    ) -> Result<(LeaderRole, LeaderLease), StoreError> {
        match &self.backend {
            LeaderElectorBackend::Postgres(pg) => {
                pg.try_acquire(leader_id, internal_url, now_ms, lease_ttl_ms)
                    .await
            }
            LeaderElectorBackend::InMemory(_) => {
                Ok(self.try_acquire(leader_id, internal_url, now_ms, lease_ttl_ms))
            }
        }
    }

    /// Explicitly releases the leader advisory lock asynchronously.
    pub async fn release_async(&self, leader_id: &str) -> Result<bool, StoreError> {
        match &self.backend {
            LeaderElectorBackend::Postgres(pg) => pg.release().await,
            LeaderElectorBackend::InMemory(_) => Ok(self.release_or_kill(leader_id)),
        }
    }

    /// Reads the currently active leader lease asynchronously.
    pub async fn current_leader_async(&self) -> Result<Option<LeaderLease>, StoreError> {
        match &self.backend {
            LeaderElectorBackend::Postgres(pg) => pg.current_leader().await,
            LeaderElectorBackend::InMemory(_) => Ok(self.current_leader()),
        }
    }

    /// Attempts non-blocking leader acquisition synchronously on the in-memory test backend.
    /// Returns `(LeaderRole::Active, lease)` when acquired or renewed by the same leader,
    /// or `(LeaderRole::Standby, active_lease)` when another live leader holds the lease.
    pub fn try_acquire(
        &self,
        leader_id: &str,
        internal_url: &str,
        now_ms: i64,
        lease_ttl_ms: i64,
    ) -> (LeaderRole, LeaderLease) {
        let LeaderElectorBackend::InMemory(ref inner) = self.backend else {
            return (
                LeaderRole::Standby,
                LeaderLease {
                    leader_id: "postgres-use-async".to_string(),
                    term: 0,
                    internal_url: String::new(),
                    acquired_at_ms: now_ms,
                    expires_at_ms: now_ms,
                },
            );
        };
        let Ok(mut guard) = inner.lock() else {
            return (
                LeaderRole::Standby,
                LeaderLease {
                    leader_id: "unknown".to_string(),
                    term: 0,
                    internal_url: String::new(),
                    acquired_at_ms: now_ms,
                    expires_at_ms: now_ms,
                },
            );
        };
        if let Some(ref current) = guard.active {
            if current.expires_at_ms > now_ms && current.leader_id != leader_id {
                return (LeaderRole::Standby, current.clone());
            }
            if current.leader_id == leader_id && current.expires_at_ms > now_ms {
                let renewed = LeaderLease {
                    leader_id: current.leader_id.clone(),
                    term: current.term,
                    internal_url: internal_url.to_string(),
                    acquired_at_ms: current.acquired_at_ms,
                    expires_at_ms: now_ms.saturating_add(lease_ttl_ms),
                };
                guard.active = Some(renewed.clone());
                return (LeaderRole::Active, renewed);
            }
        }
        guard.term = guard.term.saturating_add(1);
        let lease = LeaderLease {
            leader_id: leader_id.to_string(),
            term: guard.term,
            internal_url: internal_url.to_string(),
            acquired_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(lease_ttl_ms),
        };
        guard.active = Some(lease.clone());
        (LeaderRole::Active, lease)
    }

    /// Simulates immediate death/release of `leader_id` on the in-memory test backend.
    pub fn release_or_kill(&self, leader_id: &str) -> bool {
        let LeaderElectorBackend::InMemory(ref inner) = self.backend else {
            return false;
        };
        let Ok(mut guard) = inner.lock() else {
            return false;
        };
        if guard
            .active
            .as_ref()
            .is_some_and(|l| l.leader_id == leader_id)
        {
            guard.active = None;
            return true;
        }
        false
    }

    /// Returns the currently active leader lease on the in-memory test backend, if any.
    pub fn current_leader(&self) -> Option<LeaderLease> {
        let LeaderElectorBackend::InMemory(ref inner) = self.backend else {
            return None;
        };
        inner.lock().ok().and_then(|g| g.active.clone())
    }
}

/// Typed Kubernetes API resources constructed via `k8s-openapi` for one ephemeral environment.
#[cfg(feature = "k8s")]
#[derive(Debug, Clone)]
pub struct TypedK8sResources {
    pub namespace: Namespace,
    pub network_policy: NetworkPolicy,
    pub pod: Pod,
    pub services: Vec<Service>,
}

/// Builds validated, `PodSecurity: restricted`, default-deny egress `k8s-openapi` objects
/// (`Namespace`, `NetworkPolicy`, `Pod`, `Service`) with zero host paths or `docker.sock`.
#[cfg(feature = "k8s")]
pub fn build_typed_k8s_resources(
    run_id: &str,
    spec: &EnvironmentSpec,
    allowed_registries: &[String],
) -> Result<(TypedK8sResources, K8sEnvironmentManifests), EnvValidationError> {
    validate_environment_spec(spec, allowed_registries)?;
    let manifests = generate_k8s_environment_manifests(run_id, spec, allowed_registries)?;
    let ns_name = manifests.namespace.clone();

    let mut ns_labels = BTreeMap::new();
    ns_labels.insert(
        "pod-security.kubernetes.io/enforce".to_string(),
        "restricted".to_string(),
    );
    ns_labels.insert("com.yunta.run".to_string(), run_id.to_string());
    ns_labels.insert("com.yunta.env".to_string(), spec.name.clone());

    let namespace = Namespace {
        metadata: ObjectMeta {
            name: Some(ns_name.clone()),
            labels: Some(ns_labels),
            ..Default::default()
        },
        ..Default::default()
    };

    // Default-deny egress `NetworkPolicy`: empty egress list blocks all internet, LAN, and
    // cloud metadata (`169.254.169.254`) egress from every pod in the namespace.
    let network_policy = NetworkPolicy {
        metadata: ObjectMeta {
            name: Some("yunta-deny-all-egress".to_string()),
            namespace: Some(ns_name.clone()),
            ..Default::default()
        },
        spec: Some(NetworkPolicySpec {
            pod_selector: Some(LabelSelector::default()),
            policy_types: Some(vec!["Egress".to_string()]),
            egress: Some(Vec::new()),
            ingress: None,
        }),
    };

    let mut pod_labels = BTreeMap::new();
    pod_labels.insert("app".to_string(), "yunta-env".to_string());
    pod_labels.insert("com.yunta.run".to_string(), run_id.to_string());
    pod_labels.insert("com.yunta.env".to_string(), spec.name.clone());

    let mut containers = Vec::new();
    let mut services = Vec::new();
    for (svc_name, svc) in &spec.services {
        let mut limits = BTreeMap::new();
        limits.insert("cpu".to_string(), Quantity(svc.resources.cpu.clone()));
        limits.insert("memory".to_string(), Quantity(svc.resources.memory.clone()));

        let env_vars: Vec<EnvVar> = svc
            .env
            .iter()
            .map(|(k, v)| EnvVar {
                name: k.clone(),
                value: Some(v.clone()),
                ..Default::default()
            })
            .collect();

        containers.push(Container {
            name: svc_name.clone(),
            image: Some(svc.image.clone()),
            ports: Some(vec![ContainerPort {
                container_port: i32::from(svc.port),
                protocol: Some("TCP".to_string()),
                ..Default::default()
            }]),
            env: (!env_vars.is_empty()).then_some(env_vars),
            resources: Some(ResourceRequirements {
                limits: Some(limits),
                ..Default::default()
            }),
            security_context: Some(SecurityContext {
                allow_privilege_escalation: Some(false),
                run_as_non_root: Some(true),
                capabilities: Some(Capabilities {
                    drop: Some(vec!["ALL".to_string()]),
                    ..Default::default()
                }),
                seccomp_profile: Some(SeccompProfile {
                    type_: "RuntimeDefault".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        });

        let mut selector = BTreeMap::new();
        selector.insert("app".to_string(), "yunta-env".to_string());
        services.push(Service {
            metadata: ObjectMeta {
                name: Some(svc_name.clone()),
                namespace: Some(ns_name.clone()),
                ..Default::default()
            },
            spec: Some(ServiceSpec {
                selector: Some(selector),
                ports: Some(vec![ServicePort {
                    name: Some("svc".to_string()),
                    port: i32::from(svc.port),
                    target_port: Some(IntOrString::Int(i32::from(svc.port))),
                    protocol: Some("TCP".to_string()),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        });
    }

    let pod = Pod {
        metadata: ObjectMeta {
            name: Some("yunta-env-pod".to_string()),
            namespace: Some(ns_name),
            labels: Some(pod_labels),
            ..Default::default()
        },
        spec: Some(PodSpec {
            automount_service_account_token: Some(false),
            security_context: Some(PodSecurityContext {
                run_as_non_root: Some(true),
                run_as_user: Some(K8S_NON_ROOT_UID),
                seccomp_profile: Some(SeccompProfile {
                    type_: "RuntimeDefault".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            containers,
            ..Default::default()
        }),
        ..Default::default()
    };

    Ok((
        TypedK8sResources {
            namespace,
            network_policy,
            pod,
            services,
        },
        manifests,
    ))
}

/// Active Kubernetes ephemeral environment namespace record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionedK8sEnv {
    pub stack_id: String,
    pub manifests: K8sEnvironmentManifests,
}

#[derive(Clone)]
enum K8sEnvBackend {
    InMemory,
    #[cfg(feature = "k8s")]
    Cluster(Client),
}

/// Kubernetes ephemeral environment controller enforcing registry/digest policy,
/// `PodSecurity: restricted`, default-deny egress `NetworkPolicy`, and `parallel_environments`,
/// backed by real `kube::Client` API calls when built with the `k8s` feature and connected to a
/// cluster (or deterministic in-memory manifest verification for offline tests).
#[derive(Clone)]
pub struct K8sEnvManager {
    backend: K8sEnvBackend,
    parallel_limit: u32,
    active: Arc<Mutex<BTreeMap<String, ProvisionedK8sEnv>>>,
    reserving: Arc<Mutex<std::collections::BTreeSet<String>>>,
}

impl std::fmt::Debug for K8sEnvManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("K8sEnvManager")
            .field("is_cluster", &self.is_cluster_connected())
            .field("parallel_limit", &self.parallel_limit)
            .field("active_count", &self.active_count())
            .finish()
    }
}

impl K8sEnvManager {
    /// Creates an in-memory [`K8sEnvManager`] capped at `parallel_limit` concurrent namespaces.
    pub fn new(parallel_limit: u32) -> Self {
        Self {
            backend: K8sEnvBackend::InMemory,
            parallel_limit: parallel_limit.max(1),
            active: Arc::new(Mutex::new(BTreeMap::new())),
            reserving: Arc::new(Mutex::new(std::collections::BTreeSet::new())),
        }
    }

    /// Creates a real cluster-connected [`K8sEnvManager`] using an explicit `kube::Client`.
    #[cfg(feature = "k8s")]
    pub fn with_client(client: Client, parallel_limit: u32) -> Self {
        Self {
            backend: K8sEnvBackend::Cluster(client),
            parallel_limit: parallel_limit.max(1),
            active: Arc::new(Mutex::new(BTreeMap::new())),
            reserving: Arc::new(Mutex::new(std::collections::BTreeSet::new())),
        }
    }

    /// Attempts to connect to Kubernetes from standard kubeconfig or in-cluster service account
    /// credentials via `kube::Client::try_default`.
    #[cfg(feature = "k8s")]
    pub async fn try_from_kube_config(parallel_limit: u32) -> Result<Self, String> {
        let client = Client::try_default()
            .await
            .map_err(|e| format!("cannot connect to Kubernetes cluster: {e}"))?;
        Ok(Self::with_client(client, parallel_limit))
    }

    /// Returns an actionable error when the binary was built without the optional `k8s` feature.
    #[cfg(not(feature = "k8s"))]
    pub async fn try_from_kube_config(_parallel_limit: u32) -> Result<Self, String> {
        Err(
            "Kubernetes cluster provisioning is disabled in this build; compile `yunta-engine` with the `k8s` feature enabled"
                .to_string(),
        )
    }

    /// Returns `true` when connected to a live Kubernetes API server.
    #[must_use]
    pub fn is_cluster_connected(&self) -> bool {
        match &self.backend {
            K8sEnvBackend::InMemory => false,
            #[cfg(feature = "k8s")]
            K8sEnvBackend::Cluster(_) => true,
        }
    }

    /// Validates `spec` and provisions a `PodSecurity: restricted` namespace + default-deny egress
    /// `NetworkPolicy` synchronously on the in-memory controller.
    pub fn provision(
        &self,
        run_id: &str,
        spec: &EnvironmentSpec,
        allowed_registries: &[String],
    ) -> Result<ProvisionedK8sEnv, EnvValidationError> {
        validate_environment_spec(spec, allowed_registries)?;
        let manifests = generate_k8s_environment_manifests(run_id, spec, allowed_registries)?;
        let stack_id = format!("k8s__{run_id}__{}", spec.name);
        let Ok(mut guard) = self.active.lock() else {
            return Err(EnvValidationError::ParallelLimitExceeded(
                spec.name.clone(),
                self.parallel_limit,
            ));
        };
        let Ok(reserving) = self.reserving.lock() else {
            return Err(EnvValidationError::ParallelLimitExceeded(
                spec.name.clone(),
                self.parallel_limit,
            ));
        };
        if let Some(existing) = guard.get(&stack_id) {
            return Ok(existing.clone());
        }
        let total = guard.len().saturating_add(reserving.len());
        if reserving.contains(&stack_id)
            || total >= usize::try_from(self.parallel_limit).unwrap_or(usize::MAX)
        {
            return Err(EnvValidationError::ParallelLimitExceeded(
                spec.name.clone(),
                self.parallel_limit,
            ));
        }
        let rec = ProvisionedK8sEnv {
            stack_id: stack_id.clone(),
            manifests,
        };
        guard.insert(stack_id, rec.clone());
        Ok(rec)
    }

    /// Validates `spec` and provisions the typed `Namespace`, default-deny egress `NetworkPolicy`,
    /// hardened `Pod`, and `Service` objects asynchronously against Kubernetes (or in-memory).
    pub async fn provision_async(
        &self,
        run_id: &str,
        spec: &EnvironmentSpec,
        allowed_registries: &[String],
    ) -> Result<ProvisionedK8sEnv, String> {
        #[cfg(feature = "k8s")]
        let (resources, manifests) = build_typed_k8s_resources(run_id, spec, allowed_registries)
            .map_err(|e| e.to_string())?;
        #[cfg(not(feature = "k8s"))]
        let manifests = {
            validate_environment_spec(spec, allowed_registries).map_err(|e| e.to_string())?;
            generate_k8s_environment_manifests(run_id, spec, allowed_registries)
                .map_err(|e| e.to_string())?
        };
        let stack_id = format!("k8s__{run_id}__{}", spec.name);
        struct K8sReservingGuard {
            reserving: Arc<Mutex<BTreeSet<String>>>,
            stack_id: Option<String>,
        }
        impl K8sReservingGuard {
            fn defuse(&mut self) {
                self.stack_id = None;
            }
        }
        impl Drop for K8sReservingGuard {
            fn drop(&mut self) {
                if let Some(id) = self.stack_id.take() {
                    if let Ok(mut set) = self.reserving.lock() {
                        set.remove(&id);
                    }
                }
            }
        }

        {
            let guard = self
                .active
                .lock()
                .map_err(|_| "k8s env lock poisoned".to_string())?;
            let mut reserving = self
                .reserving
                .lock()
                .map_err(|_| "k8s env reserving lock poisoned".to_string())?;
            if let Some(existing) = guard.get(&stack_id) {
                return Ok(existing.clone());
            }
            if reserving.contains(&stack_id) {
                return Err(format!(
                    "k8s environment `{stack_id}` is already being provisioned"
                ));
            }
            let total = guard.len().saturating_add(reserving.len());
            if total >= usize::try_from(self.parallel_limit).unwrap_or(usize::MAX) {
                return Err(EnvValidationError::ParallelLimitExceeded(
                    spec.name.clone(),
                    self.parallel_limit,
                )
                .to_string());
            }
            reserving.insert(stack_id.clone());
        }
        let mut reserve_guard = K8sReservingGuard {
            reserving: Arc::clone(&self.reserving),
            stack_id: Some(stack_id.clone()),
        };

        let apply_all: Result<(), String> = async {
            #[cfg(feature = "k8s")]
            if let K8sEnvBackend::Cluster(ref client) = self.backend {
                let ns_name = manifests.namespace.clone();
                let pp = PostParams::default();
                let ns_api: Api<Namespace> = Api::all(client.clone());
                ns_api
                    .create(&pp, &resources.namespace)
                    .await
                    .map_err(|e| format!("k8s create namespace `{ns_name}` failed: {e}"))?;

                let apply_res: Result<(), String> = async {
                    let np_api: Api<NetworkPolicy> = Api::namespaced(client.clone(), &ns_name);
                    np_api
                        .create(&pp, &resources.network_policy)
                        .await
                        .map_err(|e| format!("k8s create NetworkPolicy failed: {e}"))?;

                    let pod_api: Api<Pod> = Api::namespaced(client.clone(), &ns_name);
                    pod_api
                        .create(&pp, &resources.pod)
                        .await
                        .map_err(|e| format!("k8s create Pod failed: {e}"))?;

                    let svc_api: Api<Service> = Api::namespaced(client.clone(), &ns_name);
                    for svc in &resources.services {
                        svc_api
                            .create(&pp, svc)
                            .await
                            .map_err(|e| format!("k8s create Service failed: {e}"))?;
                    }

                    let timeout_secs = spec
                        .services
                        .values()
                        .filter_map(|s| s.readiness.as_ref().map(|r| r.timeout_secs))
                        .max()
                        .unwrap_or(DEFAULT_SERVICE_READINESS_TIMEOUT_SECS);
                    wait_for_k8s_pod_ready(&pod_api, "yunta-env-pod", timeout_secs).await?;
                    Ok(())
                }
                .await;

                if let Err(err) = apply_res {
                    // best-effort: roll back namespace creation if Pod/Service/NetworkPolicy apply fails.
                    let _ = ns_api.delete(&ns_name, &DeleteParams::default()).await;
                    return Err(err);
                }
            }
            Ok(())
        }
        .await;

        apply_all?;

        let rec = ProvisionedK8sEnv {
            stack_id: stack_id.clone(),
            manifests,
        };
        let mut guard = self
            .active
            .lock()
            .map_err(|_| "k8s env lock poisoned".to_string())?;
        if let Ok(mut reserving) = self.reserving.lock() {
            reserving.remove(&stack_id);
        }
        reserve_guard.defuse();
        guard.insert(stack_id, rec.clone());
        Ok(rec)
    }

    /// Deletes the provisioned namespace cleanly synchronously and returns `(elapsed_ms, remaining_count)`.
    pub fn release(&self, stack_id: &str) -> Result<(u64, usize), String> {
        let t0 = Instant::now();
        let mut guard = self
            .active
            .lock()
            .map_err(|_| "k8s env lock poisoned".to_string())?;
        if guard.remove(stack_id).is_none() {
            return Err(format!("k8s environment `{stack_id}` not found"));
        }
        let remaining = guard.len();
        let elapsed_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok((elapsed_ms, remaining))
    }

    /// Deletes the provisioned namespace asynchronously from Kubernetes (when connected) and
    /// returns `(elapsed_ms, remaining_count)`.
    pub async fn release_async(&self, stack_id: &str) -> Result<(u64, usize), String> {
        let t0 = Instant::now();
        let removed = {
            let mut guard = self
                .active
                .lock()
                .map_err(|_| "k8s env lock poisoned".to_string())?;
            guard
                .remove(stack_id)
                .ok_or_else(|| format!("k8s environment `{stack_id}` not found"))?
        };
        #[cfg(feature = "k8s")]
        if let K8sEnvBackend::Cluster(ref client) = self.backend {
            let ns_api: Api<Namespace> = Api::all(client.clone());
            // best-effort: delete isolated Kubernetes namespace on environment teardown.
            let _ = ns_api
                .delete(&removed.manifests.namespace, &DeleteParams::default())
                .await;
        }
        #[cfg(not(feature = "k8s"))]
        drop(removed);
        let remaining = self.active_count();
        let elapsed_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok((elapsed_ms, remaining))
    }

    /// Releases every active Kubernetes ephemeral namespace provisioned across all runs, all at
    /// the same time.
    pub async fn release_all_async(&self) -> usize {
        let stacks: Vec<String> = self
            .active
            .lock()
            .map(|g| g.keys().cloned().collect())
            .unwrap_or_default();
        let released = stacks.iter().map(|stack| self.release_async(stack));
        let released = futures_util::future::join_all(released).await;
        released.into_iter().flatten().count()
    }

    /// Releases every active Kubernetes ephemeral namespace provisioned for `run_id`
    /// and returns the released environment names.
    pub async fn release_all_for_run(&self, run_id: &str) -> Vec<String> {
        let prefix = format!("k8s__{run_id}__");
        let stacks: Vec<String> = self
            .active
            .lock()
            .map(|g| {
                g.keys()
                    .filter(|k| k.starts_with(&prefix))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let mut released_names = Vec::new();
        for stack_id in stacks {
            if self.release_async(&stack_id).await.is_ok() {
                if let Some(name) = stack_id.strip_prefix(&prefix) {
                    released_names.push(name.to_string());
                }
            }
        }
        released_names
    }

    /// Number of currently active K8s ephemeral namespaces.
    pub fn active_count(&self) -> usize {
        self.active.lock().map(|g| g.len()).unwrap_or(0)
    }
}

#[cfg(feature = "k8s")]
async fn wait_for_k8s_pod_ready(
    pod_api: &Api<Pod>,
    pod_name: &str,
    timeout_secs: u32,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(u64::from(timeout_secs.max(1)));
    while Instant::now() < deadline {
        if let Ok(pod) = pod_api.get(pod_name).await {
            let ready = pod
                .status
                .as_ref()
                .and_then(|s| s.conditions.as_ref())
                .is_some_and(|conds| {
                    conds
                        .iter()
                        .any(|c| c.type_ == "Ready" && c.status == "True")
                });
            if ready {
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(K8S_POD_READY_POLL_MS)).await;
    }
    Err(format!(
        "k8s pod `{pod_name}` did not become Ready within {timeout_secs}s"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::environment::{
        EnvResetStrategy, EnvServiceResources, EnvServiceSpec, DEFAULT_ENV_MAX_TTL_SECS,
    };

    #[cfg(feature = "k8s")]
    #[test]
    fn builds_typed_k8s_resources_with_restricted_pod_security_and_deny_all_egress() {
        let digest = "c".repeat(64);
        let mut services = BTreeMap::new();
        services.insert(
            "postgres".to_string(),
            EnvServiceSpec {
                image: format!("registry.example/org/postgres@sha256:{digest}"),
                port: 5432,
                env: BTreeMap::from([("POSTGRES_DB".to_string(), "test".to_string())]),
                readiness: None,
                resources: EnvServiceResources::default(),
            },
        );
        let spec = EnvironmentSpec {
            name: "pg".to_string(),
            max_total_ttl_secs: DEFAULT_ENV_MAX_TTL_SECS,
            reset_strategy: EnvResetStrategy::Recreate,
            seed_command: None,
            services,
        };
        let (typed, manifests) =
            build_typed_k8s_resources("run_01", &spec, &["registry.example".to_string()]).unwrap();
        assert_eq!(
            typed
                .namespace
                .metadata
                .labels
                .as_ref()
                .and_then(|m| m.get("pod-security.kubernetes.io/enforce"))
                .map(String::as_str),
            Some("restricted")
        );
        assert_eq!(
            typed
                .network_policy
                .spec
                .as_ref()
                .and_then(|s| s.egress.as_ref())
                .map(Vec::len),
            Some(0)
        );
        let pod_spec = typed.pod.spec.as_ref().unwrap();
        assert_eq!(pod_spec.automount_service_account_token, Some(false));
        assert!(pod_spec.volumes.is_none());
        assert_eq!(typed.services.len(), 1);
        assert!(manifests.namespace.starts_with("yunta-env-"));
    }

    #[tokio::test]
    async fn in_memory_k8s_manager_provisions_and_releases_all() {
        let digest = "d".repeat(64);
        let mut services = BTreeMap::new();
        services.insert(
            "postgres".to_string(),
            EnvServiceSpec {
                image: format!("registry.example/org/postgres@sha256:{digest}"),
                port: 5432,
                env: BTreeMap::new(),
                readiness: None,
                resources: EnvServiceResources::default(),
            },
        );
        let spec = EnvironmentSpec {
            name: "pg".to_string(),
            max_total_ttl_secs: DEFAULT_ENV_MAX_TTL_SECS,
            reset_strategy: EnvResetStrategy::Recreate,
            seed_command: None,
            services,
        };
        let mgr = K8sEnvManager::new(2);
        assert!(!mgr.is_cluster_connected());
        let prov = mgr
            .provision_async("run_01", &spec, &["registry.example".to_string()])
            .await
            .unwrap();
        assert!(prov.manifests.namespace.starts_with("yunta-env-"));
        assert_eq!(mgr.active_count(), 1);
        assert_eq!(mgr.release_all_async().await, 1);
        assert_eq!(mgr.active_count(), 0);
        #[cfg(not(feature = "k8s"))]
        {
            let err = K8sEnvManager::try_from_kube_config(1).await.unwrap_err();
            assert!(err.contains("k8s"));
        }
    }
}
