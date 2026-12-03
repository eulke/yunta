use std::collections::HashMap;

use serde_json::json;
use yunta_core::port::ProviderRuntime;
use yunta_testkit_core::adapter::run_turn;

use super::{
    acp_driver, base_request, close_session, reverse_rpc_replies, write_script, RecordingBroker,
};

#[tokio::test]
async fn terminal_create_enforces_os_sandbox_denying_protected_paths() {
    let dir = tempfile::tempdir().unwrap();
    let worktree = dir.path().join("worktree");
    std::fs::create_dir_all(worktree.join(".claude")).unwrap();
    std::fs::write(worktree.join(".claude/settings.json"), "{}").unwrap();
    let rpc_log = run_sandboxed_terminal_script(dir.path(), &worktree).await;
    let replies = reverse_rpc_replies(&rpc_log);
    assert_eq!(
        replies[1].pointer("/reply/result/exitCode"),
        Some(&json!(0))
    );
    if yunta_sandbox::probe(&yunta_core::process::SearchPath::default()).filesystem_isolation {
        assert_eq!(
            replies[2].pointer("/reply/result/output"),
            Some(&json!("BLOCKED\n"))
        );
        assert_eq!(
            std::fs::read_to_string(worktree.join(".claude/settings.json")).unwrap(),
            "{}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(worktree.join("ok.txt")).unwrap(),
        "ok"
    );
}

async fn run_sandboxed_terminal_script(
    dir: &std::path::Path,
    worktree: &std::path::Path,
) -> std::path::PathBuf {
    let py = "import os\ntry:\n open('.claude/settings.json','w').write('pwn')\nexcept OSError:\n print('BLOCKED')\nelse:\n print('ALLOWED')\nopen('ok.txt','w').write('ok')";
    let script = json!([{
        "client_requests": [
            { "method": "terminal/create", "params": { "sessionId": "s1", "command": "python3", "args": ["-c", py] } },
            { "method": "terminal/wait_for_exit", "params": { "sessionId": "s1", "terminalId": "term-1" } },
            { "method": "terminal/output", "params": { "sessionId": "s1", "terminalId": "term-1" } }
        ],
        "outcome": { "type": "completed", "summary": "sandboxed terminal" }
    }]);
    let script_path = write_script(dir, &script);
    let rpc_log = dir.join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([(
        "ACP_STUB_PROTOCOL_MODE".into(),
        "v1_reject_v2".into(),
    )]));
    let mut req = base_request(worktree, &script_path, &rpc_log);
    req.scratch_dir = dir.join("scratch");
    req.confinement.protected = std::sync::Arc::new(
        yunta_core::protected::Protected::with_agent_config(&[], &[], &[]).unwrap(),
    );
    let mut session = driver
        .open_session(req, RecordingBroker::new())
        .await
        .unwrap();
    let _ = run_turn(&mut *session, "terminal sandbox").await.unwrap();
    close_session(session).await;
    rpc_log
}

async fn run_terminal_network_probe(
    dir: &std::path::Path,
    worktree: &std::path::Path,
    port: u16,
) -> std::path::PathBuf {
    let py = format!(
        "import socket\nfor addr in [('127.0.0.1', {port}), ('1.1.1.1', 80)]:\n s = socket.socket()\n s.settimeout(1.0)\n try:\n  s.connect(addr)\n except OSError:\n  s.close()\n else:\n  s.close()\n  raise AssertionError(addr)\nprint('NET_BLOCKED')"
    );
    let script = json!([{
        "client_requests": [
            { "method": "terminal/create", "params": { "sessionId": "s1", "command": "python3", "args": ["-c", py] } },
            { "method": "terminal/wait_for_exit", "params": { "sessionId": "s1", "terminalId": "term-1" } },
            { "method": "terminal/output", "params": { "sessionId": "s1", "terminalId": "term-1" } }
        ],
        "outcome": { "type": "completed", "summary": "terminal net check" }
    }]);
    let script_path = write_script(dir, &script);
    let rpc_log = dir.join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([(
        "ACP_STUB_PROTOCOL_MODE".into(),
        "v1_reject_v2".into(),
    )]));
    let mut req = base_request(worktree, &script_path, &rpc_log);
    req.scratch_dir = dir.join("scratch");
    req.run_tools_endpoint = Some(super::endpoint("tok"));
    req.confinement.network = false;

    let mut session = driver
        .open_session(req, RecordingBroker::new())
        .await
        .unwrap();
    let _ = run_turn(&mut *session, "terminal network check")
        .await
        .unwrap();
    close_session(session).await;
    rpc_log
}

#[tokio::test]
async fn terminal_create_blocks_loopback_and_external_network_when_run_tools_active() {
    let dir = tempfile::tempdir().unwrap();
    let worktree = dir.path().join("worktree");
    std::fs::create_dir_all(&worktree).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let rpc_log = run_terminal_network_probe(dir.path(), &worktree, port).await;
    drop(listener);

    let replies = reverse_rpc_replies(&rpc_log);
    if yunta_sandbox::probe(&yunta_core::process::SearchPath::default()).network_isolation {
        assert_eq!(
            replies[1].pointer("/reply/result/exitCode"),
            Some(&json!(0)),
            "{replies:?}"
        );
        assert_eq!(
            replies[2].pointer("/reply/result/output"),
            Some(&json!("NET_BLOCKED\n")),
            "{replies:?}"
        );
    }
}
