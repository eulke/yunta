//! The tools that speak about the run's tasks document: where its tasks
//! stand, and what one task session's task is and how its work stands.
//!
//! None of them writes the document or a task's status. A task session
//! reads its task here because this is the only place it can: the
//! document lives with the run, not in the checkout, and a copy of it in
//! the session's prompt would be a second source that could disagree
//! with the one the engine judges by. What `yunta_task` answers is the
//! task the cycle holds and the checks the log holds; what
//! `yunta_check_task` answers is the judgement the attempt's close makes.

use std::path::Path;

use serde_json::Value;
use yunta_core::events::{
    CriterionResult, CriterionUnpassablePayload, EventPayload, TaskCheckAnsweredPayload,
    TaskCheckStartedPayload, TaskEvent,
};
use yunta_core::protected::Closing;
use yunta_core::{ScopeGlob, SessionId, TaskId, TreeId};

use super::catalog::RunTool;
use super::host::TaskAccess;
use super::session::{RunToolError, SessionTools};
use super::task_sheet::{cycles_of, Answered, TaskSheet, Verdict};
use super::verdicts::json;
use crate::run_log::RunView;
use crate::scope_expansion::{read_request, GrantWindow, ScopeExpansionRequest};
use crate::task_cycle::{
    judge, JudgeEnv, Judgement, Refusals, Settle, Sitting, TaskCycleError, Work,
};

impl SessionTools {
    pub(super) async fn task_status(&self) -> Result<String, RunToolError> {
        let state = RunView::of(self.events().await?).state;
        let mut tasks: Vec<(String, String)> = state
            .tasks
            .iter()
            .map(|(id, record)| (id.to_string(), record.status.as_str().to_string()))
            .collect();
        tasks.sort();
        let map: serde_json::Map<String, Value> = tasks
            .into_iter()
            .map(|(id, status)| (id, Value::String(status)))
            .collect();
        json(&Value::Object(map))
    }

    /// This session's task as the cycle judges it — its scope, criteria
    /// and notes — with every check the log holds of its current cycle.
    pub(super) async fn task(&self) -> Result<String, RunToolError> {
        let access = self.task_access(RunTool::Task)?;
        let events = self.events().await?;
        let sheet = TaskSheet::of(access, cycles_of(&events, &access.task.id));
        let any_unrunnable = sheet
            .cycles
            .iter()
            .flat_map(|cycle| &cycle.checks)
            .flat_map(|check| &check.criteria)
            .any(|answered| answered.cannot_run.is_some());
        let sheet =
            sheet.with_runs_under(self.host.environment.as_ref().filter(|_| any_unrunnable));
        json(&sheet)
    }

    /// The judgement this session's attempt would get if it ended now.
    ///
    /// The log carries the question and its answer, so a check that is
    /// still running, and one whose answer never came, can be told apart
    /// from one that was never asked.
    pub(super) async fn check_task(&self) -> Result<String, RunToolError> {
        // Only a task session has a task to check: a node's session is refused here.
        self.task_access(RunTool::CheckTask)?;
        let judgement = self.judge_session(Settle::Dry, &[]).await?;
        self.check_verdict(judgement)
    }

    /// The tree `worktree` holds now, captured under the run's protected
    /// pathspecs: an ignored file no session may write is part of it.
    pub(super) async fn tree_now(&self, worktree: &Path) -> Result<TreeId, RunToolError> {
        crate::task_cycle::content_of(
            worktree,
            &self.host.memo.pathspecs(),
            self.host.supervision(&self.stop),
        )
        .await
        .map_err(|source| RunToolError::Check { source })
    }

    /// The judgement a session's work gets on the tree it stands at now: a
    /// task session's work on its checkout, a node's own work on the run's
    /// tree. `sessions` are the sessions whose refused writes it reads. A
    /// tool call passes none, because the listener does not know the session
    /// it answers.
    pub(super) async fn judge_session(
        &self,
        settle: Settle,
        sessions: &[SessionId],
    ) -> Result<Judgement, RunToolError> {
        match self.task.as_deref() {
            Some(access) => self.judge_task(access, settle, sessions).await,
            None => self.judge_node().await,
        }
    }

    /// What `yunta_check_task` answers for `judgement`.
    pub(super) fn check_verdict(&self, judgement: Judgement) -> Result<String, RunToolError> {
        let any_unrunnable = judgement
            .criteria
            .iter()
            .any(|run| run.could_not_run().is_some());
        json(&Verdict {
            closes: judgement.closes(),
            criteria: judgement
                .criteria
                .iter()
                .map(|run| Answered::of_run(run, &self.host.redactor))
                .collect(),
            guards_waiting: judgement.waiting,
            outside_scope: judgement.scope.violations,
            runs_under: self.host.environment.as_ref().filter(|_| any_unrunnable),
        })
    }

    /// The task this session works, or why `tool` has nothing to answer.
    pub(super) fn task_access(&self, tool: RunTool) -> Result<&TaskAccess, RunToolError> {
        self.task
            .as_deref()
            .ok_or_else(|| RunToolError::NotATaskSession {
                tool: self.called(tool),
            })
    }

    /// A task session's work judged on its checkout as its attempt's close
    /// judges it, and kept on the log as one check of the task.
    pub(super) async fn judge_task(
        &self,
        access: &TaskAccess,
        settle: Settle,
        sessions: &[SessionId],
    ) -> Result<Judgement, RunToolError> {
        let reads = self.task_reads(access, sessions).await?;
        let tree = self.tree_now(&access.unit.worktree).await?;
        let (_turn, stop) = access.checks.take(tree, &self.stop, &access.index).await;
        self.append(EventPayload::Tasks(TaskEvent::CheckStarted(
            TaskCheckStartedPayload {
                task_id: access.task.id.clone(),
            },
        )))
        .await?;
        let started = std::time::Instant::now();
        let scope = access.scope();
        let env = JudgeEnv {
            memo: &self.host.memo,
            protected: &access.protected,
            closing: Closing::Every,
            supervision: self.host.supervision(&stop),
        };
        let sitting = task_sitting(access, &scope, &reads, sessions, &self.host.run_dir, env);
        let judgement = judge(sitting, settle).await;
        access.checks.judged();
        if self.stop.is_cancelled() {
            return Err(RunToolError::Cancelled);
        }
        if stop.is_cancelled() {
            return Err(RunToolError::Superseded);
        }
        let judgement = judgement.map_err(|source| RunToolError::Check { source })?;
        let results = self.recorded(&access.task.id, &judgement.criteria).await?;
        self.append(answered(
            &access.task.id,
            &judgement,
            results,
            started.elapsed(),
        ))
        .await?;
        Ok(judgement)
    }

    /// What a task's judgement reads before its turn. The log is read only
    /// when there is a request to decide, or a session whose refused writes
    /// are read.
    async fn task_reads(
        &self,
        access: &TaskAccess,
        sessions: &[SessionId],
    ) -> Result<TaskReads, RunToolError> {
        let request = read_request(&access.unit.worktree)
            .await
            .map_err(|source| RunToolError::Check {
                source: TaskCycleError::ScopeExpansion {
                    task: access.task.id.clone(),
                    source,
                },
            })?;
        let deciding = request.is_some() || !sessions.is_empty();
        let view = RunView::of(match deciding {
            true => self.events().await?,
            false => Vec::new(),
        });
        let window = deciding.then(|| GrantWindow::seeded(view.state.grants.granted()));
        let declared = access.declared.lock().await.clone();
        Ok(TaskReads {
            request,
            view,
            window,
            declared,
        })
    }
}

/// What a task's judgement reads before its turn.
struct TaskReads {
    /// The request the session left in its checkout, if it left one.
    request: Option<ScopeExpansionRequest>,
    /// The run's log, read when a request is decided or refused writes are.
    view: RunView,
    /// The grant window a request counts against, seeded from the log.
    window: Option<GrantWindow>,
    /// The criterion the session declared impossible, as the log stands.
    declared: Option<CriterionUnpassablePayload>,
}

/// The sitting a task session's work is judged on: its task and checkout,
/// the scope it answers to, and what `reads` holds.
fn task_sitting<'a>(
    access: &'a TaskAccess,
    scope: &'a [ScopeGlob],
    reads: &'a TaskReads,
    sessions: &'a [SessionId],
    run_dir: &'a Path,
    env: JudgeEnv<'a>,
) -> Sitting<'a> {
    Sitting {
        work: Work {
            checkout: access.unit.worktree.as_path(),
            from: &access.unit.from,
            staged: access.staged.get().map_or(&[], Vec::as_slice),
        },
        task: Some(&access.task),
        scope,
        request: reads.request.as_ref(),
        refused: Refusals::Log {
            events: &reads.view.events,
            sessions,
            run_dir,
        },
        window: reads.window.as_ref(),
        bounds: reads.window.is_some().then(|| access.scope_bounds()),
        declared: reads.declared.as_ref(),
        documents: None,
        env,
    }
}

/// The answer a check of `task` gave, as the log keeps it.
fn answered(
    task: &TaskId,
    judgement: &Judgement,
    results: Vec<CriterionResult>,
    took: std::time::Duration,
) -> EventPayload {
    EventPayload::Tasks(TaskEvent::CheckAnswered(TaskCheckAnsweredPayload {
        task_id: task.clone(),
        closes: judgement.closes(),
        results,
        waiting: judgement.waiting.clone(),
        outside_scope: judgement.scope.violations.clone(),
        denied: judgement.scope.denied.clone(),
        duration_ms: yunta_core::units::whole_millis(took),
    }))
}
