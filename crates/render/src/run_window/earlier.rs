//! What a row says of the visits before it: the sentence that opens the rows it holds, and each of
//! them in one line.
//!
//! Every screen lays them out in its own way and words them here, so one loop reads the same on all
//! of them. No line has a sign, because one for each would repeat the same drawing down the list.

use yunta_domain::breakdown::counted;
use yunta_domain::mark::{Answerer, Mark, Marked};
use yunta_domain::visits::{ordinal, visited};
use yunta_protocol::thread::{CheckFailure, ThreadEntryBody};

use super::saying::failure_says;

/// `Visited 4 times: failed 3 times, then done`, which opens the rows inside `row`. Of a step that
/// the run did not have to come back to it says only how many visits there were. `None` for a row
/// with no visits to say and nothing to open.
#[must_use]
pub fn visits_say(row: &ThreadEntryBody) -> Option<String> {
    let (ThreadEntryBody::Step {
        visit,
        sign,
        inside,
        ..
    }
    | ThreadEntryBody::Checks {
        visit,
        sign,
        inside,
        ..
    }) = row
    else {
        return None;
    };
    let goes_on = matches!(mark_of(row), Some(Mark::Running | Mark::NeedsYou));
    match sign {
        Some(sign) => Some(sign.sentence()),
        None => (!inside.is_empty()).then(|| visited(*visit, goes_on)),
    }
}

/// How the visit that `row` tells stands. `None` for a row that tells none.
pub(super) fn mark_of(row: &ThreadEntryBody) -> Option<Mark> {
    match row {
        ThreadEntryBody::Step { state, .. } => Some(state.mark()),
        ThreadEntryBody::Checks { state, .. } => Some(state.mark()),
        _ => None,
    }
}

/// A row inside another one, in the parts that line up down the list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EarlierRow {
    /// `2nd`, of an earlier visit to what the other row is about. Empty for what ran in between.
    pub nth: String,
    /// `failed`, or the name of the step that ran in between. Empty for what only happened.
    pub says: String,
    /// The last line that it printed, or what came of it.
    pub came: String,
}

impl EarlierRow {
    /// `held`, which is inside `holder`.
    #[must_use]
    pub fn of(held: &ThreadEntryBody, holder: &ThreadEntryBody) -> Self {
        let (visit, label, now, word, came) = match held {
            ThreadEntryBody::Step {
                visit,
                label,
                state,
                summary,
                output,
                ..
            } => {
                let printed = output.as_deref().and_then(last_line);
                let came = printed.unwrap_or(summary).to_owned();
                (
                    visit,
                    label,
                    state.mark(),
                    Answerer::Unknown.word_of(state),
                    came,
                )
            }
            ThreadEntryBody::Checks {
                visit,
                label,
                state,
                passed,
                failures,
                ..
            } => {
                let came = checks_came(*passed, failures);
                (
                    visit,
                    label,
                    state.mark(),
                    Answerer::Unknown.word_of(state),
                    came,
                )
            }
            ThreadEntryBody::Fact { text, .. } => {
                return Self {
                    came: text.clone(),
                    ..Self::default()
                }
            }
            _ => return Self::default(),
        };
        if are_about_the_same(held, holder) {
            return Self {
                nth: ordinal(*visit),
                says: word.to_owned(),
                came,
            };
        }
        let says = match now {
            Mark::Done => label.clone(),
            _ => format!("{label} {word}"),
        };
        Self {
            nth: String::new(),
            says,
            came,
        }
    }
}

fn are_about_the_same(one: &ThreadEntryBody, other: &ThreadEntryBody) -> bool {
    match (one, other) {
        (
            ThreadEntryBody::Step { node, label, .. },
            ThreadEntryBody::Step {
                node: of_the_other,
                label: other_label,
                ..
            },
        ) => node == of_the_other && label == other_label,
        (ThreadEntryBody::Checks { .. }, ThreadEntryBody::Checks { .. }) => true,
        _ => false,
    }
}

/// What the only check printed, or the names of the ones that failed out of several.
fn checks_came(passed: usize, failures: &[CheckFailure]) -> String {
    match failures {
        [] => counted(passed, "check", "checks"),
        [only] if passed == 0 => {
            last_line(&only.output).map_or_else(|| failure_says(only), str::to_owned)
        }
        failures => {
            let names: Vec<&str> = failures.iter().map(|one| one.name.as_str()).collect();
            names.join(", ")
        }
    }
}

fn last_line(printed: &str) -> Option<&str> {
    let lines = printed.lines().rev().map(str::trim);
    lines.into_iter().find(|line| !line.is_empty())
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

    use yunta_domain::event::DecisionKind;
    use yunta_domain::mark::Mark;
    use yunta_protocol::thread::{ChecksState, ThreadEntry, VisitState};
    use yunta_testkit::run_thread::RecordedRun;

    use super::*;

    /// `check`, visited 4 times, with its failures and the repairs inside.
    fn check() -> ThreadEntryBody {
        let entries = RecordedRun::in_state("repaired").unwrap().thread.entries;
        let mut rows = entries.into_iter().map(|row| row.body);
        let is_it = |body: &ThreadEntryBody| matches!(body, ThreadEntryBody::Step { inside, .. } if !inside.is_empty());
        rows.find(is_it).unwrap()
    }

    fn list(row: &ThreadEntryBody) -> Vec<[String; 3]> {
        let ThreadEntryBody::Step { inside, .. } = row else {
            panic!("a step");
        };
        let lines = inside
            .iter()
            .map(|held: &ThreadEntry| EarlierRow::of(&held.body, row));
        lines
            .map(|EarlierRow { nth, says, came }| [nth, says, came])
            .collect()
    }

    fn checks(state: ChecksState, passed: usize, failed: &[(&str, &str)]) -> ThreadEntryBody {
        let failures = failed.iter().map(|(name, output)| CheckFailure {
            name: (*name).to_owned(),
            exit_code: Some(101),
            output: (*output).to_owned(),
        });
        ThreadEntryBody::Checks {
            commit: "9f3e1c7".to_owned(),
            nodes: Vec::new(),
            label: "Checks".to_owned(),
            state,
            passed,
            failed: failed.len(),
            visit: 1,
            failures: failures.collect(),
            sign: None,
            inside: Vec::new(),
            over: false,
        }
    }

    #[test]
    fn a_loop_says_each_failure_by_its_number_and_each_repair_by_its_name() {
        let check = check();
        let says = "Visited 4 times: failed 3 times, then done";
        assert_eq!(visits_say(&check).as_deref(), Some(says));
        let list = list(&check);
        assert_eq!(list.len(), 6);
        assert_eq!(list[0], ["1st", "failed", "1 of 4 waits are in the table"]);
        assert_eq!(
            list[1],
            ["", "fix", "The wait of attempt 1 is in the table."]
        );
        assert_eq!(list[4][..2], ["3rd", "failed"]);
    }

    /// A check that sends the run back leaves the work it repeats with rows inside and no sign.
    #[test]
    fn a_step_that_only_repeats_its_work_counts_its_visits() {
        let mut row = check();
        let says = |row: &mut ThreadEntryBody, now: VisitState| {
            let ThreadEntryBody::Step { sign, state, .. } = row else {
                panic!("a step");
            };
            *sign = None;
            *state = now;
            visits_say(row)
        };
        let on = |on| VisitState::Waiting { on };
        assert_eq!(says(&mut row, VisitState::Done).unwrap(), "Visited 4 times");
        assert_eq!(says(&mut row, VisitState::Running).unwrap(), "Visit 4");
        assert_eq!(
            says(&mut row, on(DecisionKind::Questions)).unwrap(),
            "Visit 4"
        );
        assert_eq!(
            says(&mut row, on(DecisionKind::Failure)).unwrap(),
            "Visited 4 times"
        );
        if let ThreadEntryBody::Step { inside, .. } = &mut row {
            inside.clear();
        }
        assert_eq!(visits_say(&row), None);
    }

    #[test]
    fn what_ran_in_between_says_how_it_went_only_when_it_did_not_go_well() {
        let check = check();
        let mut row = check.clone();
        let ThreadEntryBody::Step { inside, .. } = &mut row else {
            panic!("a step");
        };
        inside.truncate(2);
        if let ThreadEntryBody::Step { state, summary, .. } = &mut inside[1].body {
            *state = VisitState::Failed;
            *summary = "The provider closed the connection".to_owned();
        }
        inside[0].body = ThreadEntryBody::Fact {
            text: "The run went on".to_owned(),
            mark: Some(Mark::Done),
        };
        assert_eq!(
            list(&row),
            [
                ["", "", "The run went on"],
                ["", "fix failed", "The provider closed the connection"],
            ]
        );
    }

    #[test]
    fn earlier_checks_say_what_the_only_one_printed_or_which_ones_failed() {
        let now = checks(ChecksState::Passed, 3, &[]);
        let says = |earlier: ThreadEntryBody| {
            let EarlierRow { nth, says, came } = EarlierRow::of(&earlier, &now);
            [nth, says, came]
        };
        let one = [("tests", "running 3 tests\ntest late ... FAILED\n\n")];
        let failed =
            |passed, checked: &[(&str, &str)]| checks(ChecksState::Failed, passed, checked);
        assert_eq!(
            says(failed(0, &one)),
            ["1st", "failed", "test late ... FAILED"]
        );
        assert_eq!(
            says(failed(0, &[("tests", " \n")])),
            ["1st", "failed", "exit 101"]
        );
        assert_eq!(
            says(failed(1, &[("tests", "late"), ("lint", "")])),
            ["1st", "failed", "tests, lint"]
        );
        assert_eq!(
            says(checks(ChecksState::Passed, 3, &[])),
            ["1st", "passed", "3 checks"]
        );
    }
}
