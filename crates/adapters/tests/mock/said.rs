//! What a mock session says, and what it keeps to itself: its notes reach
//! the stream, and its reasoning never does.

use yunta_adapters::MockDriver;
use yunta_core::port::{AgentEvent, ProviderRuntime};
use yunta_testkit_core::adapter::{allow_all_broker, drain, request};

#[tokio::test]
async fn a_mock_sessions_reasoning_never_reaches_its_stream() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockDriver::from_yaml(
        "steps:\n  - { type: note, text: \"first said\" }\n  - { type: reasoning, text: \"kept to itself\" }\n  - { type: note, text: \"then said\" }\noutcome: { type: completed, summary: done }\n",
    )
    .unwrap();

    let events = drain(
        mock.open_session(request(dir.path().to_path_buf()), allow_all_broker())
            .await
            .unwrap(),
    )
    .await;

    let said: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Note { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(said[..2], ["first said", "then said"], "{events:?}");
    assert!(
        !format!("{events:?}").contains("kept to itself"),
        "the reasoning reached the stream: {events:?}"
    );
}
