use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use serde_json::json;
use yunta_core::port::{AgentEvent, AgentOutcome};
use yunta_core::process::stream::StreamGuard;
use yunta_core::{ProviderId, ToolNaming};

use super::TurnParser;
use crate::action::Checkout;

fn make_parser() -> TurnParser {
    TurnParser::new(
        ProviderId::from("acp-test"),
        Checkout::at(std::path::Path::new(".")),
        ToolNaming::McpPrefixed,
        StreamGuard::continuing(),
        Arc::new(AtomicU64::new(0)),
    )
}

#[test]
fn parse_usage_null_camel_case_keys_do_not_shadow_snake_case_counts() {
    let mut parser = make_parser();
    let outcome = parser.parse_update(&json!({
        "sessionUpdate": "usage_update",
        "inputTokens": null,
        "input_tokens": 101,
        "outputTokens": null,
        "output_tokens": 10,
        "cachedInputTokens": null,
        "cached_input_tokens": null,
        "cachedReadTokens": null,
        "cache_read_input_tokens": 7
    }));
    assert_eq!(
        outcome.events,
        vec![AgentEvent::Usage {
            input_tokens: Some(101),
            output_tokens: Some(10),
            cached_input_tokens: Some(7),
        }]
    );

    let nested_null = parser.parse_update(&json!({
        "sessionUpdate": "usage_update",
        "usage": null,
        "inputTokens": null,
        "input_tokens": 42
    }));
    assert_eq!(
        nested_null.events,
        vec![AgentEvent::Usage {
            input_tokens: Some(42),
            output_tokens: None,
            cached_input_tokens: None,
        }]
    );
}

#[test]
fn null_summary_does_not_shadow_text_in_prompt_result_or_state_update() {
    let mut parser = make_parser();
    let prompt_ev = parser.finish_from_prompt_result(&json!({
        "stopReason": "end_turn",
        "summary": null,
        "text": "prompt fallback text"
    }));
    assert_eq!(
        prompt_ev,
        Some(AgentEvent::Completed {
            result: AgentOutcome {
                summary: "prompt fallback text".to_string(),
            },
        })
    );

    let mut state_parser = make_parser();
    let state_out = state_parser.parse_update(&json!({
        "sessionUpdate": "state_update",
        "state": "idle",
        "summary": null,
        "text": "state fallback text"
    }));
    assert_eq!(
        state_out.terminal,
        Some(AgentEvent::Completed {
            result: AgentOutcome {
                summary: "state fallback text".to_string(),
            },
        })
    );
}
