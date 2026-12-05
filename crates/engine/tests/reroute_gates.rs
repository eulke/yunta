//! A failure sent back to an earlier node re-runs, in order, every node
//! between that node and the one that failed — a gate among them asks
//! again, about what was made again, before the failed node retries.

use crate::common;

use common::SequencedInteraction;
use yunta_engine::{RunReport, RunTerminal};
use yunta_testkit::Bench;

/// `build`, a gate that approves it, and a `ship` that fails once and
/// sends the run back to `build`.
const WORKFLOW: &str = r#"
name: gated-reroute
nodes:
  - id: build
    kind: bash
    run: "echo built >> builds.txt"
  - id: approve
    kind: gate
    depends_on: [build]
    assignee: lead
    message: "Approve the build?"
  - id: ship
    kind: bash
    depends_on: [approve]
    run: "test -e shipped-once || { echo x > shipped-once; exit 1; }"
    on_failure: { goto: build, max_reroutes: 1 }
"#;

#[tokio::test]
async fn a_gate_between_a_correction_and_the_node_that_failed_asks_again_before_that_node_retries()
{
    let interaction = SequencedInteraction::choosing(&["approve", "approve"]);
    let bench = Bench::new();
    let RunReport { terminal, .. } = bench
        .run_with_interaction(
            WORKFLOW,
            "dialect: claude-code\nsessions: []\n",
            &interaction,
        )
        .await;

    assert_eq!(terminal, RunTerminal::Finished);
    assert_eq!(
        interaction.shown().len(),
        2,
        "the gate asks about the build made again"
    );
    let builds = tokio::fs::read_to_string(bench.worktree.join("builds.txt"))
        .await
        .unwrap();
    assert_eq!(builds.lines().count(), 2);
}

const UNSCOPED_REVIEWED_WORK: &str = r#"
name: unscoped-reviewed
nodes:
  - id: work
    kind: prompt
    runner: executor
    prompt: "Draft the work."
  - id: review
    kind: gate
    depends_on: [work]
    assignee: lead
    options: [approve, adjust]
    on: { adjust: work }
"#;

const UNSCOPED_SESSIONS: &str = r#"
dialect: claude-code
sessions:
  - outcome: { type: completed, summary: "first draft" }
  - outcome: { type: completed, summary: "revised draft" }
"#;

const REVIEW_FEEDBACK: &str = "split the greeting into its own task";

fn opened_sessions(bench: &Bench) -> Vec<yunta_core::events::AgentSessionOpenedPayload> {
    use yunta_core::events::{EventPayload, SessionEvent};
    bench
        .events()
        .iter()
        .filter_map(|event| match event.payload() {
            Some(EventPayload::Session(SessionEvent::Opened(opened))) => Some(opened.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn an_unscoped_prompt_node_resumes_its_session_after_gate_reroute() {
    let bench = Bench::new();
    let interaction =
        SequencedInteraction::answering(vec![("adjust", Some(REVIEW_FEEDBACK)), ("approve", None)]);
    let RunReport { terminal, .. } = bench
        .run_with_interaction(UNSCOPED_REVIEWED_WORK, UNSCOPED_SESSIONS, &interaction)
        .await;

    assert_eq!(terminal, RunTerminal::Finished);
    let opened = opened_sessions(&bench);
    assert_eq!(opened.len(), 2, "{opened:?}");
    assert_eq!(opened[1].continues.as_ref(), Some(&opened[0].session_id));
    let resumed = bench.mock().prompts_seen()[1].clone();
    assert!(
        resumed.contains(REVIEW_FEEDBACK) && resumed.contains("review"),
        "the resumed unscoped session receives the gate review: {resumed}"
    );
}

#[tokio::test]
async fn an_unscoped_prompt_node_without_resume_capability_degrades_cleanly_after_gate_reroute() {
    use yunta_core::events::{EventPayload, SessionEvent};
    let bench = Bench::new().with_capabilities(yunta_core::Capabilities {
        run_tools: true,
        ..Default::default()
    });
    let interaction =
        SequencedInteraction::answering(vec![("adjust", Some(REVIEW_FEEDBACK)), ("approve", None)]);
    let RunReport { terminal, .. } = bench
        .run_with_interaction(UNSCOPED_REVIEWED_WORK, UNSCOPED_SESSIONS, &interaction)
        .await;

    assert_eq!(terminal, RunTerminal::Finished);
    let opened = opened_sessions(&bench);
    assert_eq!(opened.len(), 2, "{opened:?}");
    assert_eq!(opened[1].continues, None);
    let degraded = bench.events().iter().any(|event| {
        matches!(
            event.payload(),
            Some(EventPayload::Session(SessionEvent::CapabilityDegraded(p)))
                if p.capability == yunta_core::Capability::ResumeSession
        )
    });
    assert!(
        degraded,
        "missing resume_session on unscoped reroute must log capability_degraded"
    );
}
