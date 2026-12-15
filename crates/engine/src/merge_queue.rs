//! PR-only Merge Queue coordinator (`pr_api_strict`, `external`, `manual_pr_merge`),
//! `RejudgmentReceipt` persistence/verification, and guarded `yunta/merge-repair`.
//!
//! Never appends events to a `finished` run, keeping `Receipt.through` and `yunta verify`
//! immutable while tracking queue transitions in `merge_queue_items`, `merge_queue_events`,
//! and `tracked_prs`.

use yunta_domain::document::RejudgmentReceipt;
use yunta_domain::event::PublicEvent;
use yunta_domain::id::{Digest, RunId, Timestamp};
use yunta_domain::merge_queue::{
    check_merge_repair_reapproval, MergeQueueConfig, MergeQueueEventKind, MergeQueueItem,
    MergeQueueItemState, MergeQueueMode, MergeRepairSpec, StaleApprovalPolicy,
};
use yunta_forge::port::{CommitCheckSpec, ForgePort};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    MergeQueueEnqueueParams, MergeQueueEvictParams, MergeQueueStatusView, MergeQueueVerifyResult,
};
use yunta_store::backend::ControlStore;
use yunta_store::traits::{BlobStore, EventStore, ObjectRefOwner};

/// Maximum serialized `RejudgmentReceipt` blob size in bytes (`1 MiB`).
const MAX_REJUDGMENT_RECEIPT_BYTES: u64 = 1024 * 1024;

/// Computes a strictly monotonic `updated_at_ms` revision for a merge-queue transition even
/// when wall-clock timestamps stay constant (such as under a fixed test clock).
#[must_use]
pub(crate) fn next_updated_at_ms(prev_updated_at_ms: i64, now: Timestamp) -> i64 {
    now.as_millis().max(prev_updated_at_ms.saturating_add(1))
}

/// Enqueues a pull request backed by a finished run receipt into `merge_queue_items`.
pub fn enqueue_item(
    store: &ControlStore,
    params: &MergeQueueEnqueueParams,
    parent_receipt: Digest,
    now: Timestamp,
) -> Result<MergeQueueItem, ProtocolError> {
    let project_id = params
        .project_id
        .clone()
        .unwrap_or_else(|| "default".to_string());
    let item_id = format!("mq-{}-pr{}", project_id, params.pr_number);
    let mut inherited_requires_reapproval = false;
    let mut inherited_approved_sha: Option<String> = None;
    let mut prev_state_and_rev: Option<(MergeQueueItemState, i64)> = None;
    if let Some(existing) = store.get_merge_queue_item(&item_id).map_err(store_err)? {
        prev_state_and_rev = Some((existing.state, existing.updated_at_ms));
        match existing.state {
            MergeQueueItemState::Queued
            | MergeQueueItemState::Syncing
            | MergeQueueItemState::Rejudging
            | MergeQueueItemState::Repairing
            | MergeQueueItemState::AwaitingReapproval
            | MergeQueueItemState::ReadyToMerge
            | MergeQueueItemState::Paused => {
                if existing.pr_head_sha == params.pr_head_sha
                    && existing.run_id == params.run_id.as_str()
                    && existing.branch_name == params.branch_name
                    && existing.target_branch == params.target_branch
                {
                    return Ok(existing);
                }
                return Err(ProtocolError::conflict(
                    "merge_queue_item_active",
                    serde_json::json!({
                        "item_id": existing.item_id,
                        "state": existing.state,
                        "pr_head_sha": existing.pr_head_sha,
                    }),
                    format!(
                        "PR #{} already has an active merge queue item `{}` in state `{}`; evict or complete it before re-enqueueing",
                        params.pr_number,
                        existing.item_id,
                        existing.state.as_str()
                    ),
                ));
            }
            MergeQueueItemState::Evicted => {
                // Always preserve both outstanding mandatory reapproval and prior approved SHA
                // across re-enqueue independently of the caller-supplied SHA. A matching supplied
                // SHA only determines the initial state; sync still re-verifies against the live
                // forge head before rejudgment and merge.
                inherited_requires_reapproval = existing.requires_human_reapproval;
                inherited_approved_sha = existing.human_approved_sha;
            }
            MergeQueueItemState::Merged => {
                return Err(ProtocolError::conflict(
                    "merge_queue_invalid_state",
                    serde_json::json!({
                        "item_id": existing.item_id,
                        "state": existing.state,
                        "merge_sha": existing.merge_sha,
                    }),
                    format!(
                        "PR #{} merge queue item `{}` is already merged and cannot be re-enqueued",
                        params.pr_number, existing.item_id
                    ),
                ));
            }
        }
    }
    let initial_state = if inherited_requires_reapproval
        && inherited_approved_sha.as_deref() != Some(params.pr_head_sha.as_str())
    {
        MergeQueueItemState::AwaitingReapproval
    } else {
        MergeQueueItemState::Queued
    };
    let updated_at_ms = prev_state_and_rev.map_or_else(
        || now.as_millis(),
        |(_, prev)| next_updated_at_ms(prev, now),
    );
    let item = MergeQueueItem {
        item_id: item_id.clone(),
        project_id: project_id.clone(),
        pr_number: params.pr_number,
        run_id: params.run_id.as_str().to_string(),
        branch_name: params.branch_name.clone(),
        target_branch: params.target_branch.clone(),
        pr_head_sha: params.pr_head_sha.clone(),
        parent_receipt,
        rejudgment_receipt: None,
        state: initial_state,
        repair_count: 0,
        requires_human_reapproval: inherited_requires_reapproval,
        human_approved_sha: inherited_approved_sha,
        merge_sha: None,
        eviction_reason: None,
        repair_run_id: None,
        repair_expected_sha: None,
        updated_at_ms,
    };
    let expected_existing = prev_state_and_rev.map(|(st, rev)| (rev, st));
    match store
        .enqueue_merge_queue_item_with_parent_binding_atomic(&item, expected_existing)
        .map_err(store_err)?
    {
        yunta_store::traits::EnqueueMergeQueueOutcome::Committed => {}
        yunta_store::traits::EnqueueMergeQueueOutcome::CasConflict => {
            return Err(ProtocolError::conflict(
                "merge_queue_concurrent_update",
                serde_json::json!({ "item_id": item.item_id }),
                format!(
                    "merge queue item `{}` changed concurrently during enqueue; retry",
                    item.item_id
                ),
            ));
        }
        yunta_store::traits::EnqueueMergeQueueOutcome::ParentPrMismatch(bound_pr) => {
            return Err(ProtocolError::refused(
                "parent_pr_mismatch",
                format!(
                    "parent run `{}` is already bound to PR #{bound_pr} and cannot authorize PR #{}",
                    params.run_id.as_str(),
                    params.pr_number
                ),
            ));
        }
    }
    store
        .append_merge_queue_event(
            &item_id,
            now.as_millis(),
            MergeQueueEventKind::Enqueued,
            &format!(
                "enqueued PR #{} targeting `{}`",
                params.pr_number, params.target_branch
            ),
            Some(&params.pr_head_sha),
            None,
        )
        .map_err(store_err)?;
    Ok(item)
}

/// Returns current merge queue status for `project_id` (or all projects).
pub fn queue_status(
    store: &ControlStore,
    config: &MergeQueueConfig,
    project_id: Option<&str>,
) -> Result<MergeQueueStatusView, ProtocolError> {
    let items = store
        .list_merge_queue_items(project_id)
        .map_err(store_err)?;
    let paused = !items.is_empty()
        && items
            .iter()
            .filter(|i| {
                !matches!(
                    i.state,
                    MergeQueueItemState::Merged | MergeQueueItemState::Evicted
                )
            })
            .all(|i| i.state == MergeQueueItemState::Paused);
    Ok(MergeQueueStatusView {
        mode: config.mode,
        paused,
        items,
    })
}

/// Pauses one active merge queue item so reconciliation skips it until resumed.
pub fn pause_item(
    store: &ControlStore,
    item_id: &str,
    now: Timestamp,
) -> Result<MergeQueueItem, ProtocolError> {
    let mut item = load_item(store, item_id)?;
    if matches!(
        item.state,
        MergeQueueItemState::Merged | MergeQueueItemState::Evicted
    ) {
        return Err(ProtocolError::conflict(
            "merge_queue_invalid_state",
            serde_json::json!({ "item_id": item.item_id, "state": item.state }),
            format!(
                "cannot pause terminal merge queue item `{}` in state `{}`",
                item.item_id,
                item.state.as_str()
            ),
        ));
    }
    if matches!(
        item.state,
        MergeQueueItemState::Syncing | MergeQueueItemState::Rejudging
    ) {
        return Err(ProtocolError::conflict(
            "merge_queue_merge_in_progress",
            serde_json::json!({ "item_id": item.item_id, "state": item.state }),
            format!(
                "cannot pause merge queue item `{}` while forge merge is in progress",
                item.item_id
            ),
        ));
    }
    let prev_rev = item.updated_at_ms;
    let prev_state = item.state;
    item.state = MergeQueueItemState::Paused;
    item.updated_at_ms = next_updated_at_ms(prev_rev, now);
    let updated = store
        .cas_upsert_merge_queue_item(&item, prev_rev, Some(prev_state))
        .map_err(store_err)?;
    if !updated {
        return Err(ProtocolError::conflict(
            "merge_queue_concurrent_update",
            serde_json::json!({ "item_id": item.item_id }),
            format!(
                "merge queue item `{}` changed concurrently while pausing; retry",
                item.item_id
            ),
        ));
    }
    store
        .append_merge_queue_event(
            item_id,
            now.as_millis(),
            MergeQueueEventKind::Paused,
            "merge queue item paused",
            Some(&item.pr_head_sha),
            item.rejudgment_receipt.as_ref(),
        )
        .map_err(store_err)?;
    Ok(item)
}

/// Resumes a `Paused` merge queue item back to `Repairing` (if a repair child is active),
/// `AwaitingReapproval` (if repair modified code), or `Queued`.
pub fn resume_item(
    store: &ControlStore,
    item_id: &str,
    now: Timestamp,
) -> Result<MergeQueueItem, ProtocolError> {
    let mut item = load_item(store, item_id)?;
    if item.state != MergeQueueItemState::Paused {
        return Err(ProtocolError::conflict(
            "merge_queue_invalid_state",
            serde_json::json!({ "item_id": item.item_id, "state": item.state }),
            format!(
                "cannot resume merge queue item `{}` from state `{}`; only `paused` items may be resumed",
                item.item_id,
                item.state.as_str()
            ),
        ));
    }
    let prev_rev = item.updated_at_ms;
    item.state = if item.repair_run_id.is_some() {
        MergeQueueItemState::Repairing
    } else if item.requires_human_reapproval
        && item.human_approved_sha.as_deref() != Some(item.pr_head_sha.as_str())
    {
        MergeQueueItemState::AwaitingReapproval
    } else {
        MergeQueueItemState::Queued
    };
    item.updated_at_ms = next_updated_at_ms(prev_rev, now);
    let updated = store
        .cas_upsert_merge_queue_item(&item, prev_rev, Some(MergeQueueItemState::Paused))
        .map_err(store_err)?;
    if !updated {
        return Err(ProtocolError::conflict(
            "merge_queue_concurrent_update",
            serde_json::json!({ "item_id": item.item_id }),
            format!(
                "merge queue item `{}` changed concurrently while resuming; retry",
                item.item_id
            ),
        ));
    }
    store
        .append_merge_queue_event(
            item_id,
            now.as_millis(),
            MergeQueueEventKind::Resumed,
            "merge queue item resumed",
            Some(&item.pr_head_sha),
            item.rejudgment_receipt.as_ref(),
        )
        .map_err(store_err)?;
    Ok(item)
}

/// Evicts one item from the merge queue, publishes `PublicEvent::MergeQueueEvicted`,
/// and posts diagnostics on the pull request.
pub fn evict_item(
    store: &ControlStore,
    forge: &dyn ForgePort,
    params: &MergeQueueEvictParams,
    now: Timestamp,
) -> Result<MergeQueueItem, ProtocolError> {
    let mut item = load_item(store, &params.item_id)?;
    if item.state == MergeQueueItemState::Merged {
        return Err(ProtocolError::conflict(
            "merge_queue_invalid_state",
            serde_json::json!({ "item_id": item.item_id, "state": item.state }),
            format!(
                "cannot evict already-merged merge queue item `{}`",
                item.item_id
            ),
        ));
    }
    if matches!(
        item.state,
        MergeQueueItemState::Syncing | MergeQueueItemState::Rejudging
    ) {
        return Err(ProtocolError::conflict(
            "merge_queue_merge_in_progress",
            serde_json::json!({ "item_id": item.item_id, "state": item.state }),
            format!(
                "cannot evict merge queue item `{}` while forge merge is in progress",
                item.item_id
            ),
        ));
    }
    let prev_rev = item.updated_at_ms;
    let prev_state = item.state;
    item.state = MergeQueueItemState::Evicted;
    item.eviction_reason = Some(params.reason.clone());
    item.repair_run_id = None;
    item.repair_expected_sha = None;
    item.updated_at_ms = next_updated_at_ms(prev_rev, now);
    let updated = store
        .cas_upsert_merge_queue_item(&item, prev_rev, Some(prev_state))
        .map_err(store_err)?;
    if !updated {
        return Err(ProtocolError::conflict(
            "merge_queue_concurrent_update",
            serde_json::json!({ "item_id": item.item_id }),
            format!(
                "merge queue item `{}` changed concurrently during eviction; retry",
                item.item_id
            ),
        ));
    }
    finalize_evict_side_effects(store, forge, &item, &params.reason, now)?;
    Ok(item)
}

/// Fenced variant of [`evict_item`] that verifies `fence` and conditionally updates the row
/// only when its persisted `updated_at_ms` and `state` still match `expected`.
/// Returns `Ok(None)` if ownership was lost or another holder already mutated the item.
pub(crate) fn evict_item_fenced<F>(
    store: &ControlStore,
    forge: &dyn ForgePort,
    params: &MergeQueueEvictParams,
    now: Timestamp,
    expected_updated_at_ms: i64,
    expected_state: MergeQueueItemState,
    fence: &F,
) -> Result<Option<MergeQueueItem>, ProtocolError>
where
    F: Fn() -> Result<bool, ProtocolError>,
{
    if !fence()? {
        return Ok(None);
    }
    let Some(mut item) = store
        .get_merge_queue_item(&params.item_id)
        .map_err(store_err)?
    else {
        return Ok(None);
    };
    if item.updated_at_ms != expected_updated_at_ms || item.state != expected_state {
        return Ok(None);
    }
    item.state = MergeQueueItemState::Evicted;
    item.eviction_reason = Some(params.reason.clone());
    item.repair_run_id = None;
    item.repair_expected_sha = None;
    item.updated_at_ms = next_updated_at_ms(expected_updated_at_ms, now);
    let updated = store
        .cas_upsert_merge_queue_item(&item, expected_updated_at_ms, Some(expected_state))
        .map_err(store_err)?;
    if !updated {
        return Ok(None);
    }
    finalize_evict_side_effects(store, forge, &item, &params.reason, now)?;
    Ok(Some(item))
}

fn finalize_evict_side_effects(
    store: &ControlStore,
    forge: &dyn ForgePort,
    item: &MergeQueueItem,
    reason: &str,
    now: Timestamp,
) -> Result<(), ProtocolError> {
    store
        .append_merge_queue_event(
            &item.item_id,
            now.as_millis(),
            MergeQueueEventKind::Evicted,
            reason,
            Some(&item.pr_head_sha),
            item.rejudgment_receipt.as_ref(),
        )
        .map_err(store_err)?;
    store
        .publish_public_event(
            now.as_millis(),
            &item.run_id,
            &PublicEvent::MergeQueueEvicted {
                item_id: item.item_id.clone(),
                pr_number: item.pr_number,
                reason: reason.to_string(),
            },
        )
        .map_err(store_err)?;
    // best-effort: post eviction diagnostic comment on the forge PR when reachable
    let _ = forge.post_comment(
        item.pr_number,
        &format!(
            "Yunta merge queue evicted PR #{} (`{}`): {reason}",
            item.pr_number, item.item_id
        ),
    );
    Ok(())
}

/// Records a `yunta/merge-repair` child run result on a queue item.
///
/// Whenever `spec.modified_code_files` is non-empty, sets `requires_human_reapproval = true`
/// and transitions to `AwaitingReapproval` unless `human_approved_sha` already matches
/// `repaired_head_sha` (non-disableable in Levels 1–2). Exhausting `config.max_repairs`
/// evicts the item cleanly.
pub fn record_merge_repair(
    store: &ControlStore,
    forge: &dyn ForgePort,
    config: &MergeQueueConfig,
    item_id: &str,
    spec: &MergeRepairSpec,
    repaired_head_sha: &str,
    now: Timestamp,
) -> Result<MergeQueueItem, ProtocolError> {
    record_merge_repair_opts(
        store,
        forge,
        config,
        item_id,
        spec,
        repaired_head_sha,
        now,
        true,
    )
}

/// Records a `yunta/merge-repair` child run result, optionally incrementing `repair_count`
/// (`false` when completing an asynchronous `Repairing` attempt already counted at spawn).
#[allow(clippy::too_many_arguments)]
pub fn record_merge_repair_opts(
    store: &ControlStore,
    forge: &dyn ForgePort,
    config: &MergeQueueConfig,
    item_id: &str,
    spec: &MergeRepairSpec,
    repaired_head_sha: &str,
    now: Timestamp,
    increment_repair_count: bool,
) -> Result<MergeQueueItem, ProtocolError> {
    record_merge_repair_fenced(
        store,
        forge,
        config,
        item_id,
        spec,
        repaired_head_sha,
        now,
        increment_repair_count,
        None,
        &|| Ok(true),
    )?
    .ok_or_else(|| ProtocolError::not_found("merge_queue_item", item_id))
}

/// Fenced variant of [`record_merge_repair_opts`] enforcing lease ownership and expected
/// `(updated_at_ms, state, repair_run_id)` before persisting the repair completion.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_merge_repair_fenced<F>(
    store: &ControlStore,
    forge: &dyn ForgePort,
    config: &MergeQueueConfig,
    item_id: &str,
    spec: &MergeRepairSpec,
    repaired_head_sha: &str,
    now: Timestamp,
    increment_repair_count: bool,
    expected: Option<(i64, MergeQueueItemState, Option<&str>)>,
    fence: &F,
) -> Result<Option<MergeQueueItem>, ProtocolError>
where
    F: Fn() -> Result<bool, ProtocolError>,
{
    if !fence()? {
        return Ok(None);
    }
    let Some(mut item) = store.get_merge_queue_item(item_id).map_err(store_err)? else {
        return Ok(None);
    };
    if let Some((exp_rev, exp_state, exp_child)) = expected {
        if item.updated_at_ms != exp_rev
            || item.state != exp_state
            || item.repair_run_id.as_deref() != exp_child
        {
            return Ok(None);
        }
    }
    let prev_rev = item.updated_at_ms;
    let prev_state = item.state;
    if increment_repair_count {
        item.repair_count = item.repair_count.saturating_add(1);
    }
    if item.repair_count > config.max_repairs {
        let evict_params = MergeQueueEvictParams {
            item_id: item_id.to_string(),
            reason: format!(
                "exhausted max_repairs ({}) for PR #{}",
                config.max_repairs, item.pr_number
            ),
        };
        if let Some((exp_rev, exp_state, _)) = expected {
            return evict_item_fenced(store, forge, &evict_params, now, exp_rev, exp_state, fence);
        }
        return evict_item(store, forge, &evict_params, now).map(Some);
    }
    item.pr_head_sha = repaired_head_sha.to_string();
    item.repair_run_id = None;
    item.repair_expected_sha = None;
    if !spec.modified_code_files.is_empty() {
        item.requires_human_reapproval = true;
    }
    if item.requires_human_reapproval
        && item.human_approved_sha.as_deref() != Some(repaired_head_sha)
    {
        item.state = MergeQueueItemState::AwaitingReapproval;
    } else {
        item.state = MergeQueueItemState::Queued;
    }
    item.updated_at_ms = next_updated_at_ms(prev_rev, now);
    if expected.is_some() {
        if !fence()? {
            return Ok(None);
        }
        let ok = store
            .cas_upsert_merge_queue_item(&item, prev_rev, Some(prev_state))
            .map_err(store_err)?;
        if !ok {
            return Ok(None);
        }
    } else {
        store.upsert_merge_queue_item(&item).map_err(store_err)?;
    }
    // best-effort: sync repaired head SHA in forge double after durable state commits.
    let _ = forge.update_pull_request(item.pr_number, None, None, Some(repaired_head_sha));
    store
        .append_merge_queue_event(
            item_id,
            now.as_millis(),
            MergeQueueEventKind::RepairSpawned,
            &format!(
                "merge_repair attempt {} against guard_baseline_sha `{}` (code_modified={})",
                item.repair_count,
                spec.guard_baseline_sha,
                !spec.modified_code_files.is_empty()
            ),
            Some(repaired_head_sha),
            None,
        )
        .map_err(store_err)?;
    if item.state == MergeQueueItemState::AwaitingReapproval {
        store
            .append_merge_queue_event(
                item_id,
                now.as_millis(),
                MergeQueueEventKind::ReapprovalRequested,
                "fresh human approval required after merge_repair modified code",
                Some(repaired_head_sha),
                None,
            )
            .map_err(store_err)?;
    }
    Ok(Some(item))
}

/// Records fresh human approval on `approved_sha` so an `AwaitingReapproval` item can re-enter the queue.
pub fn record_human_reapproval(
    store: &ControlStore,
    item_id: &str,
    approved_sha: &str,
    approver: &str,
    now: Timestamp,
) -> Result<MergeQueueItem, ProtocolError> {
    let mut item = load_item(store, item_id)?;
    if matches!(
        item.state,
        MergeQueueItemState::Merged
            | MergeQueueItemState::Evicted
            | MergeQueueItemState::Syncing
            | MergeQueueItemState::Rejudging
    ) {
        return Err(ProtocolError::conflict(
            "merge_queue_invalid_state",
            serde_json::json!({ "item_id": item.item_id, "state": item.state }),
            format!(
                "cannot record human reapproval for merge queue item `{}` in state `{}`",
                item.item_id,
                item.state.as_str()
            ),
        ));
    }
    let prev_rev = item.updated_at_ms;
    let prev_state = item.state;
    item.human_approved_sha = Some(approved_sha.to_string());
    if approved_sha == item.pr_head_sha && item.state == MergeQueueItemState::AwaitingReapproval {
        item.state = MergeQueueItemState::Queued;
    }
    item.updated_at_ms = next_updated_at_ms(prev_rev, now);
    let updated = store
        .cas_upsert_merge_queue_item(&item, prev_rev, Some(prev_state))
        .map_err(store_err)?;
    if !updated {
        return Err(ProtocolError::conflict(
            "merge_queue_concurrent_update",
            serde_json::json!({ "item_id": item.item_id }),
            format!(
                "merge queue item `{}` changed concurrently while recording human approval; retry",
                item.item_id
            ),
        ));
    }
    store
        .append_merge_queue_event(
            item_id,
            now.as_millis(),
            MergeQueueEventKind::Reapproved,
            &format!("fresh human approval recorded by `{approver}`"),
            Some(approved_sha),
            None,
        )
        .map_err(store_err)?;
    Ok(item)
}

/// Fenced variant of [`record_human_reapproval`] conditioned on expected revision and state.
pub(crate) fn record_human_reapproval_fenced<F>(
    store: &ControlStore,
    item_id: &str,
    approved_sha: &str,
    approver: &str,
    now: Timestamp,
    expected_updated_at_ms: i64,
    fence: &F,
) -> Result<Option<MergeQueueItem>, ProtocolError>
where
    F: Fn() -> Result<bool, ProtocolError>,
{
    if !fence()? {
        return Ok(None);
    }
    let Some(mut item) = store.get_merge_queue_item(item_id).map_err(store_err)? else {
        return Ok(None);
    };
    if item.updated_at_ms != expected_updated_at_ms
        || item.state != MergeQueueItemState::AwaitingReapproval
    {
        return Ok(None);
    }
    item.human_approved_sha = Some(approved_sha.to_string());
    if approved_sha == item.pr_head_sha {
        item.state = MergeQueueItemState::Queued;
    }
    item.updated_at_ms = next_updated_at_ms(expected_updated_at_ms, now);
    let updated = store
        .cas_upsert_merge_queue_item(
            &item,
            expected_updated_at_ms,
            Some(MergeQueueItemState::AwaitingReapproval),
        )
        .map_err(store_err)?;
    if !updated {
        return Ok(None);
    }
    store
        .append_merge_queue_event(
            item_id,
            now.as_millis(),
            MergeQueueEventKind::Reapproved,
            &format!("fresh human approval recorded by `{approver}`"),
            Some(approved_sha),
            None,
        )
        .map_err(store_err)?;
    Ok(Some(item))
}

/// Runs one serial reconciliation tick over queued items for `project_id` using a caller-supplied
/// `rejudgment_passed` verdict (useful for deterministic unit tests and manual ticks).
///
/// Under `PrApiStrict` (default):
/// 1. Enforces mandatory human re-approval if `merge_repair` modified code.
/// 2. Syncs PR branch against `target_branch` via forge API (zero direct push to `main`).
/// 3. Persists a [`RejudgmentReceipt`] blob + `ObjectRefOwner::MergeQueue` GC root without
///    mutating the finished parent run.
/// 4. Publishes `yunta/verified` check tied to that `RejudgmentReceipt` on `pr_head_sha`.
/// 5. Merges via `forge.merge_pull_request_strict(pr_number, synced_sha)` and publishes
///    `PublicEvent::MergeQueueMerged`.
pub fn reconcile_next_item<B: BlobStore>(
    store: &ControlStore,
    blobs: &B,
    forge: &dyn ForgePort,
    config: &MergeQueueConfig,
    project_id: Option<&str>,
    rejudgment_passed: bool,
    now: Timestamp,
) -> Result<Option<MergeQueueItem>, ProtocolError> {
    let Some(mut item) = next_queued_item_checked(store, project_id, now)? else {
        return Ok(None);
    };

    // 1. Sync PR branch via forge API (NEVER direct git push to protected target_branch).
    let synced_sha =
        match sync_queued_item_fenced(store, forge, config, &mut item, now, &|| Ok(true))? {
            SyncOutcome::Synced(sha) => sha,
            SyncOutcome::AwaitingReapproval => return Ok(Some(item)),
            SyncOutcome::FencedOut => return Ok(None),
        };

    // 2-5. Persist receipt, publish `yunta/verified`, and merge or transition to `Repairing`.
    let updated = finalize_rejudged_item_fenced(
        store,
        blobs,
        forge,
        config,
        item,
        &synced_sha,
        rejudgment_passed,
        now,
        || Ok(true),
    )?;
    Ok(updated)
}

/// Finds the next `Queued` merge queue item and enforces mandatory human re-approval
/// when a prior `merge_repair` modified code files.
pub(crate) fn next_queued_item_checked(
    store: &ControlStore,
    project_id: Option<&str>,
    now: Timestamp,
) -> Result<Option<MergeQueueItem>, ProtocolError> {
    let items = store
        .list_merge_queue_items(project_id)
        .map_err(store_err)?;
    let Some(mut item) = items
        .into_iter()
        .find(|i| i.state == MergeQueueItemState::Queued)
    else {
        return Ok(None);
    };

    if let Err(msg) = check_merge_repair_reapproval(
        item.requires_human_reapproval,
        item.human_approved_sha.as_deref(),
        &item.pr_head_sha,
    ) {
        let prev_rev = item.updated_at_ms;
        item.state = MergeQueueItemState::AwaitingReapproval;
        item.updated_at_ms = next_updated_at_ms(prev_rev, now);
        // best-effort: transition unapproved item to AwaitingReapproval if still unchanged.
        let _ =
            store.cas_upsert_merge_queue_item(&item, prev_rev, Some(MergeQueueItemState::Queued));
        return Err(ProtocolError::new(
            ErrorCode::Refused,
            Some("merge_repair_reapproval_required"),
            msg,
        ));
    }
    Ok(Some(item))
}

/// Result of syncing a queued merge queue item against its target branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SyncOutcome {
    /// Branch synced and is eligible to proceed to rejudgment and merge.
    Synced(String),
    /// Branch SHA requires fresh human approval before rejudgment or merge.
    AwaitingReapproval,
    /// Reconciliation lock was lost or another holder concurrently mutated the item.
    FencedOut,
}

/// Verifies authoritative forge pull request identity before enqueue, branch sync, repair
/// publication, or strict merge so fork PRs, closed/merged PRs, retargeted bases, or missing
/// forge lookups fail closed.
pub(crate) fn verify_live_pr_for_queue_item(
    forge: &dyn ForgePort,
    pr_number: u64,
    branch_name: &str,
    target_branch: &str,
    expected_head_sha: Option<&str>,
) -> Result<yunta_forge::port::PullRequestRecord, ProtocolError> {
    let live_pr = forge.get_pull_request(pr_number).map_err(|e| {
        let (code, rule) = match e {
            yunta_forge::port::ForgeError::NotFound { .. } => {
                (ErrorCode::NotFound, "forge_pr_not_found")
            }
            yunta_forge::port::ForgeError::AuthRefused(_) => {
                (ErrorCode::Refused, "forge_auth_refused")
            }
            yunta_forge::port::ForgeError::Conflict(_) => (ErrorCode::Conflict, "forge_pr_lookup"),
            yunta_forge::port::ForgeError::Transport(_) => {
                (ErrorCode::Unavailable, "forge_pr_lookup")
            }
        };
        ProtocolError::new(code, Some(rule), e.to_string())
    })?;
    if live_pr.is_fork {
        return Err(ProtocolError::refused(
            "fork_pr_unsupported",
            format!(
                "PR #{pr_number} originates from a fork or unverifiable repository and is not supported by automated merge-queue operations"
            ),
        ));
    }
    if matches!(
        live_pr.state,
        yunta_forge::port::PullRequestState::Merged | yunta_forge::port::PullRequestState::Closed
    ) {
        let state_str = match live_pr.state {
            yunta_forge::port::PullRequestState::Merged => "merged",
            _ => "closed",
        };
        return Err(ProtocolError::refused(
            "pr_not_open",
            format!("PR #{pr_number} is already `{state_str}`"),
        ));
    }
    if live_pr.head_branch != branch_name || live_pr.base_branch != target_branch {
        return Err(ProtocolError::refused(
            "pr_branch_mismatch",
            format!(
                "PR #{pr_number} is `{}` -> `{}` on forge, not `{branch_name}` -> `{target_branch}`",
                live_pr.head_branch, live_pr.base_branch
            ),
        ));
    }
    if let Some(exp) = expected_head_sha {
        if live_pr.head_sha != exp {
            return Err(ProtocolError::new(
                ErrorCode::Conflict,
                Some("pr_head_mismatch"),
                format!(
                    "PR #{pr_number} head `{}` moved away from expected `{exp}`",
                    live_pr.head_sha
                ),
            ));
        }
    }
    Ok(live_pr)
}

/// Atomically transitions `Rejudging -> Merged` alongside `tracked_prs`, the `Merged` audit
/// entry, and `PublicEvent::MergeQueueMerged` + webhook outbox delivery in a single database
/// transaction so crashes can never lose webhooks or expose premature merge state.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finalize_merged_evidence_and_state(
    store: &ControlStore,
    item: &mut MergeQueueItem,
    expected_rejudging_rev: i64,
    synced_sha: &str,
    merge_sha: &str,
    receipt_digest: Option<&Digest>,
    audit_detail: &str,
    now: Timestamp,
) -> Result<bool, ProtocolError> {
    item.state = MergeQueueItemState::Merged;
    item.merge_sha = Some(merge_sha.to_string());
    item.updated_at_ms = next_updated_at_ms(expected_rejudging_rev, now);
    store
        .finalize_merge_queue_item_merged_atomic(
            item,
            expected_rejudging_rev,
            synced_sha,
            merge_sha,
            receipt_digest,
            audit_detail,
            now.as_millis(),
        )
        .map_err(store_err)
}

/// Typed failure from validating a queue item's persisted [`RejudgmentReceipt`].
pub(crate) enum RejudgmentReceiptCheckError {
    /// Receipt digest is missing, blob is definitively absent, corrupted, failing, or mismatched.
    Invalid(String),
    /// Transient storage or transport error while reading the receipt blob; retry without evicting.
    Transient(String),
}

/// Validates that `item`'s persisted [`RejudgmentReceipt`] blob exists, hashes cleanly, passes,
/// and binds `item.pr_head_sha` and `item.parent_receipt`.
pub(crate) fn validate_passing_rejudgment_receipt<B: BlobStore>(
    blobs: &B,
    item: &MergeQueueItem,
) -> Result<RejudgmentReceipt, RejudgmentReceiptCheckError> {
    let Some(ref digest) = item.rejudgment_receipt else {
        return Err(RejudgmentReceiptCheckError::Invalid(
            "missing RejudgmentReceipt digest on queue item".to_string(),
        ));
    };
    let bytes = blobs.get(digest).map_err(|err| match err {
        yunta_store::traits::StoreError::ObjectNotFound { .. }
        | yunta_store::traits::StoreError::DigestMismatch { .. }
        | yunta_store::traits::StoreError::Serde(_)
        | yunta_store::traits::StoreError::Id(_) => RejudgmentReceiptCheckError::Invalid(format!(
            "missing or invalid RejudgmentReceipt blob `{}`: {err}",
            digest.as_str()
        )),
        other => RejudgmentReceiptCheckError::Transient(format!(
            "transient blob store error reading RejudgmentReceipt `{}`: {other}",
            digest.as_str()
        )),
    })?;
    let actual = Digest::of_bytes(&bytes);
    if &actual != digest {
        return Err(RejudgmentReceiptCheckError::Invalid(format!(
            "RejudgmentReceipt blob digest mismatch: expected `{}`, got `{}`",
            digest.as_str(),
            actual.as_str()
        )));
    }
    let receipt: RejudgmentReceipt = serde_json::from_slice(&bytes).map_err(|e| {
        RejudgmentReceiptCheckError::Invalid(format!("invalid RejudgmentReceipt JSON: {e}"))
    })?;
    if !receipt.passed {
        return Err(RejudgmentReceiptCheckError::Invalid(
            "RejudgmentReceipt did not pass".to_string(),
        ));
    }
    if receipt.parent_receipt != item.parent_receipt {
        return Err(RejudgmentReceiptCheckError::Invalid(
            "RejudgmentReceipt `parent_receipt` does not match queue item".to_string(),
        ));
    }
    if receipt.head_sha != item.pr_head_sha {
        return Err(RejudgmentReceiptCheckError::Invalid(format!(
            "RejudgmentReceipt `head_sha` `{}` does not match item head `{}`",
            receipt.head_sha, item.pr_head_sha
        )));
    }
    Ok(receipt)
}

/// Syncs `item`'s PR branch against `target_branch` strictly through the forge API
/// (never executing a direct `git push` to a protected target branch), enforcing
/// lease ownership, persisted revision checks, mandatory repair reapproval against the
/// resolved forge head, and `config.on_stale_approval`.
pub(crate) fn sync_queued_item_fenced<F>(
    store: &ControlStore,
    forge: &dyn ForgePort,
    config: &MergeQueueConfig,
    item: &mut MergeQueueItem,
    now: Timestamp,
    fence: &F,
) -> Result<SyncOutcome, ProtocolError>
where
    F: Fn() -> Result<bool, ProtocolError>,
{
    let expected_rev = item.updated_at_ms;
    if !fence()? {
        return Ok(SyncOutcome::FencedOut);
    }
    let Some(cur) = store
        .get_merge_queue_item(&item.item_id)
        .map_err(store_err)?
    else {
        return Ok(SyncOutcome::FencedOut);
    };
    if cur.updated_at_ms != expected_rev || cur.state != MergeQueueItemState::Queued {
        return Ok(SyncOutcome::FencedOut);
    }

    verify_live_pr_for_queue_item(
        forge,
        item.pr_number,
        &item.branch_name,
        &item.target_branch,
        None,
    )?;

    let prev_sha = item.pr_head_sha.clone();
    let synced_sha = forge
        .sync_pr_branch(item.pr_number, &item.target_branch)
        .map_err(|e| {
            let code = match e {
                yunta_forge::port::ForgeError::Transport(_) => ErrorCode::Unavailable,
                yunta_forge::port::ForgeError::AuthRefused(_) => ErrorCode::Refused,
                yunta_forge::port::ForgeError::NotFound { .. } => ErrorCode::NotFound,
                yunta_forge::port::ForgeError::Conflict(_) => ErrorCode::Conflict,
            };
            ProtocolError::new(code, Some("forge_sync"), e.to_string())
        })?;
    item.pr_head_sha = synced_sha.clone();
    store
        .append_merge_queue_event(
            &item.item_id,
            now.as_millis(),
            MergeQueueEventKind::Synced,
            &format!(
                "synced PR #{} against `{}`",
                item.pr_number, item.target_branch
            ),
            Some(&synced_sha),
            None,
        )
        .map_err(store_err)?;

    let stale_approval_requires = config.on_stale_approval
        == StaleApprovalPolicy::RequireReapproval
        && synced_sha != prev_sha
        && item.human_approved_sha.as_deref() != Some(synced_sha.as_str());
    let repair_reapproval_requires = check_merge_repair_reapproval(
        item.requires_human_reapproval,
        item.human_approved_sha.as_deref(),
        &synced_sha,
    )
    .is_err();

    if stale_approval_requires || repair_reapproval_requires {
        if !fence()? {
            return Ok(SyncOutcome::FencedOut);
        }
        item.requires_human_reapproval = true;
        item.state = MergeQueueItemState::AwaitingReapproval;
        item.updated_at_ms = next_updated_at_ms(expected_rev, now);
        let updated = store
            .cas_upsert_merge_queue_item(item, expected_rev, Some(MergeQueueItemState::Queued))
            .map_err(store_err)?;
        if !updated {
            return Ok(SyncOutcome::FencedOut);
        }
        let detail = if stale_approval_requires {
            "fresh human approval required after branch sync changed PR head SHA (`on_stale_approval: require_reapproval`)"
        } else {
            "fresh human approval required on synced PR head SHA after code-modifying merge repair"
        };
        store
            .append_merge_queue_event(
                &item.item_id,
                now.as_millis(),
                MergeQueueEventKind::ReapprovalRequested,
                detail,
                Some(&synced_sha),
                None,
            )
            .map_err(store_err)?;
        return Ok(SyncOutcome::AwaitingReapproval);
    }
    Ok(SyncOutcome::Synced(synced_sha))
}

/// Persists a content-addressed [`RejudgmentReceipt`], publishes `yunta/verified`,
/// and either merges via `pr_api_strict` (publishing `PublicEvent::MergeQueueMerged`),
/// transitions to `ReadyToMerge`, or transitions to `Repairing` on failure, verifying
/// `fence` and the persisted item revision before every external forge mutation.
///
/// Returns `Ok(None)` when lock ownership is lost or another holder mutated the queue item.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finalize_rejudged_item_fenced<B, F>(
    store: &ControlStore,
    blobs: &B,
    forge: &dyn ForgePort,
    config: &MergeQueueConfig,
    mut item: MergeQueueItem,
    synced_sha: &str,
    rejudgment_passed: bool,
    now: Timestamp,
    fence: F,
) -> Result<Option<MergeQueueItem>, ProtocolError>
where
    B: BlobStore,
    F: Fn() -> Result<bool, ProtocolError>,
{
    let expected_updated_at_ms = item.updated_at_ms;
    let still_owned_and_current = || -> Result<bool, ProtocolError> {
        if !fence()? {
            return Ok(false);
        }
        let Some(current) = store
            .get_merge_queue_item(&item.item_id)
            .map_err(store_err)?
        else {
            return Ok(false);
        };
        Ok(current.updated_at_ms == expected_updated_at_ms
            && current.state == MergeQueueItemState::Queued)
    };

    if !still_owned_and_current()? {
        return Ok(None);
    }

    // Store signed/content-addressed RejudgmentReceipt in BlobStore + MergeQueue GC root.
    let receipt = RejudgmentReceipt {
        parent_receipt: item.parent_receipt.clone(),
        head_sha: synced_sha.to_string(),
        passed: rejudgment_passed,
        created_at: now,
    };
    let receipt_bytes = serde_json::to_vec(&receipt)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string()))?;
    let receipt_digest = blobs
        .put(&receipt_bytes, MAX_REJUDGMENT_RECEIPT_BYTES)
        .map_err(store_err)?;
    store
        .record_object_ref(ObjectRefOwner::MergeQueue, &item.item_id, &receipt_digest)
        .map_err(store_err)?;
    item.rejudgment_receipt = Some(receipt_digest.clone());
    store
        .append_merge_queue_event(
            &item.item_id,
            now.as_millis(),
            MergeQueueEventKind::Rejudged,
            if rejudgment_passed {
                "delivery re-judgment passed"
            } else {
                "delivery re-judgment failed"
            },
            Some(synced_sha),
            Some(&receipt_digest),
        )
        .map_err(store_err)?;

    // Fence external commit check publication against expired lock ownership or concurrent item mutation.
    if !still_owned_and_current()? {
        return Ok(None);
    }

    // Publish `yunta/verified` status check bound to this RejudgmentReceipt on `pr_head_sha`.
    // best-effort: publish check status to forge.
    let _ = forge.publish_commit_check(
        item.pr_number,
        &CommitCheckSpec {
            sha: synced_sha.to_string(),
            context: "yunta/verified".to_string(),
            state: if rejudgment_passed {
                "success".to_string()
            } else {
                "failure".to_string()
            },
            description: format!("RejudgmentReceipt {}", receipt_digest.as_str()),
            workflow_digest: item.parent_receipt.as_str().to_string(),
            receipt_digest: receipt_digest.as_str().to_string(),
        },
    );

    if !still_owned_and_current()? {
        return Ok(None);
    }

    if !rejudgment_passed {
        item.state = MergeQueueItemState::Repairing;
        item.updated_at_ms = next_updated_at_ms(expected_updated_at_ms, now);
        let ok = store
            .cas_upsert_merge_queue_item(
                &item,
                expected_updated_at_ms,
                Some(MergeQueueItemState::Queued),
            )
            .map_err(store_err)?;
        if !ok {
            return Ok(None);
        }
        return Ok(Some(item));
    }

    if check_merge_repair_reapproval(
        item.requires_human_reapproval,
        item.human_approved_sha.as_deref(),
        synced_sha,
    )
    .is_err()
    {
        item.requires_human_reapproval = true;
        item.state = MergeQueueItemState::AwaitingReapproval;
        item.updated_at_ms = next_updated_at_ms(expected_updated_at_ms, now);
        let ok = store
            .cas_upsert_merge_queue_item(
                &item,
                expected_updated_at_ms,
                Some(MergeQueueItemState::Queued),
            )
            .map_err(store_err)?;
        if !ok {
            return Ok(None);
        }
        store
            .append_merge_queue_event(
                &item.item_id,
                now.as_millis(),
                MergeQueueEventKind::ReapprovalRequested,
                "fresh human approval required on synced PR head SHA before merge",
                Some(synced_sha),
                Some(&receipt_digest),
            )
            .map_err(store_err)?;
        return Ok(Some(item));
    }

    match config.mode {
        MergeQueueMode::PrApiStrict => {
            if !still_owned_and_current()? {
                return Ok(None);
            }
            verify_live_pr_for_queue_item(
                forge,
                item.pr_number,
                &item.branch_name,
                &item.target_branch,
                Some(synced_sha),
            )?;
            if !still_owned_and_current()? {
                return Ok(None);
            }
            // Persist a recoverable merge-in-progress state (`Rejudging`) bound to the judged
            // `synced_sha` and `receipt_digest` BEFORE executing the irreversible forge merge API
            // so concurrent pause/evict RPCs cannot race and crash/transport recovery reconciles
            // against live forge PR state.
            let merging_rev = next_updated_at_ms(expected_updated_at_ms, now);
            item.pr_head_sha = synced_sha.to_string();
            item.state = MergeQueueItemState::Rejudging;
            item.updated_at_ms = merging_rev;
            let locked_in = store
                .cas_upsert_merge_queue_item(
                    &item,
                    expected_updated_at_ms,
                    Some(MergeQueueItemState::Queued),
                )
                .map_err(store_err)?;
            if !locked_in {
                return Ok(None);
            }
            let merge_sha = match forge.merge_pull_request_strict(item.pr_number, synced_sha) {
                Ok(sha) => sha,
                Err(yunta_forge::port::ForgeError::Transport(msg)) => {
                    // Ambiguous outcome (timeout, connection reset, or response parse error after
                    // GitHub may have merged): retain `Rejudging` so the recovery watcher reconciles
                    // against live forge PR state instead of re-syncing or evicting a merged PR.
                    return Err(ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some("forge_merge_ambiguous"),
                        msg,
                    ));
                }
                Err(
                    e @ (yunta_forge::port::ForgeError::AuthRefused(_)
                    | yunta_forge::port::ForgeError::NotFound { .. }),
                ) => {
                    // Definitive pre-merge refusal: evict directly from the fenced `Rejudging`
                    // revision instead of rolling back to `Queued` with an advanced revision.
                    return evict_item_fenced(
                        store,
                        forge,
                        &MergeQueueEvictParams {
                            item_id: item.item_id.clone(),
                            reason: format!(
                                "PR #{} merge definitively refused by forge: {e}",
                                item.pr_number
                            ),
                        },
                        now,
                        merging_rev,
                        MergeQueueItemState::Rejudging,
                        &fence,
                    );
                }
                Err(e) => {
                    let mut rolled_back = item.clone();
                    rolled_back.state = MergeQueueItemState::Queued;
                    rolled_back.updated_at_ms = next_updated_at_ms(merging_rev, now);
                    // best-effort: restore `Queued` state after a merge conflict so next tick re-syncs.
                    let _ = store.cas_upsert_merge_queue_item(
                        &rolled_back,
                        merging_rev,
                        Some(MergeQueueItemState::Rejudging),
                    );
                    return Err(ProtocolError::new(
                        ErrorCode::Conflict,
                        Some("forge_merge"),
                        e.to_string(),
                    ));
                }
            };
            let audit_detail = format!("merged PR #{} via pr_api_strict", item.pr_number);
            let ok = finalize_merged_evidence_and_state(
                store,
                &mut item,
                merging_rev,
                synced_sha,
                &merge_sha,
                Some(&receipt_digest),
                &audit_detail,
                now,
            )?;
            if !ok {
                return Ok(None);
            }
        }
        MergeQueueMode::External | MergeQueueMode::ManualPrMerge => {
            item.state = MergeQueueItemState::ReadyToMerge;
            item.updated_at_ms = next_updated_at_ms(expected_updated_at_ms, now);
            let ok = store
                .cas_upsert_merge_queue_item(
                    &item,
                    expected_updated_at_ms,
                    Some(MergeQueueItemState::Queued),
                )
                .map_err(store_err)?;
            if !ok {
                return Ok(None);
            }
        }
    }

    Ok(Some(item))
}

/// Verifies a merge queue item and its persisted [`RejudgmentReceipt`] (`yunta verify --queue-item <id>`).
pub fn verify_queue_item<B: BlobStore>(
    store: &ControlStore,
    blobs: &B,
    item_id: &str,
) -> Result<MergeQueueVerifyResult, ProtocolError> {
    let item = load_item(store, item_id)?;
    let events = store.list_merge_queue_events(item_id).map_err(store_err)?;
    let mut problems = Vec::new();
    let mut parsed_receipt = None;

    if let Some(ref digest) = item.rejudgment_receipt {
        match blobs.get(digest) {
            Ok(bytes) => {
                let actual = Digest::of_bytes(&bytes);
                if &actual != digest {
                    problems.push(format!(
                        "rejudgment receipt blob digest mismatch: expected `{}`, got `{}`",
                        digest.as_str(),
                        actual.as_str()
                    ));
                }
                match serde_json::from_slice::<RejudgmentReceipt>(&bytes) {
                    Ok(r) => {
                        if r.parent_receipt != item.parent_receipt {
                            problems.push(
                                "rejudgment receipt `parent_receipt` does not match queue item parent receipt"
                                    .to_string(),
                            );
                        }
                        if item.state == MergeQueueItemState::Merged {
                            if !r.passed {
                                problems.push(
                                    "merged queue item carries a failing RejudgmentReceipt"
                                        .to_string(),
                                );
                            }
                            if r.head_sha != item.pr_head_sha {
                                problems.push(format!(
                                    "rejudgment receipt `head_sha` `{}` does not match merged item head `{}`",
                                    r.head_sha, item.pr_head_sha
                                ));
                            }
                        }
                        parsed_receipt = Some(r);
                    }
                    Err(e) => problems.push(format!("invalid RejudgmentReceipt JSON: {e}")),
                }
            }
            Err(e) => problems.push(format!("missing RejudgmentReceipt blob: {e}")),
        }
    } else if item.state == MergeQueueItemState::Merged {
        problems.push("merged queue item has no RejudgmentReceipt".to_string());
    }

    // Confirm parent run event log was not mutated with merge queue events.
    if let Ok(run_id) = RunId::parse(&item.run_id) {
        if let Ok(run_events) = store.events_for_run(&run_id) {
            if let Some(finish_pos) = run_events
                .iter()
                .position(|e| matches!(e.body, yunta_domain::event::EventBody::RunFinished { .. }))
            {
                if finish_pos + 1 < run_events.len() {
                    problems.push(
                        "parent run event log contains unexpected events appended after `run_finished`"
                            .to_string(),
                    );
                }
            }
        }
    }

    Ok(MergeQueueVerifyResult {
        ok: problems.is_empty(),
        item,
        rejudgment_receipt: parsed_receipt,
        events,
        problems,
    })
}

fn load_item(store: &ControlStore, item_id: &str) -> Result<MergeQueueItem, ProtocolError> {
    store
        .get_merge_queue_item(item_id)
        .map_err(store_err)?
        .ok_or_else(|| ProtocolError::not_found("merge_queue_item", item_id))
}

fn store_err(err: yunta_store::traits::StoreError) -> ProtocolError {
    crate::engine::store_error_to_protocol(err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_store::traits::StoreError;

    struct StubBlobStore {
        mode: StubBlobMode,
    }

    enum StubBlobMode {
        TransientS3,
        Missing,
    }

    impl BlobStore for StubBlobStore {
        fn put(&self, _bytes: &[u8], _max_size: u64) -> Result<Digest, StoreError> {
            Err(StoreError::S3("read-only stub".into()))
        }

        fn get(&self, digest: &Digest) -> Result<Vec<u8>, StoreError> {
            match self.mode {
                StubBlobMode::TransientS3 => Err(StoreError::S3("503 service unavailable".into())),
                StubBlobMode::Missing => Err(StoreError::ObjectNotFound {
                    digest: digest.clone(),
                }),
            }
        }

        fn exists(&self, _digest: &Digest) -> bool {
            false
        }

        fn list(&self) -> Result<Vec<Digest>, StoreError> {
            Ok(Vec::new())
        }

        fn delete(&self, _digest: &Digest) -> Result<bool, StoreError> {
            Ok(false)
        }
    }

    #[test]
    fn rejudgment_receipt_validation_distinguishes_transient_storage_errors_from_missing_blobs() {
        let receipt_digest = Digest::of_bytes(b"placeholder");
        let item = MergeQueueItem {
            item_id: "mq-default-pr1".into(),
            project_id: "default".into(),
            pr_number: 1,
            run_id: RunId::example().as_str().to_string(),
            branch_name: "feat/x".into(),
            target_branch: "main".into(),
            pr_head_sha: "abc123".into(),
            parent_receipt: Digest::of_bytes(b"parent"),
            rejudgment_receipt: Some(receipt_digest),
            state: MergeQueueItemState::Rejudging,
            repair_count: 0,
            repair_run_id: None,
            repair_expected_sha: None,
            requires_human_reapproval: false,
            human_approved_sha: None,
            merge_sha: None,
            eviction_reason: None,
            updated_at_ms: 2,
        };

        let transient = validate_passing_rejudgment_receipt(
            &StubBlobStore {
                mode: StubBlobMode::TransientS3,
            },
            &item,
        );
        assert!(
            matches!(transient, Err(RejudgmentReceiptCheckError::Transient(_))),
            "transient S3 failure must classify as Transient so recovery retries instead of evicting"
        );

        let missing = validate_passing_rejudgment_receipt(
            &StubBlobStore {
                mode: StubBlobMode::Missing,
            },
            &item,
        );
        assert!(
            matches!(missing, Err(RejudgmentReceiptCheckError::Invalid(_))),
            "definitive ObjectNotFound must classify as Invalid"
        );
    }
}
