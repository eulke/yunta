//! Multi-turn persistence, per-turn usage reconciliation, `Turn::cancel`,
//! process-tree kill fallback, and `CliConfig::Isolated` auth preservation for
//! `ClaudeControlDriver`.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::json;
use yunta_adapters::{build_runtime, ClaudeControlDriver};
use yunta_core::port::{AgentEvent, ProviderRuntime};
use yunta_core::{CliConfig, ProviderConfig, ProviderId, ProviderProtocol, SessionId};
use yunta_testkit_core::adapter::{
    allow_all_broker, child_pid_fifo, drain_turn, grandchild_pid, run_turn, turn_request,
    wait_until_gone,
};

use super::handlers::{base_request, close_session, driver, read_rpc_log, write_script};
use super::stub_path;

fn multi_turn_script() -> serde_json::Value {
    json!([
        {
            "lines": [
                {
                    "type": "assistant",
                    "message": {
                        "id": "msg-t1",
                        "content": [{ "type": "text", "text": "turn one" }],
                        "usage": { "input_tokens": 100, "output_tokens": 20 }
                    }
                },
                {
                    "type": "result",
                    "is_error": false,
                    "result": "done one",
                    "usage": { "input_tokens": 100, "output_tokens": 25 }
                }
            ]
        },
        {
            "lines": [
                {
                    "type": "assistant",
                    "message": {
                        "id": "msg-t2",
                        "content": [{ "type": "text", "text": "turn two" }],
                        "usage": { "input_tokens": 50, "output_tokens": 10 }
                    }
                },
                {
                    "type": "result",
                    "is_error": false,
                    "result": "done two",
                    "usage": { "input_tokens": 50, "output_tokens": 15 }
                }
            ]
        }
    ])
}

fn sum_usage(events: &[AgentEvent]) -> (u64, u64) {
    events.iter().fold((0u64, 0u64), |(inp, out), e| match e {
        AgentEvent::Usage {
            input_tokens,
            output_tokens,
            ..
        } => (
            inp + input_tokens.unwrap_or(0),
            out + output_tokens.unwrap_or(0),
        ),
        _ => (inp, out),
    })
}

#[tokio::test]
async fn multi_turn_reuses_persistent_process_and_resets_per_turn_usage() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(dir.path(), &multi_turn_script());
    let rpc_log = dir.path().join("rpc.jsonl");

    let mut session = driver()
        .open_session(
            base_request(dir.path(), &script_path, &rpc_log),
            allow_all_broker(),
        )
        .await
        .unwrap();
    assert!(session.session_id().is_none());

    let ev1 = run_turn(&mut *session, "first").await.unwrap();
    assert_eq!(
        session.session_id().map(SessionId::as_str),
        Some("claude-contract-session")
    );
    let ev2 = run_turn(&mut *session, "second").await.unwrap();
    close_session(session).await;

    assert!(ev1
        .iter()
        .any(|e| matches!(e, AgentEvent::SessionOpened { .. })));
    assert!(!ev2
        .iter()
        .any(|e| matches!(e, AgentEvent::SessionOpened { .. })));
    assert_eq!(sum_usage(&ev1), (100, 25));
    assert_eq!(sum_usage(&ev2), (50, 15));

    let init_count = read_rpc_log(&rpc_log)
        .iter()
        .filter(|e| {
            e.pointer("/msg/request/subtype").and_then(|v| v.as_str()) == Some("initialize")
        })
        .count();
    assert_eq!(init_count, 1);
}

#[tokio::test]
async fn turn_cancel_sends_interrupt_and_hang_falls_back_to_kill() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(dir.path(), &json!([{ "wait_for_cancel": true }]));
    let rpc_log = dir.path().join("rpc.jsonl");

    let mut session = driver()
        .open_session(
            base_request(dir.path(), &script_path, &rpc_log),
            allow_all_broker(),
        )
        .await
        .unwrap();
    let mut turn = session.send_turn(turn_request("cancel me")).await.unwrap();
    turn.cancel().await.unwrap();
    let events = drain_turn(turn).await;
    close_session(session).await;

    assert!(matches!(events.last(), Some(AgentEvent::Failed { .. })));
    let log = read_rpc_log(&rpc_log);
    assert!(log.iter().any(|e| {
        e.pointer("/msg/request/subtype").and_then(|v| v.as_str()) == Some("interrupt")
    }));
}

#[tokio::test]
async fn hung_stub_falls_back_to_sigkill_and_cleans_process_tree() {
    let dir = tempfile::tempdir().unwrap();
    let pid_fifo = child_pid_fifo(dir.path());
    let script = write_script(dir.path(), &json!([{}]));
    let rpc_log = dir.path().join("rpc.jsonl");
    let env: HashMap<String, String> = HashMap::from([
        ("CLAUDE_STUB_HANG".into(), "1".into()),
        (
            "CLAUDE_STUB_CHILD_PID_FILE".into(),
            pid_fifo.display().to_string(),
        ),
    ]);
    let drv = ClaudeControlDriver::new(&ProviderConfig {
        protocol: Some(ProviderProtocol::ClaudeControl),
        command: Some(stub_path()),
        env: env.into_iter().collect(),
        ..Default::default()
    });
    let mut session = drv
        .open_session(
            base_request(dir.path(), &script, &rpc_log),
            allow_all_broker(),
        )
        .await
        .unwrap();
    let _turn = session.send_turn(turn_request("hang")).await.unwrap();
    let child_pid: i32 = grandchild_pid(&pid_fifo).await.parse().unwrap();
    session.interrupt().await.unwrap();
    session.allow_exit(Duration::from_millis(50)).await;
    session.kill().await.unwrap();
    wait_until_gone(yunta_core::Pid::try_from(child_pid).unwrap()).await;
    assert!(session.pgid().is_none());
    session.release().await.unwrap();
}

#[tokio::test]
async fn isolated_session_preserves_oauth_lookup_and_build_runtime_wires_claude_control() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(dir.path(), &json!([{}]));
    let rpc_log = dir.path().join("rpc.jsonl");
    let env_file = dir.path().join("env.txt");
    let fake_home = dir.path().join("fake-home");
    std::fs::create_dir_all(&fake_home).unwrap();

    let mut req = base_request(dir.path(), &script_path, &rpc_log);
    req.cli_config = CliConfig::Isolated;
    req.env
        .plain
        .insert("HOME".into(), fake_home.display().to_string());
    req.env.plain.insert(
        "CLAUDE_STUB_ENV_FILE".into(),
        env_file.display().to_string(),
    );

    let cfg = ProviderConfig {
        protocol: Some(ProviderProtocol::ClaudeControl),
        command: Some(stub_path()),
        protected_paths: vec![".custom-claude/**".parse().unwrap()],
        ..Default::default()
    };
    let runtime = build_runtime(ProviderId::from("claude-code"), &cfg).unwrap();
    assert!(runtime
        .own_config()
        .iter()
        .any(|g| g.as_str() == ".custom-claude/**"));

    let mut session = runtime.open_session(req, allow_all_broker()).await.unwrap();
    let _ = run_turn(&mut *session, "isolated").await.unwrap();
    close_session(session).await;

    let env_txt = std::fs::read_to_string(&env_file).unwrap();
    assert!(!env_txt.contains("CLAUDE_CONFIG_DIR="), "{env_txt}");
    if cfg!(target_os = "macos") {
        assert!(
            env_txt
                .lines()
                .any(|l| l == "CLAUDE_SECURESTORAGE_CONFIG_DIR="),
            "{env_txt}"
        );
    }
}

#[tokio::test]
async fn pre_turn_system_init_opens_turn_one_without_false_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let script = json!([{
        "emit_init": false,
        "lines": [
            {
                "type": "assistant",
                "message": { "id": "msg-1", "content": [{ "type": "text", "text": "hello" }] }
            },
            { "type": "result", "is_error": false, "result": "done" }
        ]
    }]);
    let script_path = write_script(dir.path(), &script);
    let rpc_log = dir.path().join("rpc.jsonl");
    let mut req = base_request(dir.path(), &script_path, &rpc_log);
    req.env
        .plain
        .insert("CLAUDE_STUB_EMIT_INIT_ON_INITIALIZE".into(), "1".into());

    let mut session = driver()
        .open_session(req, allow_all_broker())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while session.session_id().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let events = run_turn(&mut *session, "hello").await.unwrap();
    close_session(session).await;

    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::SessionOpened { .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::Note { text } if text == "hello")));
    assert!(matches!(events.last(), Some(AgentEvent::Completed { .. })));
}

#[tokio::test]
async fn turn_cancel_flushes_and_allows_subsequent_events_drain() {
    use futures::StreamExt;
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(dir.path(), &json!([{ "wait_for_cancel": true }]));
    let rpc_log = dir.path().join("rpc.jsonl");
    let mut session = driver()
        .open_session(
            base_request(dir.path(), &script_path, &rpc_log),
            allow_all_broker(),
        )
        .await
        .unwrap();
    let mut turn = session.send_turn(turn_request("cancel")).await.unwrap();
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
    assert!(log.iter().any(|e| {
        e.pointer("/msg/request/subtype").and_then(|v| v.as_str()) == Some("interrupt")
    }));
}
