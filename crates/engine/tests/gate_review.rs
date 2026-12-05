//! A gate that shows what it asks about, and a correction sent back to
//! the session that made the work.
//!
//! The person deciding reads the plan the gate approves — the version
//! the run holds, named on the log by its hash — and an option that sends
//! the run back to the planner asks what should change: those words are
//! what the planner's session picks its work back up with.

use yunta_core::events::{
    ArtifactId, Asks, Claim, EventPayload, GateEvent, NodeEvent, Refusal, SessionEvent, Shown,
};
use yunta_core::refusal::GateRefusal;
use yunta_core::shown::ShownContent;
use yunta_core::{ArtifactKind, HeldEntry};
use yunta_engine::{current_escalation, RunError, RunReport, RunTerminal};
use yunta_testkit::{Bench, MOCK_CONFIG};

use crate::common;
use common::*;

/// A planner, and the gate that shows its plan and may send it back.
const REVIEWED_PLAN: &str = r#"
name: reviewed-plan
nodes:
  - id: plan
    kind: prompt
    runner: planner
    permissions: read-only
    prompt: "Hand over the tasks document."
    artifacts:
      produces: [tasks]
  - id: approve-plan
    kind: gate
    assignee: lead
    message: "Plan registered. Approve?"
    options: [approve, adjust]
    on: { adjust: plan }
    shows: [{ node: plan, kind: tasks }]
"#;

/// Two planner sessions: the first plan, and the one after a correction.
const PLANNER: &str = r#"
dialect: claude-code
sessions:
  - steps:
      - type: run_tool
        tool: yunta_submit_tasks
        arguments:
          document:
            summary: "Make it"
            description: "Writes the file the run is about."
            tasks:
              - { id: T001, title: "Make it", description: "Writes made.txt.", scope: [made.txt], changes: [{ at: made.txt, what: "the file", code: "the file's first line" }], outcome: "made.txt exists", criteria: [{ cmd: "test -f made.txt", proves: "the file exists" }] }
    outcome: { type: completed, summary: "planned" }
  - steps:
      - type: run_tool
        tool: yunta_submit_tasks
        arguments:
          document:
            summary: "Make it"
            description: "Writes the file the run is about."
            tasks:
              - { id: T001, title: "Make it", description: "Writes made.txt.", scope: [made.txt], changes: [{ at: made.txt, what: "the file", code: "the file's first line" }], outcome: "made.txt exists", criteria: [{ cmd: "test -f made.txt", proves: "the file exists" }] }
              - { id: T002, title: "Say it", description: "Writes said.txt.", scope: [said.txt], changes: [{ at: said.txt, what: "the file", code: "the file's first line" }], outcome: "said.txt exists", criteria: [{ cmd: "test -f said.txt", proves: "it was said" }] }
    outcome: { type: completed, summary: "planned again" }
"#;

const SAID: &str = "split the greeting into its own task";

/// Every `gate_waiting` the run recorded, oldest first.
fn waiting(bench: &Bench) -> Vec<yunta_core::events::GateWaitingPayload> {
    bench
        .events()
        .iter()
        .filter_map(|event| match event.payload() {
            Some(EventPayload::Gates(GateEvent::Waiting(waiting))) => Some((**waiting).clone()),
            _ => None,
        })
        .collect()
}

/// Every session the run opened, oldest first.
fn opened(bench: &Bench) -> Vec<yunta_core::events::AgentSessionOpenedPayload> {
    bench
        .events()
        .iter()
        .filter_map(|event| match event.payload() {
            Some(EventPayload::Session(SessionEvent::Opened(opened))) => Some(opened.clone()),
            _ => None,
        })
        .collect()
}

/// The plan the run holds now, as the log names it.
fn held_plan(bench: &Bench) -> Shown {
    let tasks = ArtifactId::Interpreted {
        kind: ArtifactKind::Tasks,
    };
    let state = yunta_replay::RunState::replay(&bench.events());
    let held = state
        .artifacts
        .latest(&tasks, Some(&"plan".into()))
        .expect("the plan is held");
    Shown {
        producer: held.producer.clone(),
        artifact: held.artifact.clone(),
        content_hash: held.content_hash.clone(),
    }
}

#[tokio::test]
async fn the_gate_shows_the_plan_it_asks_about_as_the_run_holds_it() {
    let bench = Bench::new();
    let interaction = SequencedInteraction::choosing(&["approve"]);
    let RunReport { terminal, .. } = bench
        .run_with_interaction(REVIEWED_PLAN, PLANNER, &interaction)
        .await;

    assert_eq!(terminal, RunTerminal::Finished);
    assert_eq!(
        waiting(&bench)[0].shows(),
        [held_plan(&bench)],
        "the decision is recorded against the bytes it was about"
    );
    let shown = interaction.shown();
    let ShownContent::Tasks(review) = &shown[0][0].content else {
        panic!("a tasks document is shown as its tasks: {shown:?}");
    };
    let ids: Vec<&str> = review
        .plan
        .tasks
        .iter()
        .map(|task| task.id.as_str())
        .collect();
    assert_eq!(ids, ["T001"]);
    assert!(
        review.departed.is_empty(),
        "nothing was built yet to depart from it"
    );
    assert!(
        shown[0][0].path.ends_with("artifacts/plan/tasks.yaml"),
        "a plan points to the document the engine runs"
    );
}

/// The question a gate asks a person who approves it, as its log records it.
async fn question_asked_by(workflow: &str) -> Claim {
    let bench = Bench::new();
    let interaction = SequencedInteraction::choosing(&["approve"]);
    bench
        .run_with_interaction(workflow, PLANNER, &interaction)
        .await;
    waiting(&bench)[0].summary().clone()
}

/// A gate asks its own message as written. With no message, it asks to approve
/// the change its plan names. A blank message is none.
#[tokio::test]
async fn a_gate_asks_its_message_as_written_or_else_about_the_change_its_plan_names() {
    let messageless = REVIEWED_PLAN.replace("    message: \"Plan registered. Approve?\"\n", "");
    assert_eq!(
        question_asked_by(&messageless).await,
        Claim::ApprovePlan {
            summary: "Make it".to_string()
        }
    );
    let blank = REVIEWED_PLAN.replace(
        "    message: \"Plan registered. Approve?\"\n",
        "    message: \"  \"\n",
    );
    assert_eq!(
        question_asked_by(&blank).await,
        Claim::ApprovePlan {
            summary: "Make it".to_string()
        }
    );
    assert_eq!(
        question_asked_by(REVIEWED_PLAN).await,
        Claim::Written("Plan registered. Approve?".to_string())
    );
}

#[tokio::test]
async fn an_option_that_sends_the_plan_back_asks_what_should_change() {
    let bench = parked(REVIEWED_PLAN, PLANNER).await;

    let (_, escalation) = current_escalation(
        &bench.manifest(),
        &bench.run_dir(),
        &yunta_replay::RunState::replay(&bench.events()),
    )
    .await
    .unwrap()
    .expect("the run waits on the gate");
    let asks: Vec<(&str, Option<Asks>)> = escalation
        .options()
        .iter()
        .map(|option| (option.id.as_str(), option.asks()))
        .collect();
    assert_eq!(
        asks,
        [
            ("approve", None),
            ("adjust", Some(Asks::Change)),
            ("abort", None)
        ]
    );
    let words: Vec<(&str, Option<String>)> = escalation
        .options()
        .iter()
        .map(|option| (option.id.as_str(), yunta_render::offers::asks(option)))
        .collect();
    assert_eq!(
        words,
        [
            ("approve", None),
            ("adjust", Some("what should change?".to_string())),
            ("abort", None)
        ]
    );
    assert_eq!(
        escalation.shows(),
        [held_plan(&bench)],
        "a parked run rebuilds what the gate shows from the log"
    );
}

#[tokio::test]
async fn a_correction_without_words_is_refused_wherever_it_comes_from() {
    let bench = parked(REVIEWED_PLAN, PLANNER).await;
    let refused = bench.answer_parked("adjust", None).await;
    assert!(
        matches!(
            refused,
            Err(yunta_engine::ResolveGateError::Refused(
                GateRefusal::Unsaid { .. }
            ))
        ),
        "{refused:?}"
    );

    let bench = Bench::new();
    bench.create(REVIEWED_PLAN, PLANNER, MOCK_CONFIG).await;
    let error = bench
        .try_wake_answering(&SequencedInteraction::choosing(&["adjust"]))
        .await
        .expect_err("a correction that says nothing is not a decision");
    assert!(
        matches!(
            error,
            RunError::RefusedAnswer {
                refused: Refusal::Unsaid { .. },
                ..
            }
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_correction_resumes_the_planner_with_the_persons_words() {
    let bench = Bench::new();
    let interaction =
        SequencedInteraction::answering(vec![("adjust", Some(SAID)), ("approve", None)]);
    let RunReport { terminal, .. } = bench
        .run_with_interaction(REVIEWED_PLAN, PLANNER, &interaction)
        .await;

    assert_eq!(terminal, RunTerminal::Finished);
    let opened = opened(&bench);
    assert_eq!(opened.len(), 2, "{opened:?}");
    assert_eq!(opened[1].continues.as_ref(), Some(&opened[0].session_id));
    let resumed = bench.mock().requests_seen()[1].clone();
    assert!(
        resumed.prompt.contains(SAID)
            && resumed.prompt.contains("approve-plan")
            && !resumed.prompt.contains("Hand over the tasks document."),
        "the session is told the review, not the brief again: {}",
        resumed.prompt
    );
    let rerouted = bench.events().iter().any(|event| {
        matches!(
            event.payload(),
            Some(EventPayload::Node(NodeEvent::Rerouted(p))) if yunta_render::failure::sentence(&p.cause).contains(SAID)
        )
    });
    assert!(rerouted, "the reroute says why the plan went back");
    let waiting = waiting(&bench);
    assert_ne!(
        waiting[0].shows(),
        waiting[1].shows(),
        "the second question is about the second plan"
    );
}

#[tokio::test]
async fn without_a_resumable_session_a_fresh_planner_reads_the_review_and_its_plan() {
    // A CLI that runs tools and cannot resume a session: the run starts a fresh one.
    let bench = Bench::new().with_capabilities(yunta_core::Capabilities {
        run_tools: true,
        ..Default::default()
    });
    let interaction =
        SequencedInteraction::answering(vec![("adjust", Some(SAID)), ("approve", None)]);
    let RunReport { terminal, .. } = bench
        .run_with_interaction(REVIEWED_PLAN, PLANNER, &interaction)
        .await;

    assert_eq!(terminal, RunTerminal::Finished);
    let opened = opened(&bench);
    assert_eq!(opened[1].continues, None);
    let fresh = bench.mock().requests_seen()[1].clone();
    assert!(
        fresh.prompt.contains("Hand over the tasks document.")
            && fresh.prompt.contains(SAID)
            && fresh.prompt.contains("artifacts/plan/tasks.yaml"),
        "a fresh session gets the brief, the review and where its plan is: {}",
        fresh.prompt
    );
    let degraded = bench.events().iter().any(|event| {
        matches!(
            event.payload(),
            Some(EventPayload::Session(SessionEvent::CapabilityDegraded(_)))
        )
    });
    assert!(degraded, "the log says the session was not picked back up");
}

/// The same planner and gate under two modes of the workflow's own
/// naming: one runs the gate that shows the plan, the other leaves it out.
fn two_ways() -> String {
    REVIEWED_PLAN.replace(
        "name: reviewed-plan\n",
        "name: reviewed-plan\nmodes:\n  pepito: { include: [plan, approve-plan] }\n  \
         pirulo: { include: [plan] }\n",
    )
}

/// A plan with nothing for a person to read, then — when `refused` —
/// the same plan explained, after the engine refuses the first.
fn unexplained_then_explained(refused: bool) -> String {
    let unexplained = r#"
      - type: run_tool
        tool: yunta_submit_tasks
        EXPECT
        arguments:
          document:
            tasks:
              - { id: T001, title: "Make it", scope: [made.txt], criteria: [{ cmd: "test -f made.txt" }] }"#;
    let explained = r#"
      - type: run_tool
        tool: yunta_submit_tasks
        arguments:
          document:
            summary: "Make it"
            description: "Writes the file the run is about."
            tasks:
              - { id: T001, title: "Make it", description: "Writes made.txt.", scope: [made.txt], changes: [{ at: made.txt, what: "the file", code: "the file's first line" }], outcome: "made.txt exists", criteria: [{ cmd: "test -f made.txt", proves: "the file exists" }] }"#;
    let steps = match refused {
        true => format!(
            "{}{explained}",
            unexplained.replace("EXPECT", "expect: refused")
        ),
        false => unexplained.replace("        EXPECT\n", ""),
    };
    format!(
        "\ndialect: claude-code\nsessions:\n  - steps:{steps}\n    outcome: \
         {{ type: completed, summary: \"planned\" }}\n"
    )
}

/// What the engine said when it refused a submission, as the log
/// carries it.
fn refusals(bench: &Bench) -> Vec<String> {
    bench
        .events()
        .iter()
        .filter_map(|event| match event.payload() {
            Some(EventPayload::Artifacts(yunta_core::events::ArtifactEvent::Submitted(p))) => {
                match &p.outcome {
                    yunta_core::events::SubmissionOutcome::Refused { report } => {
                        Some(serde_json::to_string(report).unwrap())
                    }
                    yunta_core::events::SubmissionOutcome::Accepted { .. } => None,
                }
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_plan_a_gate_will_show_is_refused_until_it_explains_itself() {
    let bench = Bench::new().in_mode("pepito");
    let RunReport { terminal, .. } = bench
        .run(&two_ways(), &unexplained_then_explained(true))
        .await;

    assert!(
        matches!(terminal, RunTerminal::Paused { .. }),
        "{terminal:?}"
    );
    let refusals = refusals(&bench);
    assert_eq!(refusals.len(), 1, "{refusals:?}");
    for code in ["no-summary", "no-description", "unexplained-criterion"] {
        assert!(
            refusals[0].contains(code),
            "the refusal names `{code}`: {}",
            refusals[0]
        );
    }
}

/// How a plan got accepted is part of what a person decides on: the gate
/// shows it with every time it was handed over and what was refused.
#[tokio::test]
async fn the_gate_shows_how_the_plan_was_handed_over() {
    let bench = Bench::new().in_mode("pepito");
    let interaction = SequencedInteraction::choosing(&["approve"]);
    bench
        .run_with_interaction(&two_ways(), &unexplained_then_explained(true), &interaction)
        .await;

    let shown = interaction.shown();
    let ShownContent::Tasks(review) = &shown[0][0].content else {
        panic!("a tasks document is shown as its tasks: {shown:?}");
    };
    let handed = review
        .handed_over
        .as_ref()
        .expect("the log says how the plan was handed over");
    assert_eq!((handed.submissions, handed.refusals), (2, 1));
    assert!(
        handed
            .refused
            .iter()
            .any(|(code, times)| code.as_str() == "no-summary" && *times == 1),
        "{handed:?}"
    );
}

#[tokio::test]
async fn a_plan_no_gate_of_the_run_shows_needs_no_explanation() {
    let bench = Bench::new().in_mode("pirulo");
    let RunReport { terminal, .. } = bench
        .run(&two_ways(), &unexplained_then_explained(false))
        .await;

    assert_eq!(terminal, RunTerminal::Finished);
    assert!(refusals(&bench).is_empty());
}

#[tokio::test]
async fn a_gate_that_shows_a_review_shows_its_findings() {
    let workflow = REVIEWED_PLAN.replace("tasks", "findings");
    let fixture = review_session(&[(
        "halfway",
        "blocking",
        "It stops halfway",
        "a.txt",
        "No end.",
    )]);
    let interaction = SequencedInteraction::choosing(&["approve"]);
    let bench = Bench::new();
    let RunReport { terminal, .. } = bench
        .run_with_interaction(&workflow, &fixture, &interaction)
        .await;

    assert_eq!(terminal, RunTerminal::Finished);
    let shown = interaction.shown();
    let ShownContent::Findings(file) = &shown[0][0].content else {
        panic!("a findings document is shown as its findings: {shown:?}");
    };
    let HeldEntry::Written(entry) = &file.findings[0] else {
        panic!("a session's finding is shown as its own words: {file:?}");
    };
    assert_eq!(entry.title, "It stops halfway");
}
