//! What each option of a decision is called, and what the run goes on with when somebody takes
//! it: the words and the arrow of its button.

use serde_json::json;
use yunta_domain::event::RunStatus;
use yunta_domain::id::RunId;
use yunta_domain::ingestion::{Destination, WorkItemEnvelope};
use yunta_engine::engine::WorkToAdmit;
use yunta_providers::port::SessionFailureCause;

use crate::cast::{says, Act, Scene};
use crate::project::{ana, lines, Project};
use crate::stories::{small, webhooks, REQUEST, SMALL, SMALL_REQUEST, WEBHOOKS};

const HEADER: &str = "version: 1
defaults: { runner: builder, on_failure: { \"*\": ask } }
nodes:
";

/// Each workflow here is `HEADER` and these nodes.
const NODES: &[(&str, &str)] = &[
    (
        "window",
        "  check: { kind: command, script: \"true\" }
  window:
    kind: gate
    after: [check]
    message: Release now?
    options:
      - { id: go, label: release it now }
      - { id: hold, label: Hold it }
      - { id: again, label: Check it again, to: check }
  release: { kind: command, after: [window], when: 'gates.window == \"go\"', script: \"true\" }
  tell: { kind: command, after: [release], script: \"true\" }
",
    ),
    (
        "deploy",
        "  live: { kind: call, workflow: window }
",
    ),
    (
        "sorted",
        "  what:
    kind: gate
    message: What kind of change is it?
    options: [{ id: bug, label: Bug fix }, { id: feature, label: Feature }]
  depth:
    kind: gate
    after: [what]
    message: How deep does it go?
    options: [{ id: quick, label: Quick }, { id: thorough, label: Thorough }]
  change: { kind: command, when: 'gates.depth == \"quick\"', script: \"true\" }
  plan: { kind: command, when: 'gates.depth == \"thorough\"', script: \"true\" }
  build: { kind: command, after: [plan], when: 'gates.depth == \"thorough\"', script: \"true\" }
  ship:
    kind: gate
    after: [what, depth, change, build]
    message: Ship it?
    options: [{ id: ship, label: Ship it }, { id: keep, label: Keep it here }]
  send: { kind: command, after: [ship], when: 'gates.ship == \"ship\"', script: \"true\" }
",
    ),
    (
        "rethought",
        "  depth:
    kind: gate
    message: How deep does it go?
    options: [{ id: quick, label: Quick }, { id: thorough, label: Thorough }]
  look:
    kind: agent
    permissions: edit
    scope: tree
    after: [depth]
    prompt: Look whether quick is enough.
",
    ),
    (
        "tidied",
        "  review: { kind: agent, permissions: read, prompt: Look for something small. }
  ship:
    kind: gate
    after: [review]
    message: Ship it?
    shows: [findings]
    options: [{ id: ship, label: Ship it }, { id: keep, label: Keep it here }]
  mend: { kind: command, after: [ship], when: 'open(\"minor\") > 0', script: \"true\" }
  tell: { kind: command, after: [ship], when: 'open(\"minor\") == 0', script: \"true\" }
",
    ),
    (
        "polished",
        "  fix: { kind: tasks, plan: self, prompt: \"Plan and fix this: name the longest wait\" }
  good:
    kind: gate
    after: [fix]
    message: Is it good?
    options: [{ id: good, label: It is }, { id: rough, label: It is rough }]
  polish: { kind: tasks, plan: self, after: [good], when: 'gates.good == \"rough\"', prompt: \"Plan and fix this: polish it\" }
",
    ),
    (
        "limited",
        "  answer:
    kind: agent
    permissions: edit
    scope: tree
    prompt: Say it past the limit of the provider.
",
    ),
];

fn project() -> Project {
    let workflows: Vec<(&str, String)> = NODES
        .iter()
        .map(|(name, nodes)| (*name, HEADER.to_owned() + nodes))
        .collect();
    let mut workflows: Vec<(&str, &str)> = workflows
        .iter()
        .map(|(name, text)| (*name, text.as_str()))
        .collect();
    workflows.extend(SMALL);
    Project::with(&workflows, plays)
}

fn plays(scene: &Scene<'_>) -> Vec<Act> {
    if scene.is_told("Look whether quick is enough") {
        let asks = json!({
            "gate": "depth", "to": "thorough",
            "reason": "the change touches three services: billing, mail and search",
        });
        return vec![
            Act::Calls("request_reopen", asks),
            says("I ask for more depth."),
        ];
    }
    if scene.is_told("Look for something small") {
        let finding = json!({
            "title": "The guide could say more", "severity": "minor", "detail": "It is short.",
            "location": { "kind": "tree", "path": "docs/webhooks.md", "line": 3 },
        });
        return vec![
            Act::Calls("post_finding", finding),
            says("One small thing."),
        ];
    }
    if scene.is_told("Say it past the limit of the provider") {
        return vec![Act::Fails(SessionFailureCause::Limit {
            come_back_at: Some("60".into()),
            message: "Too many requests".into(),
        })];
    }
    small(scene)
}

/// Each option of the decision that is open: `Approve plan -> implement (3 tasks)`.
fn choices(at: &Project, run: &RunId) -> Vec<String> {
    let decision = at.open(run).decision;
    let view = at.engine.get_decision(run, &decision).unwrap();
    let choice = view.menu.iter().map(|option| {
        let name = option.label.as_str();
        let steps: Vec<&str> = option
            .to_node
            .iter()
            .chain(&option.next_nodes)
            .map(|step| step.as_str())
            .collect();
        let tasks = option.next_task_count;
        let tasks = tasks.map_or_else(String::new, |tasks| format!(" ({tasks} tasks)"));
        format!("{name} -> {}{tasks}", steps.join(", "))
    });
    choice.collect()
}

#[tokio::test]
async fn an_option_goes_by_the_name_its_workflow_gives_it() {
    let mut at = Project::with(&[("webhooks", WEBHOOKS)], webhooks);
    let run = at.runs("webhooks", Some(REQUEST)).await;
    assert_eq!(
        choices(&at, &run),
        [
            "Approve plan -> implement (3 tasks)",
            "Ask for changes -> plan"
        ]
    );
    at.starts_the_database();
    at.answers(&run, "approve").await;
    at.settles().await;
    assert_eq!(
        choices(&at, &run),
        ["Ship pull request -> pr", "Ask for changes -> plan"],
        "the plan is built by then, so its tasks do not come next"
    );
}

#[tokio::test]
async fn a_step_the_answer_rules_out_does_not_come_next() {
    let mut at = project();
    let run = at.runs("window", None).await;
    assert_eq!(
        choices(&at, &run),
        [
            "Release it now -> release",
            "Hold it -> tell",
            "Check it again -> check"
        ]
    );
    let called = at.runs("deploy", None).await;
    assert_eq!(
        choices(&at, &called),
        [
            "Release it now -> live/release",
            "Hold it -> live/tell",
            "Check it again -> live/check"
        ]
    );
}

#[tokio::test]
async fn a_step_that_waits_for_more_than_the_answer_does_not_come_next() {
    let mut at = project();
    let run = at.runs("sorted", None).await;
    assert_eq!(choices(&at, &run), ["Bug fix -> depth", "Feature -> depth"]);
    at.answers(&run, "bug").await;
    at.settles().await;
    assert_eq!(choices(&at, &run), ["Quick -> change", "Thorough -> plan"]);
    at.answers(&run, "quick").await;
    at.settles().await;
    assert_eq!(choices(&at, &run), ["Ship it -> send", "Keep it here -> "]);
}

/// Reached by: `crates/engine/src/engine.rs`, `crates/domain/src/scheduler.rs`
#[tokio::test]
async fn the_step_an_answer_starts_is_the_one_foreseen() {
    let mut at = project();
    let tidied = at.runs("tidied", None).await;
    assert_eq!(
        choices(&at, &tidied),
        ["Ship it -> tell", "Keep it here -> tell"],
        "the answer settles the finding that the other step waits for"
    );
    at.answers(&tidied, "ship").await;
    at.settles().await;
    let visits = |step: &str| {
        let steps = at.view(&tidied).route.nodes;
        let step = steps.iter().find(|one| one.path.as_str() == step);
        step.unwrap().visits
    };
    assert_eq!((visits("tell"), visits("mend")), (1, 0));

    let called = at.runs("release", None).await;
    assert_eq!(
        choices(&at, &called),
        ["Publish -> release", "Leave them -> release"],
        "the last gate of a called workflow ends the call"
    );
}

/// What a stranger asked for waits at a door before any step, and one of its two answers opens it.
///
/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn an_answer_that_runs_nothing_names_no_step() {
    let at = project();
    let envelope: WorkItemEnvelope = serde_json::from_value(json!({
        "source": "tracker", "external_id": "PAY-7", "fingerprint": "tracker:PAY-7",
        "idempotency_key": "7", "target": { "project_id": "default", "workflow": "window" },
        "trigger_actor": { "external_account_id": "somebody" }, "content_trust": "external_untrusted",
        "payload": { "title": "Release it", "body_markdown": "Now." },
    }))
    .unwrap();
    let destination = Destination::of_target(&envelope.target);
    let asked = WorkToAdmit::new(envelope, destination);
    let taken = at.engine.ingest_work_item(&asked, None, ana()).await;
    let run = taken.unwrap().run_id;
    assert_eq!(
        choices(&at, &run),
        [
            "Approve untrusted work item and run -> check",
            "Close without running -> "
        ]
    );
}

#[tokio::test]
async fn a_step_that_writes_its_own_plan_has_no_tasks_yet() {
    let mut at = project();
    let run = at.runs("polished", None).await;
    assert_eq!(choices(&at, &run), ["It is -> ", "It is rough -> polish"]);
}

#[tokio::test]
async fn an_option_of_the_engine_says_what_it_does_and_which_step_goes_on() {
    let mut at = project();
    at.limits_visits(2);
    let run = at.runs("report", None).await;
    assert_eq!(choices(&at, &run), ["Retry step -> report", "Stop run -> "]);
    at.answers(&run, "retry").await;
    at.settles().await;
    at.answers(&run, "retry").await;
    at.settles().await;
    assert_eq!(
        choices(&at, &run),
        ["Grant the run 1 more visit -> report", "Stop run -> "]
    );

    let asks = at.runs("brief", Some(SMALL_REQUEST)).await;
    assert_eq!(choices(&at, &asks), ["Send answers -> brief"]);
    let reaches = at.runs("guide", Some(SMALL_REQUEST)).await;
    assert_eq!(
        choices(&at, &reaches),
        [
            "Allow it -> change",
            "Allow all in this run -> change",
            "Do without it -> change"
        ]
    );
}

#[tokio::test]
async fn an_agent_that_asks_to_change_an_answer_says_why_beside_the_question() {
    let mut at = project();
    let run = at.runs("rethought", None).await;
    at.answers(&run, "quick").await;
    at.settles().await;
    assert_eq!(
        lines(&at.thread(&run)).last().unwrap(),
        "How deep does it go? | The look step asks to change the answer it had. The change touches three services: billing, mail and search. | open"
    );
    assert_eq!(
        choices(&at, &run),
        ["Reopen to thorough -> look", "Keep current option -> look"]
    );
}

/// Nothing brings such a run back when the limit lifts, so nothing may say that it does.
#[tokio::test]
async fn a_run_stopped_by_a_limit_of_its_provider_waits_for_somebody_to_resume_it() {
    let mut at = project();
    let run = at.runs("limited", None).await;
    at.hands.pass(3_600);
    at.engine.tick_expired_decisions().await.unwrap();
    let view = at.view(&run);
    assert_eq!(view.status, RunStatus::Stopped);
    assert_eq!(
        lines(&at.thread(&run)).last().unwrap(),
        "stopped: The provider's limit was reached"
    );
}
