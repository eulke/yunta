//! How a run goes on, as both stores keep it for readers that fold no run: its status, whether it
//! holds one of the `parallel_runs` places and the steps that wait for a time.
//!
//! The fold decides all of it, and no store has a rule of its own. PostgreSQL folds every event it
//! writes and copies the answer. SQLite writes a status in SQL while no step waits, and folds the
//! events that move a run only while one does. An event kind that moves a run is added to
//! [`MOVES_A_RUN`].

use yunta_domain::event::{DeadlineKind, EventBody, RunStatus};
use yunta_domain::fold::RunState;
use yunta_domain::id::Seq;

/// The kinds of events that can move the status of a run, its place, a node to or from its rest,
/// or a step that waits for a time. Folded alone, in order, they give the same as the whole log.
pub(crate) const MOVES_A_RUN: &[&str] = &[
    "run_created",
    "run_stopped",
    "run_resumed",
    "run_finished",
    "run_closed",
    "engine_fault",
    "node_started",
    "node_finished",
    "node_failed",
    "call_entered",
    "task_held",
    "tasks_rested",
    "tasks_taken_up",
    "decision_opened",
    "decision_resolved",
    "deadline_reached",
];

pub(crate) fn moves_a_run(body: &EventBody) -> bool {
    MOVES_A_RUN.contains(&body.kind_name())
}

/// Whether SQL alone cannot say how the run goes on after this event, whatever came before it.
pub(crate) fn needs_the_fold(body: &EventBody) -> bool {
    match body {
        EventBody::TaskHeld { .. }
        | EventBody::TasksRested { .. }
        | EventBody::TasksTakenUp { .. } => true,
        EventBody::DecisionOpened { about, .. } => about.is_some(),
        // It sets a stopped run going only when its provider stopped it.
        EventBody::DeadlineReached { deadline_kind, .. } => {
            *deadline_kind == DeadlineKind::ComeBack
        }
        _ => false,
    }
}

/// The status a row of `runs` holds.
pub(crate) fn read_status(column: &str) -> RunStatus {
    match column {
        "waiting" => RunStatus::Waiting,
        "held" => RunStatus::Held,
        "stopped" => RunStatus::Stopped,
        "finished" => RunStatus::Finished,
        "closed" => RunStatus::Closed,
        _ => RunStatus::Running,
    }
}

/// [`RunStatus::is_live`] for a query, which reads a run without its events.
pub(crate) const LIVE: &str = "('running', 'waiting', 'held')";

/// Whether a step of the run waits, for an answer or for a time. While one does, SQL alone cannot
/// say how the run goes on.
pub(crate) fn a_step_waits(state: &RunState) -> bool {
    let mut questions = state.open_decisions.values();
    !state.held_tasks.is_empty() || questions.any(|question| question.about.is_some())
}

/// The columns of a row of `held_tasks`, without its run.
pub(crate) struct HeldColumns<'a> {
    pub(crate) seq: i64,
    pub(crate) node: &'a str,
    pub(crate) task: &'a str,
    pub(crate) plan: i64,
    pub(crate) until_ms: i64,
}

impl<'a> HeldColumns<'a> {
    pub(crate) fn of(state: &'a RunState) -> impl Iterator<Item = Self> {
        let number = |seq: Seq| i64::try_from(seq.get()).unwrap_or(i64::MAX);
        let held = state.held_tasks.iter();
        held.map(move |(seq, held)| Self {
            seq: number(*seq),
            node: held.task.node.as_str(),
            task: held.task.task.as_str(),
            plan: number(held.task.plan),
            until_ms: held.until.as_millis(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_reads_back_and_a_query_finds_the_live_ones() {
        for status in [
            RunStatus::Running,
            RunStatus::Waiting,
            RunStatus::Held,
            RunStatus::Stopped,
            RunStatus::Finished,
            RunStatus::Closed,
        ] {
            assert_eq!(read_status(status.as_str()), status);
            let quoted = format!("'{}'", status.as_str());
            assert_eq!(LIVE.contains(&quoted), status.is_live(), "{quoted}");
        }
    }
}
