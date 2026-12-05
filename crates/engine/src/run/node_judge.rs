//! Non-rail node judgement helpers shared between the in-engine between-turn
//! loop for prompt nodes and the `yunta_check_scope` run tool.

use std::path::{Path, PathBuf};

use yunta_core::events::StoredEvent;
use yunta_core::expansion::{node_offer, Decision, Waiting};
use yunta_core::protected::{Closing, Protected};
use yunta_core::{ArtifactSpec, NodeId, NodeKind};

use crate::process::Supervision;
use crate::run_log::RunView;
use crate::run_tools::NodeScopeAccess;
use crate::scope::ScopeCheckResult;
use crate::scope_expansion::{read_request, ScopeExpansionError, ScopeExpansionOutcome};
use crate::task_cycle::{
    judge, DocumentFault, Documents, JudgeEnv, Judgement, Memo, Refusals, Settle, Sitting,
    TaskCycleError, Work,
};

/// Errors produced when judging a node's work.
#[derive(Debug, thiserror::Error)]
pub(crate) enum NodeJudgeError {
    #[error("this attempt's start is not on the log, so there is no tree to judge its work from")]
    NoStartingTree,
    #[error(transparent)]
    Check(#[from] TaskCycleError),
    #[error(transparent)]
    ScopeRequest(#[from] ScopeExpansionError),
}

/// Inputs for judging a node's work on its checkout.
pub(crate) struct NodeJudgeInput<'a> {
    pub(crate) node: &'a NodeId,
    pub(crate) node_kind: &'a NodeKind,
    pub(crate) declared: &'a [ArtifactSpec],
    pub(crate) cwd: &'a Path,
    pub(crate) run_dir: &'a Path,
    pub(crate) max_artifact_bytes: Option<u64>,
    pub(crate) memo: &'a Memo,
    pub(crate) events: &'a [StoredEvent],
    pub(crate) node_scope: Option<&'a NodeScopeAccess>,
    pub(crate) staged: &'a [PathBuf],
    pub(crate) supervision: Supervision<'a>,
}

/// Judges a node's work: scoped diff + declared documents when the node
/// carries a `NodeScopeAccess`, or unscoped document verification otherwise.
pub(crate) async fn judge_node_work(
    input: &NodeJudgeInput<'_>,
) -> Result<Judgement, NodeJudgeError> {
    match input.node_scope {
        Some(access) => judge_node(input, access).await,
        None => judge_unscoped(input).await,
    }
}

/// Judges a scoped node's work against its starting tree, scope, pending
/// scope request, and declared documents.
pub(crate) async fn judge_node(
    input: &NodeJudgeInput<'_>,
    access: &NodeScopeAccess,
) -> Result<Judgement, NodeJudgeError> {
    let view = RunView::of(input.events.to_vec());
    let from = view
        .state
        .nodes
        .from_tree(input.node)
        .cloned()
        .ok_or(NodeJudgeError::NoStartingTree)?;
    let scope = access.scope();
    let staged = access.staged.get().map_or(input.staged, Vec::as_slice);
    let env = JudgeEnv {
        memo: input.memo,
        protected: &access.protected,
        closing: Closing::Every,
        supervision: input.supervision,
    };
    let documents = documents_of(input);
    let sitting = Sitting {
        work: Work {
            checkout: input.cwd,
            from: &from,
            staged,
        },
        task: None,
        scope: &scope,
        request: None,
        refused: Refusals::None,
        window: None,
        bounds: None,
        declared: None,
        documents: Some(documents),
        env,
    };
    let mut judgement = judge(sitting, Settle::Dry).await?;
    judgement.request = evaluate_node_request(input.cwd, access).await?;
    Ok(judgement)
}

/// Judges an unscoped node's work solely on the documents it hands over.
pub(crate) async fn judge_unscoped(
    input: &NodeJudgeInput<'_>,
) -> Result<Judgement, NodeJudgeError> {
    let documents = document_faults_of_node(input).await;
    let tree = match documents.is_empty() {
        true => None,
        false => crate::task_cycle::content_of(
            input.cwd,
            &Protected::default().pathspecs(),
            input.supervision,
        )
        .await
        .ok(),
    };
    Ok(Judgement {
        criteria: Vec::new(),
        waiting: Vec::new(),
        scope: ScopeCheckResult::default(),
        request: None,
        documents,
        unpassable: None,
        tree,
    })
}

/// Returns the document faults for a node against its declared artifacts and
/// the run's events.
pub(crate) async fn document_faults_of_node(input: &NodeJudgeInput<'_>) -> Vec<DocumentFault> {
    if !Documents::any_handed(input.declared, input.node_kind) {
        return Vec::new();
    }
    documents_of(input).faults().await
}

fn documents_of<'a>(input: &'a NodeJudgeInput<'a>) -> Documents<'a> {
    Documents {
        declared: input.declared,
        node: input.node,
        node_kind: input.node_kind,
        run_dir: input.run_dir,
        max_artifact_bytes: input.max_artifact_bytes,
        events: input.events,
    }
}

async fn evaluate_node_request(
    cwd: &Path,
    access: &NodeScopeAccess,
) -> Result<Option<ScopeExpansionOutcome>, NodeJudgeError> {
    let Some(req) = read_request(cwd).await? else {
        return Ok(None);
    };
    let decision = match node_offer(&req.paths, &access.protected, access.may_ask) {
        Ok(paths) => Decision::Escalate {
            paths,
            because: Waiting::Person,
        },
        Err(denial) => Decision::Deny(denial),
    };
    Ok(Some(ScopeExpansionOutcome {
        asked: Some(req),
        precheck: None,
        decision,
        count: 0,
    }))
}
