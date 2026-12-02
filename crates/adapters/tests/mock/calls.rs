//! A mock session's calls on the engine, a run tool or a hook, leave only once the
//! engine has read every event the session said before them. The engine appends each
//! event it reads before it asks for the next, so a call placed sooner would land on
//! the log before what the session said first. Each test reads the stream as the
//! engine does, stops asking, finds no call in that time, then asks on and finds it.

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
    let mock = MockAdapter::from_yaml(
        "dialect: claude-code\nlists_tools: false\nsteps:\n  - { type: file_call, action: read, path: a.txt }\n  - { type: run_tool, tool: yunta_check_artifact }\noutcome: { type: completed, summary: done }\n",
    )
    .unwrap();
    let endpoint = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut req = request(dir.path().to_path_buf());
    req.budget.timeout = Some(CALL_TIMEOUT);
    req.run_tools_endpoint = Some(RunToolsEndpoint {
        url: format!("http://{}/mcp", endpoint.local_addr().unwrap()),
        token: Secret::new("token".to_string()),
    });
    let mut session = mock.open_session(req).await.unwrap();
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

/// A session that writes through its hook asks the hook only once the stream was
/// asked past its opening.
#[tokio::test]
async fn a_hook_is_asked_once_the_engine_read_the_sessions_opening() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockAdapter::from_yaml(
        "dialect: claude-code\neffects:\n  - { path: a.txt, content: a }\noutcome: { type: completed, summary: done }\n",
    )
    .unwrap();
    let asked = Arc::new(Notify::new());
    let mut req = request(dir.path().to_path_buf());
    req.rail = Some(hook(Arc::clone(&asked)).await);
    let mut session = mock.open_session(req).await.unwrap();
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
        "the hook was asked before the engine read on"
    );
    let after: Vec<AgentEvent> = events.collect().await;
    let heard = tokio::time::timeout(REACH, asked.notified()).await;
    assert!(heard.is_ok(), "the hook was never asked: {after:?}");
    assert!(
        dir.path().join("a.txt").exists(),
        "the write the hook let through never landed: {after:?}"
    );
}

/// A `/rail` whose write hook tells `asked` each time it is asked, and lets the
/// write go on.
async fn hook(asked: Arc<Notify>) -> RailEndpoint {
    let app = Router::new()
        .route(
            "/rail/before-write",
            post(|State(asked): State<Arc<Notify>>| async move {
                asked.notify_one();
                Json(WriteAnswer::Proceed)
            }),
        )
        .with_state(asked);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    RailEndpoint {
        url: format!("http://{addr}/rail"),
        token: Secret::new("hook-token".to_string()),
    }
}
