//! Multi-turn `turns:` fixture tests for `MockAdapter`.

use super::*;

fn assert_turn_done(events: &[AgentEvent], opened: bool, note: &str, summary: &str) {
    let has_open = events
        .iter()
        .any(|e| matches!(e, AgentEvent::SessionOpened { .. }));
    assert_eq!(has_open, opened, "{events:?}");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Note { text } if text == note)),
        "{events:?}"
    );
    assert!(
        matches!(
            events.last(),
            Some(AgentEvent::Completed { result }) if result.summary == summary
        ),
        "{events:?}"
    );
}

async fn run_one(
    session: &mut dyn yunta_core::port::AgentSession,
    prompt: &str,
) -> Vec<AgentEvent> {
    drain_turn(session.send_turn(turn_request(prompt)).await.unwrap()).await
}

#[tokio::test]
async fn a_multi_turn_mock_session_plays_turns_in_order_and_rejects_extra_turns() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = MockAdapter::from_yaml(
        r#"
dialect: claude-code
sessions:
  - turns:
      - effects: [{ path: first.txt, content: "1" }]
        steps: [{ type: note, text: "turn 1 note" }]
        outcome: { type: completed, summary: "turn 1 done" }
      - effects: [{ path: second.txt, content: "2" }]
        steps: [{ type: note, text: "turn 2 note" }]
        outcome: { type: completed, summary: "turn 2 done" }
"#,
    )
    .unwrap();
    let mut session = adapter
        .open_session(judged(request(dir.path().to_path_buf()), &adapter).await)
        .await
        .unwrap();
    let sid = session.session_id().cloned().expect("id minted on open");
    let turn1 = run_one(&mut *session, "first prompt").await;
    assert_turn_done(&turn1, true, "turn 1 note", "turn 1 done");
    assert!(
        matches!(turn1.first(), Some(AgentEvent::SessionOpened { session_id, .. }) if *session_id == sid)
    );
    assert!(dir.path().join("first.txt").exists() && !dir.path().join("second.txt").exists());
    let turn2 = run_one(&mut *session, "second prompt").await;
    assert_turn_done(&turn2, false, "turn 2 note", "turn 2 done");
    assert!(dir.path().join("second.txt").exists());
    assert_eq!(
        adapter.prompts_seen(),
        vec!["first prompt", "second prompt"]
    );
    let extra = session.send_turn(turn_request("third prompt")).await;
    assert!(extra.is_err_and(|err| err.to_string().contains("exhausted")));
}

#[test]
fn a_session_cannot_declare_both_turns_and_top_level_outcome() {
    let err = MockFixture::parse_without_a_run(
        r#"
dialect: claude-code
sessions:
  - outcome: { type: completed, summary: "top" }
    turns:
      - outcome: { type: completed, summary: "nested" }
"#,
    )
    .expect_err("cannot mix `turns` and top-level `outcome`");
    assert!(err.to_string().contains("turns"), "{err}");
}
