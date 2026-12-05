//! Cumulative token and timeout budget enforcement across fresh-session
//! retries in `task_cycle`.

use std::time::Duration;

use tokio_util::sync::CancellationToken;
use yunta_adapters::MockAdapter;
use yunta_core::events::{TaskCause, Timed};
use yunta_core::port::{AgentEvent, Budget};
use yunta_core::{Capabilities, ScopeExpansionMode};
use yunta_engine::TaskOutcome;

use super::scripted::{drive_task_with_budget, ScriptedRuntime, SessionPlan, TurnStep};
use super::tools::{call_mcp_tool, completed_turn, simple_task};

fn usage_and_complete(tokens: u64, summary: &str) -> Vec<AgentEvent> {
    let mut events = vec![AgentEvent::Usage {
        input_tokens: Some(tokens),
        output_tokens: Some(0),
        cached_input_tokens: None,
    }];
    events.extend(completed_turn(summary));
    events
}

fn ask_expansion_turn(tokens: u64) -> TurnStep {
    TurnStep::of(move |req, _| {
        Box::pin(async move {
            assert_eq!(req.budget.max_tokens, Some(100));
            let ep = req.run_tools_endpoint.unwrap();
            let args = serde_json::json!({ "paths": ["b.txt"], "reason": "need b" });
            call_mcp_tool(
                &ep.url,
                ep.token.expose(),
                "yunta_request_scope_expansion",
                args,
            )
            .await;
            usage_and_complete(tokens, "escalated under red")
        })
    })
}

#[tokio::test]
async fn escalated_red_criteria_fresh_session_retry_enforces_cumulative_budget() {
    let task = simple_task(&["a.txt"], "test -f b.txt");
    let first = SessionPlan::from_turns(vec![ask_expansion_turn(80)]);
    let second = SessionPlan::from_turns(vec![TurnStep::of(|req, _| {
        Box::pin(async move {
            assert_eq!(req.budget.max_tokens, Some(20));
            std::fs::write(req.cwd.join("b.txt"), "ok\n").unwrap();
            usage_and_complete(30, "wrote b.txt over cap")
        })
    })]);
    let runtime = ScriptedRuntime::new(vec![first, second]);
    let budget = Budget {
        max_tokens: Some(100),
        timeout: None,
    };
    let (result, _) = drive_task_with_budget(
        &task,
        &*runtime,
        ScopeExpansionMode::Ask,
        true,
        budget,
        &CancellationToken::new(),
    )
    .await;

    let report = result.expect("budget stop produces Blocked report");
    assert_eq!(
        report.outcome,
        TaskOutcome::Blocked {
            cause: TaskCause::TokenBudget {
                used: 110,
                max: 100
            }
        }
    );
    assert_eq!(report.attempts.len(), 2);
    assert_eq!(
        report
            .attempts
            .iter()
            .map(|a| a.tokens.total())
            .sum::<u64>(),
        110
    );
}

#[tokio::test]
async fn context_exhausted_timeout_carryover_stops_with_initial_timeout() {
    let task = simple_task(&["a.txt"], "test -f a.txt");
    let msg = "Autocompact is thrashing: the context refilled to the limit within 3 turns of the previous compact, 3 times in a row.";
    let yaml = format!(
        r#"
dialect: claude-code
sessions:
  - steps:
      - {{ type: note, text: "slow", after_ms: 100 }}
    outcome: {{ type: failed, message: "{msg}" }}
  - outcome: {{ type: hang }}
"#
    );
    let runtime = MockAdapter::from_yaml(&yaml)
        .unwrap()
        .narrowed(Capabilities::default());
    let budget = Budget {
        max_tokens: None,
        timeout: Some(Duration::from_millis(500)),
    };
    let (result, _) = drive_task_with_budget(
        &task,
        &runtime,
        ScopeExpansionMode::Deny,
        false,
        budget,
        &CancellationToken::new(),
    )
    .await;

    let report = result.expect("timeout stop produces Blocked report");
    assert_eq!(
        report.outcome,
        TaskOutcome::Blocked {
            cause: TaskCause::TimedOut {
                after_ms: 500,
                timed: Timed::Session,
            }
        }
    );
    let requests = runtime.requests_seen();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].budget.timeout.unwrap() < Duration::from_millis(500));
}
