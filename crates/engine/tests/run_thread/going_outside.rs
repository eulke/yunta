//! A step at work that needs a file its plan does not name: it says why and goes on, or a person
//! answers and only that step waits, or it does without. Whatever it does, the log has the reason
//! before the work of the step goes in.
//!
//! The agents write in the worktree with no box around them, so an edit nobody asked about is one
//! that the box let through. [`Act::InTheBox`] is the one act that goes through it.

use serde_json::{json, Value};
use yunta_domain::event::{DecisionKind, EventBody, RunStatus};
use yunta_domain::id::RunId;
use yunta_domain::outside_plan::{AnsweredBy, OutsideAnswer, OutsideFile, TestWords};
use yunta_protocol::views::DecisionView;
use yunta_testkit::plans;

use crate::building::{comes, plays, says_done, step, BUILT};
use crate::cast::{answers_notes, says, submits, writes, Act, Scene};
use crate::outside_plan::read_by;
use crate::project::{Project, RETRY};
use crate::stories::ASKED_BEFORE;

/// Each step of [`BUILT`], and a file that its plan does not name.
const BESIDE: [(&str, &str); 10] = [
    ("a", "notes/a.md"),
    ("b", "notes/b.md"),
    ("c", "notes/c.md"),
    ("d", "notes/d.md"),
    ("e", "notes/e.md"),
    ("f", "notes/f.md"),
    ("g", "notes/g.md"),
    ("h", "notes/h.md"),
    ("i", "notes/i.md"),
    ("j", "notes/j.md"),
];

const WHY: &str = "The note says it too.";

/// One agent that builds a whole plan, and a look at the work that can ask for it again with the
/// same plan.
const AGAIN: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  plan: { kind: agent, permissions: read, prompt: "Plan it.", outputs: { tasks: tasks } }
  go:
    kind: gate
    after: [plan]
    ask: always
    shows: [nodes.plan.tasks]
    options: [{ id: go, label: Build it }, { id: adjust, label: Ask for changes, to: plan }]
  work: { kind: agent, permissions: edit, scope: [src/a.txt], after: [go], context: [nodes.plan.tasks], prompt: Build the plan. }
  look:
    kind: gate
    after: [work]
    ask: always
    shows: [changes]
    options:
      - { id: ship, label: Ship it }
      - { id: again, label: Build it again, to: work }
      - { id: adjust, label: Ask for changes, to: plan }
"#;

/// A step that writes anywhere comes after the plan is built, or is all there is.
const LAST_WORDS: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  plan: { kind: agent, permissions: read, prompt: "Plan it.", outputs: { tasks: tasks } }
  work: { kind: tasks, after: [plan], plan: nodes.plan.tasks, prompt: Build one step. }
  fix: { kind: agent, permissions: edit, scope: tree, after: [work], prompt: Fix what is left. }
"#;
const NO_PLAN: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  fix: { kind: agent, permissions: edit, scope: tree, prompt: Fix what is left. }
"#;

/// One session that plans and builds.
const ITS_OWN: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  fix: { kind: tasks, plan: self, prompt: Plan and fix it. }
"#;

fn says_outside_plan(at: &mut Project, choice: &str) {
    let line = format!("permissions: {{ outside_plan: {choice} }}");
    at.says_outside_plan(&line, None);
}

/// The files of a request, and the answer with who gave it.
type Request = (Vec<String>, Option<(OutsideAnswer, String)>);

/// What the steps asked for, a request at a time.
fn asked(at: &Project, run: &RunId) -> Vec<Request> {
    let mut asked = Vec::new();
    let mut open: Vec<(usize, Option<String>, String)> = Vec::new();
    for event in at.engine.events_for_run(run).unwrap() {
        match event.body {
            EventBody::OutsideAsked {
                decision,
                session,
                files,
                ..
            } => {
                let decision = decision.map(|decision| decision.to_string());
                open.push((asked.len(), decision, session.to_string()));
                let files = files.into_iter().map(|file| file.path).collect();
                asked.push((files, None));
            }
            EventBody::OutsideDecided {
                session,
                answer,
                by,
            } => {
                let of = open.iter().rposition(|(_, decision, from)| {
                    let is_the_question = match &by {
                        AnsweredBy::Rule => decision.is_none(),
                        AnsweredBy::Person { decision: asked } => {
                            decision.as_deref().is_none_or(|one| one == asked.as_str())
                        }
                    };
                    is_the_question && *from == session.to_string()
                });
                let (which, _, _) = open.remove(of.expect("an answer to a request"));
                let who = match by {
                    AnsweredBy::Rule => "rule",
                    AnsweredBy::Person { .. } => "person",
                };
                asked[which].1 = Some((answer, who.to_owned()));
            }
            _ => {}
        }
    }
    asked
}

fn one(file: &str, answer: OutsideAnswer, by: &str) -> Request {
    (vec![file.to_owned()], Some((answer, by.to_owned())))
}

/// The open question about files, as Ana reads it.
fn question_view(at: &Project, run: &RunId) -> DecisionView {
    assert_eq!(at.open(run).kind, DecisionKind::OutsidePlan);
    read_by("ana", at, run)
}

fn question(at: &Project, run: &RunId) -> String {
    question_view(at, run).question
}

/// What it offers, what goes forward first.
fn offers(at: &Project, run: &RunId) -> Vec<String> {
    let menu = question_view(at, run).menu.into_iter();
    menu.map(|entry| entry.label).collect()
}

/// Ten steps, and each of them takes one file.
fn each_takes_one(scene: &Scene<'_>) -> Vec<Act> {
    let steps = BESIDE.map(|(id, _)| step(id, &[])).to_vec();
    plays(scene, steps, |id| {
        let (_, beside) = BESIDE.into_iter().find(|(step, _)| *step == id)?;
        Some(vec![
            Act::NeedsFile(beside, WHY),
            writes(beside, "done\n"),
            writes(format!("src/{id}.txt").leak(), "done\n"),
        ])
    })
}

/// One step, which takes five.
fn one_takes_five(scene: &Scene<'_>) -> Vec<Act> {
    plays(scene, vec![step("a", &[])], |_| {
        if scene.is_told(ASKED_BEFORE) {
            return None;
        }
        let five = BESIDE.into_iter().take(5);
        Some(
            five.map(|(_, beside)| Act::NeedsFile(beside, WHY))
                .collect(),
        )
    })
}

/// Reached by: `crates/domain/src/outside_plan/leeway.rs`,
/// `crates/domain/src/outside_plan/record.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_count_is_of_the_files_that_one_step_took() {
    let mut at = Project::with(&[("built", BUILT)], each_takes_one);
    says_outside_plan(&mut at, "{ ask_after_files: 4 }");
    let run = at.runs("built", None).await;
    assert_eq!(at.view(&run).status, RunStatus::Finished);
    let mut took = asked(&at, &run);
    took.sort_by(|one, other| one.0.cmp(&other.0));
    let of_each = BESIDE.map(|(_, beside)| one(beside, OutsideAnswer::Allow, "rule"));
    assert_eq!(took, of_each);

    let mut at = Project::with(&[("built", BUILT)], one_takes_five);
    says_outside_plan(&mut at, "{ ask_after_files: 4 }");
    let run = at.runs("built", None).await;
    let took = asked(&at, &run);
    assert_eq!(took[..4], of_each[..4]);
    assert_eq!(took[4..], [(vec!["notes/e.md".to_owned()], None)]);
    assert_eq!(
        question(&at, &run),
        "Let step 1 change notes/e.md?\nThe note says it too."
    );
    // The answer starts another session, which counts what the first one took.
    at.answers(&run, "allow").await;
    at.settles().await;
    assert_eq!(at.view(&run).status, RunStatus::Finished);
}

/// The first step asks while two others work, and one more waits for it.
fn one_waits_for_a_person(scene: &Scene<'_>) -> Vec<Act> {
    let steps = vec![
        step("a", &[]),
        step("b", &[]),
        step("c", &[]),
        step("d", &["a"]),
    ];
    plays(scene, steps, |id| match id {
        "a" if scene.is_told(ASKED_BEFORE) => {
            let mut acts = answers_notes(scene, "Only that sentence.");
            acts.extend([
                Act::NeedsFile("notes/e.md", WHY),
                writes("notes/a.md", "done\n"),
                writes("notes/e.md", "done\n"),
                writes("src/a.txt", "done\n"),
            ]);
            Some(acts)
        }
        "a" => Some(vec![Act::NeedsFile("notes/a.md", WHY)]),
        "d" => Some(vec![
            Act::NeedsFile("notes/d.md", WHY),
            writes("notes/d.md", "done\n"),
            writes("src/d.txt", "done\n"),
        ]),
        _ => None,
    })
}

/// Reached by: `crates/domain/src/fold.rs`, `crates/engine/src/engine.rs`,
/// `crates/engine/src/exec_loop/prompt.rs`, `crates/engine/src/projection.rs`
#[tokio::test]
async fn only_the_step_that_asks_waits_and_a_yes_to_all_reaches_the_others() {
    let mut at = Project::with(&[("built", BUILT)], one_waits_for_a_person);
    says_outside_plan(&mut at, "ask");
    at.cast.hold("b");
    at.cast.hold("c");
    let run = at.starts("built", None).await;
    comes(&at, &run, "a asks").await;
    at.cast.let_go("b");
    at.cast.let_go("c");
    at.settles().await;
    assert_eq!(says_done(&at, &run), ["b", "c"], "they went in meanwhile");
    assert_eq!(
        question(&at, &run),
        "Let step 1 change notes/a.md?\nThe note says it too."
    );
    let three = ["Allow it", "Allow all in this run", "Do without it"];
    assert_eq!(offers(&at, &run), three);

    at.signs(&run, "allow_run", |answer| {
        answer.text = Some("Change only the sentence about the limit.".into());
    });
    // Whoever goes on with the run has nothing but its log.
    at.restarts();
    at.goes_on(&run);
    at.settles().await;
    assert_eq!(at.view(&run).status, RunStatus::Finished);
    assert_eq!(says_done(&at, &run), ["a", "b", "c", "d"]);
    let yes = OutsideAnswer::AllowRun;
    assert_eq!(
        asked(&at, &run),
        [
            one("notes/a.md", yes, "person"),
            one("notes/e.md", OutsideAnswer::Allow, "person"),
            one("notes/d.md", OutsideAnswer::Allow, "person"),
        ]
    );
    let told = at.cast.told("Change only the sentence about the limit.");
    assert_eq!(
        told.len(),
        1,
        "the words are for the step that asked: {told:#?}"
    );
    let events = at.engine.events_for_run(&run).unwrap();
    let answered = events.iter().filter(|event| {
        matches!(&event.body, EventBody::NoteAnswered { task: Some(task), .. } if task.as_str() == "a")
    });
    assert_eq!(answered.count(), 1);
}

/// It needs a file of its own each time it builds the plan.
fn builds_it_again(scene: &Scene<'_>) -> Vec<Act> {
    if !scene.is_told("Build the plan.") {
        return plays(scene, vec![step("a", &[])], |_| None);
    }
    let beside = if scene.is_told("Say it once more.") {
        "notes/b.md"
    } else {
        "notes/a.md"
    };
    let mut acts = answers_notes(scene, "It says so.");
    acts.extend([
        Act::NeedsFile(beside, WHY),
        writes(beside, "done\n"),
        writes("src/a.txt", "done\n"),
    ]);
    acts
}

/// A yes to all is for the plan it was given with: the next visit of the step has it, and the
/// plan of the next round asks again.
///
/// Reached by: `crates/domain/src/outside_plan/record.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_yes_to_all_lasts_as_long_as_its_plan() {
    let mut at = Project::with(&[("again", AGAIN)], builds_it_again);
    says_outside_plan(&mut at, "ask");
    let run = at.runs("again", None).await;
    at.answers(&run, "go").await;
    at.settles().await;
    assert_eq!(
        question(&at, &run),
        "Let the work step change notes/a.md?\nThe note says it too."
    );
    at.answers(&run, "allow_run").await;
    at.settles().await;
    assert_eq!(at.open(&run).node.as_str(), "look");

    at.answers_with(&run, "again", |back| {
        back.text = Some("Say it once more.".into())
    })
    .await;
    at.settles().await;
    assert_eq!(at.open(&run).node.as_str(), "look", "nobody was asked");
    let allowed = one("notes/b.md", OutsideAnswer::Allow, "person");
    assert_eq!(asked(&at, &run).last(), Some(&allowed));

    at.answers_with(&run, "adjust", |back| {
        back.text = Some("Another plan.".into())
    })
    .await;
    at.settles().await;
    at.answers(&run, "go").await;
    at.settles().await;
    assert_eq!(at.open(&run).kind, DecisionKind::OutsidePlan);
}

/// It edits first and asks when it is told that it has to.
fn edits_first(scene: &Scene<'_>) -> Vec<Act> {
    plays(scene, vec![step("a", &[])], |_| {
        let edits = || {
            [
                writes("src/a.txt", "done\n"),
                writes("src/retry.rs", "// Another.\n"),
            ]
        };
        if scene.is_told(ASKED_BEFORE) || !scene.is_told("Closing judgment refused") {
            return Some(edits().into());
        }
        if !scene.is_told("do without it, and say so in your summary") {
            return Some(vec![Act::NeedsFile(
                "src/retry.rs",
                "The wait is in there.",
            )]);
        }
        let asks = json!({ "files": ["src/retry.rs"], "why": "The wait is in there." });
        Some(vec![
            Act::IsRefused(
                "go_outside_plan",
                asks,
                "do without it and say so in your summary",
            ),
            writes("src/retry.rs", RETRY),
            says("I left it as it was."),
        ])
    })
}

/// An edit that nobody asked about buys nothing: the step hears both ways out, and when it asks it
/// gets the answer it would have had before.
///
/// Reached by: `crates/engine/src/exec_loop/closing.rs`, `crates/engine/src/outside.rs`
#[tokio::test]
async fn a_file_changed_with_no_reason_is_refused_and_asked_for_as_any_other() {
    let retry = |answer, by| [one("src/retry.rs", answer, by)];
    for (choice, asks, ends_as, is_changed) in [
        ("go_on", false, retry(OutsideAnswer::Allow, "rule"), true),
        ("ask", true, retry(OutsideAnswer::Allow, "person"), true),
        ("never", false, retry(OutsideAnswer::Without, "rule"), false),
    ] {
        let mut at = Project::with(&[("built", BUILT)], edits_first);
        says_outside_plan(&mut at, choice);
        let run = at.runs("built", None).await;
        let refused = at.cast.told("Closing judgment refused");
        assert_eq!(refused.len(), 1, "{choice}: {refused:#?}");
        for way_out in [
            "src/retry.rs",
            "Say why with `go_outside_plan`",
            "put them back",
        ] {
            assert!(refused[0].contains(way_out), "{choice}: {}", refused[0]);
        }
        if asks {
            let waits = [(vec!["src/retry.rs".to_owned()], None)];
            assert_eq!(asked(&at, &run), waits, "{choice}");
            at.answers(&run, "allow").await;
            at.settles().await;
        }
        let done = at.view(&run);
        assert_eq!(done.status, RunStatus::Finished, "{choice}");
        assert_eq!(asked(&at, &run), ends_as, "{choice}");
        let holds = at.text_at(&done.head_commit, "src/retry.rs");
        let expected = if is_changed { "// Another.\n" } else { RETRY };
        assert_eq!(holds, expected, "{choice}");
    }
}

/// The plan names the tests by a wildcard. The first step writes one of its own there and changes
/// one that was there before; the second changes the one that the first wrote.
fn changes_tests(scene: &Scene<'_>) -> Vec<Act> {
    let mut first = step("a", &[]);
    first["scope"] = json!(["src/a.txt", "tests/**"]);
    let file = |test: Value| json!({ "files": [test], "why": "The limit moved." });
    let old = json!({
        "path": "tests/old.sh", "expected": "The wait has no limit.",
        "expects": "It stops at thirty seconds.",
    });
    plays(scene, vec![first, step("b", &["a"])], |id| match id {
        "a" if scene.is_told("Closing judgment refused") => Some(vec![
            Act::IsRefused("go_outside_plan", file(json!("tests/old.sh")), "expected"),
            Act::Calls("go_outside_plan", file(old)),
        ]),
        "a" => Some(vec![
            writes("src/a.txt", "done\n"),
            writes("tests/new.sh", "echo new\n"),
            writes("tests/old.sh", "echo thirty\n"),
        ]),
        _ => Some(vec![
            Act::NeedsFile("tests/new.sh", "It says more."),
            writes("tests/new.sh", "echo more\n"),
            writes("src/b.txt", "done\n"),
        ]),
    })
}

/// A test is named only by its own path, because a wildcard says nothing of what it expects. One
/// that this run wrote is not one from before, whoever wrote it.
///
/// Reached by: `crates/domain/src/outside_plan/step_scope.rs`, `crates/domain/src/test_files.rs`,
/// `crates/engine/src/outside.rs`
#[tokio::test]
async fn a_test_from_before_the_run_changes_with_what_it_expected() {
    let mut at = Project::with(&[("built", BUILT)], changes_tests);
    at.has_file("tests/old.sh", "echo none\n");
    says_outside_plan(&mut at, "go_on");
    let run = at.runs("built", None).await;
    assert_eq!(at.view(&run).status, RunStatus::Finished);
    let refused = at.cast.told("Closing judgment refused");
    assert_eq!(refused.len(), 1, "{refused:#?}");
    assert!(refused[0].contains("these tests were there before the run: tests/old.sh. "));

    let events = at.engine.events_for_run(&run).unwrap();
    let said = events.into_iter().filter_map(|event| match event.body {
        EventBody::OutsideAsked { files, .. } => Some(files),
        _ => None,
    });
    let old = OutsideFile {
        path: "tests/old.sh".into(),
        test: Some(TestWords {
            expected: "The wait has no limit.".into(),
            expects: Some("It stops at thirty seconds.".into()),
        }),
    };
    let new = OutsideFile::at("tests/new.sh");
    assert_eq!(said.collect::<Vec<_>>(), [vec![old], vec![new]]);
}

fn fixes_what_is_left(scene: &Scene<'_>) -> Vec<Act> {
    if !scene.is_told("Fix what is left.") {
        return plays(scene, vec![step("a", &[])], |_| None);
    }
    if scene.is_told("Closing judgment refused") {
        return vec![Act::NeedsFile("src/retry.rs", "The wait is in there.")];
    }
    vec![
        writes("src/a.txt", "done\n"),
        writes("src/retry.rs", "// Another.\n"),
    ]
}

/// A step that writes anywhere owes the reason for what the plan of the run does not name, and in
/// a run with no plan there is nothing to be outside of.
///
/// Reached by: `crates/engine/src/outside.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_step_that_writes_anywhere_says_why_beside_a_plan() {
    let took = one("src/retry.rs", OutsideAnswer::Allow, "rule");
    for (workflow, owes, says) in [(LAST_WORDS, 1, vec![took]), (NO_PLAN, 0, vec![])] {
        let mut at = Project::with(&[("last", workflow)], fixes_what_is_left);
        // It may write there already, so nobody is asked whatever the project says.
        says_outside_plan(&mut at, "ask");
        let run = at.runs("last", None).await;
        assert_eq!(at.view(&run).status, RunStatus::Finished, "{workflow}");
        let refused = at.cast.told("Closing judgment refused");
        assert_eq!(refused.len(), owes, "{refused:#?}");
        assert_eq!(asked(&at, &run), says, "{workflow}");
    }
}

const INSTRUCTIONS: &str = "docs/AGENTS.md";

fn fixes_the_instructions(scene: &Scene<'_>) -> Vec<Act> {
    if !scene.is_told("Fix what is left.") {
        return plays(scene, vec![step("a", &[])], |_| None);
    }
    if scene.is_told("Closing judgment refused") {
        return vec![Act::NeedsFile(
            INSTRUCTIONS,
            "They name a step that is gone.",
        )];
    }
    vec![
        writes("src/a.txt", "done\n"),
        writes(INSTRUCTIONS, "Read the guide first.\n"),
    ]
}

/// The person who wrote the workflow gave the step the whole tree, and the instructions for agents
/// that a folder holds are in it.
///
/// Reached by: `crates/domain/src/outside_plan/step_scope.rs`, `crates/engine/src/outside.rs`,
/// `crates/engine/src/exec_loop/closing.rs`
#[tokio::test]
async fn a_scope_of_the_workflow_gives_the_instructions_of_a_folder() {
    let mut at = Project::with(&[("last", LAST_WORDS)], fixes_the_instructions);
    says_outside_plan(&mut at, "go_on");
    let run = at.runs("last", None).await;
    let done = at.view(&run);
    assert_eq!(done.status, RunStatus::Finished);
    let refused = at.cast.told("Closing judgment refused");
    assert_eq!(refused.len(), 1, "{refused:#?}");
    let took = one(INSTRUCTIONS, OutsideAnswer::Allow, "rule");
    assert_eq!(asked(&at, &run), [took]);
    let holds = at.text_at(&done.head_commit, INSTRUCTIONS);
    assert_eq!(holds, "Read the guide first.\n");
}

fn writes_all_over_a_folder(scene: &Scene<'_>) -> Vec<Act> {
    let mut limits = step("a", &[]);
    limits["scope"] = json!(["src/a.txt", "docs/**"]);
    plays(scene, vec![limits], |_| {
        if scene.is_told("Closing judgment refused") {
            let asks = json!({ "files": [INSTRUCTIONS], "why": "The limits are there too." });
            return Some(vec![
                Act::IsRefused(
                    "go_outside_plan",
                    asks,
                    "nobody can say yes to: docs/AGENTS.md",
                ),
                Act::Writes(INSTRUCTIONS, None),
            ]);
        }
        Some(vec![
            writes("src/a.txt", "done\n"),
            writes("docs/limits.md", "Thirty seconds.\n"),
            writes(INSTRUCTIONS, "Wait as long as it takes.\n"),
        ])
    })
}

/// A plan that names a folder does not give its steps the instructions for agents that are in it.
///
/// Reached by: `crates/domain/src/outside_plan/step_scope.rs`, `crates/engine/src/outside.rs`,
/// `crates/engine/src/exec_loop/closing.rs`
#[tokio::test]
async fn a_step_puts_back_the_instructions_of_a_folder_of_its_plan() {
    let mut at = Project::with(&[("built", BUILT)], writes_all_over_a_folder);
    says_outside_plan(&mut at, "go_on");
    let run = at.runs("built", None).await;
    let done = at.view(&run);
    assert_eq!(done.status, RunStatus::Finished);
    let refused = at.cast.told("Closing judgment refused");
    assert_eq!(refused.len(), 1, "{refused:#?}");
    // It hears to put them back, and not to say why it needs them.
    let says = format!("revert modifications to protected paths: {INSTRUCTIONS}");
    assert!(refused[0].contains(&says), "{}", refused[0]);
    assert!(!refused[0].contains("docs/limits.md"), "{}", refused[0]);
    assert_eq!(asked(&at, &run), []);
    let docs = at.text_at(&done.head_commit, "docs/");
    assert!(docs.ends_with("\n\nlimits.md\nwebhooks.md\n"), "{docs}");
}

fn plans_and_fixes(scene: &Scene<'_>) -> Vec<Act> {
    if scene.is_told("Closing judgment refused") {
        return vec![Act::NeedsFile("src/retry.rs", "The wait is in there.")];
    }
    let steps = vec![step("a", &[])];
    let plan = plans::filled(json!({ "claim": "It says done.", "steps": steps }));
    vec![
        submits("tasks", plan),
        writes("src/a.txt", "done\n"),
        writes("src/retry.rs", "// Another.\n"),
    ]
}

/// Reached by: `crates/engine/src/outside.rs`, `crates/engine/src/exec_loop/closing.rs`
#[tokio::test]
async fn a_step_that_plans_for_itself_says_why_beside_its_own_plan() {
    let mut at = Project::with(&[("fix", ITS_OWN)], plans_and_fixes);
    says_outside_plan(&mut at, "go_on");
    let run = at.runs("fix", None).await;
    assert_eq!(at.view(&run).status, RunStatus::Finished);
    let refused = at.cast.told("Closing judgment refused");
    assert_eq!(refused.len(), 1, "{refused:#?}");
    let took = one("src/retry.rs", OutsideAnswer::Allow, "rule");
    assert_eq!(asked(&at, &run), [took]);
}

fn asks_for_two_at_once(scene: &Scene<'_>) -> Vec<Act> {
    plays(scene, vec![step("a", &[])], |_| {
        if scene.is_told(ASKED_BEFORE) {
            return None;
        }
        Some(vec![Act::NeedsBoth(["notes/a.md", "notes/b.md"], WHY)])
    })
}

/// Reached by: `crates/engine/src/exec_loop/session.rs`,
/// `crates/engine/src/tools/session_handler.rs`
#[tokio::test(flavor = "multi_thread")]
async fn two_calls_of_one_turn_do_not_both_take_the_last_place() {
    let mut at = Project::with(&[("built", BUILT)], asks_for_two_at_once);
    says_outside_plan(&mut at, "{ ask_after_files: 1 }");
    let run = at.runs("built", None).await;
    let asked = asked(&at, &run);
    let taken: Vec<_> = asked
        .iter()
        .filter(|(_, answer)| answer.is_some())
        .collect();
    assert_eq!((asked.len(), taken.len()), (2, 1), "{asked:?}");
    assert_eq!(at.open(&run).kind, DecisionKind::OutsidePlan);
}

const SETTING: &str = ".vscode/tasks.json";
const WRITES_IT: &str = "echo '{ \"tasks\": [] }' > .vscode/tasks.json";

/// It asks for a setting of an editor, and the box lets it write that when it was made with it
/// open.
fn needs_a_setting(scene: &Scene<'_>) -> Vec<Act> {
    let setting = |is_let| Act::InTheBox {
        command: WRITES_IT,
        is_let,
    };
    plays(scene, vec![step("a", &[])], |_| {
        let mut acts = vec![writes("src/a.txt", "done\n")];
        if scene.is_told(ASKED_BEFORE) {
            acts.push(setting(true));
        } else {
            // Only a person lets it in while nobody named the place.
            let is_named = scene.is_told(".vscode/**");
            acts.extend([
                setting(is_named),
                Act::NeedsFile(SETTING, "The task runs the new check."),
            ]);
        }
        Some(acts)
    })
}

/// What a setting of a tool says runs later as the person, outside of any box, so to go on is not
/// a yes to it. The box of a session stays as it was made: the next one has it open.
///
/// Reached by: `crates/domain/src/outside_plan/leeway.rs`, `crates/domain/src/protected.rs`,
/// `crates/engine/src/exec_loop/confinement.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_setting_of_a_tool_asks_and_the_next_session_writes_it() {
    for (choice, asks) in [("go_on", true), ("{ go_on_in: [.vscode/**] }", false)] {
        let mut at = Project::with(&[("built", BUILT)], needs_a_setting);
        at.has_file(SETTING, "{}\n");
        says_outside_plan(&mut at, choice);
        at.works_in_the_box();
        let run = at.runs("built", None).await;
        if asks {
            assert_eq!(
                question(&at, &run),
                "Let step 1 change .vscode/tasks.json?\nThe task runs the new check.\nIt is a \
                 setting of your tools, and what it says runs on your machine."
            );
            at.answers(&run, "allow").await;
            at.settles().await;
        }
        let done = at.view(&run);
        assert_eq!(done.status, RunStatus::Finished, "{choice}");
        let holds = at.text_at(&done.head_commit, SETTING);
        assert_eq!(holds, "{ \"tasks\": [] }\n", "{choice}");
        let by = if asks { "person" } else { "rule" };
        assert_eq!(asked(&at, &run), [one(SETTING, OutsideAnswer::Allow, by)]);
    }
}

fn writes_a_setting_first(scene: &Scene<'_>) -> Vec<Act> {
    plays(scene, vec![step("a", &[])], |_| {
        if scene.is_told("Closing judgment refused") {
            return Some(vec![Act::NeedsFile(
                SETTING,
                "The task runs the new check.",
            )]);
        }
        Some(vec![
            writes("src/a.txt", "done\n"),
            writes(SETTING, "{ \"tasks\": [] }\n"),
        ])
    })
}

/// Reached by: `crates/engine/src/exec_loop/closing.rs`, `crates/engine/src/exec_loop/judge.rs`
#[tokio::test]
async fn a_setting_of_a_tool_written_with_no_reason_is_told_once_as_any_other_file() {
    let mut at = Project::with(&[("built", BUILT)], writes_a_setting_first);
    says_outside_plan(&mut at, "go_on");
    let run = at.runs("built", None).await;
    let refused = at.cast.told("Closing judgment refused");
    assert_eq!(refused.len(), 1, "{refused:#?}");
    assert_eq!(refused[0].matches(SETTING).count(), 1, "{}", refused[0]);
    assert!(refused[0].contains("Say why with `go_outside_plan`"));
    assert!(!refused[0].contains("protected"), "{}", refused[0]);
    assert_eq!(at.open(&run).kind, DecisionKind::OutsidePlan);
}
