//! PR-only Merge Queue model, protected-branch direct-push guard, `merge_repair`
//! re-approval enforcement, and webhook-first forge polling backoff.
//!
//! Merge Queue state lives in `merge_queue_items`, `merge_queue_events`, and `tracked_prs`
//! and never appends events to a `finished` run, keeping `Receipt.through` and `yunta verify`
//! immutable.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::id::Digest;

/// Default maximum automated `yunta/merge-repair` attempts before evicting a queue item.
pub const DEFAULT_MERGE_QUEUE_MAX_REPAIRS: u32 = 2;

/// Initial forge polling interval in seconds when webhooks are unavailable (`60` seconds).
pub const FORGE_POLL_BASE_SECS: u64 = 60;

/// Maximum exponential backoff interval for forge polling in seconds (`15` minutes).
pub const FORGE_POLL_MAX_SECS: u64 = 15 * 60;

/// Merge strategy used by the PR-only merge queue.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MergeQueueMode {
    /// Default: sync PR branch, run `delivery_rejudgment` (`RejudgmentReceipt`),
    /// publish `yunta/verified`, and call forge PR merge API with expected head SHA.
    #[default]
    PrApiStrict,
    /// The forge has a queue of its own that puts the merges in order. Yunta re-judges each
    /// `merge_group` and publishes `yunta/verified`.
    External,
    /// Keep PR synced and verified with `yunta/verified`, leaving final Merge click to a human.
    ManualPrMerge,
}

/// Strategy when repository branch protection dismisses stale approvals on sync.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StaleApprovalPolicy {
    #[default]
    SyncBeforeApproval,
    RequireReapproval,
}

/// Project-level merge queue configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MergeQueueConfig {
    #[serde(default)]
    pub mode: MergeQueueMode,
    #[serde(default)]
    pub on_stale_approval: StaleApprovalPolicy,
    #[serde(default = "default_max_repairs")]
    pub max_repairs: u32,
}

const fn default_max_repairs() -> u32 {
    DEFAULT_MERGE_QUEUE_MAX_REPAIRS
}

impl Default for MergeQueueConfig {
    fn default() -> Self {
        Self {
            mode: MergeQueueMode::PrApiStrict,
            on_stale_approval: StaleApprovalPolicy::SyncBeforeApproval,
            max_repairs: DEFAULT_MERGE_QUEUE_MAX_REPAIRS,
        }
    }
}

/// Lifecycle state of one PR in the merge queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MergeQueueItemState {
    Queued,
    Syncing,
    Rejudging,
    AwaitingReapproval,
    Repairing,
    ReadyToMerge,
    Merged,
    Evicted,
    Paused,
}

impl MergeQueueItemState {
    /// Stable database string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Syncing => "syncing",
            Self::Rejudging => "rejudging",
            Self::AwaitingReapproval => "awaiting_reapproval",
            Self::Repairing => "repairing",
            Self::ReadyToMerge => "ready_to_merge",
            Self::Merged => "merged",
            Self::Evicted => "evicted",
            Self::Paused => "paused",
        }
    }

    /// Whether the queue has nothing more to do with it.
    pub fn is_over(self) -> bool {
        matches!(self, Self::Merged | Self::Evicted)
    }
}

/// Durable merge queue item stored in `merge_queue_items`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MergeQueueItem {
    pub item_id: String,
    pub project_id: String,
    pub pr_number: u64,
    pub run_id: String,
    pub branch_name: String,
    pub target_branch: String,
    pub pr_head_sha: String,
    pub parent_receipt: Digest,
    #[serde(default)]
    pub rejudgment_receipt: Option<Digest>,
    pub state: MergeQueueItemState,
    #[serde(default)]
    pub repair_count: u32,
    #[serde(default)]
    pub requires_human_reapproval: bool,
    #[serde(default)]
    pub human_approved_sha: Option<String>,
    #[serde(default)]
    pub merge_sha: Option<String>,
    #[serde(default)]
    pub eviction_reason: Option<String>,
    /// Engine-spawned `yunta/merge-repair` child run currently bound to this queue item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_run_id: Option<String>,
    /// Expected PR head SHA at the moment the engine spawned `repair_run_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_expected_sha: Option<String>,
    pub updated_at_ms: i64,
}

/// Audit event kind appended to `merge_queue_events`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MergeQueueEventKind {
    Enqueued,
    Synced,
    Rejudged,
    RepairSpawned,
    ReapprovalRequested,
    Reapproved,
    Merged,
    Evicted,
    Paused,
    Resumed,
}

impl MergeQueueEventKind {
    /// Stable database string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Enqueued => "enqueued",
            Self::Synced => "synced",
            Self::Rejudged => "rejudged",
            Self::RepairSpawned => "repair_spawned",
            Self::ReapprovalRequested => "reapproval_requested",
            Self::Reapproved => "reapproved",
            Self::Merged => "merged",
            Self::Evicted => "evicted",
            Self::Paused => "paused",
            Self::Resumed => "resumed",
        }
    }
}

/// One durable row in `merge_queue_events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MergeQueueEventRecord {
    pub id: i64,
    pub item_id: String,
    pub at_ms: i64,
    pub kind: MergeQueueEventKind,
    pub detail: String,
    #[serde(default)]
    pub sha: Option<String>,
    #[serde(default)]
    pub receipt_digest: Option<Digest>,
}

/// One PR tracked in `tracked_prs` for merge/revert/deployment correlation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TrackedPrRecord {
    pub project_id: String,
    pub pr_number: u64,
    pub run_id: String,
    pub branch_name: String,
    pub head_sha: String,
    #[serde(default)]
    pub merge_sha: Option<String>,
    #[serde(default)]
    pub merged_at_ms: Option<i64>,
}

/// Specification passed into a `yunta/merge-repair` child run so `fold`/`next` remain pure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MergeRepairSpec {
    pub parent_run_id: String,
    pub pr_number: u64,
    pub branch_name: String,
    pub guard_baseline_sha: String,
    pub modified_code_files: Vec<String>,
}

/// Returns `true` if `branch` is a protected default/release branch.
pub fn is_protected_branch(branch: &str) -> bool {
    matches!(branch, "main" | "master" | "develop") || branch.starts_with("release/")
}

/// Verifies whether a direct `git push` to `target_branch` is permitted.
///
/// By default (`policy_direct_push_allowed == false`), direct pushes are unconditionally
/// refused so every change lands via Pull Request.
pub fn verify_direct_push_allowed(
    target_branch: &str,
    policy_direct_push_allowed: bool,
) -> Result<(), String> {
    if !policy_direct_push_allowed {
        return Err(format!(
            "direct push to `{target_branch}` is forbidden by default; land changes through the PR-only merge queue or set `policy.merge_queue_direct_push_allowed: true`"
        ));
    }
    Ok(())
}

/// Enforces mandatory fresh human re-approval whenever a `yunta/merge-repair` run
/// modifies any code file (non-disableable across adoption levels 1–2).
pub fn check_merge_repair_reapproval(
    requires_human_reapproval: bool,
    human_approved_sha: Option<&str>,
    current_head_sha: &str,
) -> Result<(), String> {
    if !requires_human_reapproval {
        return Ok(());
    }
    match human_approved_sha {
        Some(sha) if sha == current_head_sha => Ok(()),
        Some(stale) => Err(format!(
            "merge_repair modified code on `{current_head_sha}`; prior approval on `{stale}` is stale and fresh human approval is required"
        )),
        None => Err(format!(
            "merge_repair modified code on `{current_head_sha}`; fresh human approval is required before merge"
        )),
    }
}

/// Computes exponential backoff interval in seconds for webhook-fallback forge polling
/// (`60s -> 120s -> 240s -> 480s -> 900s`).
pub fn forge_poll_backoff_secs(consecutive_unchanged: u32) -> u64 {
    let shift = consecutive_unchanged.min(4);
    let factor = 1u64 << shift;
    FORGE_POLL_BASE_SECS
        .saturating_mul(factor)
        .min(FORGE_POLL_MAX_SECS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_push_blocked_by_default_and_reapproval_enforced_after_repair() {
        assert!(verify_direct_push_allowed("main", false).is_err());
        assert!(verify_direct_push_allowed("release/1.0", false).is_err());
        assert!(verify_direct_push_allowed("main", true).is_ok());

        assert!(check_merge_repair_reapproval(true, None, "sha-new").is_err());
        assert!(check_merge_repair_reapproval(true, Some("sha-old"), "sha-new").is_err());
        assert!(check_merge_repair_reapproval(true, Some("sha-new"), "sha-new").is_ok());
        assert!(check_merge_repair_reapproval(false, None, "sha-new").is_ok());
    }

    #[test]
    fn forge_poll_backoff_scales_from_60s_to_15m_cap() {
        assert_eq!(forge_poll_backoff_secs(0), 60);
        assert_eq!(forge_poll_backoff_secs(1), 120);
        assert_eq!(forge_poll_backoff_secs(2), 240);
        assert_eq!(forge_poll_backoff_secs(3), 480);
        assert_eq!(forge_poll_backoff_secs(4), 900);
        assert_eq!(forge_poll_backoff_secs(10), 900);
    }
}
