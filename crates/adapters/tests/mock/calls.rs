//! A mock session's calls on the engine, a run tool or the policy broker,
//! leave only once the engine has read every event the session said before
//! them. The engine appends each event it reads before it asks for the next,
//! so a call placed sooner would land on the log before what the session said
//! first. Each test reads the stream as the engine does, stops asking, finds
//! no call in that time, then asks on and finds it.

use std::sync::Arc;

use tokio::net::TcpListener;
use tokio::sync::Notify;

use super::*;

/// How long a call is given to reach its endpoint before the test holds that none
/// was placed: a loopback connection takes well under a millisecond, and the player
/// runs whenever the test waits.
const REACH: Duration = Duration::from_millis(500);

/// How long the run tool call the test leaves unanswered waits before the session
/// gives up on it, so the session ends soon after the call.
const CALL_TIMEOUT: Duration = Duration::from_millis(300);

/// A session that reads a file, then calls a run tool, calls it only once the stream
/// was asked past the read.
#[tokio::test]
async fn a_run_tool_call_leaves_once_the_engine_read_what_the_session_said() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockDriver::from_yaml(
        "lists_tools: false\nsteps:\n  - { type: file_call, action: read, path: a.txt }\n  - { type: run_tool, tool: yunta_check_artifact }\noutcome: { type: completed, summary: done }\n",
    )
    .unwrap();
    let endpoint = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut req = request(dir.path().to_path_buf());
    req.budget.timeout = Some(CALL_TIMEOUT);
    req.run_tools_endpoint = Some(RunToolsEndpoint {
        url: format!("http://{}/mcp", endpoint.local_addr().unwrap()),
        token: Secret::new("token".to_string()),
    });
    let mut session = mock.open_session(req, allow_all_broker()).await.unwrap();
    let mut turn_req = turn_request("do the thing");
    turn_req.budget.timeout = Some(CALL_TIMEOUT);
    let mut turn = session.send_turn(turn_req).await.unwrap();
    let mut events = turn.events();

    let opened = events.next().await;
    let read = events.next().await;
    assert!(
        matches!(opened, Some(AgentEvent::SessionOpened { .. }))
            && matches!(read, Some(AgentEvent::ToolUse { .. })),
        "the session opens and reads: {opened:?}, {read:?}"
    );
    let soon = tokio::time::timeout(REACH, endpoint.accept()).await;
    assert!(soon.is_err(), "the call left before the engine read on");
    let after: Vec<AgentEvent> = events.collect().await;
    let called = tokio::time::timeout(REACH, endpoint.accept()).await;
    assert!(called.is_ok(), "the call never came: {after:?}");
}

/// A session that writes through its policy broker asks the broker only once
/// the stream was asked past its opening.
#[tokio::test]
async fn a_broker_is_asked_once_the_engine_read_the_sessions_opening() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockDriver::from_yaml(
        "effects:\n  - { path: a.txt, content: a }\noutcome: { type: completed, summary: done }\n",
    )
    .unwrap();
    let asked = Arc::new(Notify::new());
    let req = request(dir.path().to_path_buf());
    let mut session = mock
        .open_session(
            req,
            Arc::new(NotifyingBroker {
                asked: Arc::clone(&asked),
            }),
        )
        .await
        .unwrap();
    let mut turn = session
        .send_turn(turn_request("do the thing"))
        .await
        .unwrap();
    let mut events = turn.events();

    let opened = events.next().await;
    assert!(
        matches!(opened, Some(AgentEvent::SessionOpened { .. })),
        "the session opens: {opened:?}"
    );
    let soon = tokio::time::timeout(REACH, asked.notified()).await;
    assert!(
        soon.is_err(),
        "the broker was asked before the engine read on"
    );
    let after: Vec<AgentEvent> = events.collect().await;
    let heard = tokio::time::timeout(REACH, asked.notified()).await;
    assert!(heard.is_ok(), "the broker was never asked: {after:?}");
    assert!(
        dir.path().join("a.txt").exists(),
        "the write the broker let through never landed: {after:?}"
    );
}

struct NotifyingBroker {
    asked: Arc<Notify>,
}

#[async_trait::async_trait]
impl PolicyBroker for NotifyingBroker {
    async fn authorize_write(&self, _session: &SessionId, _paths: &[PathBuf]) -> WriteDecision {
        self.asked.notify_one();
        WriteDecision::Allow
    }

    async fn authorize_command(
        &self,
        _session: &SessionId,
        _command: &str,
        _args: &[String],
        _cwd: &Path,
    ) -> CommandDecision {
        CommandDecision::Allow
    }

    async fn on_file_written(&self, _session: &SessionId, _paths: &[PathBuf]) {}
}
