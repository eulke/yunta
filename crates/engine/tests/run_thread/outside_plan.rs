//! What a step of a real run does with a file its plan does not name, as each place that may say
//! it says it: the project, the organization over it, and the person who says yes to the plan.
//! Which of them wins is the domain's, and its own tests hold it; these hold that a run obeys it
//! to its last commit and keeps on record who picked what.

use serde_json::json;
use yunta_domain::event::{DecisionKind, EventBody, RunStatus};
use yunta_domain::id::{RunId, Seq};
use yunta_domain::outside_plan::{
    AnsweredBy, OutsideAnswer, OutsideFile, OutsidePlan, PickedForPlan,
};
use yunta_domain::plan::approval::PlanApproval;
use yunta_engine::notes::AnswerDraft;
use yunta_protocol::views::DecisionView;
use yunta_testkit::plans;

use crate::cast::{answers_notes, says, submits, writes, Act, Scene};
use crate::project::{ana, reader, Project};

/// A plan somebody says yes to, the step that builds it, and a last look that can send all of it
/// back to the plan. `WORK` is the step.
const PLANNED: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
inputs: { request: { type: text } }
nodes:
  plan: { kind: agent, permissions: read, prompt: "Plan the limit. ${inputs.request}", outputs: { tasks: tasks } }
  go:
    kind: gate
    after: [plan]
    ask: always
    shows: [nodes.plan.tasks]
    options: [{ id: go, label: Build it }, { id: adjust, label: Ask for changes, to: plan }]
  work: WORK
  ship:
    kind: gate
    after: [work]
    ask: always
    shows: [changes]
    options: [{ id: ship, label: Ship it }, { id: adjust, label: Ask for changes, to: plan }]
"#;

/// The plan is built step by step, or by one agent that reads all of it.
const STEPS: &str = "{ kind: tasks, after: [go], plan: nodes.plan.tasks, prompt: Build one step. }";
const AGENT: &str = "{ kind: agent, permissions: edit, scope: [src/limit.rs], after: [go], context: [nodes.plan.tasks], prompt: Build the plan. }";

/// What the log holds of a file that a step took with nobody asked.
const BY_ITSELF: (OutsideAnswer, AnsweredBy) = (OutsideAnswer::Allow, AnsweredBy::Rule);

/// The plan names one file, and whoever builds it finds out that it needs another.
fn plays(scene: &Scene<'_>) -> Vec<Act> {
    if scene.is_told("Plan the limit") {
        let mut acts = answers_notes(scene, "It is in the plan.");
        let word = if acts.is_empty() { "thirty" } else { "forty" };
        let step = json!({
            "id": "code", "title": "Say it in the code", "scope": ["src/limit.rs"],
            "criteria": [{ "cmd": format!("grep -q '{word}' src/limit.rs"), "proves": format!("The code says {word}"), "proof": [] }],
            "changes": [{ "at": "src/limit.rs", "what": "Say thirty" }],
        });
        let claim = "The limit is in the code.";
        let plan = plans::filled(json!({ "claim": claim, "steps": [step] }));
        acts.extend([submits("tasks", plan), says("One step.")]);
        return acts;
    }
    vec![
        writes("src/limit.rs", "thirty\n"),
        Act::NeedsFile("src/retry.rs", "The wait is in there."),
        writes("src/retry.rs", "// The limit is in limit.rs.\n"),
        says("The code says it."),
    ]
}

/// A run that waits for a yes to its plan, where the project and the organization over it say
/// this about a file outside of it.
async fn planned(work: &str, project: &str, organization: Option<&str>) -> (Project, RunId) {
    let workflow = PLANNED.replace("WORK", work);
    let mut at = Project::with(&[("planned", &workflow)], plays);
    at.says_outside_plan(project, organization);
    let run = at.runs("planned", Some("Name the limit")).await;
    (at, run)
}

fn bodies(at: &Project, run: &RunId) -> Vec<EventBody> {
    let events = at.engine.events_for_run(run).unwrap();
    events.into_iter().map(|event| event.body).collect()
}

/// The answer to each request of a step, and who gave it.
fn decided(at: &Project, run: &RunId) -> Vec<(OutsideAnswer, AnsweredBy)> {
    let decided = bodies(at, run).into_iter().filter_map(|body| match body {
        EventBody::OutsideDecided { answer, by, .. } => Some((answer, by)),
        _ => None,
    });
    decided.collect()
}

fn waits_for(at: &Project, run: &RunId) -> (DecisionKind, String) {
    let open = at.open(run);
    (open.kind, open.node.to_string())
}

/// The open decision, as `name` reads it.
pub fn read_by(name: &str, at: &Project, run: &RunId) -> DecisionView {
    let (asked, nothing) = (at.open(run).decision, AnswerDraft::default());
    let read = (at.engine).get_decision_for_reader(run, &asked, &nothing, &reader(name, true));
    read.unwrap()
}

/// What the open decision says of a yes to its plan, the same to whoever reads it.
fn approval(at: &Project, run: &RunId) -> Option<PlanApproval> {
    let says = read_by("ana", at, run).approval;
    assert_eq!(says, read_by("leo", at, run).approval);
    says
}

/// The plans of the run, oldest first.
fn plans_of(at: &Project, run: &RunId) -> Vec<Seq> {
    let events = at.engine.events_for_run(run).unwrap();
    let plans = events.iter().filter(|event| {
        matches!(&event.body, EventBody::DocumentAccepted { node, .. } if node.as_str() == "plan")
    });
    plans.map(|event| event.seq).collect()
}

/// Reached by: `crates/domain/src/outside_plan.rs`, `crates/engine/src/tools/session_handler.rs`,
/// `crates/engine/src/exec_loop/closing.rs`
#[tokio::test]
async fn a_step_goes_on_with_a_file_its_plan_does_not_name_and_says_so() {
    let (mut at, run) = planned(STEPS, "", None).await;
    at.answers(&run, "go").await;
    at.settles().await;

    assert_eq!(waits_for(&at, &run), (DecisionKind::Gate, "ship".into()));
    assert_eq!(decided(&at, &run), [BY_ITSELF]);
    let reasons = bodies(&at, &run).into_iter().filter_map(|body| match body {
        EventBody::OutsideAsked { files, why, .. } => Some((files, why)),
        _ => None,
    });
    let told = (
        vec![OutsideFile::at("src/retry.rs")],
        "The wait is in there.".to_owned(),
    );
    assert!(reasons.eq([told]));

    at.answers(&run, "ship").await;
    at.settles().await;
    let done = at.view(&run);
    assert_eq!(done.status, RunStatus::Finished);
    assert_eq!(
        at.text_at(&done.head_commit, "src/retry.rs"),
        "// The limit is in limit.rs.\n",
        "the file it took is in the work it leaves"
    );
}

/// The choice is for the plan it was made with. The plan of the next round is another one, and
/// goes by what the project says until somebody picks again.
///
/// Reached by: `crates/domain/src/fold.rs`, `crates/engine/src/tools/session_handler.rs`,
/// `crates/engine/src/exec_loop/prompt.rs`
#[tokio::test]
async fn the_yes_to_a_plan_picks_for_that_plan_and_not_for_the_next() {
    for work in [STEPS, AGENT] {
        let (mut at, run) = planned(work, "permissions: { outside_plan: ask }", None).await;
        at.answers_with(&run, "go", |yes| yes.outside_plan = Some(OutsidePlan::GoOn))
            .await;
        at.settles().await;
        assert_eq!(waits_for(&at, &run), (DecisionKind::Gate, "ship".into()));
        assert_eq!(decided(&at, &run), [BY_ITSELF]);
        let picked = bodies(&at, &run).into_iter().filter_map(|body| match body {
            EventBody::DecisionResolved { outside_plan, .. } => outside_plan,
            _ => None,
        });
        let with_the_yes = PickedForPlan {
            plan: plans_of(&at, &run)[0],
            picked: OutsidePlan::GoOn,
        };
        assert!(picked.eq([with_the_yes]));

        at.answers_with(&run, "adjust", |back| {
            back.text = Some("Name it once more.".into());
        })
        .await;
        at.settles().await;
        assert_eq!(waits_for(&at, &run), (DecisionKind::Gate, "go".into()));
        assert_eq!(plans_of(&at, &run).len(), 2);
        at.answers(&run, "go").await;
        at.settles().await;
        let asks = (DecisionKind::OutsidePlan, "work".into());
        assert_eq!(waits_for(&at, &run), asks, "{work}");
    }
}

/// Reached by: `crates/engine/src/exec_loop/prompt.rs`, `crates/domain/src/outside_plan.rs`
#[tokio::test]
async fn a_choice_goes_only_with_the_yes_to_a_plan_and_no_looser_than_the_organization() {
    let floor = "permissions: { outside_plan: { ask_in: [migrations/**] } }";
    let (mut at, run) = planned(STEPS, "", Some(floor)).await;
    let before = bodies(&at, &run).len();
    let some = |said: &str| Some(said.parse::<OutsidePlan>().unwrap());

    let refused = at.is_refused(&run, "go", |yes| yes.outside_plan = some("go_on"));
    assert_eq!(refused.rule.as_deref(), Some("outside_plan_too_loose"));
    assert_eq!(
        refused.problem,
        "Your organization picked “Ask first in some cases”. Here you can only be stricter."
    );
    let refused = at.is_refused(&run, "adjust", |back| {
        back.text = Some("Name it once more.".into());
        back.outside_plan = some("never");
    });
    assert_eq!(refused.rule.as_deref(), Some("outside_plan_without_a_plan"));
    assert_eq!(bodies(&at, &run).len(), before, "a refusal leaves nothing");

    let yes = at.open(&run).decision;
    at.answers_with(&run, "go", |yes| yes.outside_plan = some("ask"))
        .await;
    at.settles().await;
    let waits = waits_for(&at, &run);
    assert_eq!(
        waits,
        (DecisionKind::OutsidePlan, "work".into()),
        "stricter"
    );

    let refused = at.is_refused(&run, "allow", |file| file.outside_plan = some("ask"));
    assert_eq!(refused.rule.as_deref(), Some("outside_plan_without_a_plan"));
    let again = |picked: Option<OutsidePlan>| {
        let sent = at.sends(&run, &yes, "go", ana(), |yes| yes.outside_plan = picked);
        sent.map_err(|refused| refused.into_inner().rule.unwrap().into_string())
    };
    let recorded = bodies(&at, &run).len();
    assert_eq!(again(some("ask")), Ok(()), "the answer that was recorded");
    for other in [None, some("never")] {
        assert_eq!(again(other), Err("decision_already_resolved".to_owned()));
    }
    assert_eq!(bodies(&at, &run).len(), recorded);
}

/// A choice somebody writes for a plan stands with what the organization says, and the box tells
/// the two as one before the yes. The run asks where the organization does.
///
/// Reached by: `crates/domain/src/plan/approval.rs`, `crates/domain/src/plan/telling/approval.rs`,
/// `crates/domain/src/outside_plan.rs`
#[tokio::test]
async fn a_choice_of_ones_own_asks_where_the_organization_does_and_says_so() {
    let floor = "permissions: { outside_plan: { ask_in: [src/retry.rs] } }";
    let (mut at, run) = planned(STEPS, "", Some(floor)).await;
    let picked: OutsidePlan = "{ ask_in: [docs/**] }".parse().unwrap();
    let [_, how_far] = approval(&at, &run).unwrap().lines(Some(&picked));
    assert_eq!(
        how_far,
        "Ask first in some cases. In src/retry.rs and docs/**. It goes on in the rest. Only for \
         this plan."
    );
    at.answers_with(&run, "go", |yes| yes.outside_plan = Some(picked))
        .await;
    at.settles().await;
    let asks = (DecisionKind::OutsidePlan, "work".into());
    assert_eq!(waits_for(&at, &run), asks);
}

/// A gate that shows something else asks about no plan, so there is nothing to pick for.
///
/// Reached by: `crates/engine/src/exec_loop/prompt.rs`
#[tokio::test]
async fn a_yes_to_the_change_picks_for_no_plan() {
    let (mut at, run) = planned(STEPS, "", None).await;
    at.answers(&run, "go").await;
    at.settles().await;
    let refused = at.is_refused(&run, "ship", |yes| {
        yes.outside_plan = Some(OutsidePlan::Never);
    });
    assert_eq!(refused.rule.as_deref(), Some("outside_plan_without_a_plan"));
}

/// Whoever answers reads what the engine does with the answer: each way to go on that the decision
/// says nobody can pick is refused with the same words, and every other one is taken.
///
/// Reached by: `crates/domain/src/plan/telling/approval.rs`, `crates/domain/src/outside_plan.rs`,
/// `crates/engine/src/thread.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_decision_about_a_plan_says_which_ways_to_go_on_the_answer_takes() {
    let floor = "permissions: { outside_plan: { ask_in: [migrations/**] } }";
    let always = "defaults: { ask: always }";
    let organization = "Your organization picked “Ask first in some cases”. Here you can only be \
                        stricter.";
    let settings = "Your settings always ask first. Here you can only be stricter.";
    for (work, project, over, refused) in [
        (STEPS, "", None, None),
        (AGENT, "", Some(floor), Some(organization)),
        (STEPS, always, None, Some(settings)),
    ] {
        let (at, run) = planned(work, project, over).await;
        let asked = approval(&at, &run).unwrap();
        assert_eq!(
            asked.yes.iter().map(|yes| yes.as_str()).collect::<Vec<_>>(),
            ["go"]
        );
        let blocked: Vec<_> = asked
            .options
            .iter()
            .filter_map(|way| way.blocked.as_deref())
            .collect();
        assert_eq!(blocked.first().copied(), refused, "{blocked:?}");
        for way in &asked.options {
            let picks = |answer: &str| {
                let picked = Some(way.value.clone());
                let (at, asked) = (&at, at.open(&run).decision);
                at.sends(&run, &asked, answer, ana(), |yes| yes.outside_plan = picked)
            };
            match &way.blocked {
                Some(why) => {
                    let refused = picks("go").unwrap_err();
                    assert_eq!(refused.rule.as_deref(), Some("outside_plan_too_loose"));
                    assert_eq!(refused.problem, *why);
                }
                None => {
                    let refused = picks("adjust").unwrap_err();
                    let rule = refused.rule.as_deref();
                    assert_eq!(rule, Some("outside_plan_without_a_plan"));
                }
            }
        }
        let strictest = asked.options.last().unwrap();
        assert_eq!(strictest.blocked, None);
        at.signs(&run, "go", |yes| {
            yes.outside_plan = Some(strictest.value.clone())
        });
    }
}

/// The first plan asks the person before its only step, and the next one asks nothing.
fn plans_with_a_stop(scene: &Scene<'_>) -> Vec<Act> {
    let mut acts = plays(scene);
    if !scene.is_told("Plan the limit") {
        return acts;
    }
    assert!(
        scene.is_told("- `plan-in-one-go`: "),
        "it knows before it plans"
    );
    let submits = acts
        .iter()
        .position(|act| matches!(act, Act::Calls("submit", _)));
    let submits = submits.unwrap();
    let Act::Calls(tool, plan) = &acts[submits] else {
        unreachable!();
    };
    let mut asks = plan.clone();
    asks["value"]["steps"][0]["ask_first"] = json!({ "what": "Start on the limit" });
    let says = "/steps/0/ask_first: one agent builds the whole plan in one go";
    let refused = Act::IsRefused(tool, asks, says);
    acts.insert(submits, refused);
    acts
}

/// One agent that builds a whole plan never stops to ask, so the card promises no question of it:
/// the plan goes back to its author before anybody reads it. The step can be in a workflow that the
/// one of the agent calls.
///
/// Reached by: `crates/domain/src/check.rs`, `crates/engine/src/engine.rs`,
/// `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/tools/validate.rs`
#[tokio::test]
async fn a_plan_that_one_agent_builds_asks_nothing_in_the_middle() {
    let alone = PLANNED.replace("WORK", AGENT);
    let planning = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
inputs: { request: { type: text } }
outputs: { tasks: nodes.write.tasks }
nodes:
  write: { kind: agent, permissions: read, prompt: "Plan the limit. ${inputs.request}", outputs: { tasks: tasks } }
"#;
    let writer = PLANNED
        .lines()
        .find(|line| line.starts_with("  plan: "))
        .unwrap();
    let calls =
        "  plan: { kind: call, workflow: planning, inputs: { request: \"${inputs.request}\" } }";
    let calling = alone.replace(writer, calls);
    for workflows in [
        vec![("planned", alone.as_str())],
        vec![("planned", calling.as_str()), ("planning", planning)],
    ] {
        let mut at = Project::with(&workflows, plans_with_a_stop);
        let run = at.runs("planned", Some("Name the limit")).await;
        assert_eq!(waits_for(&at, &run), (DecisionKind::Gate, "go".into()));
        let lines = approval(&at, &run).unwrap().lines(None);
        assert!(!lines.join(" ").contains("before step"), "{lines:?}");
    }
}

/// The engine asks and says what a yes starts. A workflow that writes the question adds to that.
///
/// Reached by: `crates/domain/src/outline.rs`, `crates/engine/src/thread.rs`,
/// `crates/engine/src/projection.rs`
#[tokio::test]
async fn a_workflow_adds_its_own_sentence_to_what_a_yes_to_a_plan_says() {
    let shows = "    shows: [nodes.plan.tasks]\n";
    let own = "Read the limit of the service first.";
    let says = format!("    message: {own}\n{shows}");
    for (gate, question, added) in [(shows, "Approve the plan?", None), (&says, own, Some(own))] {
        let workflow = PLANNED.replace("WORK", STEPS).replace(shows, gate);
        let mut at = Project::with(&[("planned", &workflow)], plays);
        let run = at.runs("planned", Some("Name the limit")).await;
        assert_eq!(read_by("ana", &at, &run).question, question);
        let says = approval(&at, &run).unwrap();
        assert_eq!(says.added.as_deref(), added);
        assert_eq!(says.starts, "Changes 1 file on a branch.");
    }
}

/// The lines are about what is to come, so a gate says them while the step waits for the plan it
/// shows, and not of a plan that was built, which another gate can show again.
///
/// Reached by: `crates/domain/src/outline.rs`, `crates/engine/src/thread.rs`,
/// `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_decision_says_what_a_yes_starts_until_the_step_has_the_plan() {
    let again = PLANNED.replace("shows: [changes]", "shows: [nodes.plan.tasks, changes]");
    for work in [STEPS, AGENT] {
        let mut at = Project::with(&[("planned", &again.replace("WORK", work))], plays);
        at.says_outside_plan("permissions: { outside_plan: ask }", None);
        let run = at.runs("planned", Some("Name the limit")).await;
        let lines = [
            "Changes 1 file on a branch.",
            "It asks you before it goes outside the plan, to approve the changes, and if it gets stuck.",
        ];
        assert_eq!(approval(&at, &run).unwrap().lines(None), lines);

        at.answers(&run, "go").await;
        at.settles().await;
        assert_eq!(waits_for(&at, &run).0, DecisionKind::OutsidePlan);
        assert_eq!(approval(&at, &run), None, "a step that asks for a file");
        at.answers(&run, "allow").await;
        at.settles().await;
        assert_eq!(waits_for(&at, &run), (DecisionKind::Gate, "ship".into()));
        assert_eq!(approval(&at, &run), None, "a plan that was built");
        assert_eq!(read_by("ana", &at, &run).question, "Decision on ship");
        let refused = at.is_refused(&run, "ship", |yes| {
            yes.outside_plan = Some(OutsidePlan::Never);
        });
        assert_eq!(refused.rule.as_deref(), Some("outside_plan_without_a_plan"));

        at.answers_with(&run, "adjust", |back| {
            back.text = Some("Name it once more.".into());
        })
        .await;
        at.settles().await;
        assert_eq!(waits_for(&at, &run), (DecisionKind::Gate, "go".into()));
        let next = approval(&at, &run).unwrap();
        assert_eq!(next.lines(None), lines, "the plan of the next round");
    }
}
