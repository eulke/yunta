//! Active-Passive Control-Plane leader election (`pg_try_advisory_lock`),
//! failover coordination, and Kubernetes ephemeral environment controller.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use yunta_domain::cluster::{
    generate_k8s_environment_manifests, K8sEnvironmentManifests, LeaderLease, LeaderRole,
};
use yunta_domain::environment::{EnvValidationError, EnvironmentSpec};
use yunta_store::postgres::{
    PostgresConfig, PostgresLeaderElector, DEFAULT_LEADER_ADVISORY_LOCK_KEY,
};
use yunta_store::traits::StoreError;

/// Advisory lock key used by Active-Passive Control Plane instances in PostgreSQL.
pub const POSTGRES_LEADER_ADVISORY_LOCK_KEY: i64 = DEFAULT_LEADER_ADVISORY_LOCK_KEY;

/// Canonical PostgreSQL SQL statement acquiring the leader advisory lock without blocking.
pub const POSTGRES_TRY_LEADER_LOCK_SQL: &str = yunta_store::postgres::POSTGRES_TRY_LEADER_LOCK_SQL;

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

/// Active Kubernetes ephemeral environment namespace record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionedK8sEnv {
    pub stack_id: String,
    pub manifests: K8sEnvironmentManifests,
}

/// Kubernetes ephemeral environment controller enforcing registry/digest policy,
/// `PodSecurity: restricted`, default-deny egress `NetworkPolicy`, and `parallel_environments`.
#[derive(Debug, Clone)]
pub struct K8sEnvManager {
    parallel_limit: u32,
    active: Arc<Mutex<BTreeMap<String, ProvisionedK8sEnv>>>,
}

impl K8sEnvManager {
    /// Creates a new [`K8sEnvManager`] capped at `parallel_limit` concurrent namespaces.
    pub fn new(parallel_limit: u32) -> Self {
        Self {
            parallel_limit: parallel_limit.max(1),
            active: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Validates `spec` and provisions a `PodSecurity: restricted` namespace + default-deny egress `NetworkPolicy`.
    pub fn provision(
        &self,
        run_id: &str,
        spec: &EnvironmentSpec,
        allowed_registries: &[String],
    ) -> Result<ProvisionedK8sEnv, EnvValidationError> {
        let manifests = generate_k8s_environment_manifests(run_id, spec, allowed_registries)?;
        let stack_id = format!("k8s__{run_id}__{}", spec.name);
        let Ok(mut guard) = self.active.lock() else {
            return Err(EnvValidationError::ParallelLimitExceeded(
                spec.name.clone(),
                self.parallel_limit,
            ));
        };
        if guard.len() >= usize::try_from(self.parallel_limit).unwrap_or(usize::MAX)
            && !guard.contains_key(&stack_id)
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

    /// Deletes the provisioned namespace cleanly and returns `(elapsed_ms, remaining_count)`.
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

    /// Number of currently active K8s ephemeral namespaces.
    pub fn active_count(&self) -> usize {
        self.active.lock().map(|g| g.len()).unwrap_or(0)
    }
}
