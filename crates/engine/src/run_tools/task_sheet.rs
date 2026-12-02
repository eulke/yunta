//! Serializable views (`TaskSheet`, `Verdict`, `Cycle`) for `yunta_task` and
//! `yunta_check_task`, built from [`TaskAccess`] and the run event log.

use std::path::PathBuf;

use serde::Serialize;
use yunta_core::events::{
    CriterionResult, CriterionType, EventPayload, ExecutionEnvironment, NodeEvent, Phase,
    StoredEvent, TaskEvent, TaskStatus, Unanswered,
};
use yunta_core::{ScopeGlob, TaskId};

use super::host::TaskAccess;
use crate::task_cycle::{could_not_run, CriterionRun};

#[derive(Serialize)]
pub(super) struct TaskSheet<'a> {
    id: &'a TaskId,
    title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    notes: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    #[serde(skip_serializing_if = "<[TaskId]>::is_empty")]
    depends_on: &'a [TaskId],
    #[serde(skip_serializing_if = "<[yunta_core::Change]>::is_empty")]
    changes: &'a [yunta_core::Change],
    #[serde(skip_serializing_if = "Option::is_none")]
    outcome: Option<&'a str>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    uses: &'a [String],
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    invariants: &'a [String],
    scope: Vec<ScopeGlob>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    denied: Vec<ScopeGlob>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    granted: Vec<ScopeGlob>,
    criteria: Vec<Declared<'a>>,
    pub(super) cycles: Vec<Cycle>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) runs_under: Option<&'a ExecutionEnvironment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<PlanSheet<'a>>,
}

impl<'a> TaskSheet<'a> {
    /// The task `access` holds, and every cycle of it the log carries.
    pub(super) fn of(access: &'a TaskAccess, cycles: Vec<Cycle>) -> Self {
        let task = &access.task;
        TaskSheet {
            id: &task.id,
            title: &task.title,
            notes: said(&task.notes),
            description: said(&task.description),
            depends_on: &task.depends_on,
            changes: &task.changes,
            outcome: said(&task.outcome),
            uses: &task.uses,
            invariants: &task.invariants,
            scope: access.scope(),
            denied: access.protected.every(),
            granted: access.protected.granted(),
            criteria: task
                .criteria
                .iter()
                .map(|criterion| Declared {
                    cmd: &criterion.cmd,
                    guard: criterion.r#type == Some(CriterionType::Guard),
                    proves: criterion.proves.as_deref(),
                })
                .collect(),
            cycles,
            runs_under: None,
            plan: access
                .plan
                .as_deref()
                .map(|plan| PlanSheet::of(plan, &task.id)),
        }
    }

    pub(super) fn with_runs_under(mut self, env: Option<&'a ExecutionEnvironment>) -> Self {
        self.runs_under = env;
        self
    }
}

/// Text that says something, trimmed.
pub(super) fn said(text: &Option<String>) -> Option<&str> {
    text.as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

#[derive(Serialize)]
struct PlanSheet<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    design: Option<&'a str>,
    #[serde(skip_serializing_if = "<[yunta_core::Decision]>::is_empty")]
    decisions: &'a [yunta_core::Decision],
    #[serde(skip_serializing_if = "<[yunta_core::Shape]>::is_empty")]
    shapes: &'a [yunta_core::Shape],
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    risks: &'a [String],
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    out_of_scope: &'a [String],
    #[serde(skip_serializing_if = "Vec::is_empty")]
    other_tasks: Vec<OtherTask<'a>>,
}

#[derive(Serialize)]
struct OtherTask<'a> {
    id: &'a TaskId,
    title: &'a str,
    scope: &'a [ScopeGlob],
    #[serde(skip_serializing_if = "<[TaskId]>::is_empty")]
    depends_on: &'a [TaskId],
}

impl<'a> PlanSheet<'a> {
    fn of(plan: &'a yunta_core::TasksFile, task: &TaskId) -> Self {
        PlanSheet {
            summary: said(&plan.summary),
            description: said(&plan.description),
            design: said(&plan.design),
            decisions: &plan.decisions,
            shapes: &plan.shapes,
            risks: &plan.risks,
            out_of_scope: &plan.out_of_scope,
            other_tasks: plan
                .tasks
                .iter()
                .filter(|other| other.id != *task)
                .map(|other| OtherTask {
                    id: &other.id,
                    title: &other.title,
                    scope: &other.scope,
                    depends_on: &other.depends_on,
                })
                .collect(),
        }
    }
}

#[derive(Serialize)]
struct Declared<'a> {
    cmd: &'a str,
    guard: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    proves: Option<&'a str>,
}

/// A criterion and what one check of it answered.
#[derive(Serialize)]
pub(super) struct Answered {
    cmd: String,
    guard: bool,
    exit_code: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cannot_run: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tail: Vec<String>,
}

impl Answered {
    fn of_result(result: &CriterionResult) -> Self {
        Answered {
            cmd: result.cmd.clone(),
            guard: result.r#type == Some(CriterionType::Guard),
            exit_code: result.exit_code,
            cannot_run: could_not_run(result.exit_code).map(Unanswered::words),
            tail: result.tail.clone(),
        }
    }

    pub(super) fn of_run(run: &CriterionRun, redactor: &yunta_core::Redactor) -> Self {
        let tail = match (&run.output, run.exit_code) {
            (Some(output), exit_code) if exit_code != 0 => redactor
                .text(&output.tail().join("\n"))
                .lines()
                .map(str::to_string)
                .collect(),
            _ => Vec::new(),
        };
        Answered {
            cmd: run.cmd.clone(),
            guard: run.is_guard,
            exit_code: run.exit_code,
            cannot_run: run.could_not_run().map(Unanswered::words),
            tail,
        }
    }
}

#[derive(Serialize)]
pub(super) struct Cycle {
    cycle: usize,
    pub(super) checks: Vec<Check>,
}

#[derive(Serialize)]
pub(super) struct Check {
    phase: Phase,
    #[serde(skip_serializing_if = "Option::is_none")]
    attempt: Option<usize>,
    pub(super) criteria: Vec<Answered>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    outside_scope: Vec<PathBuf>,
}

/// What `yunta_check_task` answers.
#[derive(Serialize)]
pub(super) struct Verdict<'a> {
    pub(super) closes: bool,
    pub(super) criteria: Vec<Answered>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) guards_waiting: Vec<String>,
    pub(super) outside_scope: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) runs_under: Option<&'a ExecutionEnvironment>,
}

/// Every cycle `task` has run, oldest first, as the log holds them.
pub(super) fn cycles_of(events: &[StoredEvent], task: &TaskId) -> Vec<Cycle> {
    let mut cycles: Vec<Cycle> = Vec::new();
    for event in events {
        match event.payload() {
            Some(EventPayload::Tasks(TaskEvent::StatusChanged(p)))
                if p.task_id == *task && p.new_status == TaskStatus::Running =>
            {
                cycles.push(Cycle {
                    cycle: cycles.len() + 1,
                    checks: Vec::new(),
                });
            }
            Some(EventPayload::Node(NodeEvent::CriteriaChecked(p))) if p.task_id == *task => {
                let Some(cycle) = cycles.last_mut() else {
                    continue;
                };
                let attempt = match p.phase {
                    Phase::Pre => None,
                    Phase::Post => Some(
                        cycle
                            .checks
                            .iter()
                            .filter(|check| check.phase == Phase::Post)
                            .count()
                            + 1,
                    ),
                };
                cycle.checks.push(Check {
                    phase: p.phase,
                    attempt,
                    criteria: p.results.iter().map(Answered::of_result).collect(),
                    outside_scope: Vec::new(),
                });
            }
            Some(EventPayload::Node(NodeEvent::ScopeChecked(p)))
                if p.task_id.as_ref() == Some(task) =>
            {
                if let Some(check) = cycles.last_mut().and_then(|cycle| cycle.checks.last_mut()) {
                    check.outside_scope = p.violations.clone();
                }
            }
            _ => {}
        }
    }
    cycles
}
