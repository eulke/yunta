//! One selectable case per open decision, or one row for a run without an open decision.
//! A new deadline can move a row without moving keyboard focus to a different case.
//!
//! What it counts is cases: each open decision that the reader may answer, and each run that
//! something other than a person stopped and that the reader may resume. A run that a person
//! stopped is no case, so it is counted apart.

use yunta_domain::breakdown::Breakdown;
use yunta_domain::event::{RunStatus, StopReason};
use yunta_domain::id::{DecisionId, RunId, Timestamp};
use yunta_domain::mark::{Answerer, Mark, Marked};
use yunta_protocol::methods::Method;
use yunta_protocol::usage::{LimitReachedView, LimitRoom};
use yunta_protocol::views::{DecisionSummaryView, RunView, VerifyReport};
use yunta_render::views::{run_mark, run_word};

use crate::intent::fuzzy_rank_fields;
use crate::state::TuiApp;
use crate::views::usage;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    run: RunId,
    decision: Option<DecisionId>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Section {
    /// A decision for the reader.
    NeedsYou,
    /// A run that something other than a person stopped, for the reader to resume.
    Recovery,
    /// What only somebody else may answer or resume.
    ReadOnly,
    Receipt,
    Active,
    StoppedByAPerson,
    History,
}

impl Section {
    /// The heading over its rows.
    pub const fn says(self) -> &'static str {
        match self {
            Self::NeedsYou | Self::Recovery => "Needs you",
            Self::ReadOnly => "Waiting for an operator",
            Self::Receipt => "Verify receipts",
            Self::Active => "In progress",
            Self::StoppedByAPerson => "Stopped by a person",
            Self::History => "History",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Row<'a> {
    pub run: &'a RunView,
    pub decision: Option<&'a DecisionSummaryView>,
    pub section: Section,
    pub mark: Mark,
    /// How it stands, for its reader.
    pub word: &'static str,
}

impl<'a> Row<'a> {
    /// The limit its decision asks about, or the one its run stopped at.
    pub fn limit_reached(&self) -> Option<&'a LimitReachedView> {
        match self.decision {
            Some(decision) => decision.limit_reached.as_ref(),
            None => self.run.limit_reached.as_ref(),
        }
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
    /// The cases that need the reader, by the sign of each.
    pub cases: Breakdown,
    pub stopped_by_a_person: usize,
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

    pub(crate) fn verification(&self, run: &RunView) -> Option<&VerifyReport> {
        self.verifications
            .get(&run.id)
            .filter(|report| report.receipt_digest == run.receipt)
    }

    /// The row of a run in a list of runs, which stands for all of its decisions.
    pub(crate) fn run_row<'a>(&self, run: &'a RunView) -> Row<'a> {
        Row {
            mark: run_mark(run),
            word: run_word(run),
            ..self.case_row(run, run.named_decision())
        }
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
                RunStatus::Waiting | RunStatus::Running | RunStatus::Held => Section::Active,
                RunStatus::Stopped
                    if matches!(run.stop_reason, None | Some(StopReason::Person)) =>
                {
                    Section::StoppedByAPerson
                }
                RunStatus::Stopped if self.can(Method::RunResume) => Section::Recovery,
                RunStatus::Stopped => Section::ReadOnly,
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
        let answerer = match section {
            Section::ReadOnly => Answerer::Approver,
            _ => Answerer::Reader,
        };
        let (mark, word) = match decision {
            Some(held) => (held.kind.mark(), answerer.word_of(&held.kind)),
            None => (run_mark(run), run_word(run)),
        };
        Row {
            run,
            decision,
            section,
            mark,
            word,
        }
    }

    pub(crate) fn inbox(&self) -> Inbox<'_> {
        let mut rows: Vec<Row<'_>> = Vec::new();
        for run in &self.runs {
            let start = rows.len();
            for decision in run.decisions.iter().filter(|d| d.asks_person()) {
                rows.push(self.case_row(run, Some(decision)));
            }
            if rows.len() == start {
                let row = self.case_row(run, None);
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
        let of = |sections: &[Section]| {
            let held = rows.iter().filter(|row| sections.contains(&row.section));
            held.map(|row| row.mark).collect::<Vec<_>>()
        };
        let cases = Breakdown::of(of(&[Section::NeedsYou, Section::Recovery]));
        let stopped_by_a_person = of(&[Section::StoppedByAPerson]).len();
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
            cases,
            stopped_by_a_person,
        }
    }
}

/// When a limit that nobody raises has room again: `It starts again in 3 h 12 m.`
pub(crate) fn starts_again(limit: &LimitReachedView, now: Timestamp) -> Option<String> {
    match &limit.room {
        LimitRoom::NextPeriod { starts_at } if *starts_at > now => Some(format!(
            "It starts again {}.",
            usage::starts_again(*starts_at, now)
        )),
        LimitRoom::NextPeriod { .. } => Some("It started again, so the run can go on.".to_string()),
        LimitRoom::Grant { .. } => None,
    }
}

/// The limits `run` stopped at or asks about.
pub(crate) fn limits_reached(run: &RunView) -> impl Iterator<Item = &LimitReachedView> {
    let asks = run.decisions.iter().filter(|decision| decision.open);
    let asked = asks.filter_map(|decision| decision.limit_reached.as_ref());
    run.limit_reached.iter().chain(asked)
}

/// What to tell a person who is elsewhere once `run` reaches a limit it had not reached `before`.
pub(crate) fn limit_notice(before: &RunView, run: &RunView, now: Timestamp) -> Option<String> {
    let mut reached = limits_reached(run);
    let limit = reached.find(|new| limits_reached(before).all(|old| old.title != new.title))?;
    let again = starts_again(limit, now).map_or_else(String::new, |again| format!(" {again}"));
    Some(format!(
        "{}  {}.{again}",
        run.id.short_id(),
        limit.in_a_line()
    ))
}

#[cfg(test)]
mod tests {
    use yunta_domain::event::{CapKind, DecisionKind, LimitStop};
    use yunta_domain::id::{DecisionId, NodePath};
    use yunta_domain::meter::{Meter, Metered};
    use yunta_domain::project_limit::{LimitPeriod, ProjectLimit};
    use yunta_protocol::usage::UsageView;

    use super::*;
    use crate::intent::News;
    use crate::usage_cases::{limit, priced, run};

    const NOON: Timestamp = Timestamp(1_798_372_800_000);

    /// An hour of [`NOON`]'s day.
    const HOUR_MS: i64 = 3_600_000;

    fn at_work() -> RunView {
        let usage = UsageView::default();
        run("000A40", RunStatus::Running, "Cap the retry delay", usage)
    }

    fn app() -> TuiApp {
        let mut app = TuiApp::new();
        app.now = NOON;
        app.apply_news(News::RunsLoaded(vec![at_work()]));
        app
    }

    fn asks() -> Vec<DecisionSummaryView> {
        let node = NodePath::parse("sort").expect("a step");
        let meter = Meter::read(Metered {
            spent: priced("26.45", 9_000_000),
            limit: limit("25"),
            ..Metered::default()
        });
        let stop = LimitStop::at(CapKind::Cost, 26_450_000, 25_000_000);
        vec![DecisionSummaryView {
            can_resolve: None,
            id: DecisionId::from_parts(1, 1),
            kind: DecisionKind::Cap,
            limit_reached: Some(LimitReachedView::of_run(&node, &stop, meter)),
            node,
            open: true,
            pull_request_wait: None,
            about_the_checks: false,
            note_count: 0,
            resolved_option: None,
            expires_at: None,
        }]
    }

    #[test]
    fn a_limit_is_told_once_however_the_news_of_it_comes() {
        let told = "000A40  The run reached its limit: $26.45, over the run's limit of $25.";
        let held = RunView {
            decisions: asks(),
            revision: 215,
            status: RunStatus::Waiting,
            ..at_work()
        };
        let decision = News::DecisionRequested {
            run_id: held.id.clone(),
            revision: held.revision,
            decisions: asks(),
        };
        for first in [decision, News::RunUpdated(held.clone())] {
            let mut app = app();
            app.apply_news(first);
            assert_eq!(app.notice.as_deref(), Some(told));
            app.notice = None;
            app.apply_news(News::RunUpdated(held.clone()));
            assert_eq!(app.notice, None, "it was told already");
        }
    }

    #[test]
    fn a_limit_of_the_project_says_when_there_is_room_again() {
        let reached = |hours: i64| {
            let limit = ProjectLimit::reached(
                LimitPeriod::Day,
                priced("101.2", 90_000_000),
                limit("100"),
                Timestamp(NOON.as_millis() + hours * HOUR_MS),
            );
            LimitReachedView::of_project(&limit.expect("it reached its limit"))
        };
        let mut app = app();
        app.apply_news(News::RunUpdated(RunView {
            limit_reached: Some(reached(3)),
            revision: 215,
            status: RunStatus::Stopped,
            ..at_work()
        }));
        let told = app.notice.expect("it is told");
        assert!(
            told.starts_with("000A40  The project reached its daily limit: ")
                && told.ends_with(". It starts again in 3 h."),
            "{told}"
        );
        assert_eq!(
            starts_again(&reached(-1), NOON).as_deref(),
            Some("It started again, so the run can go on.")
        );
    }
}
