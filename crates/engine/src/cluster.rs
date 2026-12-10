//! Active-Passive Control-Plane leader election (`pg_try_advisory_lock`),
//! failover coordination, and Kubernetes ephemeral environment controller double.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use yunta_domain::cluster::{
    generate_k8s_environment_manifests, K8sEnvironmentManifests, LeaderLease, LeaderRole,
};
use yunta_domain::environment::{EnvValidationError, EnvironmentSpec};

/// Advisory lock key used by Active-Passive Control Plane instances in PostgreSQL.
pub const POSTGRES_LEADER_ADVISORY_LOCK_KEY: i64 = 0x5955_4E54_415F_4C44;

/// Canonical PostgreSQL SQL statement acquiring the leader advisory lock without blocking.
pub const POSTGRES_TRY_LEADER_LOCK_SQL: &str = "SELECT pg_try_advisory_lock($1)";

/// Shared leader election coordinator backing Active-Passive failover tests and Profile 3 control planes.
#[derive(Debug, Default, Clone)]
pub struct LeaderElector {
    inner: Arc<Mutex<LeaderElectorState>>,
}

#[derive(Debug, Default)]
struct LeaderElectorState {
    term: u64,
    active: Option<LeaderLease>,
}

impl LeaderElector {
    /// Creates an empty [`LeaderElector`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Attempts non-blocking leader acquisition (`pg_try_advisory_lock` semantics).
    /// Returns `(LeaderRole::Active, lease)` when acquired or renewed by the same leader,
    /// or `(LeaderRole::Standby, active_lease)` when another live leader holds the lease.
    pub fn try_acquire(
        &self,
        leader_id: &str,
        internal_url: &str,
        now_ms: i64,
        lease_ttl_ms: i64,
    ) -> (LeaderRole, LeaderLease) {
        let Ok(mut guard) = self.inner.lock() else {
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

    /// Simulates immediate death/release of `leader_id` so a standby can fail over.
    pub fn release_or_kill(&self, leader_id: &str) -> bool {
        let Ok(mut guard) = self.inner.lock() else {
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

    /// Returns the currently active leader lease, if any.
    pub fn current_leader(&self) -> Option<LeaderLease> {
        self.inner.lock().ok().and_then(|g| g.active.clone())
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
