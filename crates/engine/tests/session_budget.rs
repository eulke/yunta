//! A session's share of the run's token cap is read from what the run has
//! spent so far: settled work, and the usage an open attempt reported that
//! nothing has settled.

use crate::common;

#[path = "session_budget/cross_resume.rs"]
mod cross_resume;

use common::{plan_session, task_yaml, LOOP_CAP_WORKFLOW};
use yunta_core::events::{EventPayload, Failure, NodeEvent, PauseReason, TokenUsage};
use yunta_engine::{RunReport, RunTerminal};
use yunta_testkit::Bench;

const CAPPED: &str = r#"
runners:
  planner:
    - { adapter: mock, model: mock-model }
  executor:
    - { adapter: mock, model: mock-model }
limits:
  max_tokens_per_run: 1000
"#;

/// The two tasks' sessions, in dispatch order: the first reports 400 tokens.
const TASK_SESSIONS: &str = r#"  - steps:
      - { type: usage, input_tokens: 300, output_tokens: 100 }
    effects:
      - { path: a.txt, content: "a" }
    outcome: { type: completed, summary: "did T001" }
  - effects:
      - { path: b.txt, content: "b" }
    outcome: { type: completed, summary: "did T002" }
"#;

/// Two tasks of one loop run one after the other. The first task's session
/// reports 400 tokens, which stay in flight while the loop node is open, so
/// the second task's session is handed what is left of the cap.
#[tokio::test]
async fn a_session_s_share_of_the_cap_counts_what_an_open_attempt_reported() {
    let tasks = format!(
        "tasks:\n{}{}    depends_on: [T001]\n",
        task_yaml("T001", "a", "a.txt", "test -f a.txt"),
        task_yaml("T002", "b", "b.txt", "test -f b.txt"),
    );
    // The adapter reports usage, so the run hands its sessions a cap.
    let fixture = plan_session(&tasks) + TASK_SESSIONS;

    let bench = Bench::new();
    bench
        .run_with_config(LOOP_CAP_WORKFLOW, &fixture, CAPPED)
        .await;

    let shares: Vec<Option<u64>> = bench
        .mock()
        .requests_seen()
        .into_iter()
        .map(|request| request.budget.max_tokens)
        .collect();
    // The planner shares the cap with the loop; the first task has it
    // whole; the second has what the first left.
    assert_eq!(shares, [Some(500), Some(1000), Some(600)]);
}

/// A `parallel` group of one prompt node, the run's only work.
const GROUPED: &str = r#"
name: grouped
nodes:
  - id: group
    kind: parallel
    nodes:
      - { id: inner, kind: prompt, runner: executor, prompt: "Do the work." }
"#;

/// A run in a mode shares the cap among the nodes the mode reaches, the
/// children of a group it includes among them, as a run without modes does.
#[tokio::test]
async fn a_mode_shares_the_cap_with_the_children_of_a_group_it_includes() {
    let session =
        "dialect: claude-code\nsessions:\n  - outcome: { type: completed, summary: done }\n";
    let moded = format!("{GROUPED}modes:\n  only: {{ include: [group] }}\n");
    let mut shares = Vec::new();
    for (workflow, bench) in [
        (GROUPED.to_string(), Bench::new()),
        (moded, Bench::new().in_mode("only")),
    ] {
        bench.run_with_config(&workflow, session, CAPPED).await;
        let seen: Vec<Option<u64>> = bench
            .mock()
            .requests_seen()
            .into_iter()
            .map(|request| request.budget.max_tokens)
            .collect();
        shares.push(seen);
    }
    // The group and its child are both owed the cap: half of it each.
    assert_eq!(shares, [vec![Some(500)], vec![Some(500)]]);
}

const PROMPT_CAPPED_CONFIG: &str = r#"
runners:
  executor:
    - { adapter: mock, model: mock-model }
limits:
  max_tokens_per_run: 100
"#;

const PROMPT_WORKFLOW: &str = r#"
name: prompt-stretch-budget
nodes:
  - id: work
    kind: prompt
    runner: executor
    prompt: "Do the work."
"#;

const CONTEXT_EXHAUSTED_MSG: &str = "Autocompact is thrashing: the context refilled to the limit within 3 turns of the previous compact, 3 times in a row.";

fn node_failed_tokens(events: &[yunta_core::events::StoredEvent], node: &str) -> TokenUsage {
    events
        .iter()
        .find_map(|event| match (event.node_id.as_ref(), event.payload()) {
            (Some(id), Some(EventPayload::Node(NodeEvent::Failed(payload))))
                if id.as_str() == node =>
            {
                Some(payload.tokens_used)
            }
            _ => None,
        })
        .expect("expected node_failed event")
}

fn assert_token_budget_pause(terminal: &RunTerminal, expected_node: &str, used: u64, max: u64) {
    assert!(
        matches!(
            terminal,
            RunTerminal::Paused {
                reason: PauseReason::NodeFailed {
                    node,
                    failure: Failure::TokenBudget { used: u, max: m },
                }
            } if node.as_str() == expected_node && *u == used && *m == max
        ),
        "expected TokenBudget({used}/{max}) on `{expected_node}`, got {terminal:?}"
    );
}

#[tokio::test]
async fn prompt_node_context_exhausted_stretch_enforces_cumulative_budget() {
    let fixture = format!(
        "dialect: claude-code\nsessions:\n  - steps: [{{ type: usage, input_tokens: 80, output_tokens: 0 }}]\n    outcome: {{ type: failed, message: \"{CONTEXT_EXHAUSTED_MSG}\" }}\n  - steps: [{{ type: usage, input_tokens: 30, output_tokens: 0 }}]\n    effects: [{{ path: out.txt, content: done }}]\n    outcome: {{ type: completed, summary: s2 }}\n"
    );
    let bench = Bench::new();
    let RunReport { terminal, .. } = bench
        .run_with_config(PROMPT_WORKFLOW, &fixture, PROMPT_CAPPED_CONFIG)
        .await;

    assert_token_budget_pause(&terminal, "work", 110, 100);
    let shares: Vec<Option<u64>> = bench
        .mock()
        .requests_seen()
        .into_iter()
        .map(|r| r.budget.max_tokens)
        .collect();
    assert_eq!(shares, [Some(100), Some(20)]);
    assert_eq!(
        node_failed_tokens(&bench.events(), "work"),
        TokenUsage {
            input: 110,
            output: 0,
            cached: None
        }
    );
}

#[tokio::test]
async fn prompt_node_stretch_stops_immediately_when_earlier_tokens_exhaust_budget() {
    let fixture = format!(
        "dialect: claude-code\nsessions:\n  - steps: [{{ type: usage, input_tokens: 100, output_tokens: 0 }}]\n    outcome: {{ type: failed, message: \"{CONTEXT_EXHAUSTED_MSG}\" }}\n  - effects: [{{ path: out.txt, content: nope }}]\n    outcome: {{ type: completed, summary: s2 }}\n"
    );
    let bench = Bench::new();
    let RunReport { terminal, .. } = bench
        .run_with_config(PROMPT_WORKFLOW, &fixture, PROMPT_CAPPED_CONFIG)
        .await;

    assert_token_budget_pause(&terminal, "work", 100, 100);
    assert_eq!(bench.mock().requests_seen().len(), 1);
    assert_eq!(
        node_failed_tokens(&bench.events(), "work"),
        TokenUsage {
            input: 100,
            output: 0,
            cached: None
        }
    );
}

const LOOP_BUDGET_WORKFLOW: &str = r#"
name: loop-stretch-budget
nodes:
  - id: plan
    kind: bash
    run: "printf 'tasks:\n  - id: T001\n    title: Make out\n    scope: [out.txt]\n    criteria:\n      - cmd: test -f out.txt\n' > {{node.artifacts}}/tasks.yaml"
    artifacts:
      produces: [tasks]
  - id: implement
    kind: loop
    runner: executor
    depends_on: [plan]
    until: all_tasks_complete
    prompt: "Implement your task."
"#;

#[tokio::test]
async fn loop_task_context_exhausted_retry_enforces_cumulative_budget() {
    let fixture = format!(
        "dialect: claude-code\nsessions:\n  - steps: [{{ type: usage, input_tokens: 80, output_tokens: 0 }}]\n    outcome: {{ type: failed, message: \"{CONTEXT_EXHAUSTED_MSG}\" }}\n  - steps: [{{ type: usage, input_tokens: 30, output_tokens: 0 }}]\n    effects: [{{ path: out.txt, content: done }}]\n    outcome: {{ type: completed, summary: a2 }}\n"
    );
    let bench = Bench::new();
    let RunReport { terminal, .. } = bench
        .run_with_config(LOOP_BUDGET_WORKFLOW, &fixture, PROMPT_CAPPED_CONFIG)
        .await;

    assert_token_budget_pause(&terminal, "implement", 110, 100);
    let shares: Vec<Option<u64>> = bench
        .mock()
        .requests_seen()
        .into_iter()
        .map(|r| r.budget.max_tokens)
        .collect();
    assert_eq!(shares, [Some(100), Some(20)]);
    assert_eq!(
        node_failed_tokens(&bench.events(), "implement"),
        TokenUsage {
            input: 110,
            output: 0,
            cached: None
        }
    );
}

#[tokio::test]
async fn prompt_node_context_exhausted_stretch_records_combined_tokens_on_finish() {
    let fixture = format!(
        "dialect: claude-code\nsessions:\n  - steps: [{{ type: usage, input_tokens: 80, output_tokens: 0 }}]\n    outcome: {{ type: failed, message: \"{CONTEXT_EXHAUSTED_MSG}\" }}\n  - steps: [{{ type: usage, input_tokens: 15, output_tokens: 0 }}]\n    effects: [{{ path: out.txt, content: done }}]\n    outcome: {{ type: completed, summary: s2 }}\n"
    );
    let bench = Bench::new();
    let RunReport { terminal, state } = bench
        .run_with_config(PROMPT_WORKFLOW, &fixture, PROMPT_CAPPED_CONFIG)
        .await;

    assert_eq!(terminal, RunTerminal::Finished);
    let expected = TokenUsage {
        input: 95,
        output: 0,
        cached: None,
    };
    assert_eq!(state.spend().so_far(), expected);
    let finished = bench
        .events()
        .iter()
        .find_map(|e| match (e.node_id.as_ref(), e.payload()) {
            (Some(id), Some(EventPayload::Node(NodeEvent::Finished(p))))
                if id.as_str() == "work" =>
            {
                Some(p.tokens_used)
            }
            _ => None,
        })
        .expect("expected node_finished event");
    assert_eq!(finished, expected);
}

#[tokio::test]
async fn loop_task_retry_stops_immediately_when_earlier_tokens_exhaust_budget() {
    let fixture = format!(
        "dialect: claude-code\nsessions:\n  - steps: [{{ type: usage, input_tokens: 100, output_tokens: 0 }}]\n    outcome: {{ type: failed, message: \"{CONTEXT_EXHAUSTED_MSG}\" }}\n  - effects: [{{ path: out.txt, content: nope }}]\n    outcome: {{ type: completed, summary: a2 }}\n"
    );
    let bench = Bench::new();
    let RunReport { terminal, .. } = bench
        .run_with_config(LOOP_BUDGET_WORKFLOW, &fixture, PROMPT_CAPPED_CONFIG)
        .await;

    assert_token_budget_pause(&terminal, "implement", 100, 100);
    assert_eq!(bench.mock().requests_seen().len(), 1);
    assert_eq!(
        node_failed_tokens(&bench.events(), "implement"),
        TokenUsage {
            input: 100,
            output: 0,
            cached: None
        }
    );
}
