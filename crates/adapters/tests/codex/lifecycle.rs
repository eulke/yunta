//! Outgoing wire framing and turn cancellation lifecycle tests for Codex.

use futures::StreamExt;

use super::*;

#[tokio::test]
async fn outgoing_codex_ndjson_omits_jsonrpc_field() {
    let dir = tempfile::tempdir().unwrap();
    let script = json!([{
        "client_requests": [{
            "method": "item/commandExecution/requestApproval",
            "params": {
                "threadId": "{THREAD_ID}",
                "turnId": "{TURN_ID}",
                "itemId": "cmd-1",
                "command": "ls",
                "cwd": "{CWD}"
            }
        }],
        "outcome": { "type": "completed", "summary": "done" }
    }]);
    let script_path = write_script(dir.path(), &script);
    let rpc_log = dir.path().join("rpc.jsonl");
    let mut session = driver()
        .open_session(
            base_request(dir.path(), &script_path, &rpc_log),
            allow_all_broker(),
        )
        .await
        .unwrap();
    let events = run_turn(&mut *session, "check framing").await.unwrap();
    close_session(session).await;

    assert!(matches!(events.last(), Some(AgentEvent::Completed { .. })));
    let log = read_rpc_log(&rpc_log);
    let c2s: Vec<_> = log.iter().filter(|e| e["direction"] == "c2s").collect();
    assert!(
        c2s.len() >= 4,
        "expected handshake + turn + reply frames, got {c2s:?}"
    );
    for entry in c2s {
        assert!(
            entry["msg"].get("jsonrpc").is_none(),
            "unexpected jsonrpc field in outgoing Codex frame: {entry}"
        );
    }
}

#[tokio::test]
async fn turn_cancel_flushes_interrupt_and_allows_subsequent_events_drain() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(
        dir.path(),
        &json!([{
            "wait_for_cancel": true,
            "outcome": { "type": "completed", "summary": "unused" }
        }]),
    );
    let rpc_log = dir.path().join("rpc.jsonl");
    let mut session = driver()
        .open_session(
            base_request(dir.path(), &script_path, &rpc_log),
            allow_all_broker(),
        )
        .await
        .unwrap();
    let mut turn = session.send_turn(turn_request("wait")).await.unwrap();
    {
        let mut stream = turn.events();
        let first = stream.next().await;
        assert!(matches!(first, Some(AgentEvent::SessionOpened { .. })));
    }
    turn.cancel().await.unwrap();
    let remaining = drain_turn(turn).await;
    close_session(session).await;

    assert!(matches!(remaining.last(), Some(AgentEvent::Failed { .. })));
    let log = read_rpc_log(&rpc_log);
    assert!(log
        .iter()
        .any(|e| e.pointer("/msg/method").and_then(|v| v.as_str()) == Some("turn/interrupt")));
}

#[tokio::test]
async fn token_usage_null_camel_case_keys_emit_usage_event() {
    let dir = tempfile::tempdir().unwrap();
    let script = json!([{
        "notifications": [{
            "method": "thread/tokenUsage/updated",
            "params": {
                "threadId": "{THREAD_ID}",
                "turnId": "{TURN_ID}",
                "tokenUsage": {
                    "total": { "inputTokens": null, "input_tokens": 101, "outputTokens": null, "output_tokens": 10 }
                }
            }
        }],
        "outcome": { "type": "completed" }
    }]);
    let script_path = write_script(dir.path(), &script);
    let rpc_log = dir.path().join("rpc.jsonl");
    let mut session = driver()
        .open_session(
            base_request(dir.path(), &script_path, &rpc_log),
            allow_all_broker(),
        )
        .await
        .unwrap();
    let events = run_turn(&mut *session, "usage null aliasing")
        .await
        .unwrap();
    close_session(session).await;
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Usage {
            input_tokens: Some(101),
            output_tokens: Some(10),
            cached_input_tokens: None
        }
    )));
}

async fn run_null_turn_error_script(msg: &str, info: &str) -> Vec<AgentEvent> {
    let dir = tempfile::tempdir().unwrap();
    let script = json!([{
        "notifications": [
            {
                "method": "error",
                "params": {
                    "threadId": "{THREAD_ID}",
                    "turnId": "{TURN_ID}",
                    "willRetry": false,
                    "error": { "message": msg, "codexErrorInfo": info }
                }
            },
            {
                "method": "turn/completed",
                "params": {
                    "threadId": "{THREAD_ID}",
                    "turn": { "id": "{TURN_ID}", "items": [], "status": "failed", "error": null }
                }
            }
        ]
    }]);
    let script_path = write_script(dir.path(), &script);
    let rpc_log = dir.path().join("rpc.jsonl");
    let mut session = driver()
        .open_session(
            base_request(dir.path(), &script_path, &rpc_log),
            allow_all_broker(),
        )
        .await
        .unwrap();
    let events = run_turn(&mut *session, "null turn error").await.unwrap();
    close_session(session).await;
    events
}

#[tokio::test]
async fn error_notification_followed_by_turn_completed_null_error_preserves_cause() {
    use yunta_core::events::{FailureCause, RefusalCause};
    for (msg, info, expected) in [
        (
            "usage quota exhausted",
            "usageLimitExceeded",
            FailureCause::Limit { resets_at: None },
        ),
        (
            "context window exhausted",
            "contextWindowExceeded",
            FailureCause::Refused(RefusalCause::ContextExhausted),
        ),
        (
            "upstream stream disconnected",
            "httpConnectionFailed",
            FailureCause::Refused(RefusalCause::Unreachable),
        ),
    ] {
        let events = run_null_turn_error_script(msg, info).await;
        match events.last() {
            Some(AgentEvent::Failed { error, cause }) => {
                assert_eq!(error.message, msg);
                assert_eq!(cause, &expected);
            }
            other => panic!("expected Failed event, got {other:?}"),
        }
    }
}
