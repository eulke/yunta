//! Dispatching one task of a batch in its own worktree, with the
//! attempt number and the expansions already granted to it. What a task
//! leaves in that worktree is committed here, on the unit's own branch.

use yunta_core::commit_message::CommitMessage;
use yunta_core::events::{
    EventPayload, StoredEvent, TaskEvent, TaskStatus, TaskStatusChangedPayload,
};
use yunta_core::{CommitSha, Node, ScopeGlob, Seq, Task};
use yunta_replay::RunState;

use crate::run::{RunCtx, RunError};
use crate::scope_expansion::GrantWindow;
use crate::task_cycle::{
    run_task_with_carry, scope_in_force, AttemptEnv, Continuing, ScopeGovernance, TaskCycleError,
    TaskCycleReport,
};
use crate::worktree::{commit_work, head_commit, Lease, Unit, UnitHome, UnitId};

/// How many times this task has already been dispatched `Running` in the
/// log — 1-indexed, so the first dispatch is attempt 1. Used only to keep
/// worktree/branch names unique across a resumed orphan's fresh attempt;
/// never fed into the cycle's own decision whether to dispatch again.
pub(super) fn attempt_number(state: &RunState, task_id: &yunta_core::TaskId) -> u32 {
    state.tasks.get(task_id).map_or(0, |record| record.attempts) + 1
}

/// The checkout and the session a task reopened to resume picks back
/// up: the unit holding the work its session left, held for it, and that
/// session with the answer it waited for. `None` for a task reopened any
/// other way —
/// and for one whose checkout is gone, which then continues from the work
/// in a fresh unit, with the log saying the session was not resumed.
async fn continuation(
    ctx: &RunCtx<'_>,
    node: &Node,
    task: &Task,
    state: &RunState,
    adapter: &dyn yunta_core::port::ProviderRuntime,
) -> Result<Option<(Unit, Lease, Continuing)>, RunError> {
    let Some(record) = state.tasks.get(&task.id) else {
        return Ok(None);
    };
    // What the session is picked back up on: the answer to the departure
    // it declared when the task's reopening followed one, and otherwise
    // the answer to the scope it asked for.
    let answer = match &record.deviation_answer {
        Some(departure) => Some(crate::task_cycle::Answer::Deviation(departure.clone())),
        None => state
            .grants
            .answer_for(&task.id)
            .cloned()
            .map(crate::task_cycle::Answer::Scope),
    };
    let (Some(session), Some((_, work)), Some(answer)) =
        (record.resumes.clone(), record.left_work.as_ref(), answer)
    else {
        return Ok(None);
    };
    let reopened = ctx.pool.reopen_unit(
        ctx.run_id,
        UnitId::Task(task.id.clone()),
        Some(work),
        ctx.root_supervision(),
    );
    let Some((unit, lease)) = reopened.await? else {
        ctx.emit(
            Some(&node.id),
            EventPayload::Session(yunta_core::events::SessionEvent::CapabilityDegraded(
                yunta_core::events::CapabilityDegradedPayload::new(
                    yunta_core::Capability::ResumeSession,
                    adapter.id().clone(),
                    yunta_core::port::Policy::FreshSession,
                ),
            )),
        )
        .await?;
        return Ok(None);
    };
    Ok(Some((unit, lease, Continuing { session, answer })))
}

/// The protected set one task is judged by: the run's own, lifted by what a
/// person granted that task.
fn protection_of(
    ctx: &RunCtx<'_>,
    state: &RunState,
    task_id: &yunta_core::TaskId,
) -> std::sync::Arc<yunta_core::protected::Protected> {
    std::sync::Arc::new(
        ctx.protected()
            .lifting(state.grants.person_granted_to_task(task_id)),
    )
}

/// Everything every member of one batch dispatches with — identical
/// across the whole `batch.iter().zip(&briefs).map(...)` fan-out that
/// calls [`dispatch_task_in_isolation`]; only `task`/`instruction` vary
/// per member, so those stay their own arguments instead of living here.
#[derive(Clone, Copy)]
pub(super) struct BatchDispatchEnv<'a> {
    pub(super) events: &'a [StoredEvent],
    /// The state the batch was selected from: each member's reach and
    /// attempt number are read from it.
    pub(super) state: &'a RunState,
    /// Every task of the batch: what each member's others may write is
    /// what evidence alone never grants it.
    pub(super) batch: &'a [&'a Task],
    pub(super) base_commit: &'a CommitSha,
    pub(super) adapter: &'a dyn yunta_core::port::ProviderRuntime,
    pub(super) scope_expansion: Option<&'a yunta_core::ScopeExpansion>,
    pub(super) grants: &'a GrantWindow,
    pub(super) cancel: &'a tokio_util::sync::CancellationToken,
    pub(super) setup: &'a crate::task_cycle::SessionSetup,
}

/// One batch member's dispatch: its task, the unit it worked in and the
/// hold on that unit's checkout — kept until the task is integrated or
/// set aside — and what its cycle reported.
pub(super) struct Dispatched<'a> {
    pub(super) task: &'a Task,
    pub(super) unit: Unit,
    pub(super) lease: Lease,
    pub(super) report: TaskCycleReport,
}

/// Isolates one batch member in its own worktree — each task in the
/// batch gets its own worktree derived from the current base commit —
/// and runs it through the ordinary task cycle there — pre-check,
/// dispatch, post-check, scope-check, exactly as the sequential path
/// always has. Never commits or marks
/// the task `done`/`blocked` in the log itself; that's the caller's job
/// once every batch member's dispatch has settled, so integration can
/// stay strictly serial and in declaration order.
pub(super) async fn dispatch_task_in_isolation<'a>(
    ctx: &RunCtx<'_>,
    node: &Node,
    env: &BatchDispatchEnv<'_>,
    task: &'a Task,
    instruction: &str,
) -> Result<Dispatched<'a>, RunError> {
    let (unit, lease, resume) = open_unit(ctx, node, env, task).await?;
    let registered_seq = registration_seq(env.events, task)?;
    ctx.emit(
        Some(&node.id),
        EventPayload::Tasks(TaskEvent::StatusChanged(TaskStatusChangedPayload::to(
            task.id.clone(),
            TaskStatus::Running,
            registered_seq,
        ))),
    )
    .await?;

    let report = match Box::pin(run_cycle(ctx, node, env, task, instruction, &unit, resume)).await {
        Ok(report) => report,
        Err(error) => {
            // A session the engine could not stop may still write in this
            // checkout, so the hold stands while one of its groups runs.
            if matches!(
                error,
                RunError::TaskCycle(TaskCycleError::NotStopped { .. })
            ) && lease.groups_running().await
            {
                lease.keep();
            }
            return Err(error);
        }
    };
    Ok(Dispatched {
        task,
        unit,
        lease,
        report,
    })
}

/// The unit a task's cycle works in and the hold on its checkout: the unit a
/// session left for the task to continue, with the session to pick back up,
/// or a fresh unit cut from the batch's base commit.
async fn open_unit(
    ctx: &RunCtx<'_>,
    node: &Node,
    env: &BatchDispatchEnv<'_>,
    task: &Task,
) -> Result<(Unit, Lease, Option<Continuing>), RunError> {
    let BatchDispatchEnv {
        state,
        base_commit,
        adapter,
        ..
    } = *env;
    if let Some((unit, lease, continuing)) = continuation(ctx, node, task, state, adapter).await? {
        return Ok((unit, lease, Some(continuing)));
    }
    let (unit, lease) = ctx
        .pool
        .open(
            UnitHome {
                repo: ctx.worktree,
                run_dir: ctx.run_dir,
                run_id: ctx.run_id,
                base: base_commit,
            },
            UnitId::Task(task.id.clone()),
            attempt_number(state, &task.id),
            ctx.root_supervision(),
        )
        .await?;
    Ok((unit, lease, None))
}

/// The sequence number of the registration the log holds for `task`, which the
/// status change that starts its dispatch cites.
fn registration_seq(events: &[StoredEvent], task: &Task) -> Result<Seq, RunError> {
    events
        .iter()
        .find(|event| {
            matches!(
                event.payload(),
                Some(EventPayload::Tasks(TaskEvent::Registered(p))) if p.task_id == task.id
            )
        })
        .map(|event| event.seq)
        .ok_or_else(|| RunError::Broken {
            diagnostic: format!(
                "task `{}` is dispatched but the log has no task_registered for it",
                task.id
            ),
        })
}

/// What the other tasks of the batch may write: a path the evidence locates
/// there is a person's to grant, never the engine's.
fn beside_of(batch: &[&Task], state: &RunState, task: &Task) -> Vec<ScopeGlob> {
    batch
        .iter()
        .filter(|other| other.id != task.id)
        .flat_map(|other| scope_in_force(other, &state.grants.reach_for(&other.id)))
        .collect()
}

/// Runs the task's cycle in its unit, with the scope the rest of the batch
/// leaves it, the session it picks back up, and the budget the node has left.
async fn run_cycle(
    ctx: &RunCtx<'_>,
    node: &Node,
    env: &BatchDispatchEnv<'_>,
    task: &Task,
    instruction: &str,
    unit: &Unit,
    resume: Option<Continuing>,
) -> Result<TaskCycleReport, RunError> {
    let beside = beside_of(env.batch, env.state, task);
    let already_granted = env.state.grants.reach_for(&task.id);
    let session_budget = ctx.session_budget(&node.id).await?;
    let carry = env
        .state
        .tasks
        .get(&task.id)
        .and_then(|record| record.left_work.as_ref())
        .map(|(_, work)| work)
        .filter(|_| resume.is_none());
    let attempt_env = AttemptEnv {
        adapter: env.adapter,
        node,
        unit,
        budget: session_budget.initial,
        memo: &ctx.memo,
        history: &env.state.tasks,
        supervision: ctx.supervision(env.cancel),
        carry,
        resume,
    };
    let governance = cycle_governance(ctx, node, env, task, &already_granted, &beside);
    Ok(Box::pin(run_task_with_carry(
        task,
        instruction,
        attempt_env,
        governance,
        session_budget.prior_tokens,
        Some((ctx as &dyn crate::task_cycle::SessionObserver, &node.id)),
        env.cancel,
        env.setup,
    ))
    .await?)
}

fn cycle_governance<'a>(
    ctx: &'a RunCtx<'_>,
    node: &Node,
    env: &'a BatchDispatchEnv<'_>,
    task: &Task,
    already_granted_paths: &'a [ScopeGlob],
    beside: &'a [ScopeGlob],
) -> ScopeGovernance<'a> {
    ScopeGovernance {
        permissions: ctx.manifest.config.permissions.as_ref(),
        profile: crate::run::node_exec::session_profile(node),
        scope_expansion: env.scope_expansion,
        max_expansion_files: ctx.manifest.config.resolved_max_expansion_files(),
        grants: env.grants,
        protected: protection_of(ctx, env.state, &task.id),
        already_granted_paths,
        beside,
    }
}

/// What a blocked task's last attempt left in its unit, committed on the
/// unit's own branch so a person can have the next cycle continue from
/// it. `None` when the attempt changed nothing.
pub(super) async fn left_work(
    ctx: &RunCtx<'_>,
    node: &Node,
    task: &Task,
    unit: &Unit,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Option<CommitSha>, RunError> {
    let supervision = ctx.supervision(cancel);
    commit_work(
        unit,
        &CommitMessage::of_left_task(ctx.run_id, &node.id, &task.id).text(),
        supervision,
    )
    .await?;
    let head = head_commit(&unit.worktree, supervision).await?;
    Ok((head != unit.base).then_some(head))
}

/// Commits the work a task left in its unit as the task's own commit, before
/// anything judges it. What git ignores stays out of it: the close of the
/// task's attempt judged the ignored paths the run protects.
pub(super) async fn commit_task_work(
    ctx: &RunCtx<'_>,
    node: &Node,
    task: &Task,
    unit: &Unit,
    supervision: crate::process::Supervision<'_>,
) -> Result<(), RunError> {
    commit_work(
        unit,
        &CommitMessage::of_task(ctx.run_id, &node.id, &task.id, &task.title).text(),
        supervision,
    )
    .await?;
    Ok(())
}
