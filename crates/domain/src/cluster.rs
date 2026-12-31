//! Cluster coordination domain model: Active-Passive leader lease, Weighted Fair
//! Queuing (WFQ) with safe preemption, worker fencing (`lease_epoch`), filtered
//! bounded checkpoints (`<= 32 MiB`), Kubernetes ephemeral environment manifests,
//! and deployment status for Adoption Level 3 gating.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::environment::{validate_environment_spec, EnvValidationError, EnvironmentSpec};
use crate::id::{Digest, RunId, SessionId};

/// Maximum compressed portable checkpoint artifact size (`32 MiB`).
pub const MAX_CHECKPOINT_BYTES: u64 = 32 * 1024 * 1024;

/// Grace period in seconds before cancelling preemption of a running turn (`180` seconds).
pub const PREEMPT_GRACE_SECS: u64 = 180;

/// Minimum consecutive clean merged PRs required before Adoption Level 3 is eligible.
pub const LEVEL_3_MIN_CLEAN_PRS: u32 = 30;

/// Maximum leader failover duration budget in milliseconds (`15` seconds).
pub const LEADER_FAILOVER_BUDGET_MS: u64 = 15_000;

/// Maximum worker dispatch overhead median budget in milliseconds (`250` ms).
pub const WORKER_DISPATCH_OVERHEAD_BUDGET_MS: u64 = 250;

/// Priority tier weight for urgent work items (`40` percent share).
const SHARE_URGENT: u32 = 40;
/// Priority tier weight for high-priority work items (`25` percent share).
const SHARE_HIGH: u32 = 25;
/// Priority tier weight for normal work items (`25` percent share).
const SHARE_NORMAL: u32 = 25;
/// Priority tier weight for low-priority work items (`10` percent share).
const SHARE_LOW: u32 = 10;

/// Active-Passive control-plane role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LeaderRole {
    Active,
    Standby,
}

/// Active leader lease metadata stored in Postgres advisory lock metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LeaderLease {
    pub leader_id: String,
    pub term: u64,
    pub internal_url: String,
    pub acquired_at_ms: i64,
    pub expires_at_ms: i64,
}

/// Queue priority tier used by per-pool Weighted Fair Queuing.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum QueuePriority {
    Urgent,
    High,
    Normal,
    Low,
}

impl QueuePriority {
    /// Minimum pool share percentage for this priority tier (`40 / 25 / 25 / 10`).
    pub fn min_share_pct(self) -> u32 {
        match self {
            Self::Urgent => SHARE_URGENT,
            Self::High => SHARE_HIGH,
            Self::Normal => SHARE_NORMAL,
            Self::Low => SHARE_LOW,
        }
    }
}

/// Queued run waiting for a worker slot inside a capability pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PoolQueueEntry {
    pub run_id: String,
    pub project_id: String,
    pub pool: String,
    pub priority: QueuePriority,
    pub enqueued_at_ms: i64,
    #[serde(default)]
    pub is_merge_repair: bool,
}

/// Selects the next queued run using Weighted Fair Queuing across projects and priorities.
///
/// Prevents a single busy repository from starving other repositories by enforcing
/// `max_concurrent_per_repo` (with a `+1` anti-inversion burst slot for `Urgent` and
/// `High` `merge_repair` runs), preferring projects with fewer active slots first and
/// higher priority within equal fairness deficits.
pub fn select_next_wfq(
    queue: &[PoolQueueEntry],
    active_per_project: &BTreeMap<String, u32>,
    max_concurrent_per_repo: u32,
) -> Option<usize> {
    select_next_wfq_with_limits(
        queue,
        active_per_project,
        &BTreeMap::new(),
        Some(max_concurrent_per_repo),
    )
}

/// Variant of [`select_next_wfq`] supporting per-project effective concurrency limits
/// (`per_project_limits`). When `fallback_max_concurrent_per_repo` is `None`, entries whose
/// project has no resolved entry in `per_project_limits` are skipped rather than inheriting
/// another repository's cap.
pub fn select_next_wfq_with_limits(
    queue: &[PoolQueueEntry],
    active_per_project: &BTreeMap<String, u32>,
    per_project_limits: &BTreeMap<String, u32>,
    fallback_max_concurrent_per_repo: Option<u32>,
) -> Option<usize> {
    let mut best: Option<(usize, (u32, QueuePriority, i64))> = None;
    for (idx, entry) in queue.iter().enumerate() {
        let active = active_per_project
            .get(&entry.project_id)
            .copied()
            .unwrap_or(0);
        let Some(base_cap_raw) = per_project_limits
            .get(&entry.project_id)
            .copied()
            .or(fallback_max_concurrent_per_repo)
        else {
            continue;
        };
        let base_cap = base_cap_raw.max(1);
        let burst = u32::from(
            entry.priority == QueuePriority::Urgent
                || (entry.priority == QueuePriority::High && entry.is_merge_repair),
        );
        let cap = base_cap.saturating_add(burst);
        if active >= cap {
            continue;
        }
        // Lower active count on the repo gets fairness priority, then higher QueuePriority, then FIFO.
        let key = (active, entry.priority, entry.enqueued_at_ms);
        match best {
            None => best = Some((idx, key)),
            Some((_, best_key)) if key < best_key => best = Some((idx, key)),
            _ => {}
        }
    }
    best.map(|(idx, _)| idx)
}

/// Capability advertisement submitted by a standalone `yunta-worker` on registration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerCapabilities {
    pub pool: String,
    pub os: String,
    pub arch: String,
    pub max_slots: u32,
    #[serde(default)]
    pub has_env_runtime: bool,
}

/// Registered standalone worker node metadata persisted in `worker_nodes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerNodeRecord {
    pub worker_id: String,
    pub capabilities: WorkerCapabilities,
    pub last_heartbeat_ms: i64,
}

/// Fenced worker lease persisted in `worker_leases`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerLeaseRecord {
    pub run_id: String,
    pub worker_id: String,
    pub lease_epoch: u64,
}

/// The voice stream and control channel refer to the same fenced worker attempt.
#[must_use]
pub fn worker_session_id(run_id: &RunId, lease_epoch: u64) -> SessionId {
    let digest =
        Digest::of_bytes(format!("worker-session:{}:{lease_epoch}", run_id.as_str()).as_bytes());
    let hex = digest
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or(digest.as_str());
    let ts_ms = hex
        .get(..12)
        .and_then(|s| u64::from_str_radix(s, 16).ok())
        .unwrap_or(1_700_000_000_000);
    let entropy = hex
        .get(12..32)
        .and_then(|s| u128::from_str_radix(s, 16).ok())
        .unwrap_or(u128::from(lease_epoch));
    SessionId::from_parts(ts_ms, entropy)
}

/// Worker slots and claims belong to the durable run starter. Queue labels never grant access.
#[must_use]
pub fn worker_project(starter: Option<&str>) -> &str {
    starter
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "01J00000000000000000000000")
        .unwrap_or("default")
}

/// Execution specification dispatched to a standalone `yunta-worker` for a leased run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerWorkSpec {
    pub command: String,
    #[serde(default)]
    pub repeatable: bool,
    #[serde(default)]
    pub has_network_or_secrets: bool,
    #[serde(default)]
    pub warm_paths: Vec<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_checkpoint_bytes: Option<u64>,
}

impl WorkerWorkSpec {
    pub fn digest(&self) -> Result<Digest, serde_json::Error> {
        Ok(Digest::of_bytes(&serde_json::to_vec(self)?))
    }
}

/// One-use human retry authorization permitting a worker lease to resume an interrupted
/// non-repeatable step (with optional `checkpoint_digest`) strictly on `lease_epoch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerRetryAuthorization {
    pub decision_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_digest: Option<Digest>,
    pub lease_epoch: u64,
}

/// Evidence for the current worker step. A settled checkpoint still restores
/// workspace files, but its interruption flag belongs to the completed step.
#[derive(Default)]
pub struct WorkerStepHistory<'a> {
    pub checkpoint: Option<&'a Digest>,
    pub checkpoint_settled: bool,
    pub interruption: Option<(&'a crate::id::DecisionId, Option<&'a Digest>)>,
}

impl WorkerStepHistory<'_> {
    /// Older interruption records can omit the binding when no work spec exists.
    #[must_use]
    pub fn permits_spec(&self, spec: Option<&WorkerWorkSpec>) -> bool {
        self.interruption
            .and_then(|(_, digest)| digest)
            .is_none_or(|expected| {
                spec.is_some_and(|spec| spec.digest().as_ref().ok() == Some(expected))
            })
    }

    #[must_use]
    pub fn unsettled_checkpoint(&self) -> Option<&Digest> {
        self.checkpoint.filter(|_| !self.checkpoint_settled)
    }
}

#[must_use]
pub fn worker_step_history(events: &[crate::event::Event]) -> WorkerStepHistory<'_> {
    use crate::event::{EventBody, WorkerReleaseReason};
    let mut step = WorkerStepHistory::default();
    for event in events {
        match &event.body {
            EventBody::CheckpointSaved { digest, .. } => {
                step.checkpoint = Some(digest);
                step.checkpoint_settled = false;
            }
            EventBody::WorkerInterruptionRecorded {
                decision,
                work_spec_digest,
                ..
            } => {
                step.interruption = Some((decision, work_spec_digest.as_ref()));
            }
            EventBody::DecisionResolved {
                decision, option, ..
            } if option.as_str() == "treat_done"
                && step.interruption.is_some_and(|(id, _)| id == decision) =>
            {
                step.interruption = None;
                step.checkpoint_settled = step.checkpoint.is_some();
            }
            EventBody::WorkerReleased {
                reason: WorkerReleaseReason::Completed,
                ..
            } => {
                step.interruption = None;
                step.checkpoint_settled = step.checkpoint.is_some();
            }
            _ => {}
        }
    }
    step
}

/// Whether the worker that held the run was lost and nobody took the run on since, neither
/// another worker nor whoever resumed it. A resume leaves the work of the run queued all the same,
/// so another worker can still go on with it. Not a run its worker gave back or finished.
#[must_use]
pub fn waits_for_a_worker(events: &[crate::event::Event]) -> bool {
    use crate::event::EventBody;
    let mut latest_first = events.iter().rev();
    latest_first
        .find_map(|event| match &event.body {
            EventBody::WorkerLost { .. } => Some(true),
            EventBody::WorkerLeased { .. } | EventBody::RunResumed { .. } => Some(false),
            _ => None,
        })
        .unwrap_or(false)
}

/// Derives a strictly one-use [`WorkerRetryAuthorization`] from the immutable run event log
/// when an explicit Control-Plane [`crate::event::EventBody::WorkerInterruptionRecorded`] binding
/// matching `checkpoint_digest` (including `None` for checkpoint-free interruptions or an older
/// checkpoint digest) was resolved by a person with `"retry"`, has not been consumed by
/// [`crate::event::EventBody::WorkerRetryConsumed`], and has not been superseded by another
/// worker lease epoch.
pub fn derive_worker_retry_authorization(
    events: &[crate::event::Event],
    lease_epoch: u64,
    checkpoint_digest: Option<&Digest>,
) -> Option<WorkerRetryAuthorization> {
    let latest_cp = events.iter().rev().find_map(|ev| match &ev.body {
        crate::event::EventBody::CheckpointSaved { digest, .. } => Some(digest),
        _ => None,
    });
    if latest_cp != checkpoint_digest {
        return None;
    }
    let start_idx = match checkpoint_digest {
        Some(cp_digest) => {
            let cp_idx = events.iter().rposition(|ev| {
                matches!(
                    &ev.body,
                    crate::event::EventBody::CheckpointSaved { digest, .. } if digest == cp_digest
                )
            })?;
            cp_idx.saturating_add(1)
        }
        None => 0,
    };
    let tail = events.get(start_idx..)?;
    use crate::event::EventBody;
    // Only the latest interruption can authorize this step. A later answer cannot
    // move the start of the consumption window past a previous use.
    let index = tail
        .iter()
        .rposition(|ev| matches!(ev.body, EventBody::WorkerInterruptionRecorded { .. }))?;
    let EventBody::WorkerInterruptionRecorded {
        decision: decision_id,
        lease_epoch: interrupted,
        checkpoint_digest: bound,
        ..
    } = &tail.get(index)?.body
    else {
        return None;
    };
    if interrupted.0 >= lease_epoch || bound.as_ref() != checkpoint_digest {
        return None;
    }
    let mut approved = false;
    for ev in tail.get(index + 1..)? {
        match &ev.body {
            EventBody::DecisionResolved {
                decision, option, ..
            } if decision == decision_id => {
                if option.as_str() != "retry" {
                    return None;
                }
                approved = true;
            }
            EventBody::WorkerRetryConsumed { decision, .. } if decision == decision_id => {
                return None
            }
            EventBody::WorkerLeased {
                lease_epoch: epoch, ..
            } if epoch.0 != lease_epoch || !approved => return None,
            EventBody::WorkerReleased { .. } | EventBody::WorkerLost { .. } => return None,
            _ => {}
        }
    }
    if !approved {
        return None;
    }
    Some(WorkerRetryAuthorization {
        decision_id: decision_id.as_str().to_string(),
        checkpoint_digest: checkpoint_digest.cloned(),
        lease_epoch,
    })
}

/// Validates inside an atomic store transaction that a fenced
/// [`crate::event::EventBody::WorkerRetryConsumed`] event matches an unconsumed human retry
/// authorization for `(lease_epoch, checkpoint_digest)` on the run's latest persisted checkpoint.
pub fn validate_worker_retry_consumption(
    events: &[crate::event::Event],
    lease_epoch: u64,
    decision_id: &crate::id::DecisionId,
    checkpoint_digest: Option<&Digest>,
) -> Result<(), String> {
    let latest_cp = events.iter().rev().find_map(|ev| match &ev.body {
        crate::event::EventBody::CheckpointSaved { digest, .. } => Some(digest),
        _ => None,
    });
    if latest_cp != checkpoint_digest {
        return Err(format!(
            "retry authorization checkpoint `{}` does not match latest run checkpoint",
            checkpoint_digest.map_or("none", Digest::as_str)
        ));
    }
    let Some(auth) = derive_worker_retry_authorization(events, lease_epoch, latest_cp) else {
        return Err(format!(
            "worker retry authorization for decision `{decision_id}` on lease epoch {lease_epoch} is missing or already consumed"
        ));
    };
    if auth.decision_id != decision_id.as_str()
        || auth.checkpoint_digest.as_ref() != checkpoint_digest
        || auth.lease_epoch != lease_epoch
    {
        return Err(format!(
            "worker retry authorization for decision `{decision_id}` does not match active authorization `{}`",
            auth.decision_id
        ));
    }
    Ok(())
}

/// Control-plane directive delivered over `worker.heartbeat` or `worker.control_stream`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkerControlSignal {
    /// Forward a person's steer text into the active worker session.
    Steer { text: String },
    /// Interrupt the in-flight worker turn immediately.
    Interrupt,
    /// Request a graceful checkpoint and lease release at the next turn boundary.
    ParkAtTurnBoundary { reason: String },
}

/// Filtered, bounded portable checkpoint artifact stored in `BlobStore` (`<= 32 MiB`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckpointArtifact {
    pub run_id: String,
    pub base_sha: String,
    pub bundle_digest: Digest,
    #[serde(default)]
    pub patch_digest: Option<Digest>,
    #[serde(default)]
    pub untracked_digest: Option<Digest>,
    pub compressed_bytes: u64,
    #[serde(default)]
    pub included_untracked_paths: Vec<String>,
    #[serde(default)]
    pub excluded_warm_paths: Vec<String>,
    #[serde(default)]
    pub interrupted_non_repeatable: bool,
}

/// Error validating a portable checkpoint artifact before upload.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CheckpointError {
    #[error("checkpoint compressed size `{actual}` exceeds limit `{limit}` bytes (trim large binaries or adjust ignore rules)")]
    SizeExceeded { actual: u64, limit: u64 },
    #[error("checkpoint attempted to archive warm cache path `{0}` which must remain excluded")]
    WarmPathIncluded(String),
    #[error("checkpoint attempted to include forbidden `.git` or escaping path `{0}`")]
    UnsafePath(String),
}

/// Validates that `artifact` obeys `limits.checkpoint_size` (`<= 32 MiB`), excludes
/// `workspace.warm` paths, and contains no escaping or `.git` paths.
pub fn validate_checkpoint_artifact(
    artifact: &CheckpointArtifact,
    warm_paths: &[String],
    max_bytes: u64,
) -> Result<(), CheckpointError> {
    if artifact.compressed_bytes > max_bytes {
        return Err(CheckpointError::SizeExceeded {
            actual: artifact.compressed_bytes,
            limit: max_bytes,
        });
    }
    for path in &artifact.included_untracked_paths {
        let norm = path.trim().trim_start_matches("./");
        if norm.is_empty()
            || norm.starts_with('/')
            || norm.contains('\\')
            || norm
                .split('/')
                .any(|seg| seg == ".." || seg.eq_ignore_ascii_case(".git"))
        {
            return Err(CheckpointError::UnsafePath(path.clone()));
        }
        for warm in warm_paths {
            let w = warm.trim().trim_start_matches("./").trim_end_matches('/');
            if !w.is_empty() && (norm == w || norm.starts_with(&format!("{w}/"))) {
                return Err(CheckpointError::WarmPathIncluded(path.clone()));
            }
        }
    }
    Ok(())
}

/// Outcome reported by `deployment.status` (`deployer` token).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentOutcome {
    Deployed,
    RolledBack,
    Failed,
}

/// Deployment status record correlated to `tracked_prs.merge_sha` for Adoption Level 3.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeploymentStatusRecord {
    pub project_id: String,
    pub environment: String,
    pub merge_sha: String,
    pub outcome: DeploymentOutcome,
    pub recorded_at_ms: i64,
}

/// Generated Kubernetes manifests for one egress-blocked ephemeral environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct K8sEnvironmentManifests {
    pub namespace: String,
    pub namespace_yaml: String,
    pub network_policy_yaml: String,
    pub pod_yaml: String,
}

/// Validates `spec` against `allowed_registries` + `@sha256:` pins and generates
/// Kubernetes `Namespace` (`PodSecurity: restricted`), default-deny egress `NetworkPolicy`
/// (blocking internet, LAN, and `169.254.169.254`), and rootless `Pod` YAML with zero `docker.sock`.
pub fn generate_k8s_environment_manifests(
    run_id: &str,
    spec: &EnvironmentSpec,
    allowed_registries: &[String],
) -> Result<K8sEnvironmentManifests, EnvValidationError> {
    validate_environment_spec(spec, allowed_registries)?;
    /// Maximum length per DNS label segment for generated Kubernetes namespace names.
    const MAX_K8S_LABEL_PART_LEN: usize = 24;
    let safe_run = crate::expr::slugify(run_id, MAX_K8S_LABEL_PART_LEN);
    let safe_env = crate::expr::slugify(&spec.name, MAX_K8S_LABEL_PART_LEN);
    let namespace = format!("yunta-env-{safe_run}-{safe_env}");

    #[derive(Serialize)]
    struct K8sMetadata<'a> {
        name: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        namespace: Option<&'a str>,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        labels: BTreeMap<&'static str, &'a str>,
    }
    #[derive(Serialize)]
    struct K8sNamespace<'a> {
        #[serde(rename = "apiVersion")]
        api_version: &'static str,
        kind: &'static str,
        metadata: K8sMetadata<'a>,
    }
    #[derive(Serialize)]
    struct K8sNetworkPolicySpec {
        #[serde(rename = "podSelector")]
        pod_selector: BTreeMap<String, String>,
        #[serde(rename = "policyTypes")]
        policy_types: Vec<&'static str>,
        egress: Vec<String>,
    }
    #[derive(Serialize)]
    struct K8sNetworkPolicy<'a> {
        #[serde(rename = "apiVersion")]
        api_version: &'static str,
        kind: &'static str,
        metadata: K8sMetadata<'a>,
        spec: K8sNetworkPolicySpec,
    }
    #[derive(Serialize)]
    struct K8sSeccompProfile {
        #[serde(rename = "type")]
        kind: &'static str,
    }
    #[derive(Serialize)]
    struct K8sPodSecurityContext {
        #[serde(rename = "runAsNonRoot")]
        run_as_non_root: bool,
        #[serde(rename = "seccompProfile")]
        seccomp_profile: K8sSeccompProfile,
    }
    #[derive(Serialize)]
    struct K8sCapabilities {
        drop: Vec<&'static str>,
    }
    #[derive(Serialize)]
    struct K8sContainerSecurityContext {
        #[serde(rename = "allowPrivilegeEscalation")]
        allow_privilege_escalation: bool,
        capabilities: K8sCapabilities,
    }
    #[derive(Serialize)]
    struct K8sContainerPort {
        #[serde(rename = "containerPort")]
        container_port: u16,
    }
    #[derive(Serialize)]
    struct K8sResourceLimits<'a> {
        cpu: &'a str,
        memory: &'a str,
    }
    #[derive(Serialize)]
    struct K8sResources<'a> {
        limits: K8sResourceLimits<'a>,
    }
    #[derive(Serialize)]
    struct K8sContainer<'a> {
        name: &'a str,
        image: &'a str,
        #[serde(rename = "securityContext")]
        security_context: K8sContainerSecurityContext,
        ports: Vec<K8sContainerPort>,
        resources: K8sResources<'a>,
    }
    #[derive(Serialize)]
    struct K8sPodSpec<'a> {
        #[serde(rename = "automountServiceAccountToken")]
        automount_service_account_token: bool,
        #[serde(rename = "securityContext")]
        security_context: K8sPodSecurityContext,
        containers: Vec<K8sContainer<'a>>,
    }
    #[derive(Serialize)]
    struct K8sPod<'a> {
        #[serde(rename = "apiVersion")]
        api_version: &'static str,
        kind: &'static str,
        metadata: K8sMetadata<'a>,
        spec: K8sPodSpec<'a>,
    }

    let mut ns_labels = BTreeMap::new();
    ns_labels.insert("pod-security.kubernetes.io/enforce", "restricted");
    ns_labels.insert("com.yunta.run", run_id);
    ns_labels.insert("com.yunta.env", spec.name.as_str());
    let namespace_yaml = serde_saphyr::to_string(&K8sNamespace {
        api_version: "v1",
        kind: "Namespace",
        metadata: K8sMetadata {
            name: &namespace,
            namespace: None,
            labels: ns_labels,
        },
    })
    .unwrap_or_default();

    let network_policy_yaml = serde_saphyr::to_string(&K8sNetworkPolicy {
        api_version: "networking.k8s.io/v1",
        kind: "NetworkPolicy",
        metadata: K8sMetadata {
            name: "yunta-default-deny-egress",
            namespace: Some(&namespace),
            labels: BTreeMap::new(),
        },
        spec: K8sNetworkPolicySpec {
            pod_selector: BTreeMap::new(),
            policy_types: vec!["Egress"],
            egress: Vec::new(),
        },
    })
    .unwrap_or_default();

    let mut pod_labels = BTreeMap::new();
    pod_labels.insert("com.yunta.run", run_id);
    pod_labels.insert("com.yunta.env", spec.name.as_str());
    let containers = spec
        .services
        .iter()
        .map(|(svc_name, svc)| K8sContainer {
            name: svc_name.as_str(),
            image: svc.image.as_str(),
            security_context: K8sContainerSecurityContext {
                allow_privilege_escalation: false,
                capabilities: K8sCapabilities { drop: vec!["ALL"] },
            },
            ports: vec![K8sContainerPort {
                container_port: svc.port,
            }],
            resources: K8sResources {
                limits: K8sResourceLimits {
                    cpu: svc.resources.cpu.as_str(),
                    memory: svc.resources.memory.as_str(),
                },
            },
        })
        .collect();
    let pod_yaml = serde_saphyr::to_string(&K8sPod {
        api_version: "v1",
        kind: "Pod",
        metadata: K8sMetadata {
            name: "yunta-stack",
            namespace: Some(&namespace),
            labels: pod_labels,
        },
        spec: K8sPodSpec {
            automount_service_account_token: false,
            security_context: K8sPodSecurityContext {
                run_as_non_root: true,
                seccomp_profile: K8sSeccompProfile {
                    kind: "RuntimeDefault",
                },
            },
            containers,
        },
    })
    .unwrap_or_default();

    Ok(K8sEnvironmentManifests {
        namespace,
        namespace_yaml,
        network_policy_yaml,
        pod_yaml,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::environment::{
        EnvResetStrategy, EnvServiceResources, EnvServiceSpec, DEFAULT_ENV_MAX_TTL_SECS,
    };

    #[test]
    fn wfq_prevents_repo_starvation_and_grants_burst_for_urgent_and_merge_repair() {
        let mut active = BTreeMap::new();
        active.insert("repo-a".into(), 2);
        active.insert("repo-b".into(), 0);

        let queue = vec![
            PoolQueueEntry {
                run_id: "r1".into(),
                project_id: "repo-a".into(),
                pool: "linux-default".into(),
                priority: QueuePriority::Normal,
                enqueued_at_ms: 100,
                is_merge_repair: false,
            },
            PoolQueueEntry {
                run_id: "r2".into(),
                project_id: "repo-b".into(),
                pool: "linux-default".into(),
                priority: QueuePriority::Normal,
                enqueued_at_ms: 200,
                is_merge_repair: false,
            },
        ];
        // repo-a is at cap 2, so repo-b is selected.
        assert_eq!(select_next_wfq(&queue, &active, 2), Some(1));

        // Urgent on repo-a receives +1 burst slot when repo-b is absent.
        let urgent_only = vec![PoolQueueEntry {
            run_id: "r3".into(),
            project_id: "repo-a".into(),
            pool: "linux-default".into(),
            priority: QueuePriority::Urgent,
            enqueued_at_ms: 300,
            is_merge_repair: false,
        }];
        assert_eq!(select_next_wfq(&urgent_only, &active, 2), Some(0));
    }

    #[test]
    fn checkpoint_validation_enforces_32mib_cap_and_excludes_warm_paths() {
        let ok = CheckpointArtifact {
            run_id: "R1".into(),
            base_sha: "abc".into(),
            bundle_digest: Digest::example(),
            patch_digest: None,
            untracked_digest: None,
            compressed_bytes: 1024,
            included_untracked_paths: vec!["src/new.rs".into()],
            excluded_warm_paths: vec!["target".into()],
            interrupted_non_repeatable: false,
        };
        assert!(
            validate_checkpoint_artifact(&ok, &["target".into()], MAX_CHECKPOINT_BYTES).is_ok()
        );

        let warm_leak = CheckpointArtifact {
            included_untracked_paths: vec!["target/debug/bin".into()],
            ..ok.clone()
        };
        assert!(matches!(
            validate_checkpoint_artifact(&warm_leak, &["target".into()], MAX_CHECKPOINT_BYTES),
            Err(CheckpointError::WarmPathIncluded(_))
        ));

        let huge = CheckpointArtifact {
            compressed_bytes: MAX_CHECKPOINT_BYTES + 1,
            ..ok
        };
        assert!(matches!(
            validate_checkpoint_artifact(&huge, &["target".into()], MAX_CHECKPOINT_BYTES),
            Err(CheckpointError::SizeExceeded { .. })
        ));
    }

    #[test]
    fn k8s_manifests_enforce_pod_security_restricted_and_default_deny_egress() {
        let digest = "d".repeat(64);
        let mut services = BTreeMap::new();
        services.insert(
            "postgres".into(),
            EnvServiceSpec {
                image: format!("registry.example/org/postgres@sha256:{digest}"),
                port: 5432,
                env: BTreeMap::new(),
                readiness: None,
                resources: EnvServiceResources::default(),
            },
        );
        let spec = EnvironmentSpec {
            name: "pg".into(),
            max_total_ttl_secs: DEFAULT_ENV_MAX_TTL_SECS,
            reset_strategy: EnvResetStrategy::Recreate,
            seed_command: None,
            services,
        };
        let m = generate_k8s_environment_manifests("RUN1", &spec, &["registry.example".into()])
            .unwrap();
        let ns_doc: serde_json::Value = serde_saphyr::from_str(&m.namespace_yaml).unwrap();
        assert_eq!(
            ns_doc["metadata"]["labels"]["pod-security.kubernetes.io/enforce"],
            "restricted"
        );
        let net_doc: serde_json::Value = serde_saphyr::from_str(&m.network_policy_yaml).unwrap();
        assert_eq!(net_doc["spec"]["egress"], serde_json::json!([]));
        assert!(m.pod_yaml.contains("runAsNonRoot: true"));
        assert!(m.pod_yaml.contains("allowPrivilegeEscalation: false"));
        assert!(!m.pod_yaml.contains("docker.sock"));
    }
}
