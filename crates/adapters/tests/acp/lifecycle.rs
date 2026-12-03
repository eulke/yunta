use std::collections::HashMap;
use std::time::Duration;

use serde_json::json;
use yunta_core::port::{AgentEvent, ProviderRuntime};
use yunta_core::{RunTool, Secret};
use yunta_testkit_core::adapter::{allow_all_broker, drain_turn, turn_request};

use super::{acp_driver, base_request, close_session, read_rpc_log, write_script, RecordingBroker};

fn multi_turn_script(edit_path: &std::path::Path) -> serde_json::Value {
    let edited = edit_path.display().to_string();
    json!([
        {
            "updates": [
                { "sessionUpdate": "tool_call", "toolCallId": "rt1", "title": "mcp__yunta-run__yunta_check_artifact", "rawInput": {} },
                { "sessionUpdate": "tool_call_update", "toolCallId": "rt1", "status": "failed" },
                { "sessionUpdate": "tool_call", "toolCallId": "ed1", "kind": "edit", "title": "Edit", "locations": [{ "path": edited }] },
                { "sessionUpdate": "tool_call_update", "toolCallId": "ed1", "kind": "edit", "status": "completed", "locations": [{ "path": edited }] }
            ],
            "outcome": { "type": "completed", "summary": "turn 1 ok" }
        },
        {
            "updates": [
                { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "turn 2 note" } }
            ],
            "outcome": { "type": "completed", "summary": "turn 2 ok" }
        }
    ])
}

#[tokio::test]
async fn multi_turn_v2_and_run_tool_rejected_and_on_file_written() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(dir.path(), &multi_turn_script(&dir.path().join("src/a.rs")));
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([(
        "ACP_STUB_PROTOCOL_MODE".into(),
        "v2".into(),
    )]));
    let broker = RecordingBroker::new();

    let mut session = driver
        .open_session(
            base_request(dir.path(), &script_path, &rpc_log),
            broker.clone(),
        )
        .await
        .unwrap();
    let ev1 = drain_turn(session.send_turn(turn_request("first")).await.unwrap()).await;
    let ev2 = drain_turn(session.send_turn(turn_request("second")).await.unwrap()).await;
    close_session(session).await;

    assert!(matches!(
        ev1.first(),
        Some(AgentEvent::SessionOpened { .. })
    ));
    assert!(ev1.iter().any(|e| matches!(
        e,
        AgentEvent::RunToolRejected {
            tool: RunTool::CheckArtifact
        }
    )));
    assert!(
        matches!(ev1.last(), Some(AgentEvent::Completed { result }) if result.summary == "turn 1 ok")
    );
    assert!(!ev2
        .iter()
        .any(|e| matches!(e, AgentEvent::SessionOpened { .. })));
    assert!(
        matches!(ev2.last(), Some(AgentEvent::Completed { result }) if result.summary == "turn 2 ok")
    );
    assert_eq!(broker.written_files.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn turn_cancel_sends_session_cancel_notification() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(
        dir.path(),
        &json!([{
            "wait_for_cancel": true,
            "outcome": { "type": "completed", "summary": "unused" }
        }]),
    );
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::new());
    let req = base_request(dir.path(), &script_path, &rpc_log);

    let mut session = driver.open_session(req, allow_all_broker()).await.unwrap();
    let mut turn = session.send_turn(turn_request("wait")).await.unwrap();

    // Queue `session/cancel` behind `session/prompt` and drain the turn stream once.
    turn.cancel().await.unwrap();
    let events = drain_turn(turn).await;
    close_session(session).await;

    assert!(matches!(
        events.first(),
        Some(AgentEvent::SessionOpened { .. })
    ));
    assert!(matches!(events.last(), Some(AgentEvent::Failed { .. })));
    let log = read_rpc_log(&rpc_log);
    assert!(log
        .iter()
        .any(|e| e.pointer("/msg/method").and_then(|v| v.as_str()) == Some("session/cancel")));
}

#[tokio::test]
async fn kill_exit_and_release_are_strictly_idempotent_and_handle_broken_pipe() {
    let dir = tempfile::tempdir().unwrap();
    let stderr_path = dir.path().join("stderr.txt");
    std::fs::write(&stderr_path, "fatal: secret-key-12345\n").unwrap();
    let script_path = write_script(dir.path(), &json!([{ "outcome": { "type": "crash" } }]));
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([(
        "ACP_STUB_STDERR_FILE".into(),
        stderr_path.display().to_string(),
    )]));
    let mut req = base_request(dir.path(), &script_path, &rpc_log);
    req.env
        .secret
        .insert("API_KEY".into(), Secret::new("secret-key-12345".into()));

    let mut session = driver.open_session(req, allow_all_broker()).await.unwrap();
    assert!(session.pgid().is_some());

    // Turn 1 crashes mid-turn (stdin/stdout closes).
    let ev1 = drain_turn(session.send_turn(turn_request("crash")).await.unwrap()).await;
    assert!(matches!(ev1.as_slice(), [AgentEvent::SessionOpened { .. }]));

    // A follow-up send_turn after stdin closed must NOT error on BrokenPipe.
    let ev2 = drain_turn(
        session
            .send_turn(turn_request("after crash"))
            .await
            .unwrap(),
    )
    .await;
    assert!(ev2.is_empty());

    // exit(), kill(), and release() are all idempotent, and stderr is redacted.
    let exit1 = session.exit().await.unwrap().expect("SessionExit");
    let exit2 = session.exit().await.unwrap().expect("cached SessionExit");
    assert_eq!(exit1, exit2);
    assert_eq!(exit1.stderr_tail, vec!["fatal: [redacted]"]);
    assert!(session.pgid().is_none());

    session.kill().await.unwrap();
    session.kill().await.unwrap();
    session.release().await.unwrap();
    session.release().await.unwrap();
}

#[tokio::test]
async fn interrupt_and_kill_terminates_unresponsive_hang() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(dir.path(), &json!([{}]));
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([("ACP_STUB_HANG".into(), "1".into())]));
    let req = base_request(dir.path(), &script_path, &rpc_log);

    let mut session = driver.open_session(req, allow_all_broker()).await.unwrap();
    let _turn = session.send_turn(turn_request("hang")).await.unwrap();
    session.interrupt().await.unwrap();
    session.allow_exit(Duration::from_millis(50)).await;
    session.kill().await.unwrap();
    assert!(session.pgid().is_none());
    session.release().await.unwrap();
}

#[tokio::test]
async fn tool_call_update_omitting_kind_and_locations_still_notifies_on_file_written() {
    let dir = tempfile::tempdir().unwrap();
    let edited = dir.path().join("src/omitted.rs");
    let script = json!([{
        "updates": [
            {
                "sessionUpdate": "tool_call",
                "toolCallId": "ed-omit",
                "kind": "edit",
                "title": "Edit",
                "locations": [{ "path": edited.display().to_string() }]
            },
            {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "ed-omit",
                "status": "completed"
            }
        ],
        "outcome": { "type": "completed", "summary": "edited" }
    }]);
    let script_path = write_script(dir.path(), &script);
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([(
        "ACP_STUB_PROTOCOL_MODE".into(),
        "v2".into(),
    )]));
    let broker = RecordingBroker::new();

    let mut session = driver
        .open_session(
            base_request(dir.path(), &script_path, &rpc_log),
            broker.clone(),
        )
        .await
        .unwrap();
    let events = drain_turn(session.send_turn(turn_request("edit")).await.unwrap()).await;
    close_session(session).await;

    assert!(matches!(events.last(), Some(AgentEvent::Completed { .. })));
    assert_eq!(broker.written_files.lock().unwrap()[0].1, vec![edited]);
}

fn usage_delta_script() -> serde_json::Value {
    json!([
        {
            "updates": [{ "sessionUpdate": "usage_update", "used": 500, "size": 200000 }],
            "outcome": { "type": "completed", "summary": "t1" }
        },
        {
            "updates": [
                { "sessionUpdate": "usage_update", "used": 800, "size": 200000 },
                { "sessionUpdate": "usage_update", "used": 800, "size": 200000 }
            ],
            "outcome": { "type": "completed", "summary": "t2" }
        }
    ])
}

#[tokio::test]
async fn usage_update_used_emits_cumulative_deltas_across_turns() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(dir.path(), &usage_delta_script());
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([(
        "ACP_STUB_PROTOCOL_MODE".into(),
        "v2".into(),
    )]));

    let mut session = driver
        .open_session(
            base_request(dir.path(), &script_path, &rpc_log),
            allow_all_broker(),
        )
        .await
        .unwrap();
    let ev1 = drain_turn(session.send_turn(turn_request("one")).await.unwrap()).await;
    let ev2 = drain_turn(session.send_turn(turn_request("two")).await.unwrap()).await;
    close_session(session).await;

    let usages = |events: &[AgentEvent]| -> Vec<AgentEvent> {
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::Usage { .. }))
            .cloned()
            .collect()
    };
    let expected = |input: u64| AgentEvent::Usage {
        input_tokens: Some(input),
        output_tokens: None,
        cached_input_tokens: None,
    };
    assert_eq!(usages(&ev1), vec![expected(500)]);
    assert_eq!(usages(&ev2), vec![expected(300)]);
}

#[tokio::test]
async fn turn_cancel_flushes_and_allows_subsequent_events_drain() {
    use futures::StreamExt;
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(
        dir.path(),
        &json!([{
            "wait_for_cancel": true,
            "outcome": { "type": "completed", "summary": "unused" }
        }]),
    );
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::new());
    let req = base_request(dir.path(), &script_path, &rpc_log);

    let mut session = driver.open_session(req, allow_all_broker()).await.unwrap();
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
        .any(|e| e.pointer("/msg/method").and_then(|v| v.as_str()) == Some("session/cancel")));
}

#[tokio::test]
async fn mid_turn_malformed_json_fails_turn_cleanly_without_hanging() {
    use yunta_core::{ProviderConfig, ProviderId, ProviderProtocol};
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("bad_acp.py");
    let script = concat!(
        "#!/usr/bin/env python3\n",
        "import json, sys\n",
        "for line in sys.stdin:\n",
        "    msg = json.loads(line)\n",
        "    m, rid = msg.get('method'), msg.get('id')\n",
        "    if m == 'initialize':\n",
        "        print(json.dumps({'jsonrpc':'2.0','id':rid,'result':{'protocolVersion':2,'capabilities':{}}}), flush=True)\n",
        "    elif m == 'session/new':\n",
        "        print(json.dumps({'jsonrpc':'2.0','id':rid,'result':{'sessionId':'s-bad'}}), flush=True)\n",
        "    elif m == 'session/prompt':\n",
        "        print(json.dumps({'jsonrpc':'2.0','id':rid,'result':{'messageId':'m1'}}), flush=True)\n",
        "        print('{not-valid-json', flush=True)\n",
    );
    yunta_testkit_core::program::write(&fake, script);
    let driver = yunta_adapters::AcpDriver::new(
        ProviderId::from("bad-acp"),
        &ProviderConfig {
            protocol: Some(ProviderProtocol::Acp),
            command: Some(fake),
            ..Default::default()
        },
    );
    let req = yunta_testkit_core::adapter::request(dir.path().to_path_buf());
    let mut session = driver.open_session(req, allow_all_broker()).await.unwrap();
    let turn = session.send_turn(turn_request("hi")).await.unwrap();
    let events = tokio::time::timeout(Duration::from_secs(5), drain_turn(turn))
        .await
        .expect("malformed JSON must fail turn without waiting for process exit");
    close_session(session).await;
    assert!(matches!(events.last(), Some(AgentEvent::Failed { .. })));
}
