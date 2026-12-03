//! A mock session that sees a retry notice goes on and ends as its outcome says.

use yunta_adapters::MockDriver;
use yunta_core::port::{AgentEvent, ProviderRuntime};
use yunta_testkit_core::adapter::{allow_all_broker, drain, request};

#[tokio::test]
async fn a_mock_session_that_retries_completes() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockDriver::from_yaml(
        "steps:\n  - { type: note, text: \"before\" }\n  - { type: retry_notice }\n  - { type: note, text: \"after\" }\noutcome: { type: completed, summary: done }\n",
    )
    .unwrap();

    let events = drain(
        mock.open_session(request(dir.path().to_path_buf()), allow_all_broker())
            .await
            .unwrap(),
    )
    .await;

    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::Failed { .. })),
        "{events:?}"
    );
    assert!(
        matches!(events.last(), Some(AgentEvent::Completed { result }) if result.summary == "done"),
        "{events:?}"
    );
}
