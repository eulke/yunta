//! Failure classification (`LIMIT_MARKERS`, `codexErrorInfo`, `willRetry: true`) tests.

use super::*;
use yunta_core::events::{FailureCause, RefusalCause};

#[tokio::test]
async fn a_failed_turn_ends_the_stream_with_failed_and_its_cause() {
    let events = events_of(&[&json!({
        "method": "turn/completed",
        "params": {
            "threadId": "t1",
            "turn": {
                "id": "turn-1",
                "items": [],
                "status": "failed",
                "error": { "message": "model response stream ended unexpectedly" }
            }
        }
    })
    .to_string()])
    .await;

    match events.last().unwrap() {
        AgentEvent::Failed { error, cause } => {
            assert_eq!(error.message, "model response stream ended unexpectedly");
            assert_eq!(cause, &FailureCause::Refused(RefusalCause::Unreachable));
        }
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[tokio::test]
async fn a_codex_limit_is_classified_from_message_or_error_info() {
    for (msg, info) in [
        ("You've hit your usage limit. Try again later.", json!(null)),
        (
            "You\u{2019}ve hit your usage limit. Try again later.",
            json!(null),
        ),
        ("exceeded retry limit, last status: 429", json!(null)),
        ("rate limited", json!("usageLimitExceeded")),
    ] {
        let mut err = json!({ "message": msg });
        if !info.is_null() {
            err["codexErrorInfo"] = info;
        }
        let events = events_of(&[&json!({
            "method": "turn/completed",
            "params": {
                "threadId": "t1",
                "turn": { "id": "turn-1", "items": [], "status": "failed", "error": err }
            }
        })
        .to_string()])
        .await;
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Failed {
                cause: FailureCause::Limit { resets_at: None },
                ..
            })
        ));
    }
}

#[tokio::test]
async fn context_window_and_auth_codex_error_info_classify_cleanly() {
    let ctx_events = events_of(&[&json!({
        "method": "turn/completed",
        "params": {
            "threadId": "t1",
            "turn": {
                "id": "turn-1",
                "items": [],
                "status": "failed",
                "error": { "message": "token limit reached", "codexErrorInfo": "contextWindowExceeded" }
            }
        }
    })
    .to_string()])
    .await;
    assert!(matches!(
        ctx_events.last(),
        Some(AgentEvent::Failed {
            cause: FailureCause::Refused(RefusalCause::ContextExhausted),
            ..
        })
    ));

    let auth_events = events_of(&[&json!({
        "method": "turn/completed",
        "params": {
            "threadId": "t1",
            "turn": {
                "id": "turn-1",
                "items": [],
                "status": "failed",
                "error": { "message": "401 Unauthorized" }
            }
        }
    })
    .to_string()])
    .await;
    assert!(matches!(
        auth_events.last(),
        Some(AgentEvent::Failed {
            cause: FailureCause::Refused(RefusalCause::Authentication),
            ..
        })
    ));
}

#[tokio::test]
async fn a_retry_notice_does_not_end_the_session() {
    let events = events_of(&[
        &json!({
            "method": "error",
            "params": {
                "threadId": "t1",
                "turnId": "turn-1",
                "willRetry": true,
                "error": { "message": "Reconnecting... 2/5 (unexpected status 503 Service Unavailable)" }
            }
        })
        .to_string(),
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": "t1",
                "turnId": "turn-1",
                "completedAtMs": 1000,
                "item": { "id": "m1", "type": "agentMessage", "text": "Done after the retry." }
            }
        })
        .to_string(),
    ])
    .await;

    assert!(!events
        .iter()
        .any(|event| matches!(event, AgentEvent::Failed { .. })));
    assert!(
        matches!(events.last(), Some(AgentEvent::Completed { result }) if result.summary == "Done after the retry.")
    );
}
