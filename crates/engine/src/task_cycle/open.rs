//! Opening one attempt's session: the run-tools listener it is given, the
//! brief it starts from, and post-dispatch run-tools checks.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use super::attempt::AttemptParams;
use super::dispatch::{DispatchError, Dispatched};
use super::judge::scope_in_force;
use super::TaskCycleError;
use crate::run::session_plan::OpenedSession;
use crate::run_tools::{unrecorded_storage_cause, EnginePolicyBroker, RunToolsSession, TaskAccess};

/// Everything prepared for an attempt before opening `LiveSession`.
pub(super) struct PreparedAttempt {
    pub(super) last_staged: Vec<PathBuf>,
    pub(super) access: Arc<TaskAccess>,
    pub(super) opened: OpenedSession,
    pub(super) brief: String,
    pub(super) initial_prompt: String,
}

/// Builds `TaskAccess`, opens the per-attempt run-tools listener, and computes
/// the opening request and turn-1 prompt.
pub(super) async fn prepare_attempt(
    params: &AttemptParams<'_>,
    attempt: u32,
) -> Result<PreparedAttempt, TaskCycleError> {
    let access = task_access(params, attempt);
    let opened = open_the_session(params, &access).await?;
    let last_staged = params.adapter.staged_paths(&opened.request);
    let brief = opened.prompt.clone();
    let initial_prompt = match params.resume {
        Some(continuing) => crate::run_tools::continuation_notice(
            opened.run_tools.as_ref(),
            &continuing.answer,
            crate::run_tools::Asker::Task,
        ),
        None => brief.clone(),
    };
    Ok(PreparedAttempt {
        last_staged,
        access,
        opened,
        brief,
        initial_prompt,
    })
}

/// Verifies no policy/tool refusal failed to append and records unlisted tools
/// if any session opened without listing its MCP tools.
pub(super) async fn check_run_tools(
    params: &AttemptParams<'_>,
    policy: &EnginePolicyBroker,
    run_tools: Option<&RunToolsSession>,
    dispatched: &Dispatched,
) -> Result<(), TaskCycleError> {
    check_unrecorded_policy(params, policy, run_tools)?;
    super::record_unlisted_tools(params.audit, params.adapter.id(), run_tools, dispatched)
        .await
        .map_err(|source| TaskCycleError::Audit {
            task: params.task.id.clone(),
            source,
        })
}

/// Verifies no policy/tool refusal failed to append to the run's log.
pub(super) fn check_unrecorded_policy(
    params: &AttemptParams<'_>,
    policy: &EnginePolicyBroker,
    run_tools: Option<&RunToolsSession>,
) -> Result<(), TaskCycleError> {
    let unrecorded = unrecorded_storage_cause(Some(policy), run_tools);
    if let Some(source) = unrecorded {
        return Err(TaskCycleError::Audit {
            task: params.task.id.clone(),
            source,
        });
    }
    Ok(())
}

/// Maps a [`DispatchError`] onto [`TaskCycleError`] for `task`.
pub(super) fn map_dispatch_error(
    task: &yunta_core::TaskId,
    error: DispatchError,
) -> TaskCycleError {
    match error {
        DispatchError::Adapter(source) | DispatchError::Release(source) => TaskCycleError::Spawn {
            task: task.clone(),
            source,
        },
        DispatchError::Audit(source) => TaskCycleError::Audit {
            task: task.clone(),
            source,
        },
        DispatchError::NotStopped {
            detail,
            release,
            tokens,
            ..
        } => TaskCycleError::NotStopped {
            task: task.clone(),
            detail,
            release,
            tokens,
        },
    }
}

/// The task access one attempt's session answers its tools from: the task the
/// cycle holds, the scope it is held to (declared plus everything granted
/// before this attempt), and the unit it works in.
fn task_access(params: &AttemptParams<'_>, attempt: u32) -> Arc<TaskAccess> {
    Arc::new(TaskAccess {
        task: params.task.clone(),
        scope: Arc::new(RwLock::new(scope_in_force(
            params.task,
            params.already_granted_paths,
        ))),
        protected: Arc::new(params.protected.clone()),
        unit: params.unit.clone(),
        cancel: params.supervision.cancel.clone(),
        staged: Default::default(),
        checks: Default::default(),
        plan: params.setup.plan.clone(),
        held: params.setup.held.clone(),
        declared: Arc::new(tokio::sync::Mutex::new(None)),
        expansion: expansion_of(params, attempt),
    })
}

/// Opens the attempt's session through the one door every session has: the
/// per-attempt listener, the brief, and the request itself.
async fn open_the_session(
    params: &AttemptParams<'_>,
    access: &Arc<TaskAccess>,
) -> Result<OpenedSession, TaskCycleError> {
    crate::run::session_plan::open_session(
        params.setup,
        crate::run::session_plan::SessionPlan {
            node: params.node,
            task: Some(access.clone()),
            prompt: crate::run_tools::words::task_brief(params.instruction, params.task),
            cwd: params.unit.worktree.as_path().to_path_buf(),
            profile: params.profile,
            budget: params.budget,
        },
        params.adapter,
        params.audit,
    )
    .await
    .map_err(|error| match error {
        crate::run::session_plan::OpenSessionError::Audit(source) => TaskCycleError::Audit {
            task: params.task.id.clone(),
            source,
        },
        crate::run::session_plan::OpenSessionError::RunTools(source) => TaskCycleError::RunTools {
            task: params.task.id.clone(),
            source,
        },
        crate::run::session_plan::OpenSessionError::Confinement(source) => {
            TaskCycleError::Confinement {
                task: params.task.id.clone(),
                source,
            }
        }
        crate::run::session_plan::OpenSessionError::AlreadyStaged => {
            TaskCycleError::AlreadyStaged {
                task: params.task.id.clone(),
            }
        }
    })
}

/// What a session's scope decision reads from its node and run: the node's
/// mode and grant cap, the run's file bound, what the batch's other tasks may
/// write, and the attempt the decision is made in.
fn expansion_of(params: &AttemptParams<'_>, attempt: u32) -> crate::run_tools::TaskExpansion {
    crate::run_tools::TaskExpansion {
        mode: params
            .scope_expansion
            .map(|policy| policy.mode)
            .unwrap_or_default(),
        max_files: params.max_expansion_files,
        max_per_run: params.scope_expansion.and_then(|policy| policy.max_per_run),
        beside: params.beside.to_vec(),
        attempt,
    }
}

/// Captures the cumulative token and timeout carry-over for opening an attempt.
pub(super) fn budget_carry(params: &AttemptParams<'_>) -> super::dispatch::BudgetCarry {
    super::dispatch::BudgetCarry::of(
        params.initial_budget,
        params.earlier_tokens,
        params.elapsed_before,
    )
}
