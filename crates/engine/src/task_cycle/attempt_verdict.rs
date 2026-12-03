//! Judging and recording a task attempt's verdict: building [`AttemptRecord`],
//! settling scope expansion requests, mapping unclosed failures, and handling
//! interrupted attempts.

use std::path::PathBuf;

use yunta_core::events::{
    AccountLimit, CriterionResult, CriterionUnpassablePayload, FailureCause, LimitSource, Phase,
    RefusalCause, SessionDeath, SessionRefusal, TaskCause, TokenUsage,
};
use yunta_core::expansion::Decision;
use yunta_core::protected::Closing;
use yunta_core::{ProviderId, ScopeGlob, SessionId, Task};

use super::attempt::{AttemptParams, AttemptStep};
use super::criteria::could_not_run;
use super::judge::{judge, scope_in_force, JudgeEnv, Judgement, Refusals, Settle, Sitting, Work};
use super::record::{Checked, Recorder};
use super::session::SessionObserver;
use super::{AttemptRecord, DispatchOutcome, TaskCycleError, TaskOutcome};
use crate::run_tools::TaskAccess;
use crate::scope_expansion::{consume_request, read_request, ScopeExpansionOutcome};

/// Builds and records an [`AttemptRecord`] from `judgement`, returning it
/// without mapping into [`AttemptStep`].
#[allow(clippy::too_many_arguments)]
pub(super) async fn build_attempt_record(
    params: &AttemptParams<'_>,
    recorder: &Recorder<'_>,
    attempt: u32,
    session: Option<SessionId>,
    dispatch: DispatchOutcome,
    tokens: TokenUsage,
    fence: Option<yunta_core::fence::Coverage>,
    confinement: Option<yunta_core::events::ConfinementRecord>,
    judgement: Judgement,
) -> Result<AttemptRecord, TaskCycleError> {
    let succeeded = judgement.closes();
    let withdrawn = withdrawn_of(succeeded, judgement.request.as_ref());
    let Judgement {
        criteria: post_runs,
        waiting,
        scope,
        request: expansion_outcome,
        ..
    } = judgement;
    let Checked {
        seq: recorded,
        results: post_results,
    } = recorder.post_check(&post_runs, &waiting).await?;
    recorder.scope(&scope).await?;
    let record = AttemptRecord {
        attempt,
        session,
        dispatch,
        tokens,
        fence_breach: crate::scope::fence_breach(fence.as_ref(), confinement.as_ref(), &scope),
        post_check: post_runs,
        post_results,
        scope,
        succeeded,
        scope_expansion: expansion_outcome,
        withdrawn,
        recorded,
    };
    if record.request_settled() {
        consume_request(params.unit.worktree.as_path())
            .await
            .map_err(|source| TaskCycleError::ScopeExpansion {
                task: params.task.id.clone(),
                source,
            })?;
    }
    Ok(record)
}

/// Records what the judgement found on the log, then the attempt as a record,
/// and returns the step the cycle takes next from it.
pub(super) async fn verdict(
    params: &AttemptParams<'_>,
    recorder: &Recorder<'_>,
    attempt: u32,
    dispatched: super::Dispatched,
    tokens: TokenUsage,
    _last_staged: &[PathBuf],
    judgement: Judgement,
) -> Result<AttemptStep, TaskCycleError> {
    let session_death = session_death_of(&dispatched.outcome, params.adapter.id());
    let unpassable = judgement.unpassable.clone();
    let record = build_attempt_record(
        params,
        recorder,
        attempt,
        dispatched.sessions.last().cloned(),
        dispatched.outcome,
        tokens,
        dispatched.fence,
        dispatched.confinement,
        judgement,
    )
    .await?;
    step_of(params, record, unpassable, session_death).await
}

/// Judges the work an attempt's session left against the scope in force and
/// the request the session made. `None` when a cancellation landed while the
/// work was judged.
pub(super) async fn judge_attempt(
    params: &AttemptParams<'_>,
    access: &TaskAccess,
    granted: &[ScopeGlob],
    sessions: &[SessionId],
    staged: &[PathBuf],
    settle: Settle,
) -> Result<Option<Judgement>, TaskCycleError> {
    let request = read_request(params.unit.worktree.as_path())
        .await
        .map_err(|source| TaskCycleError::ScopeExpansion {
            task: params.task.id.clone(),
            source,
        })?;
    let declared = access.declared.lock().await.clone();
    let in_force = scope_in_force(params.task, granted);
    let refused = refused_of(params.audit, sessions);
    let judged = judge(
        Sitting {
            work: Work {
                checkout: params.unit.worktree.as_path(),
                from: &params.unit.from,
                staged,
            },
            task: Some(params.task),
            scope: &in_force,
            request: request.as_ref(),
            refused,
            window: Some(params.grants),
            bounds: Some(access.scope_bounds()),
            declared: declared.as_ref(),
            documents: None,
            env: JudgeEnv {
                memo: params.memo,
                protected: params.protected,
                closing: Closing::Every,
                supervision: params.supervision,
            },
        },
        settle,
    )
    .await;
    if params.supervision.cancel.is_cancelled() {
        return Ok(None);
    }
    judged.map(Some)
}

fn refused_of<'a>(
    audit: Option<(&'a dyn SessionObserver, &'a yunta_core::NodeId)>,
    sessions: &'a [SessionId],
) -> Refusals<'a> {
    match audit {
        Some((observer, node)) => Refusals::Observer {
            observer,
            node,
            sessions,
        },
        None => Refusals::None,
    }
}

async fn step_of(
    params: &AttemptParams<'_>,
    record: AttemptRecord,
    unpassable: Option<CriterionUnpassablePayload>,
    session_death: Option<SessionDeath>,
) -> Result<AttemptStep, TaskCycleError> {
    if let Some(cause) = budget_stop_cause(params, &record).await? {
        return Ok(stop(record, TaskOutcome::Blocked { cause }));
    }
    if record.succeeded {
        return Ok(stop(record, TaskOutcome::Done));
    }
    if let Some(declared) = unpassable {
        let cause = TaskCause::CriterionUnpassable { declared };
        return Ok(stop(record, TaskOutcome::Blocked { cause }));
    }
    match unclosed_cause(params.adapter.id(), &record, session_death) {
        Some(TaskCause::SessionRefused(SessionRefusal {
            cause: RefusalCause::ContextExhausted,
            ..
        })) => return Ok(AttemptStep::Unmet(record)),
        Some(cause) => return stop_unclosed(params.unit, params.task, record, cause).await,
        None => {}
    }
    Ok(AttemptStep::Unmet(record))
}

async fn budget_stop_cause(
    params: &AttemptParams<'_>,
    record: &AttemptRecord,
) -> Result<Option<TaskCause>, TaskCycleError> {
    let budget_failure = match &record.dispatch {
        DispatchOutcome::BudgetExceeded { cause } => Some(cause.clone()),
        _ => super::stream::over_cap(
            params.initial_budget.max_tokens,
            (params.earlier_tokens + record.tokens).total(),
        )
        .and_then(|outcome| match outcome {
            DispatchOutcome::BudgetExceeded { cause } => Some(cause),
            _ => None,
        }),
    };
    let Some(cause) = budget_failure else {
        return Ok(None);
    };
    if record.escalated() {
        consume_request(params.unit.worktree.as_path())
            .await
            .map_err(|source| TaskCycleError::ScopeExpansion {
                task: params.task.id.clone(),
                source,
            })?;
    }
    Ok(super::dispatch::budget_task_cause(&cause))
}

pub(super) fn next_attempt_params<'a>(
    params: &AttemptParams<'a>,
    granted: &'a [ScopeGlob],
    continuing: Option<&'a super::Continuing>,
    attempts: &[AttemptRecord],
    first_session_at: &mut Option<std::time::Instant>,
) -> Result<AttemptParams<'a>, TaskCause> {
    let elapsed = if attempts.is_empty() {
        *first_session_at = Some(std::time::Instant::now());
        std::time::Duration::ZERO
    } else {
        first_session_at.map_or(std::time::Duration::ZERO, |t| t.elapsed())
    };
    let attempt_tokens: TokenUsage = attempts.iter().map(|record| record.tokens).sum();
    let earlier = params.prior_tokens + attempt_tokens;
    match super::dispatch::remaining_budget(&params.initial_budget, &earlier, elapsed) {
        Ok(remaining) => Ok(AttemptParams {
            already_granted_paths: granted,
            resume: continuing,
            budget: remaining,
            earlier_tokens: earlier,
            elapsed_before: elapsed,
            ..*params
        }),
        Err(exhausted) => Err(exhausted.into_task_cause()),
    }
}

pub(super) fn stop_report(
    params: &AttemptParams<'_>,
    staged: Vec<PathBuf>,
    pre_check: Vec<super::CriterionRun>,
    attempts: Vec<AttemptRecord>,
    outcome: TaskOutcome,
    needs_human_decision: bool,
    last_check: Option<yunta_core::Seq>,
) -> super::TaskCycleReport {
    super::TaskCycleReport {
        task_id: params.task.id.clone(),
        staged,
        pre_check,
        attempts,
        outcome,
        needs_human_decision,
        last_check,
    }
}

pub(super) async fn budget_blocked_report(
    params: &AttemptParams<'_>,
    recorder: &Recorder<'_>,
    staged: Vec<PathBuf>,
    pre_check: Vec<super::CriterionRun>,
    attempts: Vec<AttemptRecord>,
    last_check: Option<yunta_core::Seq>,
    cause: TaskCause,
) -> Result<super::TaskCycleReport, TaskCycleError> {
    if attempts.last().is_some_and(AttemptRecord::escalated) {
        consume_request(params.unit.worktree.as_path())
            .await
            .map_err(|source| TaskCycleError::ScopeExpansion {
                task: params.task.id.clone(),
                source,
            })?;
    }
    let last_check = match last_check {
        Some(seq) => Some(seq),
        None => recorder.criteria(Phase::Post, &[]).await?.seq,
    };
    Ok(super::TaskCycleReport {
        task_id: params.task.id.clone(),
        staged,
        pre_check,
        attempts,
        outcome: TaskOutcome::Blocked { cause },
        needs_human_decision: false,
        last_check,
    })
}

fn unclosed_cause(
    adapter: &ProviderId,
    record: &AttemptRecord,
    session_death: Option<SessionDeath>,
) -> Option<TaskCause> {
    let unrunnable: Vec<CriterionResult> = record
        .post_results
        .iter()
        .filter(|result| could_not_run(result.exit_code).is_some())
        .cloned()
        .collect();
    if !unrunnable.is_empty() {
        return Some(TaskCause::Unrunnable { runs: unrunnable });
    }
    if let Some(died) = session_death {
        return Some(TaskCause::SessionDied(died));
    }
    failure_stop(adapter, &record.dispatch)
}

fn session_death_of(dispatch: &DispatchOutcome, adapter: &ProviderId) -> Option<SessionDeath> {
    match dispatch {
        DispatchOutcome::Crashed { exit } => Some(SessionDeath {
            adapter: adapter.clone(),
            exit: exit.clone(),
        }),
        _ => None,
    }
}

pub(super) fn failure_stop(adapter: &ProviderId, dispatch: &DispatchOutcome) -> Option<TaskCause> {
    let DispatchOutcome::Failed { error, cause } = dispatch else {
        return None;
    };
    let message = yunta_core::describe(error);
    Some(match cause {
        FailureCause::Refused(cause) => TaskCause::SessionRefused(SessionRefusal {
            adapter: adapter.clone(),
            cause: cause.clone(),
            message,
        }),
        FailureCause::Limit { resets_at } => TaskCause::SessionLimited(AccountLimit {
            source: LimitSource::Session {
                adapter: adapter.clone(),
            },
            resets_at: *resets_at,
            message,
        }),
    })
}

fn withdrawn_of(
    succeeded: bool,
    outcome: Option<&ScopeExpansionOutcome>,
) -> Option<Vec<ScopeGlob>> {
    match outcome.map(|outcome| &outcome.decision) {
        Some(Decision::Escalate { paths, .. }) if succeeded => Some(paths.clone()),
        _ => None,
    }
}

fn stop(record: AttemptRecord, outcome: TaskOutcome) -> AttemptStep {
    AttemptStep::Stop {
        record,
        outcome,
        needs_human_decision: false,
    }
}

async fn stop_unclosed(
    unit: &crate::worktree::Unit,
    task: &Task,
    record: AttemptRecord,
    cause: TaskCause,
) -> Result<AttemptStep, TaskCycleError> {
    if !record.escalated() {
        return Ok(stop(record, TaskOutcome::Blocked { cause }));
    }
    consume_request(unit.worktree.as_path())
        .await
        .map_err(|source| TaskCycleError::ScopeExpansion {
            task: task.id.clone(),
            source,
        })?;
    Ok(AttemptStep::Stop {
        record,
        outcome: TaskOutcome::Blocked {
            cause: TaskCause::ScopeDecisionOwed,
        },
        needs_human_decision: true,
    })
}

pub(super) async fn interrupted(
    recorder: &Recorder<'_>,
    attempt: u32,
    session: Option<yunta_core::SessionId>,
    tokens: yunta_core::events::TokenUsage,
    _last_staged: Vec<PathBuf>,
) -> Result<AttemptStep, TaskCycleError> {
    let scope = crate::scope::ScopeCheckResult::default();
    let Checked {
        seq: recorded,
        results: post_results,
    } = recorder.criteria(Phase::Post, &[]).await?;
    recorder.scope(&scope).await?;
    let record = AttemptRecord {
        attempt,
        session,
        dispatch: DispatchOutcome::Cancelled,
        tokens,
        fence_breach: None,
        post_check: Vec::new(),
        post_results,
        scope,
        succeeded: false,
        scope_expansion: None,
        withdrawn: None,
        recorded,
    };
    Ok(stop(record, TaskOutcome::Interrupted))
}

pub(super) fn delta_tokens(total: TokenUsage, prev: TokenUsage) -> TokenUsage {
    TokenUsage {
        input: total.input.saturating_sub(prev.input),
        output: total.output.saturating_sub(prev.output),
        cached: match (total.cached, prev.cached) {
            (Some(t), Some(p)) => Some(t.saturating_sub(p)),
            (Some(t), None) => Some(t),
            (None, _) => None,
        },
    }
}
