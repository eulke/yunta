//! Compose ephemeral test environment lifecycle, egress-blocked network generation,
//! concurrency cap enforcement, and per-service [`crate::confinement::EnvEndpoint`] binding.
//!
//! Spawning `docker compose` / `podman compose` stays strictly inside `yunta-sandbox`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use thiserror::Error;
use yunta_domain::environment::{
    generate_compose_yaml, validate_environment_spec, EnvEndpointBinding, EnvValidationError,
    EnvironmentSpec,
};

use crate::confinement::EnvEndpoint;

/// First local port allocated for deterministic loopback service forwarders.
const FORWARDER_PORT_BASE: u16 = 25_000;

/// Backend strategy for ephemeral Compose stacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposeBackend {
    /// Deterministic in-memory double for unit/contract suites without a container daemon.
    InMemory,
    /// Real OCI Compose CLI (`docker` or `podman`), strictly owned by `yunta-sandbox`.
    Cli { binary: String },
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

/// Teardown metrics returned by [`ComposeEnvManager::release`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeardownReport {
    pub stack_id: String,
    pub elapsed_ms: u64,
    pub remaining_stacks: usize,
}

/// Error provisioning or tearing down an ephemeral Compose environment.
#[derive(Debug, Error)]
pub enum ComposeError {
    #[error(transparent)]
    Validation(#[from] EnvValidationError),
    #[error("environment stack `{0}` not found")]
    NotFound(String),
    #[error("compose I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("compose command failed: {0}")]
    Command(String),
    #[error("compose manager lock poisoned")]
    LockPoisoned,
}

/// Thread-safe manager enforcing `limits.parallel_environments`, registry/digest
/// validation before pull, `internal: true` Compose networks, and zero-leak teardown.
#[derive(Debug, Clone)]
pub struct ComposeEnvManager {
    backend: ComposeBackend,
    state_root: PathBuf,
    parallel_limit: u32,
    active: Arc<Mutex<BTreeMap<String, ProvisionedEnvironment>>>,
}

impl ComposeEnvManager {
    /// Creates a new manager storing generated Compose files and socket descriptors under `state_root`.
    pub fn new(backend: ComposeBackend, state_root: PathBuf, parallel_limit: u32) -> Self {
        Self {
            backend,
            state_root,
            parallel_limit: parallel_limit.max(1),
            active: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Returns the number of currently active environment stacks.
    pub fn active_count(&self) -> usize {
        self.active.lock().map(|g| g.len()).unwrap_or(0)
    }

    /// Validates `spec` against `allowed_registries`, checks `limits.parallel_environments`,
    /// writes the egress-blocked `docker-compose.yml` (`internal: true`), provisions the stack,
    /// and returns per-service forwarder endpoints.
    pub fn provision(
        &self,
        run_id: &str,
        spec: &EnvironmentSpec,
        allowed_registries: &[String],
    ) -> Result<ProvisionedEnvironment, ComposeError> {
        validate_environment_spec(spec, allowed_registries)?;

        let stack_id = format!("{run_id}__{}", spec.name);
        {
            let guard = self.active.lock().map_err(|_| ComposeError::LockPoisoned)?;
            if guard.len() >= usize::try_from(self.parallel_limit).unwrap_or(usize::MAX)
                && !guard.contains_key(&stack_id)
            {
                return Err(ComposeError::Validation(
                    EnvValidationError::ParallelLimitExceeded(
                        spec.name.clone(),
                        self.parallel_limit,
                    ),
                ));
            }
        }

        let env_dir = self.state_root.join("env").join(&stack_id);
        std::fs::create_dir_all(&env_dir)?;
        let compose_yaml = generate_compose_yaml(run_id, spec);
        let compose_path = env_dir.join("docker-compose.yml");
        std::fs::write(&compose_path, &compose_yaml)?;

        if let ComposeBackend::Cli { ref binary } = self.backend {
            run_compose_cmd(binary, &compose_path, &stack_id, &["up", "-d", "--wait"])?;
        }

        let mut endpoints = Vec::new();
        let mut sandbox_endpoints = Vec::new();
        for (idx, (svc_name, _svc)) in spec.services.iter().enumerate() {
            let offset = u16::try_from(idx).unwrap_or(0);
            let local_port = FORWARDER_PORT_BASE.saturating_add(offset);
            let sock_path = env_dir.join(format!("{svc_name}.sock"));
            let unix_socket = if cfg!(target_os = "macos") {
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

        let provisioned = ProvisionedEnvironment {
            stack_id: stack_id.clone(),
            run_id: run_id.to_string(),
            env_name: spec.name.clone(),
            compose_path,
            compose_yaml,
            endpoints,
            sandbox_endpoints,
        };
        let mut guard = self.active.lock().map_err(|_| ComposeError::LockPoisoned)?;
        guard.insert(stack_id, provisioned.clone());
        Ok(provisioned)
    }

    /// Tears down the provisioned stack, removes volumes/orphans and temporary files,
    /// and reports teardown duration and remaining active stack count.
    pub fn release(&self, stack_id: &str) -> Result<TeardownReport, ComposeError> {
        let t0 = Instant::now();
        let removed = {
            let mut guard = self.active.lock().map_err(|_| ComposeError::LockPoisoned)?;
            guard
                .remove(stack_id)
                .ok_or_else(|| ComposeError::NotFound(stack_id.to_string()))?
        };

        if let ComposeBackend::Cli { ref binary } = self.backend {
            run_compose_cmd(
                binary,
                &removed.compose_path,
                &removed.stack_id,
                &["down", "-v", "--remove-orphans"],
            )?;
        }
        if let Some(dir) = removed.compose_path.parent() {
            if dir.exists() {
                std::fs::remove_dir_all(dir)?;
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
}

fn run_compose_cmd(
    binary: &str,
    compose_path: &Path,
    project_name: &str,
    sub_args: &[&str],
) -> Result<(), ComposeError> {
    let mut cmd = Command::new(binary);
    cmd.args([
        "compose",
        "-p",
        project_name,
        "-f",
        &compose_path.to_string_lossy(),
    ]);
    cmd.args(sub_args);
    let output = cmd.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(ComposeError::Command(format!(
            "`{binary} compose` exited with {}: {}",
            output.status,
            stderr.trim()
        )));
    }
    Ok(())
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
}
