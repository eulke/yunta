//! One selectable case per open decision, or one row for a run without an open decision.
//! A new deadline can move a row without moving keyboard focus to a different case.

use yunta_domain::event::{RunStatus, StopReason};
use yunta_domain::id::{DecisionId, RunId};
use yunta_protocol::methods::Method;
use yunta_protocol::views::{DecisionSummaryView, DecisionView, RunView, VerifyReport};

use crate::intent::fuzzy_rank_fields;
use crate::state::TuiApp;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    run: RunId,
    decision: Option<DecisionId>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Section {
    NeedsYou,
    Recovery,
    ReadOnly,
    Receipt,
    Active,
    Stopped,
    History,
}

#[derive(Clone, Copy)]
pub(crate) struct Row<'a> {
    pub run: &'a RunView,
    pub decision: Option<&'a DecisionSummaryView>,
    pub section: Section,
}

impl Row<'_> {
    pub fn has_session(&self) -> bool {
        self.run.status == RunStatus::Running
            && self.run.sessions.iter().any(|s| s.active && !s.parked)
    }

    pub fn key(&self) -> Selection {
        Selection {
            run: self.run.id.clone(),
            decision: self.decision.map(|d| d.id.clone()),
        }
    }
}

pub(crate) struct Inbox<'a> {
    pub rows: Vec<Row<'a>>,
    pub selected: usize,
    pub needs_you: usize,
    pub stopped: usize,
}

pub(crate) fn carry_permissions(before: &[DecisionSummaryView], after: &mut [DecisionSummaryView]) {
    for decision in after.iter_mut().filter(|d| d.can_resolve.is_none()) {
        decision.can_resolve = before
            .iter()
            .find(|previous| previous.id == decision.id)
            .and_then(|previous| previous.can_resolve);
    }
}

impl TuiApp {
    pub(crate) fn can(&self, method: Method) -> bool {
        self.connected_role
            .map_or(self.target_label == "local", |role| role.can_invoke(method))
    }

    pub(crate) fn can_answer(&self, decision: &DecisionView) -> bool {
        self.can(Method::DecisionResolve)
            && self
                .runs
                .iter()
                .find(|r| r.id == decision.run)
                .and_then(|run| run.decisions.iter().find(|d| d.id == decision.id))
                .is_none_or(|d| d.open && d.can_resolve != Some(false))
    }

    pub(crate) fn verification(&self, run: &RunView) -> Option<&VerifyReport> {
        self.verifications
            .get(&run.id)
            .filter(|report| report.receipt_digest == run.receipt)
    }

    pub(crate) fn run_row<'a>(&self, run: &'a RunView) -> Row<'a> {
        let decision = run.decisions.iter().filter(|d| d.open).min_by_key(|d| {
            (
                d.can_resolve == Some(false),
                d.expires_at.is_none(),
                d.expires_at,
            )
        });
        self.case_row(run, decision)
    }

    fn case_row<'a>(&self, run: &'a RunView, decision: Option<&'a DecisionSummaryView>) -> Row<'a> {
        let section = if let Some(d) = decision {
            if self.can(Method::DecisionResolve) && d.can_resolve != Some(false) {
                Section::NeedsYou
            } else {
                Section::ReadOnly
            }
        } else {
            match run.status {
                RunStatus::Waiting | RunStatus::Running => Section::Active,
                RunStatus::Stopped
                    if matches!(run.stop_reason, Some(ref reason) if *reason != StopReason::Person)
                        && self.can(Method::RunResume) =>
                {
                    Section::Recovery
                }
                RunStatus::Stopped => Section::Stopped,
                RunStatus::Finished
                    if run.receipt.is_some()
                        && self.can(Method::RunVerify)
                        && !self.verification(run).is_some_and(|report| report.ok) =>
                {
                    Section::Receipt
                }
                RunStatus::Finished | RunStatus::Closed => Section::History,
            }
        };
        Row {
            run,
            decision,
            section,
        }
    }

    pub(crate) fn inbox(&self) -> Inbox<'_> {
        let mut rows = Vec::new();
        let mut stopped = 0;
        for run in &self.runs {
            let start = rows.len();
            for decision in run.decisions.iter().filter(|d| d.open) {
                rows.push(self.case_row(run, Some(decision)));
            }
            if rows.len() == start {
                let row = self.case_row(run, None);
                stopped += usize::from(run.status == RunStatus::Stopped);
                if row.section != Section::History {
                    rows.push(row);
                }
            }
        }
        rows.sort_by_key(|row| {
            let deadline = row.decision.and_then(|d| d.expires_at);
            (
                row.section,
                deadline.is_none(),
                deadline,
                row.decision.map_or(row.run.id.as_str(), |d| d.id.as_str()),
            )
        });
        let needs_you = rows
            .iter()
            .take_while(|row| matches!(row.section, Section::NeedsYou | Section::Recovery))
            .count();
        let query = self.run_filter.as_str().trim();
        if !query.is_empty() {
            let hits = fuzzy_rank_fields(query, &rows, |row| {
                crate::state::run_search_fields(row.run, row.decision)
            });
            rows = hits
                .into_iter()
                .filter_map(|i| rows.get(i).copied())
                .collect();
            rows.sort_by_key(|row| row.section);
        }
        let selected = self
            .inbox_selection
            .as_ref()
            .and_then(|key| {
                rows.iter().position(|row| {
                    row.run.id == key.run && row.decision.map(|d| &d.id) == key.decision.as_ref()
                })
            })
            .unwrap_or(0);
        Inbox {
            rows,
            selected,
            needs_you,
            stopped,
        }
    }
}

pub(crate) fn failure_summary(failure: &yunta_protocol::views::NodeFailureView) -> String {
    let exit = failure
        .exit_code
        .map_or_else(String::new, |code| format!("  Exit {code}"));
    format!(
        "{}  {}  Attempt {} failed{exit}",
        failure.node,
        failure.kind.as_str(),
        failure.visit
    )
}
