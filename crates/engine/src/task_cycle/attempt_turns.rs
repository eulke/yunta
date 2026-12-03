//! Per-turn transition helpers for [`super::attempt`]: applying in-place scope
//! grants, formatting between turns, and closing interrupted or non-completed
//! sessions.

use std::path::PathBuf;

use yunta_core::events::ScopeAnswer;
use yunta_core::fence::{Advice, Fence};
use yunta_core::{FormatNote, ScopeGlob, SessionId};

use super::attempt::{AttemptParams, AttemptStep, TurnLoopState};
use super::attempt_verdict::{
    build_attempt_record, delta_tokens, interrupted, judge_attempt, verdict,
};
use super::judge::{format_notes_require_turn, Judgement, Settle};
use super::live::LiveSession;
use super::open::{check_run_tools, map_dispatch_error};
use super::record::Recorder;
use super::{DispatchOutcome, TaskCycleError};
use crate::run_tools::{BetweenTurnsFormat, EnginePolicyBroker, RunToolsSession, TaskAccess};

pub(super) async fn settle_if_requested(
    params: &AttemptParams<'_>,
    access: &TaskAccess,
    granted: &[ScopeGlob],
    sessions: &[SessionId],
    last_staged: &[PathBuf],
    judgement: Judgement,
) -> Result<Judgement, TaskCycleError> {
    if judgement.request.is_none() {
        return Ok(judgement);
    }
    Ok(judge_attempt(
        params,
        access,
        granted,
        sessions,
        last_staged,
        Settle::Commit,
    )
    .await?
    .unwrap_or(judgement))
}

pub(super) async fn record_grant_turn(
    params: &AttemptParams<'_>,
    recorder: &Recorder<'_>,
    live: &LiveSession<'_>,
    state: &mut TurnLoopState,
    judgement: Judgement,
) -> Result<(), TaskCycleError> {
    let tokens = delta_tokens(live.totals.tokens, state.prev_tokens);
    state.prev_tokens = live.totals.tokens;
    let record = build_attempt_record(
        params,
        recorder,
        state.next_attempt_no,
        live.totals.sessions.last().cloned(),
        DispatchOutcome::Completed {
            summary: String::new(),
        },
        tokens,
        live.totals.fence.clone(),
        live.totals.confinement.clone(),
        judgement,
    )
    .await?;
    state.next_attempt_no += 1;
    state.extra_records.push(record);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_in_place_grant(
    params: &AttemptParams<'_>,
    access: &TaskAccess,
    policy: &EnginePolicyBroker,
    run_tools: Option<&RunToolsSession>,
    live: &LiveSession<'_>,
    state: &mut TurnLoopState,
    granted_paths: Vec<ScopeGlob>,
    format_notes: &[FormatNote],
) {
    state.granted.extend(granted_paths.iter().cloned());
    access.widen_scope(&granted_paths);
    let advice = if run_tools.is_some() {
        Advice::RequestExpansion
    } else {
        Advice::ReportFinding
    };
    let new_fence = Fence::for_session(params.profile, Some(&access.scope()), &[], advice);
    policy.set_fence(new_fence.clone());
    state.fence = new_fence;
    state.last_refused_state = None;
    let mut notice = crate::run_tools::continuation_notice(
        run_tools,
        &super::Answer::Scope(ScopeAnswer::Granted(granted_paths)),
        crate::run_tools::Asker::Task,
    );
    if format_notes_require_turn(format_notes) {
        for note in format_notes {
            notice.push_str(&format!("\n{note}"));
        }
    }
    state.turn_prompt = live.redact(&notice);
}

pub(super) async fn capture_turn_start(params: &AttemptParams<'_>) -> Option<yunta_core::TreeId> {
    if params.setup.formatters.is_empty() {
        return None;
    }
    super::tree::content_of(
        params.unit.worktree.as_path(),
        &params.protected.pathspecs(),
        params.supervision,
    )
    .await
    .ok()
}

pub(super) async fn run_between_turns_format(
    params: &AttemptParams<'_>,
    policy: &EnginePolicyBroker,
    live: &LiveSession<'_>,
    state: &TurnLoopState,
    turn_start_tree: Option<&yunta_core::TreeId>,
) -> Vec<FormatNote> {
    let mut written_targets = live.totals.written_targets.clone();
    for path in policy.take_written_paths() {
        if !written_targets.contains(&path) {
            written_targets.push(path);
        }
    }
    crate::run_tools::format_between_turns(BetweenTurnsFormat {
        formatters: &params.setup.formatters,
        cwd: params.unit.worktree.as_path(),
        fence: &state.fence,
        confinement: &state.confinement,
        written_targets: &written_targets,
        turn_start_tree,
        pathspecs: &params.protected.pathspecs(),
        redactor: &live.terms.redactor,
        supervision: params.supervision,
    })
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn close_interrupted(
    params: &AttemptParams<'_>,
    recorder: &Recorder<'_>,
    policy: &EnginePolicyBroker,
    run_tools: Option<&RunToolsSession>,
    last_staged: &[PathBuf],
    live: LiveSession<'_>,
    stopped_already: bool,
    state: &TurnLoopState,
) -> Result<AttemptStep, TaskCycleError> {
    let dispatched = live
        .close(DispatchOutcome::Cancelled, stopped_already)
        .await
        .map_err(|e| map_dispatch_error(&params.task.id, e))?;
    check_run_tools(params, policy, run_tools, &dispatched).await?;
    let tokens = delta_tokens(dispatched.tokens, state.prev_tokens);
    interrupted(
        recorder,
        state.next_attempt_no,
        dispatched.sessions.last().cloned(),
        tokens,
        last_staged.to_vec(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn close_non_completed(
    params: &AttemptParams<'_>,
    recorder: &Recorder<'_>,
    access: &TaskAccess,
    policy: &EnginePolicyBroker,
    run_tools: Option<&RunToolsSession>,
    last_staged: &[PathBuf],
    live: LiveSession<'_>,
    outcome: DispatchOutcome,
    stopped_already: bool,
    state: &TurnLoopState,
) -> Result<AttemptStep, TaskCycleError> {
    let dispatched = live
        .close(outcome, stopped_already)
        .await
        .map_err(|e| map_dispatch_error(&params.task.id, e))?;
    check_run_tools(params, policy, run_tools, &dispatched).await?;
    let Some(judgement) = judge_attempt(
        params,
        access,
        &state.granted,
        &dispatched.sessions,
        last_staged,
        Settle::Commit,
    )
    .await?
    else {
        let tokens = delta_tokens(dispatched.tokens, state.prev_tokens);
        return interrupted(
            recorder,
            state.next_attempt_no,
            dispatched.sessions.last().cloned(),
            tokens,
            last_staged.to_vec(),
        )
        .await;
    };
    let tokens = delta_tokens(dispatched.tokens, state.prev_tokens);
    verdict(
        params,
        recorder,
        state.next_attempt_no,
        dispatched,
        tokens,
        last_staged,
        judgement,
    )
    .await
}
