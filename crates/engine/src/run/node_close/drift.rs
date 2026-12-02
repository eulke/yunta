//! Pre-session `CheckoutDrift` failure attribution without running
//! `capture_tree` (`git add -A`), so broken clean filters or drifted `HEAD`
//! blobs record the failure with zero tokens instead of failing git.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use yunta_core::events::{
    EventPayload, Failure, NodeEvent, NodeFailedPayload, NodeStartedPayload, TokenUsage,
};
use yunta_core::Node;

use super::super::{RunCtx, RunError};
use super::emit_failed;
use crate::run::node_exec::NodeEnd;

type DriftEnd<'a> = Pin<Box<dyn Future<Output = Result<NodeEnd, RunError>> + Send + 'a>>;

/// Records `node_started` and immediately fails the node on pre-session
/// `CheckoutDrift` before any session opens or spends tokens.
pub(in crate::run) fn fail_pre_session_drift<'a>(
    ctx: &'a RunCtx<'_>,
    node: &'a Node,
    attempt: u32,
    files: Vec<PathBuf>,
    reason: String,
) -> DriftEnd<'a> {
    Box::pin(async move {
        let run_tree = ctx.unit.as_ref().map_or(ctx.worktree, |mine| mine.into);
        let tree = crate::worktree::head_tree(run_tree, ctx.root_supervision()).await?;
        ctx.emit(
            Some(&node.id),
            EventPayload::Node(NodeEvent::Started(NodeStartedPayload::attempt_from(
                attempt,
                tree.clone(),
            ))),
        )
        .await?;
        emit_failed(
            ctx,
            node,
            NodeFailedPayload::new(
                Failure::checkout_drift(files, reason),
                TokenUsage::default(),
            )
            .leaving(tree),
        )
        .await
    })
}

/// Fails an already-started node on pre-session `CheckoutDrift` without
/// running `capture_tree`.
pub(in crate::run) async fn fail_drift_after_start(
    ctx: &RunCtx<'_>,
    node: &Node,
    files: Vec<PathBuf>,
    reason: String,
) -> Result<NodeEnd, RunError> {
    let run_tree = ctx.unit.as_ref().map_or(ctx.worktree, |mine| mine.into);
    let tree = crate::worktree::head_tree(run_tree, ctx.root_supervision()).await?;
    emit_failed(
        ctx,
        node,
        NodeFailedPayload::new(
            Failure::checkout_drift(files, reason),
            TokenUsage::default(),
        )
        .leaving(tree),
    )
    .await
}
