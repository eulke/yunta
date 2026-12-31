//! What the card of a plan says of a run that really went that way: whose words it answers, how long
//! the work took and what earlier runs took. The words themselves are the domain's, and its own
//! tests hold them; these hold that a run gives them what is true of it.

use serde_json::{json, Value};
use yunta_contract::planning::PLANNING;
use yunta_domain::event::{Actor, DecisionKind, Surface};
use yunta_domain::id::{Digest, RunId};
use yunta_domain::plan::card::{
    LaneBar, LaneMark, PlanBlockBody, PlanCard, PlanPanes, PlanTarget, StepRow, TouchRow,
};
use yunta_domain::plan::PlanDocument;
use yunta_domain::spend::Prices;
use yunta_engine::notes::AnswerDraft;
use yunta_engine::thread::RunReader;
use yunta_protocol::methods::{PartNote, RunResumeParams};
use yunta_protocol::thread::{RunThread, ThreadEntryBody};
use yunta_providers::port::SessionFailureCause;
use yunta_testkit::plans;

use crate::cast::{answers_notes, says, stays_in, submits, writes, Act, Scene};
use crate::models::sonnet;
use crate::project::{ana, reader, steps, within, Project};
use crate::stories::ASKED_BEFORE;

const HOUR: i64 = 60 * 60;

const IN_A_SETTING: &str = "In a setting";
const SECRET: &str = "tok-live-4242-abcdef";

const HEADER: &str = "version: 1
defaults: { role: builder, on_failure: { \"*\": ask } }
inputs: { request: { type: text } }
nodes:
  plan: { kind: agent, permissions: read, prompt: \"Plan the limit. ${inputs.request}\", outputs: { tasks: tasks } }
";

const GATE: &str = "  go:
    kind: gate
    after: [plan]
    ask: always
    message: Build it like this?
    shows: [nodes.plan.tasks]
    options: [{ id: go, label: Build it }, { id: adjust, label: Ask for changes, to: plan }]
";

/// Each workflow here is `HEADER`, `GATE` for one that asks about its plan, and these nodes.
const WORKFLOWS: &[(&str, bool, &str)] = &[
    ("builds", false, "  work: { kind: tasks, after: [plan], plan: nodes.plan.tasks, prompt: \"Build one step. ${inputs.request}\" }\n"),
    ("asks", true, "  work: { kind: tasks, after: [go], plan: nodes.plan.tasks, prompt: \"Build one step. ${inputs.request}\" }\n"),
    ("asks-too", true, "  work: { kind: tasks, after: [go], plan: nodes.plan.tasks, prompt: \"Build one step. ${inputs.request}\" }\n"),
    ("only-plans", true, ""),
    (
        "ships",
        true,
        "  work: { kind: tasks, after: [go], plan: nodes.plan.tasks, prompt: \"Build one step. ${inputs.request}\" }
  review: { kind: agent, permissions: read, after: [work], prompt: Look at the change. }
  tests: { kind: command, run: test, invariant: true }
  ship:
    kind: gate
    after: [review]
    ask: always
    message: Ship it?
    shows: [changes, findings]
    options: [{ id: ship, label: Ship it }, { id: adjust, label: Ask for changes, to: plan }]
  pr: { kind: pull_request, after: [ship], title: Name the longest wait }
",
    ),
    (
        "proves-ahead",
        false,
        "  spec: { kind: agent, permissions: read, context: [nodes.plan.tasks], prompt: Write one proof for each step., outputs: { spec: spec } }
  go:
    kind: gate
    after: [spec]
    ask: always
    message: Build it like this?
    shows: [nodes.plan.tasks, nodes.spec.spec]
    options: [{ id: go, label: Build it }, { id: adjust, label: Ask for changes, to: plan }]
  work: { kind: tasks, after: [go], plan: nodes.plan.tasks, spec: nodes.spec.spec, prompt: Build one step. }
",
    ),
];

/// What two tests of the project say before any run, in a project whose steps are proven ahead.
const TESTS_THERE: [(&str, &str); 2] = [
    (
        "tests/adds.sh",
        "# tok-live-4242-abcdef\ngrep -q 'wait' src/retry.rs\n",
    ),
    ("tests/changes.sh", "grep -q 'sixty' src/limit.rs\n"),
];

fn project() -> Project {
    let sources = WORKFLOWS.iter().map(|(name, asks, nodes)| {
        let gate = if *asks { GATE } else { "" };
        (*name, format!("{HEADER}{gate}{nodes}"))
    });
    let sources: Vec<(&str, String)> = sources.collect();
    let workflows: Vec<(&str, &str)> = sources
        .iter()
        .map(|(name, source)| (*name, source.as_str()))
        .collect();
    Project::with(&workflows, plays)
}

/// Two steps, one after the other: the first makes a file and the second changes one.
fn two_steps() -> Value {
    plans::filled(json!({
        "claim": "The limit is in the code and in the guide.",
        "choices": [{
            "id": "where", "question": "Where does the limit live?",
            "picked": { "name": "In the code", "says": "Every wait goes through it." },
            "others": [{ "name": IN_A_SETTING, "says": "One more thing to set." }],
        }],
        "steps": [
            {
                "id": "code", "title": "Say it in the code", "scope": ["src/limit.rs"],
                "criteria": [{ "cmd": "grep -q 'thirty' src/limit.rs", "proves": "The code says thirty", "proof": [] }],
                "changes": [{ "at": "src/limit.rs", "what": "Say thirty" }],
            },
            {
                "id": "text", "title": "Say it in the guide", "scope": ["docs/webhooks.md"],
                "depends_on": ["code"],
                "criteria": [{ "cmd": "grep -q 'seconds' docs/webhooks.md", "proves": "The guide says seconds", "proof": [] }],
                "changes": [{ "at": "docs/webhooks.md", "what": "Say seconds" }],
            },
        ],
    }))
}

/// One proof for each of [`two_steps`]. The first writes over both of [`TESTS_THERE`]: it adds to
/// one of them and changes what the other expects.
fn proofs_ahead() -> Value {
    let [(adds, had), (changes, _)] = TESTS_THERE;
    let file = |path: &str, content: &str| json!({ "path": path, "content": content });
    let more = format!("{had}grep -q 'thirty' src/limit.rs\n");
    json!({ "tasks": {
        "code": {
            "files": [file(adds, &more), file(changes, "grep -q 'thirty' src/limit.rs\n")],
            "tests": [{ "cmd": format!("sh {changes}"), "proves": "The code says thirty" }],
        },
        "text": {
            "files": [file("tests/guide.sh", "grep -q 'seconds' docs/webhooks.md\n")],
            "tests": [{ "cmd": "sh tests/guide.sh", "proves": "The guide says seconds" }],
        },
    } })
}

/// What the agents do. The request of a run says what is odd about it.
fn plays(scene: &Scene<'_>) -> Vec<Act> {
    if scene.is_told("Write one proof for each step") {
        return vec![submits("spec", proofs_ahead()), says("Two proofs.")];
    }
    if scene.is_told("As your contract says") {
        return plans_as_told(scene);
    }
    if scene.is_told("Plan the limit") {
        let mut plan = two_steps();
        if scene.is_told("Give it days") {
            plan["starts"] = json!("2026-08-07");
        }
        if scene.is_told("Quote the machine") {
            plan = quotes_the_machine();
        }
        if scene.is_told("Prove it ahead") {
            let [(adds, _), (changes, _)] = TESTS_THERE;
            plan["steps"][0]["scope"] = json!(["src/limit.rs", adds, changes]);
            plan["steps"][1]["scope"] = json!(["docs/webhooks.md", "tests/guide.sh"]);
        }
        if scene.is_told("Test it all") {
            let command = &mut plan["steps"][0]["criteria"][0]["cmd"];
            *command = json!(format!("sh ci/test.sh && {}", command.as_str().unwrap()));
        }
        let answers = answers_notes(scene, "It is a setting now.");
        if scene.is_told(&prefers(IN_A_SETTING)) {
            let choice = &mut plan["choices"][0];
            let (picked, other) = (choice["picked"].take(), choice["others"][0].take());
            choice["picked"] = other;
            choice["others"][0] = picked;
        }
        let mut acts = answers;
        acts.extend([submits("tasks", plan), says("Two steps.")]);
        return acts;
    }
    if scene.is_told("### Current Task (`code`)") {
        let mut acts = vec![says("I am writing the limit.")];
        if scene.is_told("Run out of quota") && scene.model == "claude-opus-5-6" {
            let message = "You've hit your limit".to_owned();
            acts.push(Act::Fails(SessionFailureCause::QuotaExhausted { message }));
            return acts;
        }
        if scene.is_told("Reach further") && !scene.is_told(ASKED_BEFORE) {
            acts.push(Act::NeedsFile("src/retry.rs", "The wait is in there."));
            return acts;
        }
        acts.extend([
            writes("src/limit.rs", "thirty\n"),
            stays_in("code", "cat src/limit.rs"),
            says("The code says it."),
        ]);
        return acts;
    }
    if scene.is_told("### Current Task (`text`)") {
        return vec![
            writes("docs/webhooks.md", "Up to thirty seconds.\n"),
            stays_in("text", "cat docs/webhooks.md"),
            says("The guide says it."),
        ];
    }
    vec![says("Nothing to say about it.")]
}

/// An agent that knows of a plan what its session tells it and nothing else. It takes the example
/// it is shown, gets two things wrong, and mends each where the refusal says it is.
fn plans_as_told(scene: &Scene<'_>) -> Vec<Act> {
    assert!(scene.is_told(PLANNING), "nobody says how to write a plan");
    let example = scene.prompt.split("```json\n").nth(1);
    let example = example.and_then(|rest| rest.split("\n```").next());
    let mut plan: Value = serde_json::from_str(example.expect("an example")).unwrap();
    plan["why"]["from"] = json!(["src/retry.rs:1"]);
    plan["steps"][0]["criteria"][0]["cmd"] = json!("false");
    plan["steps"][0]["takes"] = json!("short");
    plan["summary"] = json!("Cap the wait");
    let patch = |path, value| json!({ "path": path, "value": value });
    let handed_in = json!({ "output": "tasks", "value": plan });
    vec![
        Act::IsRefused("submit", handed_in, "/summary: there is no such field"),
        Act::IsRefused(
            "patch_submission",
            patch("/summary", Value::Null),
            "/steps/0/takes: invalid",
        ),
        Act::Calls("patch_submission", patch("/steps/0/takes", json!("9m"))),
        says("One step."),
    ]
}

fn prefers(option: &str) -> String {
    format!("Prefer: {option}")
}

/// A plan with what the machine keeps to itself in every text that can hold it.
fn quotes_the_machine() -> Value {
    fn places(value: &Value, at: &str, found: &mut Vec<String>) {
        match value {
            Value::String(_) => found.push(at.to_owned()),
            Value::Array(items) => {
                for (nth, item) in items.iter().enumerate() {
                    places(item, &format!("{at}/{nth}"), found);
                }
            }
            Value::Object(fields) => {
                for (name, field) in fields {
                    places(field, &format!("{at}/{name}"), found);
                }
            }
            _ => {}
        }
    }
    let mut plan = serde_json::to_value(PlanDocument::example()).unwrap();
    plan["steps"][0]["criteria"][0]["cmd"] = json!("false");
    let mut found = Vec::new();
    places(&plan, "", &mut found);
    for place in found {
        let was = plan.pointer(&place).cloned().unwrap();
        let quoted = format!("{} {SECRET}", was.as_str().unwrap());
        *plan.pointer_mut(&place).unwrap() = json!(quoted);
        let read = serde_json::from_value::<PlanDocument>(plan.clone());
        let holds = read.is_ok_and(|plan| yunta_domain::plan::check::faults(&plan).is_empty());
        if !holds {
            *plan.pointer_mut(&place).unwrap() = was;
        }
    }
    plan
}

/// The last plan of the thread, with its document.
pub fn last_plan(thread: &RunThread) -> (&PlanCard, &Digest) {
    let mut entries = thread.entries.iter().rev();
    let plan = entries.find_map(|entry| match &entry.body {
        ThreadEntryBody::Plan { card, document, .. } => Some((card, document)),
        _ => None,
    });
    plan.expect("a plan")
}

fn card(thread: &RunThread) -> PlanCard {
    last_plan(thread).0.clone()
}

/// The plan beside the question a person has to answer now.
fn asked_beside(at: &Project, run: &RunId) -> PlanCard {
    let (asked, nothing) = (at.open(run).decision, AnswerDraft::default());
    let ana = reader("ana", true);
    let asked = (at.engine).get_decision_for_reader(run, &asked, &nothing, &ana);
    asked.unwrap().card.expect("a plan beside the question")
}

fn panes(at: &Project, run: &RunId) -> PlanPanes {
    let thread = at.thread(run);
    let (card, document) = last_plan(&thread);
    let read = (at.engine).run_plan(run, document, &reader("ana", true));
    let read = read.unwrap();
    assert_eq!(read.card, *card, "one plan, one card");
    read.panes
}

/// Every row of the steps as a person would read it out.
fn rows(card: &PlanCard) -> Vec<String> {
    let rows = steps(card).rows.iter().map(|row| match row {
        StepRow::Step(step) => {
            let says = [format!("{}. {}", step.step.number, step.title.text)];
            let says = says.into_iter().chain(step.says.iter().cloned());
            says.collect::<Vec<_>>().join(", ")
        }
        StepRow::Person {
            who, what, past, ..
        } => format!("{who} {what}{}", if *past { ", answered" } else { "" }),
        StepRow::After { says, .. } => says.clone(),
        other => panic!("{other:?}"),
    });
    rows.collect()
}

fn bars(card: &PlanCard, nth: usize) -> &[LaneBar] {
    match &steps(card).rows[nth] {
        StepRow::Step(step) => &step.bars,
        other => panic!("{other:?}"),
    }
}

fn marks(card: &PlanCard, nth: usize) -> Vec<LaneMark> {
    bars(card, nth).iter().map(|bar| bar.mark).collect()
}

/// `1 min, estimated`.
fn fact(card: &PlanCard, name: &str) -> String {
    let mut blocks = card.blocks.iter();
    let facts = blocks.find_map(|block| match &block.body {
        PlanBlockBody::Facts { facts } => Some(facts),
        _ => None,
    });
    let fact = facts.unwrap().iter().find(|fact| fact.name == name);
    let fact = fact.unwrap_or_else(|| panic!("no {name}: {facts:?}"));
    let says = std::iter::once(fact.value.as_str()).chain(fact.small.as_deref());
    says.collect::<Vec<_>>().join(", ")
}

/// What a round changed, with its heading first.
fn since(card: &PlanCard) -> Vec<String> {
    let mut blocks = card.blocks.iter();
    let since = blocks.find_map(|block| match &block.body {
        PlanBlockBody::Since { rows } => Some((block.heading.clone(), rows)),
        _ => None,
    });
    let (heading, rows) = since.expect("what changed since");
    let rows = rows.iter().map(|row| format!("{}: {}", row.what, row.says));
    heading.into_iter().chain(rows).collect()
}

/// The texts of the notes the links of a card write.
fn notes(card: &PlanCard) -> Vec<String> {
    fn within(value: &Value, notes: &mut Vec<String>) {
        if let Ok(PlanTarget::Note { text, .. }) = serde_json::from_value(value.clone()) {
            notes.push(text);
        }
        match value {
            Value::Array(items) => items.iter().for_each(|item| within(item, notes)),
            Value::Object(fields) => fields.values().for_each(|field| within(field, notes)),
            _ => {}
        }
    }
    let mut notes = Vec::new();
    within(&serde_json::to_value(card).unwrap(), &mut notes);
    notes
}

async fn resumes(at: &Project, run: &RunId) {
    let resume = RunResumeParams {
        run_id: run.clone(),
        grant: None,
        agent_profile_override: None,
        model: None,
    };
    at.engine.resume_run(&resume, ana()).await.unwrap();
}

/// Reached by: `crates/engine/src/thread.rs`, `crates/domain/src/plan/telling/since.rs`
#[tokio::test]
async fn a_card_names_whose_note_it_answers_for_whoever_reads_it() {
    let mut at = project();
    let run = at.runs("ships", Some("Name the limit")).await;
    let first = card(&at.thread(&run));
    let asked = notes(&first).into_iter();
    let asked: Vec<String> = asked
        .filter(|note| *note == prefers(IN_A_SETTING))
        .collect();
    assert_eq!(
        asked.len(),
        1,
        "the card offers the other option: {first:#?}"
    );

    at.answers_with(&run, "adjust", |answer| {
        answer.notes = vec![PartNote {
            part: yunta_domain::document::Part::parse("choice:where").unwrap(),
            passage: None,
            text: asked[0].clone(),
        }];
    })
    .await;
    at.settles().await;
    let as_read_by = |name: &str| since(&card(&at.read(&run, name, true)));
    assert_eq!(
        as_read_by("ana"),
        ["What your note changed", "Choice: In a setting, your pick"]
    );
    assert_eq!(
        as_read_by("ben"),
        [
            "What ana's note changed",
            "Choice: In a setting, ana's pick"
        ]
    );

    // The gate shows the same card, to the same reader.
    let gate = at.open(&run).decision;
    for name in ["ana", "ben"] {
        let nothing = AnswerDraft::default();
        let asks = (at.engine).get_decision_for_reader(&run, &gate, &nothing, &reader(name, true));
        let shown = asks.unwrap().card.expect("the gate shows a plan");
        assert_eq!(shown, card(&at.read(&run, name, true)));
    }

    // Who says yes changes nothing of whose note it was.
    let ben = Actor::person("ben", Surface::Web);
    at.signs_as(&run, "go", ben, |_| {});
    let settled = card(&at.read(&run, "ben", true));
    assert_eq!(settled.title, "Plan");
    assert_eq!(since(&settled)[0], "What ana's note changed");
    assert_eq!(
        notes(&settled),
        Vec::<String>::new(),
        "nothing changes it now"
    );
}

/// A proof written ahead can add to a file of tests or change what one of them expects, and only
/// the text the project had says which. The machine keeps a word of that text to itself, and that
/// is no change.
///
/// Reached by: `crates/domain/src/plan/existing_tests.rs`, `crates/engine/src/changes.rs`,
/// `crates/engine/src/thread/service.rs`
#[tokio::test]
async fn a_test_that_a_proof_written_ahead_changes_is_told_before_the_yes() {
    let mut at = project();
    at.keeps_a_secret(SECRET);
    for (path, text) in TESTS_THERE {
        at.has_file(path, text);
    }
    let run = at.runs("proves-ahead", Some("Prove it ahead")).await;
    let asked = asked_beside(&at, &run);
    let mut blocks = asked.blocks.iter();
    let first = blocks.find_map(|block| match &block.body {
        PlanBlockBody::First { rows } => Some(rows),
        _ => None,
    });
    let first = first.expect("something to look at first").iter();
    let first: Vec<_> = first
        .map(|row| format!("{} {}", row.what, row.why))
        .collect();
    assert_eq!(
        first,
        ["Step 1 changes an existing test. `tests/changes.sh`: its proof shows what it expects now."]
    );
}

/// Reached by: `crates/engine/src/working_time.rs`
#[tokio::test]
async fn an_hour_of_waiting_is_in_no_time_of_the_card_and_opens_no_try() {
    let mut at = project();
    let run = at.runs("builds", Some("Reach further")).await;
    let asks = card(&at.thread(&run));
    assert_eq!(asks.title, "Plan in progress");
    assert_eq!(
        rows(&asks),
        [
            "1. Say it in the code, needs you",
            "2. Say it in the guide, after 1",
        ]
    );
    at.hands.pass(HOUR);
    assert_eq!(card(&at.thread(&run)), asks, "nobody worked in that hour");

    at.cast.hold("code");
    at.answers(&run, "allow").await;
    at.is_there("code").await;
    let works = card(&at.thread(&run));
    assert_eq!(rows(&works)[0], "1. Say it in the code, working now");
    assert_eq!(marks(&works, 0), [LaneMark::Working]);
    assert_eq!(fact(&works, "Time"), "1 min, of about 10 min");

    at.engine.stop_run(&run, ana()).await.unwrap();
    at.settles().await;
    let stopped = card(&at.thread(&run));
    at.hands.pass(HOUR);
    assert_eq!(
        card(&at.thread(&run)),
        stopped,
        "a stopped run does not work"
    );

    at.cast.let_go("code");
    resumes(&at, &run).await;
    let built = card(&at.thread(&run));
    assert_eq!(built.title, "Plan done");
    assert_eq!(
        rows(&built),
        ["1. Say it in the code", "2. Say it in the guide, after 1"],
        "whoever came next went on with the same try"
    );
    assert_eq!(marks(&built, 0), [LaneMark::Done]);
    assert_eq!(bars(&built, 0)[0].from.0, 0);
    assert_eq!(fact(&built, "Time"), "1 min, planned about 10 min");
}

/// Reached by: `crates/engine/src/working_time.rs`
#[tokio::test]
async fn a_plan_with_days_counts_every_hour_and_tells_a_step_by_its_day() {
    let mut at = project();
    let run = at.runs("builds", Some("Give it days. Reach further")).await;
    let when = |card: &PlanCard| match &steps(card).rows[0] {
        StepRow::Step(step) => step.when.clone(),
        other => panic!("{other:?}"),
    };
    let asks = card(&at.thread(&run));
    assert_eq!(
        when(&asks).as_deref(),
        Some("5 min"),
        "it is all on a Friday"
    );
    at.hands.pass(HOUR);
    let later = card(&at.thread(&run));
    assert_ne!(steps(&later).now, steps(&asks).now, "the hour is in it");
    assert_eq!(when(&later).as_deref(), Some("60 min"));

    at.hands.pass(24 * HOUR);
    let next_day = card(&at.thread(&run));
    assert_eq!(when(&next_day).as_deref(), Some("Fri to Sat"));
    assert_eq!(rows(&next_day)[0], "1. Say it in the code, needs you");
}

/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_step_that_failed_and_was_built_again_shows_both_tries() {
    let mut at = project();
    let run = at.runs("builds", Some("Test it all")).await;
    let failed = card(&at.thread(&run));
    assert_eq!(rows(&failed)[0], "1. Say it in the code, failed");
    assert_eq!(marks(&failed, 0), [LaneMark::Failed]);
    assert_eq!(failed.says.as_deref(), Some("0 of 2 steps done, 1 failed"));
    assert_eq!(at.open(&run).kind, DecisionKind::Failure);
    assert_eq!(
        asked_beside(&at, &run),
        failed,
        "whoever answers reads another plan"
    );

    at.starts_the_database();
    at.cast.hold("code");
    at.answers(&run, "retry").await;
    at.is_there("code").await;
    let again = card(&at.thread(&run));
    assert_eq!(
        rows(&again)[0],
        "1. Say it in the code, second try, working now"
    );
    assert_eq!(marks(&again, 0), [LaneMark::Failed, LaneMark::Working]);

    at.cast.let_go("code");
    at.settles().await;
    let built = card(&at.thread(&run));
    assert_eq!(built.title, "Plan done");
    assert_eq!(rows(&built)[0], "1. Say it in the code, second try");
    assert_eq!(marks(&built, 0), [LaneMark::Failed, LaneMark::Done]);
}

/// Reached by: `crates/engine/src/thread/building.rs`
#[tokio::test]
async fn an_agent_that_lost_its_model_halfway_leaves_its_try_to_the_next_one() {
    let mut at = project();
    let run = at.runs("builds", Some("Run out of quota")).await;
    let stopped = card(&at.thread(&run));
    assert_eq!(marks(&stopped, 0).len(), 1, "{:#?}", steps(&stopped).rows);

    at.answers_with(&run, "retry", |answer| answer.model = Some(sonnet()))
        .await;
    at.settles().await;
    let built = card(&at.thread(&run));
    assert_eq!(built.title, "Plan done");
    assert_eq!(
        rows(&built)[0],
        "1. Say it in the code",
        "nothing it did failed"
    );
    assert_eq!(marks(&built, 0), [LaneMark::Done]);
}

#[tokio::test]
async fn a_run_closed_halfway_says_what_nobody_finished_and_what_nobody_began() {
    let mut at = project();
    at.cast.hold("code");
    let run = at.starts("builds", Some("Name the limit")).await;
    at.is_there("code").await;
    at.engine.stop_run(&run, ana()).await.unwrap();
    at.settles().await;
    let stopped = card(&at.thread(&run));
    assert_eq!(stopped.title, "Plan in progress", "somebody can resume it");

    at.engine.close_run(&run, ana()).await.unwrap();
    let closed = card(&at.thread(&run));
    assert_eq!(closed.title, "Plan stopped");
    assert_eq!(
        rows(&closed),
        [
            "1. Say it in the code, stopped",
            "2. Say it in the guide, after 1, not started",
        ]
    );
    assert_eq!(marks(&closed, 0), [LaneMark::Stopped]);
}

/// Reached by: `crates/engine/src/thread/service.rs`, `crates/domain/src/plan/forecast.rs`
#[tokio::test]
async fn three_runs_of_the_same_workflow_say_how_long_a_plan_takes() {
    let mut at = project();
    let guess = (
        "about 10 min, estimated",
        "not known yet, too few past runs",
    );
    let says = |card: &PlanCard| (fact(card, "Time"), fact(card, "Cost"));
    let mut learnt = Vec::new();
    for workflow in ["asks", "asks", "asks-too", "asks", "asks"] {
        let run = at.runs(workflow, Some("Name the limit")).await;
        let gate = at.open(&run).decision;
        let first = at.engine.get_decision(&run, &gate).unwrap().card.unwrap();
        let (time, cost) = says(&first);
        assert_eq!((time.as_str(), cost.as_str()), guess, "nobody waits");
        if let Some(reads) = at.engine.learn_from_earlier_runs(&run) {
            within(reads).await.unwrap();
        }
        learnt.push(says(&card(&at.thread(&run))));
        at.answers(&run, "go").await;
        at.settles().await;
        assert_eq!(card(&at.thread(&run)).title, "Plan done");
    }
    let guess = (guess.0.to_owned(), guess.1.to_owned());
    assert_eq!(learnt[0], guess);
    assert_eq!(learnt[3], guess, "two runs, and one of another workflow");
    let by_three = (
        "about 1 min, from 3 past runs",
        "about $0.05, to build, from past runs",
    );
    assert_eq!(learnt[4], (by_three.0.to_owned(), by_three.1.to_owned()));
}

/// The plan and what opens beside it are sentences, so the engine writes them again for somebody
/// who may not see prices.
///
/// Reached by: `crates/domain/src/plan/telling/facts.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn who_may_not_see_prices_reads_none_in_a_plan() {
    let mut at = project();
    let run = at.runs("asks", Some("Name the limit")).await;
    at.answers(&run, "go").await;
    at.settles().await;
    let read_with = |prices| {
        let who = RunReader {
            prices,
            ..reader("ana", true)
        };
        let thread = at.engine.run_thread(&run, &who).unwrap();
        let (card, document) = last_plan(&thread);
        let read = at.engine.run_plan(&run, document, &who).unwrap();
        assert_eq!(read.card, *card, "one plan, one card");
        read
    };
    let shown = fact(&read_with(Prices::Shown).card, "Cost");
    assert!(shown.starts_with('$'), "{shown}");

    let hidden = read_with(Prices::Hidden);
    assert_eq!(fact(&hidden.card, "Cost"), "Not shown, on this machine");
    assert_eq!(
        hidden.panes.cost.notes,
        ["Prices are not shown on this machine."]
    );
    let all = serde_json::to_string(&hidden).unwrap();
    assert!(!all.contains('$'), "{all}");
}

/// Reached by: `crates/contract/src/session.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn an_agent_writes_a_plan_from_what_its_session_tells_it() {
    let mut at = project();
    let run = at.runs("asks", Some("As your contract says")).await;
    let shown = serde_json::to_string(&card(&at.thread(&run))).unwrap();
    assert!(shown.contains(&PlanDocument::example().claim), "{shown}");
}

/// Reached by: `crates/domain/src/outline.rs`
#[tokio::test]
async fn a_workflow_that_only_plans_promises_nothing_after_the_plan() {
    let mut at = project();
    let run = at.runs("only-plans", Some("Name the limit")).await;
    let open = card(&at.thread(&run));
    let two = ["1. Say it in the code", "2. Say it in the guide, after 1"];
    assert_eq!(rows(&open), two);
    assert_eq!(notes(&open), [prefers(IN_A_SETTING)]);

    at.answers(&run, "go").await;
    at.settles().await;
    let settled = card(&at.thread(&run));
    assert_eq!(settled.title, "Plan");
    assert_eq!(rows(&settled), two);
    assert_eq!(notes(&settled), Vec::<String>::new());
}

/// Reached by: `crates/engine/src/thread.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_plan_that_quotes_a_secret_shows_it_nowhere() {
    let written = quotes_the_machine();
    let quotes = written.to_string().matches(SECRET).count();
    assert!(quotes >= 30, "it quotes it {quotes} times: {written:#}");

    let mut at = project();
    at.keeps_a_secret(SECRET);
    let run = at.runs("asks", Some("Quote the machine")).await;
    let thread = at.thread(&run);
    let (shown, document) = last_plan(&thread);
    assert!(shown.blocks.len() > 8, "{shown:#?}");
    let ana = reader("ana", true);
    let plan = at.engine.run_plan(&run, document, &ana).unwrap();
    let gate = at.open(&run).decision;
    let nothing = AnswerDraft::default();
    let gate = (at.engine).get_decision_for_reader(&run, &gate, &nothing, &ana);
    let read = [
        ("the thread", serde_json::to_string(&thread).unwrap()),
        ("its card", serde_json::to_string(&plan.card).unwrap()),
        ("its panes", serde_json::to_string(&plan.panes).unwrap()),
        (
            "the gate",
            serde_json::to_string(&gate.unwrap().card).unwrap(),
        ),
    ];
    for (what, text) in read {
        assert!(!text.contains(SECRET), "{what} shows it: {text}");
        assert!(text.contains("No webhook retry") || what == "its panes");
    }
}

#[tokio::test]
async fn a_plan_that_left_in_a_pull_request_says_which_one() {
    let mut at = project();
    let run = at.runs("ships", Some("Name the limit")).await;
    let proposed = card(&at.thread(&run));
    let ahead = [
        "Then review and tests",
        "You approve the change before opening a PR to main",
    ];
    assert_eq!(rows(&proposed)[2..], ahead);
    assert_eq!(fact(&proposed, "Undo"), "All of it, until you ship");

    // The tests fail where the run was about to ask, and somebody answers that.
    at.answers(&run, "go").await;
    at.settles().await;
    assert_eq!(at.open(&run).kind, DecisionKind::Failure);
    at.starts_the_database();
    at.answers(&run, "retry").await;
    at.settles().await;
    let built = card(&at.thread(&run));
    assert_eq!(built.title, "Plan done");
    assert_eq!(rows(&built)[2..], ahead, "nobody answered the gate yet");
    assert_eq!(asked_beside(&at, &run), built, "the gate shows no plan");
    assert_eq!(
        fact(&built, "Undo"),
        "All of it, nothing has left the branch"
    );

    at.answers(&run, "ship").await;
    at.settles().await;
    let number = at.view(&run).pull_request.unwrap().number;
    let shipped = card(&at.thread(&run));
    assert_eq!(
        rows(&shipped)[3],
        "You approve the change before opening a PR to main, answered"
    );
    assert_eq!(
        fact(&shipped, "Undo"),
        format!("Revert one change, pull request #{number}")
    );
    assert_eq!(fact(&shipped, "Touches"), "2 files");
}

/// Reached by: `crates/engine/src/changes.rs`, `crates/workspace/src/git.rs`
#[tokio::test]
async fn the_panes_of_a_plan_say_which_file_is_new_and_who_planned_it() {
    let mut at = project();
    let run = at.runs("asks", Some("Name the limit")).await;
    let touched = |panes: &PlanPanes| -> Vec<String> {
        let row = |row: &TouchRow| format!("{} {}", row.says, row.what);
        panes.touches.rows.iter().map(row).collect()
    };
    let proposed = panes(&at, &run);
    assert_eq!(
        touched(&proposed),
        ["new src/limit.rs", "changes docs/webhooks.md"]
    );
    assert_eq!(
        proposed.sources.planned_by.as_deref(),
        Some("builder · Opus 5.6 · High, 1 min")
    );
    at.answers(&run, "go").await;
    at.settles().await;
    assert_eq!(
        touched(&panes(&at, &run)),
        ["added src/limit.rs", "changed docs/webhooks.md"],
        "a file is new for the project the run started from"
    );
}
