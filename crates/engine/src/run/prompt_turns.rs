//! Between-turn formatting, node-judgement loop, and in-place `Decision::Grant`
//! widening for `kind: prompt` nodes.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;
use yunta_core::events::{FailureCause, RefusalCause, ScopeAnswer, TokenUsage};
use yunta_core::expansion::Decision;
use yunta_core::fence::{Advice, Fence};
use yunta_core::port::Budget;
use yunta_core::{ContentHash, FormatNote, Node, RunTool};

use crate::run_tools::{
    unrecorded_storage_cause, BetweenTurnsFormat, EnginePolicyBroker, RunToolsSession,
};
use crate::task_cycle::{
    format_notes_require_turn, state_with_format_notes, DispatchError, DispatchOutcome, Dispatched,
    Documents, LiveSession, SessionSetup,
};

use super::node_exec::session_profile;
use super::node_judge::{judge_node_work, NodeJudgeError, NodeJudgeInput};
use super::{RunCtx, RunError};

/// Mutable state maintained across turns of a prompt node's live session.
pub(super) struct NodeLoopState {
    pub(super) fence: Fence,
    pub(super) confinement: yunta_core::Confinement,
    pub(super) declared: Vec<yunta_core::ArtifactSpec>,
    pub(super) max_artifact_bytes: Option<u64>,
    pub(super) last_refused_state: Option<ContentHash>,
    pub(super) prior_tokens: TokenUsage,
    pub(super) earlier_tokens: TokenUsage,
    pub(super) initial_budget: Budget,
    pub(super) stretch_budget: Budget,
    pub(super) first_session_at: Option<Instant>,
    pub(super) elapsed_before: Duration,
    pub(super) refreshed_context: bool,
    pub(super) resume_id: Option<yunta_core::SessionId>,
    pub(super) turn1_prompt: String,
    pub(super) brief: String,
}

pub(super) enum NodeSessionEnd {
    Done(Dispatched),
    ContextExhausted(Dispatched),
}

pub(super) enum NodeLoopError {
    Dispatch(DispatchError),
    Run(RunError),
}

impl From<RunError> for NodeLoopError {
    fn from(err: RunError) -> Self {
        NodeLoopError::Run(err)
    }
}

impl From<DispatchError> for NodeLoopError {
    fn from(err: DispatchError) -> Self {
        NodeLoopError::Dispatch(err)
    }
}

struct NodeTurnCtx<'a> {
    ctx: &'a RunCtx<'a>,
    node: &'a Node,
    setup: &'a SessionSetup,
    policy: &'a EnginePolicyBroker,
    run_tools: Option<&'a RunToolsSession>,
    staged: &'a [PathBuf],
    cancel: &'a CancellationToken,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn drive_node_turns(
    ctx: &RunCtx<'_>,
    node: &Node,
    setup: &SessionSetup,
    policy: &EnginePolicyBroker,
    run_tools: Option<&RunToolsSession>,
    staged: &[PathBuf],
    cancel: &CancellationToken,
    state: &mut NodeLoopState,
    mut live: LiveSession<'_>,
) -> Result<NodeSessionEnd, NodeLoopError> {
    let cx = NodeTurnCtx {
        ctx,
        node,
        setup,
        policy,
        run_tools,
        staged,
        cancel,
    };
    let mut turn_prompt = live.initial_prompt.clone();
    loop {
        let control = match Box::pin(step_node_turn(&cx, state, &mut live, turn_prompt)).await {
            Ok(control) => control,
            Err(err) => {
                close_node_on_error(live, false).await;
                return Err(err);
            }
        };
        match control {
            NodeTurnControl::NextTurn(next) => turn_prompt = next,
            NodeTurnControl::Stop(stop) => return finish_node_loop(live, stop).await,
        }
    }
}

async fn finish_node_loop(
    live: LiveSession<'_>,
    stop: NodeTurnStop,
) -> Result<NodeSessionEnd, NodeLoopError> {
    match stop {
        NodeTurnStop::DispatchError(err) => {
            if !matches!(err, DispatchError::NotStopped { .. }) {
                close_node_on_error(live, false).await;
            }
            Err(NodeLoopError::Dispatch(err))
        }
        NodeTurnStop::Finish {
            outcome,
            stopped_already,
            exhausted,
        } => {
            let dispatched = live.close(outcome, stopped_already).await?;
            Ok(if exhausted {
                NodeSessionEnd::ContextExhausted(dispatched)
            } else {
                NodeSessionEnd::Done(dispatched)
            })
        }
        NodeTurnStop::PolicyError(source, stopped_already) => {
            close_node_on_error(live, stopped_already).await;
            Err(NodeLoopError::Run(RunError::Storage(source)))
        }
    }
}

async fn close_node_on_error(live: LiveSession<'_>, stopped_already: bool) {
    if let Err(err) = live
        .close(DispatchOutcome::Cancelled, stopped_already)
        .await
    {
        tracing::warn!(error = %err, "failed to close prompt session after error");
    }
}

enum NodeTurnControl {
    NextTurn(String),
    Stop(NodeTurnStop),
}

enum NodeTurnStop {
    DispatchError(DispatchError),
    Finish {
        outcome: DispatchOutcome,
        stopped_already: bool,
        exhausted: bool,
    },
    PolicyError(yunta_storage::StorageError, bool),
}

async fn step_node_turn(
    cx: &NodeTurnCtx<'_>,
    state: &mut NodeLoopState,
    live: &mut LiveSession<'_>,
    turn_prompt: String,
) -> Result<NodeTurnControl, NodeLoopError> {
    let turn_start_tree = capture_node_turn_start(cx.ctx, cx.setup).await;
    let turn_run = match live.run_turn(turn_prompt).await {
        Ok(turn_run) => turn_run,
        Err(err) => return Ok(NodeTurnControl::Stop(NodeTurnStop::DispatchError(err))),
    };
    if let Some(source) = unrecorded_storage_cause(Some(cx.policy), cx.run_tools) {
        return Ok(NodeTurnControl::Stop(NodeTurnStop::PolicyError(
            source,
            turn_run.stopped_already,
        )));
    }
    if let Some(early) =
        non_completed_control(&turn_run.outcome, turn_run.stopped_already, cx.cancel)
    {
        return Ok(early);
    }
    let DispatchOutcome::Completed { summary } = turn_run.outcome else {
        return Ok(NodeTurnControl::Stop(NodeTurnStop::Finish {
            outcome: turn_run.outcome,
            stopped_already: turn_run.stopped_already,
            exhausted: false,
        }));
    };
    finish_completed_node_turn(cx, state, live, turn_start_tree.as_ref(), summary).await
}

async fn finish_completed_node_turn(
    cx: &NodeTurnCtx<'_>,
    state: &mut NodeLoopState,
    live: &mut LiveSession<'_>,
    turn_start_tree: Option<&yunta_core::TreeId>,
    summary: String,
) -> Result<NodeTurnControl, NodeLoopError> {
    let format_notes = run_node_between_turns_format(
        cx.ctx,
        cx.setup,
        cx.policy,
        live,
        state,
        turn_start_tree,
        cx.cancel,
    )
    .await;
    let judgement =
        judge_node_in_loop(cx.ctx, cx.node, cx.setup, state, cx.staged, cx.cancel).await?;
    Ok(
        match next_node_turn_prompt(
            cx.node,
            cx.setup,
            cx.policy,
            cx.run_tools,
            live,
            state,
            &judgement,
            &format_notes,
        ) {
            Some(next_prompt) => NodeTurnControl::NextTurn(next_prompt),
            None => NodeTurnControl::Stop(NodeTurnStop::Finish {
                outcome: DispatchOutcome::Completed { summary },
                stopped_already: false,
                exhausted: false,
            }),
        },
    )
}

fn non_completed_control(
    outcome: &DispatchOutcome,
    stopped_already: bool,
    cancel: &CancellationToken,
) -> Option<NodeTurnControl> {
    if matches!(outcome, DispatchOutcome::Cancelled) || cancel.is_cancelled() {
        return Some(NodeTurnControl::Stop(NodeTurnStop::Finish {
            outcome: DispatchOutcome::Cancelled,
            stopped_already,
            exhausted: false,
        }));
    }
    if matches!(
        outcome,
        DispatchOutcome::Failed {
            cause: FailureCause::Refused(RefusalCause::ContextExhausted),
            ..
        }
    ) {
        return Some(NodeTurnControl::Stop(NodeTurnStop::Finish {
            outcome: outcome.clone(),
            stopped_already,
            exhausted: true,
        }));
    }
    None
}

async fn capture_node_turn_start(
    ctx: &RunCtx<'_>,
    setup: &SessionSetup,
) -> Option<yunta_core::TreeId> {
    if ctx.run_tools_host.formatters().is_empty() {
        return None;
    }
    crate::task_cycle::content_of(
        ctx.worktree,
        &setup.protected.pathspecs(),
        ctx.root_supervision(),
    )
    .await
    .ok()
}

async fn run_node_between_turns_format(
    ctx: &RunCtx<'_>,
    setup: &SessionSetup,
    policy: &EnginePolicyBroker,
    live: &LiveSession<'_>,
    state: &NodeLoopState,
    turn_start_tree: Option<&yunta_core::TreeId>,
    cancel: &CancellationToken,
) -> Vec<FormatNote> {
    let mut written_targets = live.totals.written_targets.clone();
    for path in policy.take_written_paths() {
        if !written_targets.contains(&path) {
            written_targets.push(path);
        }
    }
    crate::run_tools::format_between_turns(BetweenTurnsFormat {
        formatters: ctx.run_tools_host.formatters(),
        cwd: ctx.worktree,
        fence: &state.fence,
        confinement: &state.confinement,
        written_targets: &written_targets,
        turn_start_tree,
        pathspecs: &setup.protected.pathspecs(),
        redactor: &live.terms.redactor,
        supervision: ctx.supervision(cancel),
    })
    .await
}

async fn judge_node_in_loop(
    ctx: &RunCtx<'_>,
    node: &Node,
    setup: &SessionSetup,
    state: &NodeLoopState,
    staged: &[PathBuf],
    cancel: &CancellationToken,
) -> Result<crate::task_cycle::Judgement, NodeLoopError> {
    let events = if setup.node_scope.is_some() || Documents::any_handed(&state.declared, &node.kind)
    {
        ctx.load_events().await?
    } else {
        Vec::new()
    };
    let input = NodeJudgeInput {
        node: &node.id,
        node_kind: &node.kind,
        declared: &state.declared,
        cwd: ctx.worktree,
        run_dir: ctx.run_dir,
        max_artifact_bytes: state.max_artifact_bytes,
        memo: &ctx.memo,
        events: &events,
        node_scope: setup.node_scope.as_deref(),
        staged,
        supervision: ctx.supervision(cancel),
    };
    judge_node_work(&input).await.map_err(|err| {
        NodeLoopError::Run(match err {
            NodeJudgeError::NoStartingTree => RunError::Broken {
                diagnostic: format!(
                    "node `{}` started without a starting tree on the log",
                    node.id
                ),
            },
            NodeJudgeError::Check(source) => RunError::from(source),
            NodeJudgeError::ScopeRequest(source) => RunError::Broken {
                diagnostic: source.to_string(),
            },
        })
    })
}

#[allow(clippy::too_many_arguments)]
fn next_node_turn_prompt(
    node: &Node,
    setup: &SessionSetup,
    policy: &EnginePolicyBroker,
    run_tools: Option<&RunToolsSession>,
    live: &LiveSession<'_>,
    state: &mut NodeLoopState,
    judgement: &crate::task_cycle::Judgement,
    format_notes: &[FormatNote],
) -> Option<String> {
    let needs_fmt_turn = format_notes_require_turn(format_notes);
    if judgement.closes() && !needs_fmt_turn {
        return None;
    }
    if let Some(Decision::Grant { paths, .. }) = judgement.request.as_ref().map(|o| &o.decision) {
        let notice =
            widen_node_scope_in_place(node, setup, policy, run_tools, state, paths, format_notes);
        return Some(live.redact(&notice));
    }
    if judgement.holds_a_stop() || needs_fmt_turn {
        let hash = state_with_format_notes(judgement, format_notes);
        if state.last_refused_state.as_ref() != Some(&hash) {
            state.last_refused_state = Some(hash);
            let request_tool = run_tools
                .map(|rt| rt.called(RunTool::RequestScopeExpansion))
                .unwrap_or_default();
            let text =
                crate::run_tools::words::stop_unfinished(judgement, &request_tool, format_notes);
            return Some(live.redact(&text));
        }
    }
    None
}

fn widen_node_scope_in_place(
    node: &Node,
    setup: &SessionSetup,
    policy: &EnginePolicyBroker,
    run_tools: Option<&RunToolsSession>,
    state: &mut NodeLoopState,
    paths: &[yunta_core::ScopeGlob],
    format_notes: &[FormatNote],
) -> String {
    if let Some(access) = &setup.node_scope {
        access.widen_scope(paths);
        let advice = if run_tools.is_some() && access.may_ask {
            Advice::RequestExpansion
        } else {
            Advice::ReportFinding
        };
        let new_fence =
            Fence::for_session(session_profile(node), Some(&access.scope()), &[], advice);
        policy.set_fence(new_fence.clone());
        state.fence = new_fence;
    }
    state.last_refused_state = None;
    let mut notice = crate::run_tools::continuation_notice(
        run_tools,
        &crate::task_cycle::Answer::Scope(ScopeAnswer::Granted(paths.to_vec())),
        crate::run_tools::Asker::Node,
    );
    if format_notes_require_turn(format_notes) {
        for note in format_notes {
            notice.push_str(&format!("\n{note}"));
        }
    }
    notice
}
