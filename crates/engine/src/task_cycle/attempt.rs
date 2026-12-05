//! One attempt of a task: opening a live `AgentSession`, driving its
//! between-turn formatter and criterion/scope loop in place, and reporting
//! what `run_task` does next.

use std::path::PathBuf;
use std::sync::Arc;
use yunta_core::{ContentHash, ScopeGlob};

use tokio_util::sync::CancellationToken;
use yunta_core::events::TokenUsage;
use yunta_core::expansion::Decision;
use yunta_core::fence::Fence;
use yunta_core::port::{Budget, PermissionProfile, PolicyBroker, ProviderRuntime};
use yunta_core::protected::Protected;
use yunta_core::{FormatNote, RunTool, Task};

use super::attempt_turns::{
    apply_in_place_grant, capture_turn_start, close_interrupted, close_non_completed,
    record_grant_turn, run_between_turns_format, settle_if_requested,
};
pub(super) use super::attempt_verdict::failure_stop;
use super::attempt_verdict::{delta_tokens, interrupted, judge_attempt, verdict};
use super::dispatch::{DispatchError, Opening, Resume};
use super::judge::{format_notes_require_turn, state_with_format_notes, Judgement, Settle};
use super::live::LiveSession;
use super::memo::Memo;
use super::open::{
    budget_carry, check_run_tools, check_unrecorded_policy, map_dispatch_error, prepare_attempt,
};
use super::record::Recorder;
use super::session::{SessionObserver, SessionSetup};
use super::{AttemptRecord, DispatchOutcome, TaskCycleError, TaskOutcome};
use crate::process::Supervision;
use crate::run_tools::{EnginePolicyBroker, RunToolsSession, TaskAccess};

/// Everything one attempt of [`run_task`](super::run_task) reads.
pub(super) struct AttemptParams<'a> {
    pub(super) task: &'a Task,
    pub(super) instruction: &'a str,
    pub(super) adapter: &'a dyn ProviderRuntime,
    pub(super) node: &'a yunta_core::Node,
    pub(super) unit: &'a crate::worktree::Unit,
    pub(super) budget: Budget,
    pub(super) initial_budget: Budget,
    pub(super) prior_tokens: TokenUsage,
    pub(super) earlier_tokens: TokenUsage,
    pub(super) elapsed_before: std::time::Duration,
    pub(super) memo: &'a Memo,
    pub(super) profile: PermissionProfile,
    pub(super) scope_expansion: Option<&'a yunta_core::ScopeExpansion>,
    pub(super) max_expansion_files: usize,
    pub(super) grants: &'a crate::scope_expansion::GrantWindow,
    pub(super) already_granted_paths: &'a [ScopeGlob],
    pub(super) beside: &'a [ScopeGlob],
    pub(super) protected: &'a Protected,
    pub(super) resume: Option<&'a super::Continuing>,
    pub(super) audit: Option<(&'a dyn SessionObserver, &'a yunta_core::NodeId)>,
    pub(super) cancel: &'a CancellationToken,
    pub(super) setup: &'a SessionSetup,
    pub(super) supervision: Supervision<'a>,
}

/// What one attempt tells [`run_task`](super::run_task) to do next.
pub(super) enum AttemptStep {
    /// The cycle is over — record this attempt and report this outcome.
    Stop {
        record: AttemptRecord,
        outcome: TaskOutcome,
        needs_human_decision: bool,
    },
    /// Not settled: record it. `run_task` decides between another attempt
    /// (when a fresh session is owed) and the end of the cycle.
    Unmet(AttemptRecord),
}

/// Mutable state maintained across turns of one live `AgentSession`.
pub(super) struct TurnLoopState {
    pub(super) turn_prompt: String,
    pub(super) last_refused_state: Option<ContentHash>,
    pub(super) granted: Vec<ScopeGlob>,
    pub(super) fence: Fence,
    pub(super) confinement: yunta_core::Confinement,
    pub(super) extra_records: Vec<AttemptRecord>,
    pub(super) prev_tokens: TokenUsage,
    pub(super) next_attempt_no: u32,
}

impl TurnLoopState {
    fn new(
        params: &AttemptParams<'_>,
        attempt: u32,
        turn_prompt: String,
        fence: Fence,
        confinement: yunta_core::Confinement,
    ) -> Self {
        Self {
            turn_prompt,
            last_refused_state: None,
            granted: params.already_granted_paths.to_vec(),
            fence,
            confinement,
            extra_records: Vec::new(),
            prev_tokens: TokenUsage::default(),
            next_attempt_no: attempt,
        }
    }
}

struct TurnCtx<'a> {
    params: &'a AttemptParams<'a>,
    recorder: &'a Recorder<'a>,
    access: &'a TaskAccess,
    policy: &'a EnginePolicyBroker,
    run_tools: Option<&'a RunToolsSession>,
    last_staged: &'a [PathBuf],
}

/// Runs one attempt of the task cycle on a live `AgentSession`, driving the
/// in-engine between-turn formatter, criterion/scope judgement, and in-place
/// `Decision::Grant` loop until the task passes, stops without progress, or
/// ends on an unrecoverable failure.
pub(super) async fn run_one_attempt(
    params: &AttemptParams<'_>,
    recorder: Recorder<'_>,
    attempt: u32,
) -> Result<(Vec<PathBuf>, Vec<AttemptRecord>, AttemptStep), TaskCycleError> {
    let prepared = prepare_attempt(params, attempt).await?;
    let policy = prepared.opened.policy;
    let run_tools = prepared.opened.run_tools;
    let broker: Arc<dyn PolicyBroker> = policy.clone();
    let Some(live) = open_attempt_session(
        params,
        prepared.opened.request,
        prepared.initial_prompt,
        &prepared.brief,
        &broker,
        run_tools.as_ref(),
    )
    .await?
    else {
        let step = interrupted(
            &recorder,
            attempt,
            None,
            TokenUsage::default(),
            prepared.last_staged.clone(),
        )
        .await?;
        return Ok((prepared.last_staged, Vec::new(), step));
    };
    let state = TurnLoopState::new(
        params,
        attempt,
        live.initial_prompt.clone(),
        prepared.opened.fence,
        prepared.opened.confinement,
    );
    let cx = TurnCtx {
        params,
        recorder: &recorder,
        access: &prepared.access,
        policy: &policy,
        run_tools: run_tools.as_ref(),
        last_staged: &prepared.last_staged,
    };
    Box::pin(drive_live_turns(&cx, live, state)).await
}

async fn open_attempt_session<'a>(
    params: &'a AttemptParams<'a>,
    request: yunta_core::port::SessionOpenRequest,
    initial_prompt: String,
    brief: &'a str,
    broker: &'a Arc<dyn PolicyBroker>,
    run_tools: Option<&'a RunToolsSession>,
) -> Result<Option<LiveSession<'a>>, TaskCycleError> {
    let opening = Opening {
        task: Some(&params.task.id),
        arrivals: run_tools.map(RunToolsSession::arrivals),
        broker: Some(broker),
        run_tools_required: params.setup.run_tools_required.is_some(),
        resume: params.resume.map(|c| Resume {
            session: &c.session,
            fresh_prompt: Some(brief),
        }),
        budget_carry: Some(budget_carry(params)),
    };
    LiveSession::open(
        params.adapter,
        request,
        initial_prompt,
        params.cancel,
        params.audit,
        opening,
    )
    .await
    .map_err(|e| map_dispatch_error(&params.task.id, e))
}

async fn drive_live_turns(
    cx: &TurnCtx<'_>,
    mut live: LiveSession<'_>,
    mut state: TurnLoopState,
) -> Result<(Vec<PathBuf>, Vec<AttemptRecord>, AttemptStep), TaskCycleError> {
    loop {
        let control = match Box::pin(step_live_turn(cx, &mut live, &mut state)).await {
            Ok(control) => control,
            Err(err) => {
                close_on_loop_error(live, false).await;
                return Err(err);
            }
        };
        match control {
            TurnLoopControl::Continue => continue,
            TurnLoopControl::Stop(stop) => {
                let step = finish_turn_loop(cx, live, &state, stop).await?;
                return Ok((cx.last_staged.to_vec(), state.extra_records, step));
            }
        }
    }
}

async fn finish_turn_loop(
    cx: &TurnCtx<'_>,
    live: LiveSession<'_>,
    state: &TurnLoopState,
    stop: TurnLoopStop,
) -> Result<AttemptStep, TaskCycleError> {
    match stop {
        TurnLoopStop::DispatchError(err) => {
            if !matches!(err, DispatchError::NotStopped { .. }) {
                close_on_loop_error(live, false).await;
            }
            Err(map_dispatch_error(&cx.params.task.id, err))
        }
        TurnLoopStop::PolicyError(err, stopped) => {
            close_on_loop_error(live, stopped).await;
            Err(err)
        }
        TurnLoopStop::Interrupted(stopped) => {
            Box::pin(close_interrupted(
                cx.params,
                cx.recorder,
                cx.policy,
                cx.run_tools,
                cx.last_staged,
                live,
                stopped,
                state,
            ))
            .await
        }
        TurnLoopStop::NonCompleted(outcome, stopped) => {
            Box::pin(close_non_completed(
                cx.params,
                cx.recorder,
                cx.access,
                cx.policy,
                cx.run_tools,
                cx.last_staged,
                live,
                outcome,
                stopped,
                state,
            ))
            .await
        }
        TurnLoopStop::Verdict(summary, judgement) => {
            Box::pin(close_with_verdict(cx, live, state, summary, *judgement)).await
        }
    }
}

async fn close_on_loop_error(live: LiveSession<'_>, stopped: bool) {
    if let Err(close_err) = live.close(DispatchOutcome::Cancelled, stopped).await {
        tracing::warn!(error = %close_err, "failed to close live session after error");
    }
}

enum TurnLoopControl {
    Continue,
    Stop(TurnLoopStop),
}

enum TurnLoopStop {
    DispatchError(DispatchError),
    PolicyError(TaskCycleError, bool),
    Interrupted(bool),
    NonCompleted(DispatchOutcome, bool),
    Verdict(String, Box<Judgement>),
}

async fn step_live_turn(
    cx: &TurnCtx<'_>,
    live: &mut LiveSession<'_>,
    state: &mut TurnLoopState,
) -> Result<TurnLoopControl, TaskCycleError> {
    let turn_start_tree = capture_turn_start(cx.params).await;
    let turn_run = match live.run_turn(state.turn_prompt.clone()).await {
        Ok(turn_run) => turn_run,
        Err(err) => return Ok(TurnLoopControl::Stop(TurnLoopStop::DispatchError(err))),
    };
    if let Err(err) = check_unrecorded_policy(cx.params, cx.policy, cx.run_tools) {
        return Ok(TurnLoopControl::Stop(TurnLoopStop::PolicyError(
            err,
            turn_run.stopped_already,
        )));
    }
    if matches!(turn_run.outcome, DispatchOutcome::Cancelled)
        || cx.params.supervision.cancel.is_cancelled()
    {
        return Ok(TurnLoopControl::Stop(TurnLoopStop::Interrupted(
            turn_run.stopped_already,
        )));
    }
    let DispatchOutcome::Completed { summary } = turn_run.outcome else {
        return Ok(TurnLoopControl::Stop(TurnLoopStop::NonCompleted(
            turn_run.outcome,
            turn_run.stopped_already,
        )));
    };
    finish_completed_live_turn(cx, live, state, turn_start_tree.as_ref(), summary).await
}

async fn finish_completed_live_turn(
    cx: &TurnCtx<'_>,
    live: &mut LiveSession<'_>,
    state: &mut TurnLoopState,
    turn_start_tree: Option<&yunta_core::TreeId>,
    summary: String,
) -> Result<TurnLoopControl, TaskCycleError> {
    let format_notes = Box::pin(run_between_turns_format(
        cx.params,
        cx.policy,
        live,
        state,
        turn_start_tree,
    ))
    .await;
    let Some(judgement) = Box::pin(judge_attempt(
        cx.params,
        cx.access,
        &state.granted,
        &live.totals.sessions,
        cx.last_staged,
        Settle::Dry,
    ))
    .await?
    else {
        return Ok(TurnLoopControl::Stop(TurnLoopStop::Interrupted(false)));
    };
    Ok(
        match Box::pin(decide_turn_next(cx, live, state, judgement, &format_notes)).await? {
            TurnNext::Continue => TurnLoopControl::Continue,
            TurnNext::Finish(judgement) => {
                TurnLoopControl::Stop(TurnLoopStop::Verdict(summary, judgement))
            }
        },
    )
}

async fn close_with_verdict(
    cx: &TurnCtx<'_>,
    live: LiveSession<'_>,
    state: &TurnLoopState,
    summary: String,
    judgement: Judgement,
) -> Result<AttemptStep, TaskCycleError> {
    let dispatched = live
        .close(DispatchOutcome::Completed { summary }, false)
        .await
        .map_err(|e| map_dispatch_error(&cx.params.task.id, e))?;
    check_run_tools(cx.params, cx.policy, cx.run_tools, &dispatched).await?;
    let tokens = delta_tokens(dispatched.tokens, state.prev_tokens);
    verdict(
        cx.params,
        cx.recorder,
        state.next_attempt_no,
        dispatched,
        tokens,
        cx.last_staged,
        judgement,
    )
    .await
}

enum TurnNext {
    Continue,
    Finish(Box<Judgement>),
}

async fn decide_turn_next(
    cx: &TurnCtx<'_>,
    live: &mut LiveSession<'_>,
    state: &mut TurnLoopState,
    judgement: Judgement,
    format_notes: &[FormatNote],
) -> Result<TurnNext, TaskCycleError> {
    let needs_fmt_turn = format_notes_require_turn(format_notes);
    if judgement.closes() && !needs_fmt_turn {
        return finish_settled(cx, live, state, judgement).await;
    }
    if matches!(
        judgement.request.as_ref().map(|o| &o.decision),
        Some(Decision::Grant { .. })
    ) {
        if let Some(next) = try_in_place_grant(cx, live, state, format_notes).await? {
            return Ok(next);
        }
    }
    if let Some(prompt) = feedback_turn_prompt(
        &judgement,
        cx.run_tools,
        live,
        state,
        format_notes,
        needs_fmt_turn,
    ) {
        state.turn_prompt = prompt;
        return Ok(TurnNext::Continue);
    }
    finish_settled(cx, live, state, judgement).await
}

async fn finish_settled(
    cx: &TurnCtx<'_>,
    live: &LiveSession<'_>,
    state: &TurnLoopState,
    judgement: Judgement,
) -> Result<TurnNext, TaskCycleError> {
    let final_judgement = settle_if_requested(
        cx.params,
        cx.access,
        &state.granted,
        &live.totals.sessions,
        cx.last_staged,
        judgement,
    )
    .await?;
    Ok(TurnNext::Finish(Box::new(final_judgement)))
}

fn feedback_turn_prompt(
    judgement: &Judgement,
    run_tools: Option<&RunToolsSession>,
    live: &LiveSession<'_>,
    state: &mut TurnLoopState,
    format_notes: &[FormatNote],
    needs_fmt_turn: bool,
) -> Option<String> {
    if !judgement.holds_a_stop() && !needs_fmt_turn {
        return None;
    }
    let hash = state_with_format_notes(judgement, format_notes);
    if state.last_refused_state.as_ref() == Some(&hash) {
        return None;
    }
    state.last_refused_state = Some(hash);
    let request_tool = run_tools
        .map(|rt| rt.called(RunTool::RequestScopeExpansion))
        .unwrap_or_default();
    let text = crate::run_tools::words::stop_unfinished(judgement, &request_tool, format_notes);
    Some(live.redact(&text))
}

async fn try_in_place_grant(
    cx: &TurnCtx<'_>,
    live: &mut LiveSession<'_>,
    state: &mut TurnLoopState,
    format_notes: &[FormatNote],
) -> Result<Option<TurnNext>, TaskCycleError> {
    let Some(committed) = judge_attempt(
        cx.params,
        cx.access,
        &state.granted,
        &live.totals.sessions,
        cx.last_staged,
        Settle::Commit,
    )
    .await?
    else {
        return Ok(None);
    };
    if let Some(Decision::Grant { paths, .. }) = committed.request.as_ref().map(|o| &o.decision) {
        let granted_paths = paths.clone();
        record_grant_turn(cx.params, cx.recorder, live, state, committed).await?;
        apply_in_place_grant(
            cx.params,
            cx.access,
            cx.policy,
            cx.run_tools,
            live,
            state,
            granted_paths,
            format_notes,
        );
        return Ok(Some(TurnNext::Continue));
    }
    Ok(Some(TurnNext::Finish(Box::new(committed))))
}
