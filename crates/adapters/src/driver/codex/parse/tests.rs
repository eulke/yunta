use super::*;
use serde_json::json;

#[test]
fn a_retry_error_notification_ends_nothing() {
    let mut parser = TurnParser::new(
        ProviderId::from("codex"),
        Checkout::at(std::path::Path::new("/")),
        StreamGuard::continuing(),
    );
    let mut tracker = TokenUsageTracker::new(false);
    for message in [
        "Reconnecting... 2/5 (unexpected status 503 Service Unavailable)",
        "stream disconnected before completion",
        "You've hit your usage limit. Try again later.",
    ] {
        let outcome = parser.parse_notification(
            "error",
            &json!({
                "threadId": "t1",
                "turnId": "turn-1",
                "willRetry": true,
                "error": { "message": message },
            }),
            &mut tracker,
            None,
        );
        assert!(outcome.events.is_empty(), "{message}");
        assert!(outcome.terminal.is_none(), "{message}");
    }
}

#[test]
fn both_apostrophes_are_codex_limit_phrases() {
    for message in [
        "You\u{2019}ve hit your usage limit. Try again later.",
        "You've hit your usage limit. Try again later.",
    ] {
        assert_eq!(
            failure_cause(message, None),
            FailureCause::Limit { resets_at: None },
            "{message}"
        );
    }
}

#[test]
fn token_usage_tracker_emits_monotonic_deltas() {
    let mut fresh = TokenUsageTracker::new(false);
    assert_eq!(
        fresh.record_notification(&json!({
            "tokenUsage": {
                "total": { "inputTokens": 100, "outputTokens": 20, "cachedInputTokens": 10 },
                "last": { "inputTokens": 100, "outputTokens": 20, "cachedInputTokens": 10 },
            }
        })),
        Some(AgentEvent::Usage {
            input_tokens: Some(100),
            output_tokens: Some(20),
            cached_input_tokens: Some(10),
        })
    );
    assert_eq!(
        fresh.record_notification(&json!({
            "tokenUsage": {
                "total": { "inputTokens": 100, "outputTokens": 20, "cachedInputTokens": 10 },
                "last": { "inputTokens": 100, "outputTokens": 20, "cachedInputTokens": 10 },
            }
        })),
        None
    );
    assert_eq!(
        fresh.record_notification(&json!({
            "tokenUsage": {
                "total": { "inputTokens": 160, "outputTokens": 35, "cachedInputTokens": 25 },
                "last": { "inputTokens": 60, "outputTokens": 15, "cachedInputTokens": 15 },
            }
        })),
        Some(AgentEvent::Usage {
            input_tokens: Some(60),
            output_tokens: Some(15),
            cached_input_tokens: Some(15),
        })
    );
}

#[test]
fn token_usage_tracker_seeds_resumed_baseline() {
    let mut resumed = TokenUsageTracker::new(true);
    assert_eq!(
        resumed.record_notification(&json!({
            "tokenUsage": {
                "total": { "inputTokens": 1000, "outputTokens": 200, "cachedInputTokens": 500 },
                "last": { "inputTokens": 120, "outputTokens": 30, "cachedInputTokens": 40 },
            }
        })),
        Some(AgentEvent::Usage {
            input_tokens: Some(120),
            output_tokens: Some(30),
            cached_input_tokens: Some(40),
        })
    );
}

#[test]
fn absent_cached_tokens_stay_absent() {
    let mut tracker = TokenUsageTracker::new(false);
    assert_eq!(
        tracker.record_notification(&json!({
            "tokenUsage": {
                "total": { "inputTokens": 40, "outputTokens": 2 },
                "last": { "inputTokens": 40, "outputTokens": 2 },
            }
        })),
        Some(AgentEvent::Usage {
            input_tokens: Some(40),
            output_tokens: Some(2),
            cached_input_tokens: None,
        })
    );
}

#[test]
fn declined_and_failed_file_changes_and_declined_commands_emit_no_tool_use() {
    let mut parser = TurnParser::new(
        ProviderId::from("codex"),
        Checkout::at(std::path::Path::new("/repo")),
        StreamGuard::continuing(),
    );
    let mut tracker = TokenUsageTracker::new(false);
    for item in [
        json!({ "id": "fc-dec", "type": "fileChange", "status": "declined", "changes": [{ "path": "src/declined.txt", "kind": { "type": "update" }, "diff": "" }] }),
        json!({ "id": "fc-fail", "type": "fileChange", "status": "failed", "changes": [{ "path": "src/failed.txt", "kind": { "type": "update" }, "diff": "" }] }),
        json!({ "id": "cmd-dec", "type": "commandExecution", "command": "sed -i s/a/b/ src/x.txt", "cwd": "/repo", "status": "declined" }),
        json!({ "id": "fc-bad", "type": "fileChange", "status": "completed", "changes": [{ "path": "src/ok.txt", "kind": { "type": "rename" }, "diff": "" }] }),
    ] {
        let outcome = parser.parse_notification(
            "item/completed",
            &json!({ "threadId": "t1", "turnId": "turn-1", "item": item }),
            &mut tracker,
            None,
        );
        assert!(outcome.events.is_empty(), "{:?}", outcome.events);
        assert!(outcome.written_paths.is_empty());
    }
}

#[test]
fn completed_file_change_with_empty_changes_uses_fallback_for_tool_use_and_written_paths() {
    let mut parser = TurnParser::new(
        ProviderId::from("codex"),
        Checkout::at(std::path::Path::new("/repo")),
        StreamGuard::continuing(),
    );
    let mut tracker = TokenUsageTracker::new(false);
    let ok_outcome = parser.parse_notification(
        "item/completed",
        &json!({
            "threadId": "t1", "turnId": "turn-1",
            "item": { "id": "fc-ok", "type": "fileChange", "status": "completed", "changes": [] }
        }),
        &mut tracker,
        Some(vec![FileUpdateChange {
            path: "src/ok.txt".to_string(),
            kind: PatchChangeKind::Add,
        }]),
    );
    assert_eq!(ok_outcome.written_paths, vec![PathBuf::from("src/ok.txt")]);
    assert!(matches!(
        ok_outcome.events.as_slice(),
        [AgentEvent::ToolUse { name, action: ToolAction::Write, target }]
            if name == "file_change" && target.display() == Some("src/ok.txt")
    ));
}

#[test]
fn null_camel_case_token_fields_do_not_shadow_snake_case_counts() {
    let mut tracker = TokenUsageTracker::new(false);
    assert_eq!(
        tracker.record_notification(&json!({
            "tokenUsage": {
                "total": {
                    "inputTokens": null,
                    "input_tokens": 101,
                    "outputTokens": null,
                    "output_tokens": 10,
                    "cachedInputTokens": null,
                    "cached_input_tokens": 7
                }
            }
        })),
        Some(AgentEvent::Usage {
            input_tokens: Some(101),
            output_tokens: Some(10),
            cached_input_tokens: Some(7),
        })
    );
}

fn parse_null_turn_error(msg: &str, info: &str) -> Option<AgentEvent> {
    let mut parser = TurnParser::new(
        ProviderId::from("codex"),
        Checkout::at(std::path::Path::new("/")),
        StreamGuard::continuing(),
    );
    let mut tracker = TokenUsageTracker::new(false);
    let err_outcome = parser.parse_notification(
        "error",
        &json!({
            "threadId": "t1",
            "turnId": "turn-1",
            "willRetry": false,
            "error": { "message": msg, "codexErrorInfo": info },
        }),
        &mut tracker,
        None,
    );
    assert!(err_outcome.terminal.is_none());
    // A later null-error notification must not overwrite `last_error`.
    let null_err = parser.parse_notification(
        "error",
        &json!({ "threadId": "t1", "turnId": "turn-1", "willRetry": false, "error": null }),
        &mut tracker,
        None,
    );
    assert!(null_err.terminal.is_none());
    parser
        .parse_notification(
            "turn/completed",
            &json!({
                "threadId": "t1",
                "turn": { "id": "turn-1", "items": [], "status": "failed", "error": null }
            }),
            &mut tracker,
            None,
        )
        .terminal
}

#[test]
fn null_turn_error_preserves_last_error_message_and_codex_error_info() {
    for (msg, info, expected) in [
        (
            "rate limited on account",
            "usageLimitExceeded",
            FailureCause::Limit { resets_at: None },
        ),
        (
            "conversation exceeds window",
            "contextWindowExceeded",
            FailureCause::Refused(RefusalCause::ContextExhausted),
        ),
        (
            "upstream socket closed",
            "httpConnectionFailed",
            FailureCause::Refused(RefusalCause::Unreachable),
        ),
    ] {
        match parse_null_turn_error(msg, info) {
            Some(AgentEvent::Failed { error, cause }) => {
                assert_eq!(error.message, msg);
                assert_eq!(cause, expected);
            }
            other => panic!("expected Failed terminal, got {other:?}"),
        }
    }
}
