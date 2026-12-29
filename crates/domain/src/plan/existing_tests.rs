//! Which tests from before the run a plan changes, step by step ([`ExistingTests`]).
//!
//! Such a test is what tells a person that the rest still works, so a card says before the yes that
//! a step changes one.
//!
//! A step also proves itself, and its proof often goes in a file of tests that was there. That
//! changes no test, and nothing in the plan tells it from a proof that does. So the one a step
//! writes for itself is left to the review, which answers for it once it is written. The one that
//! another step of the workflow wrote ahead can be read: it only adds while every line the file had
//! is still in it, in the same order.

use std::collections::BTreeMap;

use super::{PlanDocument, PlanStep};
use crate::document::{SpecDocument, SpecFile};
use crate::id::TaskId;
use crate::outside_plan::untold_by_a_step;

/// The tests from before the run that each step of a plan changes.
///
/// Not [`ChangedTest`](super::difference::ChangedTest), which is one that the work did change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExistingTests(BTreeMap<TaskId, Vec<String>>);

impl ExistingTests {
    /// `ahead` are the proofs another step of the workflow wrote. `is_there` says whether the run
    /// found a test at a path, and `said` what that test said, `None` when nobody can read it.
    #[must_use]
    pub fn changed_by(
        plan: &PlanDocument,
        ahead: Option<&SpecDocument>,
        is_there: impl Fn(&str) -> bool,
        said: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let steps = plan.steps.iter().map(|step| {
            let ahead = ahead.and_then(|ahead| ahead.tasks.get(&step.id));
            let ahead = ahead.map_or(&[][..], |ahead| &ahead.files);
            let mut tests = written_by(step, ahead);
            tests.retain(|path| {
                is_there(path)
                    && match ahead.iter().find(|file| file.path == *path) {
                        Some(now) => {
                            !said(path).is_some_and(|was| keeps_every_line(&was, &now.content))
                        }
                        None => !step.proof_files().any(|proof| proof == *path),
                    }
            });
            let tests = tests.into_iter().map(str::to_owned);
            (step.id.clone(), tests.collect::<Vec<_>>())
        });
        Self(steps.filter(|(_, tests)| !tests.is_empty()).collect())
    }

    /// The ones `step` changes, in the order its plan names them.
    #[must_use]
    pub fn of(&self, step: &TaskId) -> &[String] {
        self.0.get(step).map_or(&[], Vec::as_slice)
    }
}

/// Every place `step` writes in, each once.
fn written_by<'a>(step: &'a PlanStep, ahead: &'a [SpecFile]) -> Vec<&'a str> {
    let told = step.changes.iter().map(|change| change.at.as_str());
    let ahead = ahead.iter().map(|file| file.path.as_str());
    let mut places = Vec::new();
    for place in told.chain(untold_by_a_step(step)).chain(ahead) {
        if !places.contains(&place) {
            places.push(place);
        }
    }
    places
}

/// Whether `now` only adds lines to `was`. Blank lines, and blank space where a line ends, check
/// nothing.
fn keeps_every_line(was: &str, now: &str) -> bool {
    let mut now = now.lines().map(str::trim_end);
    let mut was = was.lines().map(str::trim_end);
    was.all(|line| line.is_empty() || now.any(|new| new == line))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_text_keeps_another_one_while_no_line_of_it_is_gone() {
        let was = "one\n\n  two\nthree\n";
        for (now, keeps) in [
            ("one\n  two\nthree\nfour\n", true),
            ("zero\none\n  two\n  and a half\nthree", true),
            ("one \r\n\r\n  two\r\nthree\r\n", true),
            ("one\n  two\n", false),
            ("one\n  2\nthree\n", false),
            ("  two\none\nthree\n", false),
            ("", false),
        ] {
            assert_eq!(keeps_every_line(was, now), keeps, "{now:?}");
        }
    }

    /// A plan of one step that writes in four tests from before the run and a new one: it tells
    /// the change of the first, only names the second, and proves itself with the others.
    #[test]
    fn a_proof_is_told_as_a_change_only_when_it_can_be_read() {
        let mut plan = serde_json::to_value(PlanDocument::example()).unwrap();
        plan["steps"] = json!([{
            "id": "cap", "title": "Cap it", "does": "It caps it.", "takes": "5m",
            "scope": ["src/**", "tests/named", "tests/own", "tests/adds", "tests/changes", "tests/new"],
            "criteria": [{ "cmd": "check", "proves": "It is capped", "proof": ["tests/own"] }],
            "changes": [
                { "at": "tests/told", "what": "It expects 30" },
                { "at": "tests/own", "what": "It expects 30" },
                { "at": "tests/adds", "what": "One more" },
            ],
        }]);
        let plan: PlanDocument = serde_json::from_value(plan).unwrap();
        let step = &plan.steps[0].id;
        let file = |path: &str, content: &str| json!({ "path": path, "content": content });
        let ahead = json!({ "tasks": { "cap": { "tests": [], "files": [
            file("tests/adds", "expects 512\nexpects 30\n"),
            file("tests/changes", "expects 30\n"),
            file("tests/new", "expects 30\n"),
        ] } } });
        let ahead: SpecDocument = serde_json::from_value(ahead).unwrap();
        let is_there = |path: &str| path.starts_with("tests/") && path != "tests/new";
        let changed = |ahead: Option<&SpecDocument>, said: Option<&str>| {
            let said = |_: &str| said.map(str::to_owned);
            let tests = ExistingTests::changed_by(&plan, ahead, is_there, said);
            tests.of(step).join(" ")
        };
        assert_eq!(
            changed(Some(&ahead), Some("expects 512\n")),
            "tests/told tests/named tests/changes"
        );
        assert_eq!(
            changed(Some(&ahead), None),
            "tests/told tests/adds tests/named tests/changes",
            "one that nobody can read may have lost a line"
        );
        assert_eq!(
            changed(None, Some("expects 512\n")),
            "tests/told tests/adds tests/named tests/changes"
        );
    }
}
