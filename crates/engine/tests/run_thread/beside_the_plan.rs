//! What a run says it did beside the plan somebody approved, and what the review answers for each
//! test that changed: on the card, in the question that ships the change, in the pull request, and
//! long after its branch is gone. Which file belongs to whom is the domain's, and its own tests
//! hold it; these hold that a real run gives it the change, the words and the answers.

use serde_json::json;
use yunta_domain::event::{EventBody, RunStatus};
use yunta_domain::id::RunId;
use yunta_domain::plan::card::{PlanBlockBody, PlanEvidence, PlanTarget, StepRow};
use yunta_engine::notes::AnswerDraft;
use yunta_forge::port::ForgePort as _;
use yunta_protocol::thread::{DecisionState, RunThread, ThreadEntryBody};
use yunta_providers::port::SessionFailureCause;

use crate::building::{plays, step, BUILT};
use crate::cast::{says, writes, Act, Scene, Script};
use crate::plans::last_plan;
use crate::project::{reader, steps, Project, GUIDE};
use crate::stories::{
    agrees, beside, changes_test, does_not_agree, BESIDE, BESIDE_IT, REQUEST, TWO_BY_ITSELF,
};

/// A plan, its review and a last look that can ask for either again.
const REVIEWED: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  plan: { kind: agent, permissions: read, prompt: "Plan it.", outputs: { tasks: tasks } }
  work: { kind: tasks, after: [plan], plan: nodes.plan.tasks, prompt: Build one step. }
  how:
    kind: gate
    after: [work]
    ask: always
    message: Review it?
    options: [{ id: yes, label: Review it }, { id: no, label: Go on without }]
  review: { kind: agent, permissions: read, after: [how], when: 'gates.how == "yes"', context: [changes], prompt: Look at it. }
  ship:
    kind: gate
    after: [review]
    ask: always
    message: Ship it?
    shows: [changes, findings]
    options: [{ id: ship, label: Ship it }, { id: again, label: Look again, to: review }]
"#;

pub fn project(workflow: &str, script: Script) -> Project {
    let mut at = Project::with(&[("beside", workflow)], script);
    for (path, text) in BESIDE_IT {
        at.has_file(path, text);
    }
    at.says_outside_plan(TWO_BY_ITSELF, None);
    at
}

/// The two agents that review [`beside`], each by the command it stays in.
const REVIEWERS: [&str; 2] = ["review", "second review"];

/// Runs [`beside`] up to the review, whose agents stay at work. Each step asks somebody for its
/// third file: the first one gets it and the second does without.
pub async fn is_reviewed(at: &mut Project) -> RunId {
    let run = at.runs("beside", Some(REQUEST)).await;
    at.answers(&run, "approve").await;
    for reviewer in REVIEWERS {
        at.cast.hold(reviewer);
    }
    builds(at, &run).await;
    for reviewer in REVIEWERS {
        at.is_there(reviewer).await;
    }
    run
}

/// Lets both go on, up to the question that ships the change.
pub async fn is_to_ship(at: &mut Project) {
    for reviewer in REVIEWERS {
        at.cast.let_go(reviewer);
    }
    at.settles().await;
}

/// Answers what the two steps ask.
pub async fn builds(at: &mut Project, run: &RunId) {
    at.settles().await;
    at.answers(run, "allow").await;
    at.settles().await;
    at.answers(run, "without").await;
}

/// Each thing that differs, as its row says it, with the file its change opens.
fn differs(thread: &RunThread) -> Vec<String> {
    let mut blocks = last_plan(thread).0.blocks.iter();
    let rows = blocks.find_map(|block| match &block.body {
        PlanBlockBody::Differs { rows } => Some(rows),
        _ => None,
    });
    let rows = rows.into_iter().flatten().map(|row| {
        let opens = match &row.link.to {
            PlanTarget::Evidence {
                evidence: PlanEvidence::Change { path },
            } => path,
            other => panic!("it opens {other:?}"),
        };
        format!("{}. {} [{opens}]", row.what, row.why)
    });
    rows.collect()
}

/// What the row of each step says it did besides.
fn also(thread: &RunThread) -> Vec<Vec<String>> {
    let rows = steps(last_plan(thread).0).rows.iter();
    let also = rows.filter_map(|row| match row {
        StepRow::Step(line) => Some(line.also.clone()),
        _ => None,
    });
    also.collect()
}

/// What the open question warns of, and the file its words open.
fn warns(thread: &RunThread) -> Option<(String, String)> {
    let mut entries = thread.entries.iter().rev();
    entries.find_map(|entry| match &entry.body {
        ThreadEntryBody::Decision {
            not_in_the_plan: Some(files),
            state: DecisionState::Open { .. },
            ..
        } => Some((files.says.clone(), files.opens.clone())),
        _ => None,
    })
}

fn answers(at: &Project, run: &RunId) -> Vec<(String, bool, bool)> {
    let events = at.engine.events_for_run(run).unwrap().into_iter();
    let answers = events.filter_map(|event| match event.body {
        EventBody::TestAnswered {
            path,
            agrees,
            finding,
            ..
        } => Some((path, agrees, finding.is_some())),
        _ => None,
    });
    answers.collect()
}

fn findings(at: &Project, run: &RunId) -> Vec<String> {
    let events = at.engine.events_for_run(run).unwrap().into_iter();
    let posted = events.filter_map(|event| match event.body {
        EventBody::FindingPosted { title, .. } => Some(title),
        _ => None,
    });
    posted.collect()
}

/// The words are for whoever approved the plan, so they are all here, in the order they are read.
///
/// Reached by: `crates/domain/src/plan/difference.rs`, `crates/domain/src/outside_plan/record.rs`,
/// `crates/engine/src/thread.rs`, `crates/engine/src/engine.rs`,
/// `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/judge.rs`
#[tokio::test]
async fn a_run_says_what_it_did_beside_its_plan_wherever_it_is_read() {
    let mut at = project(BESIDE, beside);
    let run = is_reviewed(&mut at).await;
    let reviewing = at.thread(&run);
    assert_eq!(
        also(&reviewing),
        [
            vec![
                "Also changed `README.md`, which you allowed",
                "Also added `docs/limits.md`, not in the plan",
                "Also changed `tests/waits.sh`, an existing test",
            ],
            vec![
                "Did without `ci/test.sh`, as you said",
                "Also changed `src/attempt.rs`, not in the plan",
                "Also removed `tests/doubling.sh`, an existing test",
            ],
        ]
    );
    let gone =
        "Step 2 removed an existing test. `tests/doubling.sh` expected each wait to be twice \
                the last one. Past the cap no wait doubles.";
    let changed = "Step 1 changed an existing test. `tests/waits.sh` expected the tenth try after \
                   512 seconds.";
    assert_eq!(
        differs(&reviewing),
        [
            format!("{gone} The review has not looked at it yet. [tests/doubling.sh]"),
            format!("{changed} Now it expects 30. The review has not looked at it yet. [tests/waits.sh]"),
            "Step 1 also changed `README.md`. It names the longest wait. You allowed it. [README.md]".into(),
            "Step 1 also added `docs/limits.md`. The guide links to it. [docs/limits.md]".into(),
            "Step 2 also changed `src/attempt.rs`. Attempt 64 overflows before the cap. [src/attempt.rs]".into(),
        ]
    );

    is_to_ship(&mut at).await;
    let to_ship = at.thread(&run);
    let expected = [
        format!("{gone} The review does not agree: Nothing checks the short waits now. [tests/doubling.sh]"),
        format!("{changed} Now it expects the sixth to wait as long. Fix findings also changed it: the cap starts at the sixth try. It changed again after the review. [tests/waits.sh]"),
        "Step 1 also changed `README.md`. It names the longest wait. You allowed it. [README.md]".into(),
        "Step 1 also added `docs/limits.md`. The guide links to it. Fix findings also changed it: the number was wrong. [docs/limits.md]".into(),
        "Step 2 also changed `src/attempt.rs`. Attempt 64 overflows before the cap. [src/attempt.rs]".into(),
        "Fix findings also removed `docs/old-waits.md`. The guide has all of it. [docs/old-waits.md]".into(),
    ];
    assert_eq!(differs(&to_ship), expected);
    let caution = "Six files were not in the plan. Two are existing tests.";
    let opens = "tests/doubling.sh".to_owned();
    assert_eq!(warns(&to_ship), Some((caution.to_owned(), opens)));
    // Who answers from a terminal or a tool reads the same in the decision.
    let nothing = AnswerDraft::default();
    let ana = reader("ana", true);
    let decision = at.open(&run).decision;
    let view = (at.engine).get_decision_for_reader(&run, &decision, &nothing, &ana);
    let detail = view.unwrap().detail.unwrap();
    assert!(detail.ends_with(caution), "{detail}");
    // Ben did not answer, so he reads who did.
    let read_by_ben = differs(&at.read(&run, "ben", true));
    assert_eq!(
        read_by_ben[2],
        expected[2].replace("You allowed", "Ana allowed")
    );

    at.answers(&run, "ship").await;
    at.settles().await;
    let done = at.view(&run);
    assert_eq!(done.status, RunStatus::Finished);
    let body = at.forge.get_pull_request(done.pull_request.unwrap().number);
    let body = body.unwrap().body;
    let told = body.split_once("Not in the plan:\n\n").expect(&body).1;
    let told: Vec<&str> = told
        .lines()
        .take_while(|line| line.starts_with('-'))
        .collect();
    assert_eq!(told.len(), 6, "{body}");
    assert_eq!(
        told[0],
        "- Step 2 removed an existing test. `tests/doubling.sh` expected each wait to be twice the \
         last one. Past the cap no wait doubles. The review does not agree: Nothing checks the \
         short waits now."
    );
    assert!(!body.contains("You allowed"), "{body}");
}

/// It answers for one of the two tests it owes, and for the other once it is told.
fn skips_a_test(scene: &Scene<'_>) -> Vec<Act> {
    if !scene.is_told("Look at it.") {
        return changes_two_tests(scene);
    }
    if scene.is_told("Closing judgment refused") {
        return vec![
            does_not_agree(
                "tests/doubling.sh",
                "It checked the short waits.",
                "A lost test",
            ),
            // Said twice, it is still one finding.
            does_not_agree("tests/doubling.sh", "It is the only one.", "A lost test"),
        ];
    }
    vec![
        Act::IsRefused(
            "answer_test",
            json!({ "path": "tests/doubling.sh", "agrees": false, "says": "It checked them." }),
            "finding",
        ),
        Act::IsRefused(
            "answer_test",
            json!({ "path": "src/retry.rs", "agrees": true, "says": "It is fine." }),
            "tests/waits.sh",
        ),
        agrees("tests/waits.sh", "The plan asks for it."),
        says("All is well."),
    ]
}

/// The plan names one of the two tests by its path, and the other is outside of it.
fn changes_two_tests(scene: &Scene<'_>) -> Vec<Act> {
    let mut first = step("a", &[]);
    first["scope"] = json!(["src/a.txt", "tests/waits.sh"]);
    let waits = json!({ "at": "tests/waits.sh", "what": "Expect 30 seconds" });
    first["changes"].as_array_mut().unwrap().push(waits);
    plays(scene, vec![first], |_| {
        Some(vec![
            changes_test(
                "tests/doubling.sh",
                "each wait to double",
                None,
                "None does.",
            ),
            Act::Writes("tests/doubling.sh", None),
            writes("tests/waits.sh", "# 30 seconds.\n"),
            writes("src/a.txt", "done\n"),
        ])
    })
}

/// A test the plan names is answered for as any other: the plan says what changes and the review
/// whether that is what happened.
///
/// Reached by: `crates/engine/src/owed_tests.rs`, `crates/engine/src/exec_loop/closing.rs`,
/// `crates/engine/src/exec_loop/prompt.rs`, `crates/engine/src/tools/session_handler.rs`
#[tokio::test]
async fn a_review_that_skips_a_test_hears_which_and_goes_on_in_its_session() {
    let mut at = project(REVIEWED, skips_a_test);
    let run = at.runs("beside", None).await;
    at.answers(&run, "yes").await;
    at.settles().await;
    assert_eq!(at.open(&run).node.as_str(), "ship");

    let asked = at.cast.told("### Tests from before the run");
    let listed: Vec<&str> = asked[0]
        .lines()
        .filter(|line| line.starts_with("- `tests/"))
        .collect();
    assert_eq!(
        listed,
        [
            "- `tests/doubling.sh`: Step 1 removed it. Expected: each wait to double. Why: None does.",
            "- `tests/waits.sh`: Step 1 changed it. Why: Expect 30 seconds.",
        ]
    );
    let refused = at.cast.told("Closing judgment refused");
    assert_eq!(refused.len(), 1, "{refused:#?}");
    assert!(refused[0].contains("(`tests-owed`)"), "{}", refused[0]);
    assert!(
        refused[0].contains("- `tests/doubling.sh`: "),
        "{}",
        refused[0]
    );
    assert!(
        !refused[0].contains("- `tests/waits.sh`: "),
        "{}",
        refused[0]
    );
    let sessions = at.engine.events_for_run(&run).unwrap().into_iter();
    let of_the_review = sessions.filter(|event| {
        matches!(&event.body, EventBody::SessionOpened { node, .. } if node.as_str() == "review")
    });
    assert_eq!(of_the_review.count(), 1, "it goes on in the same session");

    let gone = "tests/doubling.sh".to_owned();
    let waits = "tests/waits.sh".to_owned();
    let said = [
        (waits, true, false),
        (gone.clone(), false, true),
        (gone, false, true),
    ];
    assert_eq!(answers(&at, &run), said);
    assert_eq!(findings(&at, &run), ["A lost test"]);
    // Only what is outside of the plan differs from it.
    let told = differs(&at.thread(&run));
    let words =
        "Step 1 removed an existing test. `tests/doubling.sh` expected each wait to double. \
                 None does. The review does not agree: It is the only one. [tests/doubling.sh]";
    assert_eq!(told, [words]);
}

/// An answer is of what the test held then. The next visit of the review owes the ones that
/// changed since, and not the others.
///
/// Reached by: `crates/engine/src/owed_tests.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_test_that_changes_after_the_review_is_owed_again() {
    let mut at = project(BESIDE, beside);
    let run = is_reviewed(&mut at).await;
    is_to_ship(&mut at).await;
    let of_waits = |told: &[String]| {
        let row = told.iter().find(|row| row.contains("`tests/waits.sh`"));
        row.expect("the test").clone()
    };
    let before = of_waits(&differs(&at.thread(&run)));
    assert!(
        before.contains("It changed again after the review."),
        "{before}"
    );
    let first = at.cast.told("### Tests from before the run").len();

    for reviewer in REVIEWERS {
        at.cast.hold(reviewer);
    }
    at.answers(&run, "again").await;
    for reviewer in REVIEWERS {
        at.is_there(reviewer).await;
    }
    let asked = at.cast.told("### Tests from before the run");
    let again = asked[first..].iter().map(|told| {
        let list = told
            .lines()
            .filter_map(|line| line.strip_prefix("- `tests/"));
        list.filter_map(|line| line.split('`').next()).collect()
    });
    let again: Vec<Vec<&str>> = again.collect();
    assert!(!again.is_empty());
    assert!(again.iter().all(|owed| *owed == ["waits.sh"]), "{again:?}");
    let owes = "Step 1 and Fix findings changed it. Expected: the tenth try after 512 seconds. \
                Expects now: the sixth to wait as long. Why: The cap starts at the sixth try.";
    assert!(asked[first].contains(owes), "{}", asked[first]);
}

fn looks_or_fails(scene: &Scene<'_>) -> Vec<Act> {
    if scene.is_told("Look at it.") {
        let message = "It broke.".to_owned();
        return vec![Act::Fails(SessionFailureCause::ProtocolError { message })];
    }
    changes_two_tests(scene)
}

/// Whoever reads the card must not wait for a review that nobody will do.
///
/// Reached by: `crates/domain/src/outline.rs`, `crates/engine/src/thread.rs`
#[tokio::test]
async fn a_review_left_out_or_broken_is_not_one_to_come() {
    // Left out by a person, and broken in the middle.
    for answer in ["no", "yes"] {
        let mut at = project(REVIEWED, looks_or_fails);
        let run = at.runs("beside", None).await;
        let waits = differs(&at.thread(&run));
        assert!(
            waits[0].contains("The review has not looked at it yet."),
            "{waits:?}"
        );
        at.answers(&run, answer).await;
        at.settles().await;
        let told = differs(&at.thread(&run));
        let nobody = "No review looked at it.";
        assert!(told[0].contains(nobody), "{answer}: {told:?}");
    }
}

const LONG_TEST: &str = "# The first try waits 1 second.\n# The second try waits 2 seconds.\n\
                         # The third try waits 4 seconds.\n# The fourth try waits 8 seconds.\n";

/// The first step moves a test and touches the guide; the second puts the guide back and takes
/// away a file that the first one added.
fn moves_and_puts_back(scene: &Scene<'_>) -> Vec<Act> {
    let moved = json!({
        "files": [
            { "path": "tests/old.sh", "expected": "the fourth try after 8 seconds",
              "expects": "9" },
            "tests/new.sh",
        ],
        "why": "It is about new waits.",
    });
    plays(scene, vec![step("a", &[]), step("b", &["a"])], |id| {
        Some(match id {
            "a" => vec![
                Act::Calls("go_outside_plan", moved),
                Act::NeedsFile("docs/webhooks.md", "The guide says it too."),
                Act::NeedsFile("notes/a.md", "A place to think."),
                Act::Writes("tests/old.sh", None),
                writes("tests/new.sh", &LONG_TEST.replace("8 seconds", "9 seconds")),
                writes("docs/webhooks.md", "Nothing.\n"),
                writes("notes/a.md", "Nothing yet.\n"),
                writes("src/a.txt", "done\n"),
            ],
            _ => vec![
                Act::NeedsFile("docs/webhooks.md", "It has to stay as it was."),
                Act::NeedsFile("notes/a.md", "Nobody needs it."),
                writes("docs/webhooks.md", GUIDE),
                Act::Writes("notes/a.md", None),
                writes("src/b.txt", "done\n"),
            ],
        })
    })
}

/// What differs once both steps are done.
const MOVED: &str = "Step 1 changed an existing test. `tests/new.sh` (was `tests/old.sh`) \
                     expected the fourth try after 8 seconds. Now it expects 9. No review looked \
                     at it. [tests/new.sh]";

async fn has_moved_a_test() -> (Project, RunId) {
    let mut at = Project::with(&[("built", BUILT)], moves_and_puts_back);
    at.has_file("tests/old.sh", LONG_TEST);
    at.says_outside_plan("permissions: { outside_plan: go_on }", None);
    let run = at.runs("built", None).await;
    assert_eq!(at.view(&run).status, RunStatus::Finished);
    (at, run)
}

/// Git says what became of each file, and only once the plan is built: a file somebody put back is
/// not a change, and a test that moved is not a test that is gone.
///
/// Reached by: `crates/workspace/src/git.rs`, `crates/domain/src/run_change.rs`,
/// `crates/engine/src/changes.rs`
#[tokio::test]
async fn a_test_that_moved_has_both_names_and_a_file_put_back_is_not_told() {
    let (at, run) = has_moved_a_test().await;
    assert_eq!(differs(&at.thread(&run)), [MOVED]);
}

/// The receipt is what stays of a run: git forgets the branch and its commits, and with them what
/// tells a file that moved or was put back from what a step asked for.
///
/// Reached by: `crates/engine/src/changes.rs`, `crates/engine/src/thread/beside.rs`
#[tokio::test]
async fn a_finished_run_says_the_same_once_its_commits_are_gone() {
    let (mut at, run) = has_moved_a_test().await;
    let head = at.view(&run).head_commit;
    at.forgets_its_branches();
    assert!(!at.has_commit(&head));
    at.restarts();
    assert_eq!(differs(&at.thread(&run)), [MOVED]);
}

fn renames_a_file_the_plan_names(scene: &Scene<'_>) -> Vec<Act> {
    let mut first = step("a", &[]);
    first["scope"] = json!(["src/a.txt", "docs/old.md", "docs/new.md"]);
    first["changes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"at": "docs/old.md", "what": "Move the note"}));
    plays(scene, vec![first], |_| {
        Some(vec![
            Act::Writes("docs/old.md", None),
            writes("docs/new.md", LONG_TEST),
            writes("src/a.txt", "done\n"),
        ])
    })
}

/// `What it touches` of the last plan of a finished run, a row in a line.
fn touched(at: &Project, run: &RunId) -> Vec<String> {
    assert_eq!(at.view(run).status, RunStatus::Finished);
    let thread = at.thread(run);
    let (_, document) = last_plan(&thread);
    let card = at.engine.run_plan(run, document, &reader("ana", true));
    let rows = card.unwrap().panes.touches.rows.into_iter();
    rows.map(|row| format!("{} {}", row.says, row.what))
        .collect()
}

/// The plan tells of the file at the name it had, and lets its step write at the other one.
///
/// Reached by: `crates/domain/src/plan/telling/panes.rs`, `crates/domain/src/plan/difference.rs`,
/// `crates/domain/src/run_change.rs`
#[tokio::test]
async fn a_file_that_moved_is_told_at_both_of_its_names() {
    let mut at = Project::with(&[("built", BUILT)], renames_a_file_the_plan_names);
    at.has_file("docs/old.md", LONG_TEST);
    let run = at.runs("built", None).await;
    assert_eq!(
        touched(&at, &run),
        [
            "added src/a.txt",
            "removed docs/old.md",
            "added docs/new.md"
        ]
    );
    assert!(differs(&at.thread(&run)).is_empty());
}

fn finds_it_done(scene: &Scene<'_>) -> Vec<Act> {
    let mut first = step("a", &[]);
    first["criteria"][0]["guard"] = json!(true);
    first["unproven"] = json!("The check held before the step.");
    plays(scene, vec![first], |_| Some(vec![says("It says done.")]))
}

/// Reached by: `crates/engine/src/changes.rs`, `crates/domain/src/plan/telling/panes.rs`
#[tokio::test]
async fn a_plan_built_with_no_commit_says_that_its_file_did_not_change() {
    let mut at = Project::with(&[("built", BUILT)], finds_it_done);
    at.has_file("src/a.txt", "done\n");
    let run = at.runs("built", None).await;
    assert_eq!(touched(&at, &run), ["not changed src/a.txt"]);
}

fn asks_once_without_editing_then_edits(scene: &Scene<'_>) -> Vec<Act> {
    plays(scene, vec![step("a", &[]), step("b", &["a"])], |id| {
        let mut acts = vec![writes(crate::building::file_of(id), "done\n")];
        if id == "a" {
            acts.push(Act::NeedsFile("docs/webhooks.md", "It might need a note."));
        } else {
            acts.extend([
                Act::NeedsFile("docs/webhooks.md", "Name the new setting."),
                writes("docs/webhooks.md", "The new setting.\n"),
            ]);
        }
        Some(acts)
    })
}

/// Both ask for the file, and only the second one changes it.
///
/// Reached by: `crates/domain/src/plan/difference.rs`, `crates/engine/src/exec_loop/closing.rs`
#[tokio::test]
async fn a_file_is_of_the_step_that_changed_it() {
    let mut at = Project::with(&[("built", BUILT)], asks_once_without_editing_then_edits);
    at.says_outside_plan("permissions: { outside_plan: go_on }", None);
    let run = at.runs("built", None).await;
    assert_eq!(
        differs(&at.thread(&run)),
        ["Step 2 also changed `docs/webhooks.md`. Name the new setting. [docs/webhooks.md]"]
    );
}

/// The second step fits by itself, and with the first one only once a note says how.
fn mends_where_they_meet(scene: &Scene<'_>) -> Vec<Act> {
    // A turn that mends goes on in the session of its step, and does not say again which one.
    if scene.is_told("Integration failed") {
        return vec![writes("notes/fit.md", "Read both.\n"), says("They fit.")];
    }
    let mut second = step("b", &[]);
    let fits = "grep -q done src/b.txt && { [ ! -f src/a.txt ] || [ -f notes/fit.md ]; }";
    second["criteria"][0]["cmd"] = json!(fits);
    plays(scene, vec![step("a", &[]), second], |_| None)
}

/// What it takes to put two steps together is the work of neither, and where a step may go outside
/// its plan nobody has to say why. The card still tells it, with no reason in place of a made-up
/// one.
///
/// Reached by: `crates/engine/src/exec_loop/integration.rs`, `crates/engine/src/outside.rs`
#[tokio::test]
async fn a_repair_where_two_steps_meet_is_of_the_integration() {
    let mut at = Project::with(&[("built", BUILT)], mends_where_they_meet);
    at.says_outside_plan("permissions: { outside_plan: go_on }", None);
    at.cast.hold("b");
    let run = at.starts("built", None).await;
    at.lands(&run, "a").await;
    at.cast.let_go("b");
    at.settles().await;
    assert_eq!(at.view(&run).status, RunStatus::Finished);
    assert_eq!(at.cast.told("Integration failed").len(), 1);
    assert_eq!(
        differs(&at.thread(&run)),
        ["The integration also added `notes/fit.md`. It did not say why. [notes/fit.md]"]
    );
}
