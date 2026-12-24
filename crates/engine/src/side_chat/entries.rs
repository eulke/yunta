//! The ids and the labels of what an answer can take its reader to.
//!
//! A row of the thread is named from what it is, never from its place, so an answer still finds
//! it after the run has moved. Every id of a row this module writes is here.

use yunta_domain::id::{DecisionId, NodePath, TaskId};

pub(super) const REQUEST: &str = "request";
pub(super) const CHANGES: &str = "changes";
pub(super) const OUTCOME: &str = "outcome";

/// The work of one agent or command in one visit of a step. `role` tells the reviewers that
/// share it apart.
pub(super) fn step(node: &NodePath, visit: u32, role: Option<&str>) -> String {
    match role {
        Some(role) => format!("step:{node}:{visit}:{role}"),
        None => format!("step:{node}:{visit}"),
    }
}

/// The plan a step wrote in one of its rounds.
pub(super) fn plan(node: &NodePath, round: u32) -> String {
    format!("plan:{node}:{round}")
}

pub(super) fn decision(id: &DecisionId) -> String {
    format!("decision:{id}")
}

/// The checks of a delivery, by the event that judged them.
pub(super) fn checks(seq: u64) -> String {
    format!("checks:{seq}")
}

/// A step as a person reads it: `plan`, `repair / plan`.
pub(super) fn step_label(node: &NodePath) -> String {
    node.as_str().replace('/', " / ")
}

pub(super) fn task_label(task: &TaskId) -> String {
    format!("plan/{task}")
}

pub(super) fn choice_label(choice: &TaskId) -> String {
    format!("choice/{choice}")
}

pub(super) fn line_label(path: &str, line: usize) -> String {
    format!("{path}:{line}")
}
