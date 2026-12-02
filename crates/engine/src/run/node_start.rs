//! The one `node_started` this engine writes, and the tree the attempt
//! begins from.

use yunta_core::events::{EventPayload, Failure, NodeEvent, NodeStartedPayload};
use yunta_core::{CommitSha, Isolation, Node, NodeId, NodeScope, ScopeGlob, TreeId};
use yunta_replay::RunState;

use super::{find_node, RunCtx, RunError};

/// Checks whether a freshly opened `Isolation::Worktree` run checkout fails to
/// round-trip `HEAD` before any node in `batch` executes or edits the tree.
///
/// Built in a plain function returning `Pin<Box<...>>` so `steps::execute_batch`
/// never carries this frame inline in composed runs.
pub(super) fn batch_drift_failed<'a>(
    ctx: &'a RunCtx<'_>,
    state: &'a RunState,
    batch: &'a [(NodeId, u32)],
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, RunError>> + Send + 'a>> {
    Box::pin(async move {
        if ctx.manifest.isolation != Isolation::Worktree
            || !never_ran_work(state)
            || !ctx.pool.keeps(ctx.worktree, ctx.root_supervision()).await
        {
            return Ok(false);
        }
        let Some((first_id, first_attempt)) = batch.first() else {
            return Ok(false);
        };
        let first_node = find_node(&ctx.manifest.workflow, first_id)?;
        match crate::worktree::verify_round_trip(ctx.worktree, ctx.root_supervision()).await {
            Ok(()) => Ok(false),
            Err(crate::worktree::WorktreeError::CheckoutDrift { files, reason, .. }) => {
                super::node_close::fail_pre_session_drift(
                    ctx,
                    first_node,
                    *first_attempt,
                    files,
                    reason,
                )
                .await?;
                Ok(true)
            }
            Err(other) => Err(other.into()),
        }
    })
}

fn never_ran_work(state: &RunState) -> bool {
    state.nodes.values().all(|record| {
        record.open_since.is_none()
            && record.last_finished.is_none()
            && record
                .failures
                .iter()
                .all(|failure| matches!(failure, Failure::CheckoutDrift { .. }))
    })
}

/// Writes the one `node_started` this engine ever writes, with the tree
/// the attempt begins from.
///
/// The starting point is recorded here and nowhere else, because a fact
/// derived from the log has to be written at exactly one moment: the
/// audit that reads it back at close is only as true as the single
/// instant this call names. A node given a checkout of its own already
/// has that instant — the one its unit was opened at; a node working in
/// the run's tree starts from what it finds there. A node scoped to the
/// run is given, at the same instant, what the run had changed.
pub(super) async fn emit_started(
    ctx: &RunCtx<'_>,
    node: &Node,
    attempt: u32,
) -> Result<(), RunError> {
    let Some(mine) = ctx.unit else {
        // Finding, committing and starting are one step: no landing moves
        // the run's tree in between.
        let _landing = ctx.landing.lock().await;
        let (found, from) = Box::pin(in_the_runs_tree(ctx, node)).await?;
        return started(ctx, node, attempt, from, found, None).await;
    };
    let _landing = ctx.landing.lock().await;
    let found = Box::pin(super::shared_tree::found(ctx, node)).await?;
    let from = mine.unit.from.clone();
    let run_scope = match node.scope {
        NodeScope::Run => Some(changed_by_the_run(ctx, &from).await?),
        NodeScope::Unscoped | NodeScope::Globs(_) => None,
    };
    started(
        ctx,
        node,
        attempt,
        from,
        found.and_then(|captured| captured.commit),
        run_scope,
    )
    .await
}

/// What the run had changed since its base, as the tree `from` an
/// attempt starts from holds it: the paths a node scoped to the run may
/// change, each as the glob that selects exactly it.
async fn changed_by_the_run(ctx: &RunCtx<'_>, from: &TreeId) -> Result<Vec<ScopeGlob>, RunError> {
    let paths = crate::scope::changed_between(
        ctx.worktree,
        ctx.manifest.base_commit.as_str(),
        from.as_str(),
        ctx.root_supervision(),
    )
    .await?;
    // Escaping a path always yields a glob that parses.
    Ok(paths
        .iter()
        .filter_map(|path| ScopeGlob::exact(path).ok())
        .collect())
}

/// What a node working in the run's tree starts from. What the tree
/// holds that no node committed — a person's edits while the run was
/// parked, what an interrupted attempt left — is committed first, as
/// found, so the attempt starts from a branch that holds it.
async fn in_the_runs_tree(
    ctx: &RunCtx<'_>,
    node: &Node,
) -> Result<(Option<CommitSha>, TreeId), RunError> {
    if let Some(captured) = super::shared_tree::found(ctx, node).await? {
        return Ok((captured.commit, captured.tree));
    }
    Ok((None, super::shared_tree::recorded_tree(ctx, node).await?))
}

async fn started(
    ctx: &RunCtx<'_>,
    node: &Node,
    attempt: u32,
    from: TreeId,
    found: Option<CommitSha>,
    run_scope: Option<Vec<ScopeGlob>>,
) -> Result<(), RunError> {
    ctx.emit(
        Some(&node.id),
        EventPayload::Node(NodeEvent::Started(
            NodeStartedPayload::attempt_from(attempt, from)
                .found(found)
                .run_scope(run_scope),
        )),
    )
    .await?;
    Ok(())
}
