//! What a scripted session reports for the steps it plays: a Codex turn's
//! usage and summary, a rejected run tool step that needs no endpoint, a
//! fixture that cannot state a retry for an auth failure, a session the
//! account's limit stops, with the reset its CLI names when it names one, and
//! a hung session, which says nothing more until it is killed.

use super::*;

/// A Codex turn reports the usage its steps counted on the line that ends the
/// turn, after the summary, wherever the usage steps sit in the script.
#[tokio::test]
async fn a_mock_session_reports_each_usage_step_and_summary() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockDriver::from_yaml(
        r#"
outcome: { type: completed, summary: "the fixture's summary" }
steps:
  - { type: usage, input_tokens: 10, output_tokens: 5 }
  - { type: note, text: "a note" }
  - { type: usage, input_tokens: 2, output_tokens: 1 }
"#,
    )
    .unwrap();

    let events = drain(
        mock.open_session(request(dir.path().to_path_buf()), allow_all_broker())
            .await
            .unwrap(),
    )
    .await;

    let usages: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Usage {
                input_tokens,
                output_tokens,
                ..
            } => Some((*input_tokens, *output_tokens)),
            _ => None,
        })
        .collect();
    assert_eq!(
        usages,
        vec![(Some(10), Some(5)), (Some(2), Some(1))],
        "{events:?}"
    );
    assert!(
        matches!(
            events.last().unwrap(),
            AgentEvent::Completed { result } if result.summary == "the fixture's summary"
        ),
        "{events:?}"
    );
}

/// A rejected run tool step is reported without a call, so the session needs
/// no endpoint to report it and goes on to its outcome.
#[tokio::test]
async fn a_run_tool_rejected_step_reports_the_rejection_without_a_call() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockDriver::from_yaml(
        r#"
outcome: { type: completed, summary: "done" }
steps:
  - { type: run_tool_rejected, tool: yunta_check_artifact }
"#,
    )
    .unwrap();

    let events = drain(
        mock.open_session(request(dir.path().to_path_buf()), allow_all_broker())
            .await
            .unwrap(),
    )
    .await;

    assert!(
        events.contains(&AgentEvent::RunToolRejected {
            tool: RunTool::CheckArtifact
        }),
        "{events:?}"
    );
    assert!(matches!(
        events.last().unwrap(),
        AgentEvent::Completed { .. }
    ));
}

/// A fixture has no key for a retry, so it cannot state one for an auth failure.
#[test]
fn a_fixture_cannot_state_a_retry_for_an_auth_failure() {
    let yaml = "sessions:\n  - outcome: {type: failed, message: \"401 Unauthorized\", retry: true}";
    assert!(MockFixture::parse_without_a_run(yaml).is_err());
}

/// The instant a scripted limit resets at, in Unix seconds.
const RESETS_AT: i64 = 1_792_022_586;

/// A limited session ends on that limit, with the reset it names when one is given.
#[tokio::test]
async fn a_limited_session_ends_on_the_limit_and_optional_reset() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockDriver::from_yaml(&format!(
        "outcome: {{ type: limited, resets_at: {RESETS_AT} }}\n"
    ))
    .unwrap();

    let events = drain(
        mock.open_session(request(dir.path().to_path_buf()), allow_all_broker())
            .await
            .unwrap(),
    )
    .await;

    let reset = jiff::Timestamp::from_second(RESETS_AT).ok();
    assert!(
        matches!(
            events.last(),
            Some(AgentEvent::Failed { cause: FailureCause::Limit { resets_at }, .. })
                if *resets_at == reset
        ),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_limited_session_without_reset_ends_with_none() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockDriver::from_yaml("outcome: { type: limited }\n").unwrap();
    let events = drain(
        mock.open_session(request(dir.path().to_path_buf()), allow_all_broker())
            .await
            .unwrap(),
    )
    .await;

    assert!(
        matches!(
            events.last(),
            Some(AgentEvent::Failed {
                cause: FailureCause::Limit { resets_at: None },
                ..
            })
        ),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_hung_session_never_produces_a_second_event_on_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = MockDriver::from_yaml("outcome: { type: hang }").unwrap();

    let mut session = fixture
        .open_session(request(dir.path().to_path_buf()), allow_all_broker())
        .await
        .unwrap();
    let mut turn = session
        .send_turn(turn_request("do the thing"))
        .await
        .unwrap();
    let mut stream = turn.events();

    assert!(matches!(
        stream.next().await,
        Some(AgentEvent::SessionOpened { .. })
    ));
    let second = tokio::time::timeout(Duration::from_millis(50), stream.next()).await;
    assert!(
        second.is_err(),
        "a hung session must not produce a second event unprompted"
    );
}

#[tokio::test]
async fn killing_a_hung_session_before_draining_ends_the_stream_with_no_terminal_event() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = MockDriver::from_yaml("outcome: { type: hang }").unwrap();

    let mut session = fixture
        .open_session(request(dir.path().to_path_buf()), allow_all_broker())
        .await
        .unwrap();
    let turn = session
        .send_turn(turn_request("do the thing"))
        .await
        .unwrap();
    session.kill().await.unwrap();

    let events = tokio::time::timeout(Duration::from_millis(200), drain_turn(turn))
        .await
        .expect("kill should let the session wind down promptly");

    assert!(matches!(
        events.as_slice(),
        [AgentEvent::SessionOpened { .. }]
    ));
}
