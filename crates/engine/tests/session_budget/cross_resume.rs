use crate::common::SequencedInteraction;
use yunta_core::events::{EventPayload, NodeEvent, PauseReason, TokenUsage};
use yunta_engine::{RunReport, RunTerminal};
use yunta_testkit::Bench;

use super::{assert_token_budget_pause, LOOP_BUDGET_WORKFLOW, PROMPT_CAPPED_CONFIG};

fn all_node_failed_tokens(
    events: &[yunta_core::events::StoredEvent],
    node: &str,
) -> Vec<TokenUsage> {
    events
        .iter()
        .filter_map(|event| match (event.node_id.as_ref(), event.payload()) {
            (Some(id), Some(EventPayload::Node(NodeEvent::Failed(payload))))
                if id.as_str() == node =>
            {
                Some(payload.tokens_used)
            }
            _ => None,
        })
        .collect()
}

fn shares_seen(bench: &Bench) -> Vec<Option<u64>> {
    bench
        .mock()
        .requests_seen()
        .into_iter()
        .map(|r| r.budget.max_tokens)
        .collect()
}

fn tokens(input: u64) -> TokenUsage {
    TokenUsage {
        input,
        output: 0,
        cached: None,
    }
}

#[tokio::test]
async fn loop_node_cross_resume_retry_reports_cumulative_token_budget() {
    let fixture = "dialect: claude-code\nsessions:\n  - steps: [{ type: usage, input_tokens: 60, output_tokens: 0 }]\n    outcome: { type: limited }\n  - steps: [{ type: usage, input_tokens: 50, output_tokens: 0 }]\n    effects: [{ path: out.txt, content: done }]\n    outcome: { type: completed, summary: a2 }\n";
    let bench = Bench::new();
    let first = bench
        .run_with_config(LOOP_BUDGET_WORKFLOW, fixture, PROMPT_CAPPED_CONFIG)
        .await;
    assert!(matches!(
        first.terminal,
        RunTerminal::Paused {
            reason: PauseReason::NodeFailed { ref node, .. }
        } if node.as_str() == "implement"
    ));

    let resumed = bench
        .wake_answering(&SequencedInteraction::choosing(&["retry"]))
        .await;
    assert_token_budget_pause(&resumed.terminal, "implement", 110, 100);
    assert_eq!(shares_seen(&bench), [Some(100), Some(40)]);
    assert_eq!(resumed.state.spend().so_far(), tokens(110));
    assert_eq!(
        all_node_failed_tokens(&bench.events(), "implement"),
        vec![tokens(60), tokens(50)]
    );
}

#[tokio::test]
async fn prompt_node_cross_resume_retry_reports_cumulative_token_budget() {
    let workflow = r#"
name: prompt-resume-budget
nodes:
  - id: work
    kind: prompt
    runner: executor
    prompt: "Create out.txt."
    hooks:
      after:
        - run: "test -f out.txt"
"#;
    let fixture = "dialect: claude-code\nsessions:\n  - steps: [{ type: usage, input_tokens: 60, output_tokens: 0 }]\n    outcome: { type: completed, summary: a1 }\n  - steps: [{ type: usage, input_tokens: 50, output_tokens: 0 }]\n    effects: [{ path: out.txt, content: done }]\n    outcome: { type: completed, summary: a2 }\n";
    let bench = Bench::new();
    let first = bench
        .run_with_config(workflow, fixture, PROMPT_CAPPED_CONFIG)
        .await;
    assert!(matches!(
        first.terminal,
        RunTerminal::Paused {
            reason: PauseReason::NodeFailed { ref node, .. }
        } if node.as_str() == "work"
    ));

    let resumed = bench
        .wake_answering(&SequencedInteraction::choosing(&["retry"]))
        .await;
    assert_token_budget_pause(&resumed.terminal, "work", 110, 100);
    assert_eq!(shares_seen(&bench), [Some(100), Some(40)]);
    assert_eq!(resumed.state.spend().so_far(), tokens(110));
    assert_eq!(
        all_node_failed_tokens(&bench.events(), "work"),
        vec![tokens(60), tokens(50)]
    );
}

#[tokio::test]
async fn cross_resume_enforces_prior_spend_from_earlier_nodes() {
    let workflow = r#"
name: prior-node-spend
nodes:
  - id: prep
    kind: prompt
    runner: executor
    prompt: "Prepare."
  - id: work
    kind: prompt
    runner: executor
    depends_on: [prep]
    prompt: "Create out.txt."
    hooks:
      after:
        - run: "test -f out.txt"
"#;
    let fixture = "dialect: claude-code\nsessions:\n  - steps: [{ type: usage, input_tokens: 20, output_tokens: 0 }]\n    outcome: { type: completed, summary: prep }\n  - steps: [{ type: usage, input_tokens: 50, output_tokens: 0 }]\n    outcome: { type: completed, summary: a1 }\n  - steps: [{ type: usage, input_tokens: 35, output_tokens: 0 }]\n    effects: [{ path: out.txt, content: done }]\n    outcome: { type: completed, summary: a2 }\n";
    let bench = Bench::new();
    let first = bench
        .run_with_config(workflow, fixture, PROMPT_CAPPED_CONFIG)
        .await;
    assert!(matches!(
        first.terminal,
        RunTerminal::Paused {
            reason: PauseReason::NodeFailed { ref node, .. }
        } if node.as_str() == "work"
    ));

    let resumed = bench
        .wake_answering(&SequencedInteraction::choosing(&["retry"]))
        .await;
    assert_token_budget_pause(&resumed.terminal, "work", 85, 80);
    assert_eq!(shares_seen(&bench), [Some(50), Some(80), Some(30)]);
    assert_eq!(resumed.state.spend().so_far(), tokens(105));
}

#[tokio::test]
async fn loop_next_task_stops_without_opening_session_when_cap_already_spent() {
    let workflow = r#"
name: two-task-exact-cap
nodes:
  - id: plan
    kind: bash
    run: "printf 'tasks:\n  - id: T001\n    title: One\n    scope: [one.txt]\n    criteria:\n      - cmd: test -f one.txt\n  - id: T002\n    title: Two\n    depends_on: [T001]\n    scope: [two.txt]\n    criteria:\n      - cmd: test -f two.txt\n' > {{node.artifacts}}/tasks.yaml"
    artifacts:
      produces: [tasks]
  - id: implement
    kind: loop
    runner: executor
    depends_on: [plan]
    until: all_tasks_complete
    prompt: "Implement your task."
"#;
    let fixture = "dialect: claude-code\nsessions:\n  - steps: [{ type: usage, input_tokens: 100, output_tokens: 0 }]\n    effects: [{ path: one.txt, content: one }]\n    outcome: { type: completed, summary: t1 }\n  - effects: [{ path: two.txt, content: two }]\n    outcome: { type: completed, summary: t2 }\n";
    let bench = Bench::new();
    let RunReport { terminal, state } = bench
        .run_with_config(workflow, fixture, PROMPT_CAPPED_CONFIG)
        .await;

    assert_token_budget_pause(&terminal, "implement", 100, 100);
    assert_eq!(bench.mock().requests_seen().len(), 1);
    assert_eq!(state.spend().so_far(), tokens(100));
}

#[tokio::test]
async fn non_agent_gate_and_bash_nodes_do_not_dilute_session_token_share() {
    let workflow = r#"
name: prompt-gate-prompt
nodes:
  - id: a
    kind: prompt
    runner: executor
    prompt: "Step A."
  - id: g
    kind: gate
    depends_on: [a]
    assignee: lead
  - id: b
    kind: prompt
    runner: executor
    depends_on: [g]
    prompt: "Step B."
"#;
    let fixture = "dialect: claude-code\nsessions:\n  - steps: [{ type: usage, input_tokens: 45, output_tokens: 0 }]\n    outcome: { type: completed, summary: a_done }\n  - steps: [{ type: usage, input_tokens: 10, output_tokens: 0 }]\n    outcome: { type: completed, summary: b_done }\n";
    let bench = Bench::new();
    let interaction = SequencedInteraction::choosing(&["approve"]);
    let RunReport { terminal, state } = bench
        .run_full(workflow, fixture, PROMPT_CAPPED_CONFIG, &interaction)
        .await;

    assert_eq!(terminal, RunTerminal::Finished);
    assert_eq!(shares_seen(&bench), [Some(50), Some(55)]);
    assert_eq!(state.spend().so_far(), tokens(55));
}
