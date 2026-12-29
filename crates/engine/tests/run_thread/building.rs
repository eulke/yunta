//! What a run does while it builds a plan: which step starts when, what a question or a day holds
//! and what goes on beside it, and what an answer changes that comes in the middle.
//!
//! Every test tells the run by [`told`], what its log says of the steps in the order it happened.
//! Where two steps work at once a test holds an agent by name, so the order is the test's and not
//! the machine's.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::runtime::Runtime;
use yunta_domain::event::{DecisionKind, Event, EventBody, RunStatus};
use yunta_domain::id::{DecisionId, RunId};
use yunta_engine::gap::Gap;
use yunta_protocol::methods::DecisionSubmission;
use yunta_protocol::thread::ThreadEntryBody;
use yunta_testkit::plans;

use crate::cast::{answers_notes, says, stays_in, submits, writes, Act, Scene, Script};
use crate::project::{ana, answer_to, line, within, Project};
use crate::stories::ASKED_BEFORE;

pub const SECONDS_OF_A_DAY: i64 = 24 * 60 * 60;

/// A plan, the node that builds it with room for three steps at once, and one node after it.
pub const BUILT: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  plan: { kind: agent, permissions: read, prompt: "Plan it.", outputs: { tasks: tasks } }
  work: { kind: tasks, after: [plan], plan: nodes.plan.tasks, concurrency: 3, prompt: Build one step. }
  tell: { kind: command, after: [work], script: "true" }
"#;

/// The same with a yes to the plan.
const APPROVED: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  plan: { kind: agent, permissions: read, prompt: "Plan it.", outputs: { tasks: tasks } }
  go:
    kind: gate
    after: [plan]
    ask: always
    shows: [nodes.plan.tasks]
    options: [{ id: go, label: Build it }, { id: adjust, label: Ask for changes, to: plan }]
  work: { kind: tasks, after: [go], plan: nodes.plan.tasks, concurrency: 3, prompt: Build one step. }
"#;

/// A plan that is built while somebody looks at it, who can send it back.
pub const LOOKED_AT: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  plan: { kind: agent, permissions: read, prompt: "Plan it.", outputs: { tasks: tasks } }
  work: { kind: tasks, after: [plan], plan: nodes.plan.tasks, concurrency: 3, prompt: Build one step. }
  look:
    kind: gate
    after: [plan]
    ask: always
    shows: [nodes.plan.tasks]
    options: [{ id: fine, label: It is fine }, { id: adjust, label: Ask for changes, to: plan }]
"#;

/// Every step a plan here can have, and the file it says its word in.
const STEPS: [(&str, &str); 10] = [
    ("a", "src/a.txt"),
    ("b", "src/b.txt"),
    ("c", "src/c.txt"),
    ("d", "src/d.txt"),
    ("e", "src/e.txt"),
    ("f", "src/f.txt"),
    ("g", "src/g.txt"),
    ("h", "src/h.txt"),
    ("i", "src/i.txt"),
    ("j", "src/j.txt"),
];

pub fn file_of(step: &str) -> &'static str {
    let (_, file) = STEPS.iter().find(|(id, _)| *id == step).unwrap();
    file
}

/// A step that starts once `after` are closed, and is done when its file says so.
pub fn step(id: &str, after: &[&str]) -> Value {
    let file = file_of(id);
    json!({
        "id": id, "title": format!("Do {id}"), "scope": [file], "depends_on": after,
        "criteria": [{ "cmd": format!("grep -q 'done' {file}"), "proves": format!("{id} is done"), "proof": [] }],
        "changes": [{ "at": file, "what": "Say that it is done" }],
    })
}

/// The same, which somebody lets start: `ask` is what its plan says of that.
pub fn asked(id: &str, after: &[&str], ask: Value) -> Value {
    let mut step = step(id, after);
    step["ask_first"] = ask;
    step
}

pub fn lets_go() -> Value {
    json!({ "what": "Let go of the old table" })
}

/// The agent that plans submits `steps`. The one of a step does what `acts` says of it, and else
/// stays in a command by the name of the step and writes its file.
pub fn plays(
    scene: &Scene<'_>,
    steps: Vec<Value>,
    acts: impl FnOnce(&'static str) -> Option<Vec<Act>>,
) -> Vec<Act> {
    let of = |id: &str| scene.is_told(&format!("### Current Task (`{id}`)"));
    let Some((id, file)) = STEPS.into_iter().find(|(id, _)| of(id)) else {
        let plan = plans::filled(json!({ "claim": "Everything says done.", "steps": steps }));
        let mut acts = answers_notes(scene, "This plan says it.");
        acts.extend([submits("tasks", plan), says("Planned.")]);
        return acts;
    };
    acts(id).unwrap_or_else(|| {
        let looks = stays_in(id, &format!("cat {file}"));
        vec![looks, writes(file, "done\n"), says("It says done.")]
    })
}

/// What an agent asks in the middle of a step: a file its plan does not name.
fn needs_the_guide() -> Act {
    Act::NeedsFile("docs/webhooks.md", "The guide says it too.")
}

pub fn events(at: &Project, run: &RunId) -> Vec<Event> {
    at.engine.events_for_run(run).unwrap()
}

/// What the log says of `node` and its steps, in the order it happened.
pub fn told_of(events: &[Event], of: &str) -> Vec<String> {
    let mut asked: BTreeMap<DecisionId, String> = BTreeMap::new();
    let mut held = BTreeMap::new();
    let mut told = Vec::new();
    for event in events {
        let says = match &event.body {
            EventBody::NodeStarted { node, .. } if node.as_str() == of => "starts".to_owned(),
            EventBody::NodeFinished { node, .. } if node.as_str() == of => "ends".to_owned(),
            EventBody::NodeFailed { node, .. } if node.as_str() == of => "fails".to_owned(),
            EventBody::TasksRested { .. } => "rests".to_owned(),
            EventBody::TasksTakenUp { .. } => "goes on".to_owned(),
            EventBody::TaskStarted { task, .. } => format!("{task} starts"),
            EventBody::TaskClosed { task, .. } => format!("{task} closed"),
            EventBody::TaskLeftOut { task, .. } => format!("{} left out", task.task),
            EventBody::TaskHeld { task, .. } => {
                held.insert(event.seq, task.task.clone());
                format!("{} waits", task.task)
            }
            EventBody::DeadlineReached { source_seq, .. } => match held.get(source_seq) {
                Some(task) => format!("{task} its time came"),
                None => continue,
            },
            EventBody::DecisionOpened {
                decision,
                about: Some(task),
                ..
            } => {
                asked.insert(decision.clone(), task.task.to_string());
                format!("{} asks", task.task)
            }
            EventBody::DecisionResolved {
                decision, option, ..
            } => match asked.get(decision) {
                Some(task) => format!("{task} told {option}"),
                None => continue,
            },
            _ => continue,
        };
        told.push(says);
    }
    told
}

pub fn told(at: &Project, run: &RunId) -> Vec<String> {
    told_of(&events(at, run), "work")
}

/// How many times the log says `what` of the steps.
pub fn times(at: &Project, run: &RunId, what: &str) -> usize {
    told(at, run).iter().filter(|says| *says == what).count()
}

/// Waits until the log says `what` of the steps.
pub async fn comes(at: &Project, run: &RunId, what: &str) {
    within(async {
        while times(at, run, what) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
}

/// The open question about `step`.
fn question_in(events: &[Event], step: &str) -> DecisionId {
    let mut open = None;
    for event in events {
        match &event.body {
            EventBody::DecisionOpened {
                decision,
                about: Some(task),
                ..
            } if task.task.as_str() == step => open = Some(decision),
            EventBody::DecisionResolved { decision, .. } if open == Some(decision) => open = None,
            _ => {}
        }
    }
    let open = open.unwrap_or_else(|| panic!("nobody asks about {step}"));
    open.clone()
}

pub fn question_about(at: &Project, run: &RunId, step: &str) -> DecisionId {
    question_in(&events(at, run), step)
}

pub fn answers(at: &Project, run: &RunId, step: &str, option: &str) {
    let decision = question_about(at, run, step);
    at.sends(run, &decision, option, ana(), |_| {}).unwrap();
}

pub fn says_done(at: &Project, run: &RunId) -> Vec<&'static str> {
    let head = at.view(run).head_commit;
    let there = at.files_at(&head);
    let mut steps = STEPS.to_vec();
    steps.retain(|(_, file)| there.iter().any(|path| path == file));
    steps.into_iter().map(|(id, _)| id).collect()
}

fn one_waits_and_one_is_long(scene: &Scene<'_>) -> Vec<Act> {
    let steps = vec![step("a", &[]), step("b", &["a"]), step("c", &[])];
    plays(scene, steps, |_| None)
}

/// Reached by: `crates/domain/src/plan/work.rs`, `crates/engine/src/exec_loop/tasks.rs`
#[tokio::test]
async fn a_step_starts_as_soon_as_what_it_waits_for_is_done() {
    let mut at = Project::with(&[("built", BUILT)], one_waits_and_one_is_long);
    at.cast.hold("b");
    at.cast.hold("c");
    let run = at.starts("built", None).await;
    at.is_there("c").await;
    at.is_there("b").await;
    assert_eq!(times(&at, &run, "c closed"), 0, "it is still at work");
    at.cast.let_go("b");
    comes(&at, &run, "b closed").await;
    at.cast.let_go("c");
    at.settles().await;
    assert_eq!(at.view(&run).status, RunStatus::Finished);
    assert_eq!(
        told(&at, &run),
        [
            "starts", "a starts", "c starts", "a closed", "b starts", "b closed", "c closed",
            "ends"
        ]
    );
    assert_eq!(says_done(&at, &run), ["a", "b", "c"]);
}

/// The first step asks and the second takes two turns, with its first one held in the middle.
fn one_asks_and_one_takes_two_turns(scene: &Scene<'_>) -> Vec<Act> {
    let steps = vec![step("a", &[]), step("b", &[])];
    plays(scene, steps, |id| match id {
        "a" if !scene.is_told(ASKED_BEFORE) => Some(vec![needs_the_guide()]),
        "b" if !scene.is_told("Closing judgment") => Some(vec![stays_in("b", "cat src/b.txt")]),
        "b" => Some(vec![
            stays_in("b again", "ls src"),
            writes("src/b.txt", "done\n"),
        ]),
        _ => None,
    })
}

/// Reached by: `crates/domain/src/fold.rs`, `crates/engine/src/engine.rs`,
/// `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/tools/session_handler.rs`
#[tokio::test]
async fn a_question_holds_the_step_it_is_about_and_no_other() {
    let mut at = Project::with(&[("built", BUILT)], one_asks_and_one_takes_two_turns);
    for name in ["a", "b", "b again"] {
        at.cast.hold(name);
    }
    let run = at.starts("built", None).await;
    at.is_there("b").await;
    comes(&at, &run, "a asks").await;

    // The answer comes in the middle of a turn of the other step, and the step it is about goes
    // on before that one ends.
    answers(&at, &run, "a", "allow");
    at.is_there("a").await;
    assert_eq!(times(&at, &run, "b closed"), 0);

    // The turn after it is not refused.
    at.cast.let_go("b");
    at.is_there("b again").await;
    at.cast.let_go("a");
    at.cast.let_go("b again");
    at.settles().await;
    assert_eq!(at.view(&run).status, RunStatus::Finished);
    assert_eq!(times(&at, &run, "starts"), 1, "{:?}", told(&at, &run));
    assert_eq!(times(&at, &run, "b starts"), 1, "nothing cut it");
    assert_eq!(says_done(&at, &run), ["a", "b"]);
}

/// The check of the second step holds its integration, on the tree that has the first one too.
fn the_second_one_lands_slowly(scene: &Scene<'_>) -> Vec<Act> {
    let mut slow = step("b", &[]);
    slow["criteria"][0]["cmd"] = json!("sh ci/lands.sh");
    let steps = vec![step("a", &[]), slow, asked("c", &["a"], lets_go())];
    plays(scene, steps, |id| {
        (id == "b" && scene.is_told("Integration failed")).then(|| vec![says("I look again.")])
    })
}

/// What stands on the tree of the run while a step is judged is not on the branch yet, and may
/// never be. A step that starts then starts from the branch.
///
/// Reached by: `crates/engine/src/exec_loop/integration.rs`, `crates/workspace/src/manager.rs`
#[tokio::test]
async fn a_step_that_starts_during_an_integration_starts_from_the_branch() {
    let mut at = Project::with(&[("built", BUILT)], the_second_one_lands_slowly);
    let word = at.has_a_check_that_waits();
    at.cast.hold("b");
    at.cast.hold("c");
    let run = at.starts("built", None).await;
    at.is_there("b").await;
    comes(&at, &run, "c asks").await;
    at.cast.let_go("b");

    let judged = word.is_asked().await;
    answers(&at, &run, "c", "start_it");
    at.is_there("c").await;
    let starts = events(&at, &run);
    let closed_at = starts.iter().find_map(|event| match &event.body {
        EventBody::TaskClosed { commit, .. } => commit.clone(),
        _ => None,
    });
    let began_at = starts.iter().find_map(|event| match &event.body {
        EventBody::TaskStarted {
            task, base_commit, ..
        } if task.as_str() == "c" => Some(base_commit.clone()),
        _ => None,
    });
    assert_eq!(began_at, closed_at, "the head has the first step alone");

    // It goes back to its own tree, and lands after the turn that mends it.
    judged.fails_this_once();
    comes(&at, &run, "b closed").await;
    at.cast.let_go("c");
    at.settles().await;
    assert_eq!(at.view(&run).status, RunStatus::Finished);
    assert_eq!(says_done(&at, &run), ["a", "b", "c"]);
}

/// The second step lands slowly on the first one. The fourth breaks the check of the third as long
/// as it says nothing of it.
fn two_end_while_one_lands(scene: &Scene<'_>) -> Vec<Act> {
    let mut slow = step("b", &[]);
    slow["criteria"][0]["cmd"] = json!("sh ci/lands.sh");
    let mut minds = step("c", &[]);
    let beside = "{ [ ! -f src/d.txt ] || grep -q 'beside c' src/d.txt; }";
    minds["criteria"][0]["cmd"] = json!(format!("grep -q 'done' src/c.txt && {beside}"));
    let steps = vec![step("a", &[]), slow, minds, step("d", &[])];
    plays(scene, steps, |id| {
        let mends = id == "d" && scene.is_told("Integration failed");
        mends.then(|| vec![writes("src/d.txt", "done beside c\n"), says("It fits now.")])
    })
}

/// Steps that end together go on the branch one after the other in the order of the plan, and each
/// of them answers to the checks of those that are there already.
///
/// Reached by: `crates/engine/src/exec_loop/integration.rs`, `crates/workspace/src/manager.rs`
#[tokio::test]
async fn steps_that_end_together_land_one_after_the_other() {
    let mut at = Project::with(&[("built", BUILT)], two_end_while_one_lands);
    let word = at.has_a_check_that_waits();
    for step in ["b", "c", "d"] {
        at.cast.hold(step);
    }
    let run = at.starts("built", None).await;
    at.is_there("d").await;
    at.cast.let_go("b");
    let judged = word.is_asked().await;
    // The later one ends first.
    for step in ["d", "c"] {
        at.cast.let_go(step);
        within(async {
            while !at.has_a_commit_of(file_of(step)) {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }
    assert_eq!(times(&at, &run, "c closed"), 0, "the other one is landing");
    judged.passes();
    at.settles().await;
    assert_eq!(at.view(&run).status, RunStatus::Finished);

    let mut landed = Vec::new();
    for event in events(&at, &run) {
        if let EventBody::TaskClosed { task, commit, .. } = event.body {
            landed.push((task.to_string(), commit.unwrap()));
        }
    }
    let order: Vec<_> = landed.iter().map(|(step, _)| step.as_str()).collect();
    assert_eq!(order, ["a", "b", "c", "d"]);
    for (before, after) in landed.iter().zip(&landed[1..]) {
        assert_eq!(
            at.parent_of(&after.1),
            before.1,
            "{} on {}",
            after.0,
            before.0
        );
    }
    let (_, last) = landed.last().unwrap();
    assert_eq!(at.text_at(last, "src/d.txt"), "done beside c\n");
}

/// The fifth of eight waits for a person, and the last three wait for it.
fn the_fifth_asks(scene: &Scene<'_>) -> Vec<Act> {
    let steps = vec![
        step("a", &[]),
        step("b", &["a"]),
        step("c", &["b"]),
        step("d", &["c"]),
        asked("e", &["d"], lets_go()),
        step("f", &["e"]),
        step("g", &["f"]),
        step("h", &["f"]),
    ];
    plays(scene, steps, |_| None)
}

/// Nobody owes what a person left out, and neither does the run when it delivers.
///
/// Reached by: `crates/domain/src/plan/work.rs`, `crates/engine/src/engine.rs`,
/// `crates/engine/src/exec_loop/tasks.rs`
#[tokio::test]
async fn a_step_left_out_takes_what_waits_for_it_and_the_run_ends() {
    let mut at = Project::with(&[("built", BUILT)], the_fifth_asks);
    let run = at.runs("built", None).await;
    assert_eq!(told(&at, &run).last().unwrap(), "rests");
    at.answers(&run, "leave_out").await;
    at.settles().await;

    let end = [
        "e asks",
        "rests",
        "e told leave_out",
        "e left out",
        "goes on",
        "ends",
    ];
    assert!(told(&at, &run).ends_with(&end.map(str::to_owned)));
    assert_eq!(at.view(&run).status, RunStatus::Finished);
    assert_eq!(says_done(&at, &run), ["a", "b", "c", "d"]);
    let asked = events(&at, &run)
        .into_iter()
        .rev()
        .find_map(|event| match event.body {
            EventBody::DeliveryJudged { results, .. } => Some(results),
            _ => None,
        });
    let asked = asked.expect("the run judges what it delivers");
    let mut of: Vec<_> = asked.iter().map(|check| check.name.as_str()).collect();
    of.retain(|check| check.starts_with("task:"));
    assert_eq!(of, ["task:a:c1", "task:b:c1", "task:c:c1", "task:d:c1"]);
}

/// Both steps of the plan wait for the same yes, one straight and one through the other.
fn everything_waits_for_a_yes(scene: &Scene<'_>) -> Vec<Act> {
    let steps = vec![asked("a", &[], lets_go()), step("b", &["a"])];
    plays(scene, steps, |_| None)
}

#[tokio::test]
async fn a_plan_with_every_step_left_out_reaches_what_comes_after() {
    for workflow in [BUILT, APPROVED] {
        let mut at = Project::with(&[("built", workflow)], everything_waits_for_a_yes);
        let run = at.runs("built", None).await;
        if workflow == APPROVED {
            at.answers(&run, "go").await;
            at.settles().await;
        }
        at.answers(&run, "leave_out").await;
        at.settles().await;
        assert_eq!(
            told(&at, &run),
            [
                "starts",
                "a asks",
                "rests",
                "a told leave_out",
                "a left out",
                "goes on",
                "ends"
            ]
        );
        assert_eq!(at.view(&run).status, RunStatus::Finished);
        assert_eq!(says_done(&at, &run), [""; 0]);
    }
}

/// Six steps in a line, each with a question before it.
fn every_step_asks(scene: &Scene<'_>) -> Vec<Act> {
    let ids = ["a", "b", "c", "d", "e", "f"];
    let steps = ids.iter().enumerate().map(|(nth, id)| {
        let after = nth.checked_sub(1).map(|before| ids[before]);
        asked(id, after.as_slice(), lets_go())
    });
    plays(scene, steps.collect(), |_| None)
}

/// A question is part of the visit that asks it, so a plan with many does not run into the limit
/// of visits.
///
/// Reached by: `crates/domain/src/scheduler.rs`, `crates/domain/src/fold.rs`
#[tokio::test]
async fn six_questions_of_a_plan_cost_one_visit() {
    let mut at = Project::with(&[("built", BUILT)], every_step_asks);
    // As many as nodes.
    at.limits_visits(3);
    let run = at.runs("built", None).await;
    for _ in 0..6 {
        assert_eq!(at.view(&run).status, RunStatus::Waiting);
        at.answers(&run, "start_it").await;
        at.settles().await;
    }
    assert_eq!(at.view(&run).status, RunStatus::Finished);
    assert_eq!(times(&at, &run, "starts"), 1);
    assert_eq!(times(&at, &run, "goes on"), 6);
    assert_eq!(says_done(&at, &run), ["a", "b", "c", "d", "e", "f"]);
}

/// Reads the clock at the first moment of `day`, and records which steps it is the time of, as the
/// daemon does each round. Returns how many.
pub fn it_is(at: &Project, day: &str) -> usize {
    let day: jiff::civil::Date = day.parse().unwrap();
    let begins = jiff::tz::TimeZone::UTC.to_timestamp(day.at(0, 0, 0, 0));
    let begins = begins.unwrap();
    let away = begins.as_millisecond() - at.hands.now().as_millis();
    at.hands.pass(away / 1_000);
    days_that_came(at)
}

pub fn days_that_came(at: &Project) -> usize {
    let due = at.engine.due_tasks(at.hands.now().as_millis()).unwrap();
    let came = due
        .iter()
        .filter(|due| at.engine.commit_due_task(due).unwrap());
    came.count()
}

/// A shop that opens in March: what is asked on the 5th starts on the 8th.
fn stock_waits_for_two_days(scene: &Scene<'_>) -> Vec<Act> {
    if !scene.is_told("### Current Task (`") {
        let ask = json!({ "what": "Buy the stock", "on": "2027-03-05" });
        let mut stock = asked("b", &["a"], ask);
        stock["not_before"] = json!("2027-03-08");
        let plan = json!({
            "claim": "The shop opens in March.", "starts": "2027-03-01",
            "steps": [step("a", &[]), stock],
        });
        return vec![submits("tasks", plans::filled(plan)), says("Planned.")];
    }
    plays(scene, Vec::new(), |_| None)
}

/// Reached by: `crates/domain/src/plan/work.rs`, `crates/domain/src/plan/order.rs`,
/// `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_step_is_asked_on_its_day_and_starts_on_the_other_whenever_it_is_answered() {
    for answered_on in ["2027-03-05", "2027-03-06"] {
        let mut at = Project::with(&[("built", BUILT)], stock_waits_for_two_days);
        it_is(&at, "2027-03-01");
        let run = at.runs("built", None).await;
        assert_eq!(told(&at, &run).last().unwrap(), "rests");
        assert_eq!(it_is(&at, "2027-03-04"), 0);
        assert_eq!(it_is(&at, "2027-03-05"), 1);
        at.goes_on(&run);
        at.settles().await;
        it_is(&at, answered_on);
        answers(&at, &run, "b", "start_it");
        at.goes_on(&run);
        at.settles().await;
        assert_eq!(it_is(&at, "2027-03-07"), 0, "answered on {answered_on}");
        assert_eq!(it_is(&at, "2027-03-08"), 1, "answered on {answered_on}");
        at.goes_on(&run);
        at.settles().await;
        assert_eq!(
            told(&at, &run),
            [
                "starts",
                "a starts",
                "a closed",
                "b waits",
                "rests",
                "b its time came",
                "goes on",
                "b asks",
                "rests",
                "b told start_it",
                "goes on",
                "b waits",
                "rests",
                "b its time came",
                "goes on",
                "b starts",
                "b closed",
                "ends"
            ]
        );
        assert_eq!(at.view(&run).status, RunStatus::Finished);
    }
}

pub fn after_a_day() -> Value {
    json!({ "what": "Let go of the old table", "wait": "1d" })
}

/// Somebody lets the first start now, and the second is asked about tomorrow.
fn one_asks_and_one_waits_a_day(scene: &Scene<'_>) -> Vec<Act> {
    let steps = vec![asked("a", &[], lets_go()), asked("b", &[], after_a_day())];
    plays(scene, steps, |_| None)
}

/// A run at rest is one that nobody looks at, so what comes while it is about to rest has to be
/// read before it does. The node says that it rests against the log as it read it.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/domain/src/plan/work.rs`
#[tokio::test]
async fn what_comes_between_the_last_look_and_the_rest_is_read_first() {
    let answered = ["a told start_it", "a starts", "a closed"];
    let came = ["b its time came", "b asks"];
    let cases: [(bool, bool, Vec<&str>); 3] = [
        (true, false, answered.to_vec()),
        (false, true, came.to_vec()),
        (
            true,
            true,
            vec![
                "a told start_it",
                "b its time came",
                "a starts",
                "b asks",
                "a closed",
            ],
        ),
    ];
    for (answers, day_comes, meanwhile) in cases {
        let mut at = Project::with(&[("built", BUILT)], one_asks_and_one_waits_a_day);
        let first = AtomicBool::new(true);
        let (engine, hands) = (Arc::downgrade(&at.engine), at.hands.clone());
        at.engine.stand_in_the_gaps(Arc::new(move |gap| {
            if gap != Gap::BeforeRest || !first.swap(false, Ordering::SeqCst) {
                return;
            }
            let engine = engine.upgrade().unwrap();
            let run = engine.list_runs().unwrap().remove(0).id;
            if answers {
                let decision = question_in(&engine.events_for_run(&run).unwrap(), "a");
                let starts = DecisionSubmission::scoped(answer_to(&run, &decision, "start_it"));
                engine.commit_decision(&starts, ana(), &[], false).unwrap();
            }
            if day_comes {
                hands.pass(SECONDS_OF_A_DAY);
                for due in engine.due_tasks(hands.now().as_millis()).unwrap() {
                    assert!(engine.commit_due_task(&due).unwrap());
                }
            }
        }));
        let run = at.runs("built", None).await;
        let mut expected = vec!["starts", "a asks", "b waits"];
        expected.extend(meanwhile);
        expected.push("rests");
        assert_eq!(told(&at, &run), expected);
    }
}

/// The first of the plan's steps is asked about, and the others work.
fn one_asks_and_the_rest_work(scene: &Scene<'_>) -> Vec<Act> {
    let steps = vec![
        asked("a", &[], lets_go()),
        step("b", &[]),
        step("c", &["b"]),
        step("d", &["c"]),
    ];
    plays(scene, steps, |_| None)
}

/// A person answers what they read, and what they read stays true while other steps write.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/store/src/sqlite.rs`
#[tokio::test]
async fn an_answer_about_a_step_goes_in_whatever_the_other_steps_wrote_meanwhile() {
    let mut at = Project::with(&[("built", BUILT)], one_asks_and_the_rest_work);
    at.cast.hold("d");
    let run = at.starts("built", None).await;
    comes(&at, &run, "a asks").await;
    let question = question_about(&at, &run, "a");
    let seen = events(&at, &run)
        .iter()
        .find_map(|event| match &event.body {
            EventBody::DecisionOpened { decision, .. } if *decision == question => {
                Some(event.seq.get())
            }
            _ => None,
        });
    at.is_there("d").await;
    let since = events(&at, &run).last().unwrap().seq.get() - seen.unwrap();
    assert!(since > 20, "{since} events since the question");

    // One more comes between what the answer is checked against and the answer itself.
    let (engine, wrote) = (Arc::downgrade(&at.engine), AtomicBool::new(false));
    let (its_run, hands) = (run.clone(), at.hands.clone());
    at.engine.stand_in_the_gaps(Arc::new(move |gap| {
        if gap == Gap::BeforeAnswer && !wrote.swap(true, Ordering::SeqCst) {
            let engine = engine.upgrade().unwrap();
            let body = EventBody::BranchRebound {
                old_branch: "main".into(),
                new_branch: "main".into(),
            };
            let batch = vec![(yunta_domain::event::Actor::engine(), body)];
            let store = engine.store_arc();
            let written = store.append_next_batch(&its_run, hands.now(), batch);
            assert!(written.unwrap().is_some());
        }
    }));
    let answer = |option: &str, revision: Option<u64>| {
        at.sends(&run, &question, option, ana(), |answer| {
            answer.expected_revision = revision;
        })
    };
    answer("start_it", seen).unwrap();
    assert_eq!(times(&at, &run, "a told start_it"), 1);

    answer("start_it", seen).unwrap();
    assert_eq!(
        times(&at, &run, "a told start_it"),
        1,
        "it says nothing new"
    );
    let other = answer("leave_out", seen).unwrap_err();
    assert!(other.problem.contains("ana"), "{other}");
    at.cast.let_go("d");
    at.settles().await;
    assert_eq!(at.view(&run).status, RunStatus::Finished);
}

/// The first step of the first plan asks with its work half done. The next plan has other steps.
fn the_next_plan_is_another(scene: &Scene<'_>) -> Vec<Act> {
    let steps = if scene.is_told(MOVED) {
        vec![step("b", &[]), step("c", &["b"])]
    } else {
        vec![step("a", &[]), step("b", &["a"])]
    };
    plays(scene, steps, |id| {
        (id == "a").then(|| vec![writes("src/a.txt", "half"), needs_the_guide()])
    })
}

/// Why a plan goes back.
const MOVED: &str = "The table has moved";

/// The gate that looks at the plan while it is built sends it back.
async fn sends_the_plan_back(at: &mut Project, run: &RunId) {
    let look = gate_of(at, run);
    at.sends(run, &look, "adjust", ana(), |answer| {
        answer.text = Some(MOVED.to_owned());
    })
    .unwrap();
    at.goes_on(run);
    at.settles().await;
}

/// The open question of the gate that looks at the plan.
fn gate_of(at: &Project, run: &RunId) -> DecisionId {
    let mut open = None;
    for event in events(at, run) {
        match event.body {
            EventBody::DecisionOpened {
                decision,
                decision_kind: DecisionKind::Gate,
                ..
            } => open = Some(decision),
            EventBody::DecisionResolved { decision, .. } if open.as_ref() == Some(&decision) => {
                open = None;
            }
            _ => {}
        }
    }
    open.unwrap_or_else(|| panic!("nobody looks at the plan: {:?}", told(at, run)))
}

/// Reached by: `crates/engine/src/exec_loop/steps.rs`, `crates/domain/src/scheduler.rs`
#[tokio::test]
async fn the_next_plan_starts_from_the_branch_and_not_from_work_left_half_done() {
    let mut at = Project::with(&[("built", LOOKED_AT)], the_next_plan_is_another);
    let run = at.runs("built", None).await;
    let first = ["starts", "a starts", "a asks", "rests"];
    assert_eq!(told(&at, &run), first);
    sends_the_plan_back(&mut at, &run).await;
    let look = gate_of(&at, &run);
    at.sends(&run, &look, "fine", ana(), |_| {}).unwrap();
    at.goes_on(&run);
    at.settles().await;
    assert_eq!(
        at.view(&run).status,
        RunStatus::Finished,
        "{:?}",
        told(&at, &run)
    );
    assert_eq!(says_done(&at, &run), ["b", "c"]);
}

/// The second step of either plan waits for a yes.
fn both_plans_ask(scene: &Scene<'_>) -> Vec<Act> {
    let steps = if scene.is_told(MOVED) {
        vec![asked("b", &[], lets_go())]
    } else {
        vec![step("a", &[]), asked("b", &["a"], lets_go())]
    };
    plays(scene, steps, |_| None)
}

/// Reached by: `crates/engine/src/engine.rs`, `crates/domain/src/scheduler.rs`
#[tokio::test]
async fn an_answer_to_a_question_of_a_plan_that_was_replaced_says_so() {
    let mut at = Project::with(&[("built", LOOKED_AT)], both_plans_ask);
    let run = at.runs("built", None).await;
    let of_the_first = question_about(&at, &run, "b");
    sends_the_plan_back(&mut at, &run).await;
    let look = gate_of(&at, &run);
    at.sends(&run, &look, "fine", ana(), |_| {}).unwrap();
    at.goes_on(&run);
    at.settles().await;

    let of_the_second = question_about(&at, &run, "b");
    assert_ne!(of_the_first, of_the_second, "the next plan asks again");
    let refused = at
        .sends(&run, &of_the_first, "start_it", ana(), |_| {})
        .unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("question_ended"), "{refused}");
    assert!(
        refused.problem.contains("another plan replaced"),
        "{refused}"
    );
    at.sends(&run, &of_the_second, "start_it", ana(), |_| {})
        .unwrap();
    at.goes_on(&run);
    at.settles().await;
    assert_eq!(at.view(&run).status, RunStatus::Finished);
    assert_eq!(says_done(&at, &run), ["a", "b"]);
}

/// A plan of one step that is asked about tomorrow. The one of `request` is as long as the test
/// wants.
fn tomorrow_or_long(scene: &Scene<'_>) -> Vec<Act> {
    plays(scene, vec![asked("a", &[], after_a_day())], |_| None)
}

const LONG: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  work: { kind: agent, permissions: edit, scope: ["src/**"], prompt: '### Current Task (`b`)' }
"#;

/// A run that waits for a day works on nothing, so another one can start. When the day comes it
/// needs a place as any other.
///
/// Reached by: `crates/store/src/sqlite.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_run_that_waits_for_a_day_leaves_its_place_and_takes_one_when_it_comes() {
    let workflows = [("built", BUILT), ("long", LONG)];
    let mut at = Project::with(&workflows, tomorrow_or_long);
    at.runs_one_at_a_time();
    let waits = at.runs("built", None).await;
    assert_eq!(told(&at, &waits), ["starts", "a waits", "rests"]);

    at.cast.hold("b");
    let long = at.starts("long", None).await;
    at.is_there("b").await;
    at.hands.pass(SECONDS_OF_A_DAY);
    assert_eq!(days_that_came(&at), 0, "there is no place for it");
    assert_eq!(told(&at, &waits), ["starts", "a waits", "rests"]);

    at.cast.let_go("b");
    at.settles().await;
    assert_eq!(at.view(&long).status, RunStatus::Finished);
    assert_eq!(days_that_came(&at), 1);
    at.goes_on(&waits);
    at.settles().await;
    at.answers(&waits, "start_it").await;
    at.settles().await;
    assert_eq!(at.view(&waits).status, RunStatus::Finished);
}

fn a_line(scene: &Scene<'_>) -> Vec<Act> {
    let steps = vec![
        step("a", &[]),
        step("b", &["a"]),
        step("c", &["b"]),
        step("d", &["c"]),
    ];
    plays(scene, steps, |_| None)
}

fn two_lines(scene: &Scene<'_>) -> Vec<Act> {
    let steps = vec![
        step("a", &[]),
        step("b", &["a"]),
        step("c", &[]),
        step("d", &["c"]),
    ];
    // The two last ones are at work at once, whatever the machine does.
    plays(scene, steps, |id| match id {
        "b" => Some(vec![
            Act::Arrives("b"),
            Act::WaitsFor("d"),
            writes("src/b.txt", "done\n"),
        ]),
        "d" => Some(vec![
            Act::Arrives("d"),
            Act::WaitsFor("b"),
            writes("src/d.txt", "done\n"),
        ]),
        _ => None,
    })
}

fn three_loose_steps(scene: &Scene<'_>) -> Vec<Act> {
    plays(
        scene,
        vec![step("a", &[]), step("b", &[]), step("c", &[])],
        |_| None,
    )
}

/// A tree costs time and disk, so a step has one of its own only when another can be at work
/// beside it.
///
/// Reached by: `crates/domain/src/plan/work.rs`
#[tokio::test]
async fn a_plan_in_a_line_makes_no_other_tree() {
    let scripts: [(Script, usize); 3] = [(a_line, 0), (two_lines, 4), (three_loose_steps, 3)];
    for (script, trees) in scripts {
        let mut at = Project::with(&[("built", BUILT)], script);
        let run = at.runs("built", None).await;
        assert_eq!(at.view(&run).status, RunStatus::Finished);
        let own = events(&at, &run)
            .into_iter()
            .filter(|event| matches!(event.body, EventBody::TaskStarted { isolated: true, .. }));
        assert_eq!(own.count(), trees, "{:?}", told(&at, &run));
    }
}

/// Two steps at once, then one that waits a day and a yes, and one more.
fn a_little_of_everything(scene: &Scene<'_>) -> Vec<Act> {
    let steps = vec![
        step("a", &[]),
        step("b", &[]),
        asked("c", &["a", "b"], after_a_day()),
        step("d", &["c"]),
    ];
    plays(scene, steps, |_| None)
}

/// When the daemon dies: right after this many events of the run.
struct Death {
    after: usize,
    came: AtomicBool,
    tells: tokio::sync::Notify,
}

impl Death {
    fn strikes(self: &Arc<Self>, at: &Project) {
        let (death, engine) = (Arc::clone(self), Arc::downgrade(&at.engine));
        at.engine.set_run_event_sink(Arc::new(move |run| {
            let events = engine
                .upgrade()
                .map(|engine| engine.events_for_run(run).unwrap().len());
            if events.is_some_and(|events| events >= death.after) {
                death.came.store(true, Ordering::SeqCst);
                death.tells.notify_one();
                // Nothing that comes after the event in the same step of the same thread happens.
                std::panic::resume_unwind(Box::new("the daemon died"));
            }
        }));
    }
}

/// Runs the plan to its end with a daemon that dies after `after` events, and another one that
/// takes its place. Returns the files of the run, the card of its plan, and its log.
fn lives_through(after: usize) -> (Vec<String>, String, Vec<Event>) {
    let death = Arc::new(Death {
        after,
        came: AtomicBool::new(false),
        tells: tokio::sync::Notify::new(),
    });
    // The first daemon and everything it had under way end with its runtime.
    let mut daemon = Runtime::new().unwrap();
    let mut at = Project::with(&[("built", BUILT)], a_little_of_everything);
    let run = daemon.block_on(async {
        let run = at.starts("built", None).await;
        death.strikes(&at);
        run
    });
    let mut died = false;
    for passes in 0.. {
        assert!(passes < 20, "after event {after}: {:?}", told(&at, &run));
        if died {
            daemon.block_on(at.settles());
        } else {
            daemon.block_on(at.settles_unless(death.tells.notified()));
        }
        let came = death.came.load(Ordering::SeqCst);
        if !came && at.view(&run).status == RunStatus::Finished {
            break;
        }
        if !came {
            // The daemon can die as it writes what a person or a day says.
            let says = std::panic::AssertUnwindSafe(|| goes_on_with_a_word(&at, &run));
            let _ = std::panic::catch_unwind(says);
        }
        if death.came.load(Ordering::SeqCst) {
            assert!(!std::mem::replace(&mut died, true), "it dies once");
            // Two threads can write at once, and both die of it. Neither is there after this.
            drop(daemon);
            death.came.store(false, Ordering::SeqCst);
            daemon = Runtime::new().unwrap();
            at.restarts();
            daemon.block_on(async {
                // Somebody else drives the run as the new daemon starts.
                at.goes_on(&run);
                at.comes_back(&run);
            });
        } else {
            daemon.block_on(async { at.goes_on(&run) });
        }
    }
    assert!(
        died || after == usize::MAX,
        "it never came to event {after}"
    );
    let head = at.view(&run).head_commit;
    let mut plans = at.thread(&run).entries.into_iter();
    let card = plans.find(|entry| matches!(entry.body, ThreadEntryBody::Plan { .. }));
    (at.files_at(&head), line(&card.unwrap()), events(&at, &run))
}

/// The day comes, or somebody says yes, whichever the run waits for.
fn goes_on_with_a_word(at: &Project, run: &RunId) {
    let told = told(at, run);
    match told
        .iter()
        .rfind(|says| says.starts_with("c "))
        .map(String::as_str)
    {
        Some("c waits") => {
            at.hands.pass(SECONDS_OF_A_DAY);
            days_that_came(at);
        }
        Some("c asks") => answers(at, run, "c", "start_it"),
        _ => {}
    }
}

/// The loop keeps nothing that the log does not say, so a daemon that dies after any event of the
/// run is one more that reads it.
///
/// Reached by: `crates/domain/src/fold.rs`, `crates/domain/src/plan/work.rs`,
/// `crates/engine/src/engine.rs`, `crates/engine/src/exec_loop/session.rs`,
/// `crates/workspace/src/manager.rs`
#[test]
fn a_daemon_that_dies_after_any_event_leaves_a_run_that_ends_the_same() {
    let (files, card, log) = lives_through(usize::MAX);
    let first = log.iter().position(|event| {
        matches!(&event.body, EventBody::NodeStarted { node, .. } if node.as_str() == "work")
    });
    // The run is over with its last event, and nobody goes on with it.
    let next = AtomicUsize::new(first.unwrap() + 1);
    std::thread::scope(|threads| {
        for _ in 0..8 {
            threads.spawn(|| loop {
                let after = next.fetch_add(1, Ordering::SeqCst);
                if after >= log.len() {
                    break;
                }
                let (same_files, same_card, its_log) = lives_through(after);
                assert_eq!(same_files, files, "after event {after}");
                assert_eq!(same_card, card, "after event {after}");
                let told = told_of(&its_log, "work");
                for once in [
                    "a closed", "b closed", "c asks", "c closed", "d closed", "ends",
                ] {
                    let times = told.iter().filter(|says| *says == once).count();
                    assert_eq!(times, 1, "{once}, after event {after}: {told:?}");
                }
            });
        }
    });
}

/// A run whose daemon died when it was about to close step `a`. `held` is a step that stays at work.
fn dies_before_it_closes(script: Script, held: &'static str) -> (Project, RunId) {
    let daemon = Runtime::new().unwrap();
    let mut at = Project::with(&[("built", BUILT)], script);
    at.cast.hold(held);
    let died = Arc::new(tokio::sync::Notify::new());
    let tells = Arc::clone(&died);
    at.engine.stand_in_the_gaps(Arc::new(move |gap| {
        if gap == Gap::BeforeClosed {
            tells.notify_one();
            std::panic::resume_unwind(Box::new("the daemon died"));
        }
    }));
    let run = daemon.block_on(at.starts("built", None));
    daemon.block_on(at.settles_unless(died.notified()));
    assert_eq!(times(&at, &run, "a closed"), 0);
    at.cast.let_go(held);
    (at, run)
}

/// Another daemon ends the run, with no other session for step `a`.
fn another_ends_it(at: &mut Project, run: &RunId) {
    at.restarts();
    Runtime::new().unwrap().block_on(async {
        at.comes_back(run);
        at.settles().await;
    });
    assert_eq!(at.view(run).status, RunStatus::Finished);
    assert_eq!(times(at, run, "a closed"), 1);
    let sessions = events(at, run).into_iter().filter(|event| {
        matches!(&event.body, EventBody::SessionOpened { task: Some(task), .. } if task.as_str() == "a")
    });
    assert_eq!(sessions.count(), 1, "its work was done");
}

/// An agent can end well and leave nothing to commit. When the daemon dies before it closes the
/// step, the next one goes by what the log says of its agent.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/closing.rs`,
/// `crates/engine/src/exec_loop/tasks.rs`
#[test]
fn a_step_whose_agent_was_done_is_closed_with_no_other_turn() {
    fn looks(scene: &Scene<'_>, beside: Vec<Value>) -> Vec<Act> {
        let mut a = step("a", &[]);
        a["criteria"] = json!([{
            "cmd": "test -f README.md", "guard": true, "proves": "There is one", "proof": [],
        }]);
        a["unproven"] = json!("It only looks.");
        let steps = [vec![a], beside].concat();
        plays(scene, steps, |id| {
            (id == "a").then(|| vec![says("There is one.")])
        })
    }
    let in_the_tree_of_the_run: Script = |scene| looks(scene, Vec::new());
    let on_its_own_tree: Script = |scene| looks(scene, vec![step("c", &[])]);
    for script in [in_the_tree_of_the_run, on_its_own_tree] {
        let (mut at, run) = dies_before_it_closes(script, "c");
        another_ends_it(&mut at, &run);
    }
}

/// A step is on the tree of the run before the log says that it is on the branch. When the daemon
/// dies between the two, the next one takes that commit back and makes it again from the edits
/// the step still has, with no other turn of its agent.
///
/// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/exec_loop/integration.rs`,
/// `crates/engine/src/exec_loop/session.rs`, `crates/workspace/src/manager.rs`
#[test]
fn a_commit_the_log_does_not_know_is_made_again() {
    let in_the_tree_of_the_run: Script = a_line;
    let on_its_own_tree: Script = one_waits_and_one_is_long;
    for script in [in_the_tree_of_the_run, on_its_own_tree] {
        let (mut at, run) = dies_before_it_closes(script, "c");
        assert!(at.has_a_commit_of("src/a.txt"));

        another_ends_it(&mut at, &run);
        let mut head = None;
        for event in events(&at, &run) {
            match event.body {
                EventBody::RunCreated { base_sha, .. } => head = Some(base_sha),
                EventBody::TaskClosed { commit, .. } => {
                    let commit = commit.unwrap();
                    assert_eq!(Some(at.parent_of(&commit)), head, "nothing lands twice");
                    head = Some(commit);
                }
                _ => {}
            }
        }
    }
}
