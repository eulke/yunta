//! What a review owes for the tests that were there before the run: an answer for each one that
//! changed or is gone.
//!
//! A test is what tells a person whether the rest still works, and a run changes one without
//! asking them. So whoever reviews the change says of each test whether it had to change, and the
//! engine holds the review to it as it holds a session to the notes of a person: the prompt lists
//! them, the tool takes an answer for each, and the closing refuses a review that skipped one.
//!
//! An answer is for what the test held when the reviewer looked at it. A test that changes again
//! is owed again, by the next visit of the review. Each reviewer of a step answers for all of them.

use yunta_domain::event::{Event, EventBody};
use yunta_domain::id::{FindingId, NodePath, RunnerName, SessionId};
use yunta_domain::plan::difference::ChangedTest;
use yunta_domain::run_change::TestContent;

/// Who answers: a step of the workflow, or one of its reviewers when it has several.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reviewer {
    pub(crate) node: NodePath,
    pub(crate) role: Option<RunnerName>,
}

/// One answer of a reviewer.
struct Answer<'a> {
    names: &'a str,
    holds: Option<&'a str>,
    finding: Option<&'a FindingId>,
}

impl Reviewer {
    /// The one that works in `session`.
    pub(crate) fn of(session: &SessionId, node: &NodePath, events: &[Event]) -> Self {
        Self {
            node: node.clone(),
            role: role_of(session, events),
        }
    }

    /// Those of `tests` that they said nothing of, as each test is now.
    pub(crate) fn owes(&self, tests: &[ChangedTest], events: &[Event]) -> Vec<ChangedTest> {
        let answers = self.answers(events);
        let is_owed = |test: &&ChangedTest| {
            !answers
                .iter()
                .any(|answer| test.goes_by(answer.names) && answer.holds == test.holds.name())
        };
        tests.iter().filter(is_owed).cloned().collect()
    }

    /// The finding they left the last time they disagreed about `test`, while it is open.
    pub(crate) fn finding_about(&self, test: &ChangedTest, events: &[Event]) -> Option<FindingId> {
        let answers = self.answers(events);
        let answers = answers.iter().rev();
        let mut about = answers.filter(|answer| test.goes_by(answer.names));
        let finding = about.find_map(|answer| answer.finding)?;
        let is_closed = events.iter().any(|event| {
            matches!(
                &event.body,
                EventBody::FindingSettled { id, .. } | EventBody::FindingWithdrawn { id, .. }
                    if id == finding
            )
        });
        (!is_closed).then(|| finding.clone())
    }

    fn answers<'e>(&self, events: &'e [Event]) -> Vec<Answer<'e>> {
        let answers = events.iter().filter_map(|event| match &event.body {
            EventBody::TestAnswered {
                node,
                session,
                path,
                content,
                finding,
                ..
            } if *node == self.node && role_of(session, events) == self.role => Some(Answer {
                names: path,
                holds: content.as_deref(),
                finding: finding.as_ref(),
            }),
            _ => None,
        });
        answers.collect()
    }
}

fn role_of(session: &SessionId, events: &[Event]) -> Option<RunnerName> {
    events.iter().find_map(|event| match &event.body {
        EventBody::SessionOpened {
            session: opened,
            review_role,
            ..
        } if opened == session => review_role.clone(),
        _ => None,
    })
}

/// A line for each test, as the prompt and the closing list them.
pub(crate) fn listed(tests: &[ChangedTest]) -> String {
    let lines = tests.iter().map(|test| format!("- {}", said(test)));
    lines.collect::<Vec<_>>().join("\n")
}

/// `` `tests/retry.rs`: Step 2 changed it. Expected: 30. Expects now: 20. Why: The wait is
/// shorter. ``
fn said(test: &ChangedTest) -> String {
    let was = test.was.as_ref().map(|was| format!(" (was `{was}`)"));
    let verb = if test.holds != TestContent::Gone {
        "changed"
    } else {
        "removed"
    };
    let mut says = format!(
        "`{}`{}: {} {verb} it.",
        test.path,
        was.unwrap_or_default(),
        test.by.join(" and ")
    );
    let words = [
        ("Expected", &test.expected),
        ("Expects now", &test.expects),
        ("Why", &test.why),
    ];
    for (name, words) in words {
        if let Some(words) = words {
            let words = words.trim().trim_end_matches('.');
            says.push_str(&format!(" {name}: {words}."));
        }
    }
    if test.expected.is_none() && test.why.is_none() {
        says.push_str(" Nobody said why.");
    }
    says
}

/// What the prompt of a review says of the tests it owes. Empty when it owes none.
pub(crate) fn section(tests: &[ChangedTest]) -> String {
    if tests.is_empty() {
        return String::new();
    }
    format!(
        "\n### Tests from before the run (answer each via `answer_test`)\n\
         These tests were there before the run, and it changed or removed them. Look at each one \
         and say whether it is what the plan asks for, or whether it was changed so that a check \
         passes.\n{}\n\
         A test inside a source file is not in this list, because its path does not tell it. When \
         the change touches one that the plan does not ask to change, post a finding that names \
         it.\n",
        listed(tests)
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use serde_json::{json, Value};
    use yunta_domain::event::Actor;
    use yunta_domain::id::{Digest, RunId, Seq, Timestamp};
    use yunta_domain::launch::SessionLaunch;

    use super::*;

    const ONE: &str = "01J8Z7Q3F5K9M2N4P6R8T0V1W3";
    const OTHER: &str = "01J8Z7Q3F5K9M2N4P6R8T0V1W4";
    /// The first one again, in a session of a later visit.
    const LATER: &str = "01J8Z7Q3F5K9M2N4P6R8T0V1W5";

    fn test(path: &str, holds: Option<&str>) -> ChangedTest {
        ChangedTest {
            path: path.to_owned(),
            was: None,
            holds: holds.map_or(TestContent::Gone, |text| {
                TestContent::Holds(Digest::of_bytes(text.as_bytes()).to_string())
            }),
            by: vec!["Step 1".to_owned()],
            expected: None,
            expects: None,
            why: None,
        }
    }

    /// Two reviewers of `review` at work at once.
    struct Log(Vec<Event>);

    impl Log {
        fn new() -> Self {
            let mut log = Self(Vec::new());
            for (session, role) in [(ONE, "deep"), (OTHER, "quick"), (LATER, "deep")] {
                log.says(json!({
                    "kind": "session_opened", "session": session, "node": "review", "visit": 1,
                    "provider": "claude", "model": "auto", "review_role": role,
                    "launch": SessionLaunch::example(),
                }));
            }
            log
        }

        fn says(&mut self, body: Value) {
            self.0.push(Event {
                run: RunId::example(),
                seq: Seq::new(self.0.len() as u64 + 1).unwrap(),
                at: Timestamp::from_millis(0),
                actor: Actor::engine(),
                body: serde_json::from_value(body).unwrap(),
            });
        }

        fn answers(&mut self, session: &str, about: &ChangedTest, finding: Option<&str>) {
            self.says(json!({
                "kind": "test_answered", "node": "review", "visit": 1, "session": session,
                "path": about.path, "content": about.holds.name(), "agrees": finding.is_none(),
                "says": "I read it.", "finding": finding,
            }));
        }

        fn owes(&self, session: &str, tests: &[ChangedTest]) -> Vec<String> {
            let owed = self.reviewer(session).owes(tests, &self.0);
            owed.into_iter().map(|test| test.path).collect()
        }

        fn reviewer(&self, session: &str) -> Reviewer {
            let session = SessionId::parse(session).unwrap();
            Reviewer::of(&session, &NodePath::parse("review").unwrap(), &self.0)
        }
    }

    #[test]
    fn each_reviewer_owes_each_test_until_it_changes_again() {
        let nothing: [&str; 0] = [];
        let mut log = Log::new();
        let (kept, gone) = (test("tests/a.rs", Some("30")), test("tests/b.rs", None));
        let both = [kept.clone(), gone.clone()];
        log.answers(ONE, &kept, None);
        log.answers(ONE, &gone, None);
        assert_eq!(log.owes(ONE, &both), nothing);
        assert_eq!(log.owes(LATER, &both), nothing, "it is the same reviewer");
        assert_eq!(log.owes(OTHER, &both), ["tests/a.rs", "tests/b.rs"]);

        let again = [
            test("tests/a.rs", Some("29")),
            test("tests/b.rs", Some("it is back")),
        ];
        assert_eq!(log.owes(ONE, &again), ["tests/a.rs", "tests/b.rs"]);
        // One that only moved holds what they read.
        let moved = ChangedTest {
            path: "tests/new.rs".to_owned(),
            was: Some("tests/a.rs".to_owned()),
            ..kept
        };
        assert_eq!(log.owes(ONE, &[moved]), nothing);
    }

    #[test]
    fn a_finding_about_a_test_is_theirs_until_somebody_closes_it() {
        let mut log = Log::new();
        let about = test("tests/a.rs", Some("30"));
        let finding = "01J8Z7Q3F5K9M2N4P6R8T0V1W6";
        log.answers(ONE, &about, Some(finding));
        let open = |log: &Log, session: &str| {
            let found = log.reviewer(session).finding_about(&about, &log.0);
            found.map(|finding| finding.to_string())
        };
        assert_eq!(open(&log, LATER).as_deref(), Some(finding));
        assert_eq!(open(&log, OTHER), None);
        let closes =
            json!({ "kind": "finding_withdrawn", "id": finding, "reason": "It is right." });
        log.says(closes);
        assert_eq!(open(&log, LATER), None);
    }

    #[test]
    fn a_line_says_who_changed_a_test_and_what_nobody_said() {
        let mut told = test("tests/new.rs", Some("30"));
        assert_eq!(
            listed(std::slice::from_ref(&told)),
            "- `tests/new.rs`: Step 1 changed it. Nobody said why."
        );
        told.was = Some("tests/old.rs".to_owned());
        told.by.push("Fix findings".to_owned());
        told.expected = Some("512 seconds.".to_owned());
        told.expects = Some("30".to_owned());
        told.why = Some("The plan caps it.".to_owned());
        assert_eq!(
            listed(&[told]),
            "- `tests/new.rs` (was `tests/old.rs`): Step 1 and Fix findings changed it. Expected: \
             512 seconds. Expects now: 30. Why: The plan caps it."
        );
        assert_eq!(section(&[]), "");
        let gone = section(&[test("tests/b.rs", None)]);
        assert!(
            gone.contains("- `tests/b.rs`: Step 1 removed it."),
            "{gone}"
        );
    }
}
