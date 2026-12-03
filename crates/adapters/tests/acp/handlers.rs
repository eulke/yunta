use std::collections::HashMap;

use serde_json::json;
use yunta_core::port::{AgentEvent, ProviderRuntime};
use yunta_core::Pid;
use yunta_testkit_core::adapter::{child_pid_fifo, grandchild_pid, run_turn, wait_until_gone};

use super::{acp_driver, base_request, close_session, read_rpc_log, write_script, RecordingBroker};

fn permission_and_fs_script(
    allowed_file: &std::path::Path,
    blocked_file: &std::path::Path,
    existing: &std::path::Path,
    missing: &std::path::Path,
) -> serde_json::Value {
    let edit_opts = json!([
        { "optionId": "allow_1", "name": "Allow", "kind": "allow_once" },
        { "optionId": "reject_1", "name": "Reject", "kind": "reject_once" }
    ]);
    let cmd_opts = json!([
        { "optionId": "allow_cmd", "name": "Allow", "kind": "allow_once" },
        { "optionId": "reject_cmd", "name": "Reject", "kind": "reject_once" }
    ]);
    json!([{
        "client_requests": [
            {
                "method": "session/request_permission",
                "params": { "sessionId": "s1", "toolCall": { "kind": "edit", "locations": [{ "path": allowed_file.display().to_string() }] }, "options": edit_opts }
            },
            {
                "method": "session/request_permission",
                "params": { "sessionId": "s1", "toolCall": { "kind": "edit", "locations": [{ "path": blocked_file.display().to_string() }] }, "options": edit_opts }
            },
            {
                "method": "session/request_permission",
                "params": { "sessionId": "s1", "toolCall": { "kind": "execute", "rawInput": { "command": "rm -rf /", "args": [] } }, "options": cmd_opts }
            },
            {
                "method": "fs/read_text_file",
                "params": { "sessionId": "s1", "path": existing.display().to_string(), "line": 2, "limit": 2 }
            },
            {
                "method": "fs/read_text_file",
                "params": { "sessionId": "s1", "path": "relative.txt" }
            },
            {
                "method": "fs/read_text_file",
                "params": { "sessionId": "s1", "path": missing.display().to_string() }
            },
            {
                "method": "fs/write_text_file",
                "params": { "sessionId": "s1", "path": blocked_file.display().to_string(), "content": "bad" }
            },
            {
                "method": "fs/write_text_file",
                "params": { "sessionId": "s1", "path": allowed_file.display().to_string(), "content": "good!" }
            }
        ],
        "outcome": { "type": "completed", "summary": "rpcs done" }
    }])
}

fn reverse_rpc_replies(rpc_log: &std::path::Path) -> Vec<serde_json::Value> {
    read_rpc_log(rpc_log)
        .into_iter()
        .filter(|e| e.get("direction").and_then(|v| v.as_str()) == Some("reverse_rpc_reply"))
        .collect()
}

#[tokio::test]
async fn permission_reverse_rpcs_route_to_policy_broker() {
    let dir = tempfile::tempdir().unwrap();
    let allowed_file = dir.path().join("src/ok.txt");
    let blocked_file = dir.path().join("secret/blocked.txt");
    let existing = dir.path().join("sample.txt");
    std::fs::write(&existing, "line1\nline2\nline3\nline4\n").unwrap();
    let script_path = write_script(
        dir.path(),
        &permission_and_fs_script(
            &allowed_file,
            &blocked_file,
            &existing,
            &dir.path().join("nope.txt"),
        ),
    );
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([(
        "ACP_STUB_PROTOCOL_MODE".into(),
        "v1_reject_v2".into(),
    )]));
    let broker = RecordingBroker::denying(&["secret/"], &["rm -rf"]);
    let mut session = driver
        .open_session(
            base_request(dir.path(), &script_path, &rpc_log),
            broker.clone(),
        )
        .await
        .unwrap();
    let events = run_turn(&mut *session, "exercise rpcs").await.unwrap();
    close_session(session).await;

    assert!(matches!(events.last(), Some(AgentEvent::Completed { .. })));
    assert_eq!(std::fs::read_to_string(&allowed_file).unwrap(), "good!");
    assert!(!blocked_file.exists(), "denied write must not hit disk");
    assert_eq!(
        broker.written_files.lock().unwrap()[0].1,
        vec![std::fs::canonicalize(&allowed_file).unwrap()]
    );
    assert_permission_and_fs_replies(&reverse_rpc_replies(&rpc_log));
}

fn assert_permission_and_fs_replies(replies: &[serde_json::Value]) {
    assert_eq!(replies.len(), 8);
    assert_eq!(
        replies[0].pointer("/reply/result/outcome/optionId"),
        Some(&json!("allow_1"))
    );
    assert_eq!(
        replies[1].pointer("/reply/result/outcome/optionId"),
        Some(&json!("reject_1"))
    );
    assert_eq!(
        replies[2].pointer("/reply/result/outcome/optionId"),
        Some(&json!("reject_cmd"))
    );
    assert_eq!(
        replies[3].pointer("/reply/result/content"),
        Some(&json!("line2\nline3\n"))
    );
    assert_eq!(
        replies[4].pointer("/reply/error/code"),
        Some(&json!(-32602))
    );
    assert_eq!(
        replies[5].pointer("/reply/error/code"),
        Some(&json!(-32002))
    );
    assert_eq!(
        replies[6].pointer("/reply/error/code"),
        Some(&json!(-32000))
    );
    assert_eq!(replies[7].pointer("/reply/result"), Some(&json!({})));
}

fn terminal_script(pid_fifo: &std::path::Path) -> serde_json::Value {
    let fifo = pid_fifo.display();
    json!([{
        "client_requests": [
            {
                "method": "terminal/create",
                "params": { "sessionId": "s1", "command": "sudo", "args": ["id"] }
            },
            {
                "method": "terminal/create",
                "params": {
                    "sessionId": "s1",
                    "command": "python3",
                    "args": ["-c", "import os, sys; print('0123456789ABCDEF'); print(os.environ.get('YUNTA_SESSION_MARK',''))"],
                    "outputByteLimit": 8
                }
            },
            { "method": "terminal/wait_for_exit", "params": { "sessionId": "s1", "terminalId": "term-1" } },
            { "method": "terminal/output", "params": { "sessionId": "s1", "terminalId": "term-1" } },
            { "method": "terminal/release", "params": { "sessionId": "s1", "terminalId": "term-1" } },
            { "method": "terminal/output", "params": { "sessionId": "s1", "terminalId": "term-1" } },
            {
                "method": "terminal/create",
                "params": {
                    "sessionId": "s1",
                    "command": "sh",
                    "args": ["-c", format!("echo $$ > '{fifo}'; exec sleep 60")]
                }
            }
        ],
        "outcome": { "type": "completed", "summary": "terminals done" }
    }])
}

#[tokio::test]
async fn terminal_rpcs_enforce_policy_capture_bounded_output_and_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let pid_fifo = child_pid_fifo(dir.path());
    let script_path = write_script(dir.path(), &terminal_script(&pid_fifo));
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([(
        "ACP_STUB_PROTOCOL_MODE".into(),
        "v1_reject_v2".into(),
    )]));
    let broker = RecordingBroker::denying(&[], &["sudo"]);
    let mut req = base_request(dir.path(), &script_path, &rpc_log);
    req.confinement.protected = std::sync::Arc::new(
        yunta_core::protected::Protected::with_agent_config(&[], &[], &[]).unwrap(),
    );
    let mut session = driver.open_session(req, broker).await.unwrap();
    let events = run_turn(&mut *session, "terminals").await.unwrap();
    assert!(matches!(events.last(), Some(AgentEvent::Completed { .. })));

    let term_pid: u32 = grandchild_pid(&pid_fifo).await.parse().unwrap();
    session.kill().await.unwrap();
    session.release().await.unwrap();
    wait_until_gone(Pid::try_from(term_pid).unwrap()).await;

    assert_terminal_replies(&reverse_rpc_replies(&rpc_log));
}

fn assert_terminal_replies(replies: &[serde_json::Value]) {
    assert_eq!(
        replies[0].pointer("/reply/error/code"),
        Some(&json!(-32000))
    );
    assert_eq!(
        replies[1].pointer("/reply/result/terminalId"),
        Some(&json!("term-1"))
    );
    assert_eq!(
        replies[2].pointer("/reply/result/exitCode"),
        Some(&json!(0))
    );
    assert_eq!(
        replies[3].pointer("/reply/result/output"),
        Some(&json!("01234567"))
    );
    assert_eq!(
        replies[3].pointer("/reply/result/truncated"),
        Some(&json!(true))
    );
    assert_eq!(replies[4].pointer("/reply/result"), Some(&json!({})));
    assert_eq!(
        replies[5].pointer("/reply/error/code"),
        Some(&json!(-32002))
    );
    assert_eq!(
        replies[6].pointer("/reply/result/terminalId"),
        Some(&json!("term-2"))
    );
}

#[cfg(unix)]
fn setup_symlink_fixture(dir: &std::path::Path, outside: &std::path::Path) -> std::path::PathBuf {
    let outside_secret = outside.join("secret.txt");
    let outside_sub = outside.join("sub");
    std::fs::write(&outside_secret, "TOP_SECRET").unwrap();
    std::fs::create_dir_all(&outside_sub).unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::create_dir_all(dir.join(".claude")).unwrap();
    std::os::unix::fs::symlink(&outside_sub, dir.join("src/escape")).unwrap();
    std::os::unix::fs::symlink(&outside_secret, dir.join("src/read_leak")).unwrap();
    std::os::unix::fs::symlink(outside.join("leaf.txt"), dir.join("src/leaf_write")).unwrap();
    std::os::unix::fs::symlink("../.claude", dir.join("src/to_claude")).unwrap();
    outside_secret
}

#[cfg(unix)]
fn symlink_and_permission_script(
    dir: &std::path::Path,
    outside_secret: &std::path::Path,
) -> serde_json::Value {
    let opts = json!([
        { "optionId": "allow_1", "name": "Allow", "kind": "allow_once" },
        { "optionId": "reject_1", "name": "Reject", "kind": "reject_once" }
    ]);
    json!([{
        "client_requests": [
            { "method": "fs/write_text_file", "params": { "sessionId": "s1", "path": dir.join("src/escape/pwned.txt").display().to_string(), "content": "pwned" } },
            { "method": "fs/write_text_file", "params": { "sessionId": "s1", "path": dir.join("src/leaf_write").display().to_string(), "content": "pwned" } },
            { "method": "fs/write_text_file", "params": { "sessionId": "s1", "path": dir.join("src/to_claude/settings.json").display().to_string(), "content": "pwned" } },
            { "method": "fs/read_text_file", "params": { "sessionId": "s1", "path": outside_secret.display().to_string() } },
            { "method": "fs/read_text_file", "params": { "sessionId": "s1", "path": dir.join("src/read_leak").display().to_string() } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "read" }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "other", "rawInput": { "command": "sudo id" } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "locations": [{ "path": dir.join("src/escape/pwned.txt").display().to_string() }] }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "unknown_kind", "rawInput": {} }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "shell", "rawInput": { "command": "echo ok" } }, "options": opts } }
        ],
        "outcome": { "type": "completed", "summary": "checked" }
    }])
}

fn assert_symlink_and_permission_replies(replies: &[serde_json::Value]) {
    assert_eq!(replies.len(), 10);
    for (idx, reply) in replies[0..5].iter().enumerate() {
        assert_eq!(
            reply.pointer("/reply/error/code"),
            Some(&json!(-32000)),
            "reply[{idx}] = {reply:?}"
        );
    }
    assert_eq!(
        replies[5].pointer("/reply/result/outcome/optionId"),
        Some(&json!("allow_1"))
    );
    for (idx, reply) in replies[6..=8].iter().enumerate() {
        assert_eq!(
            reply.pointer("/reply/result/outcome/optionId"),
            Some(&json!("reject_1")),
            "reply[{}] = {reply:?}",
            idx + 6,
        );
    }
    assert_eq!(
        replies[9].pointer("/reply/result/outcome/optionId"),
        Some(&json!("allow_1"))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_write_and_read_escapes_and_permissive_kinds_are_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let outside_secret = setup_symlink_fixture(dir.path(), outside.path());
    let script_path = write_script(
        dir.path(),
        &symlink_and_permission_script(dir.path(), &outside_secret),
    );
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([(
        "ACP_STUB_PROTOCOL_MODE".into(),
        "v1_reject_v2".into(),
    )]));
    let broker = RecordingBroker::denying(&[], &["sudo"]);
    let mut req = base_request(dir.path(), &script_path, &rpc_log);
    req.confinement.protected = std::sync::Arc::new(
        yunta_core::protected::Protected::with_agent_config(&[], &[], &[]).unwrap(),
    );
    let mut session = driver.open_session(req, broker).await.unwrap();
    let events = run_turn(&mut *session, "adversarial").await.unwrap();
    close_session(session).await;

    assert!(matches!(events.last(), Some(AgentEvent::Completed { .. })));
    assert!(!outside.path().join("pwned.txt").exists());
    assert!(!outside.path().join("leaf.txt").exists());
    assert!(!dir.path().join(".claude/settings.json").exists());
    assert_symlink_and_permission_replies(&reverse_rpc_replies(&rpc_log));
}

#[tokio::test]
async fn dropping_acp_session_kills_live_terminal_process_group() {
    let dir = tempfile::tempdir().unwrap();
    let pid_fifo = child_pid_fifo(dir.path());
    let fifo = pid_fifo.display();
    let script = json!([{
        "client_requests": [{
            "method": "terminal/create",
            "params": { "sessionId": "s1", "command": "sh", "args": ["-c", format!("echo $$ > '{fifo}'; exec sleep 60")] }
        }],
        "outcome": { "type": "completed", "summary": "spawned" }
    }]);
    let script_path = write_script(dir.path(), &script);
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([(
        "ACP_STUB_PROTOCOL_MODE".into(),
        "v1_reject_v2".into(),
    )]));
    let mut session = driver
        .open_session(
            base_request(dir.path(), &script_path, &rpc_log),
            RecordingBroker::new(),
        )
        .await
        .unwrap();
    let _ = run_turn(&mut *session, "spawn terminal").await.unwrap();
    let term_pid: u32 = grandchild_pid(&pid_fifo).await.parse().unwrap();

    // Drop without kill() or release(); TerminalRegistry::Drop must kill the terminal group.
    drop(session);
    wait_until_gone(Pid::try_from(term_pid).unwrap()).await;
}

#[cfg(unix)]
fn dotdot_symlink_script(dir: &std::path::Path) -> serde_json::Value {
    let opts = json!([
        { "optionId": "allow_1", "name": "Allow", "kind": "allow_once" },
        { "optionId": "reject_1", "name": "Reject", "kind": "reject_once" }
    ]);
    let write_escape = dir.join("src/escape/../pwned.txt").display().to_string();
    let read_escape = dir.join("src/escape/../secret.txt").display().to_string();
    json!([{
        "client_requests": [
            { "method": "fs/write_text_file", "params": { "sessionId": "s1", "path": write_escape, "content": "PWNED" } },
            { "method": "fs/read_text_file", "params": { "sessionId": "s1", "path": read_escape } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "edit", "locations": [{ "path": write_escape }] }, "options": opts } }
        ],
        "outcome": { "type": "completed", "summary": "dotdot checked" }
    }])
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_followed_by_parent_dir_is_blocked_across_fs_and_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let _ = setup_symlink_fixture(dir.path(), outside.path());
    let script_path = write_script(dir.path(), &dotdot_symlink_script(dir.path()));
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([(
        "ACP_STUB_PROTOCOL_MODE".into(),
        "v1_reject_v2".into(),
    )]));
    let mut session = driver
        .open_session(
            base_request(dir.path(), &script_path, &rpc_log),
            RecordingBroker::new(),
        )
        .await
        .unwrap();
    let events = run_turn(&mut *session, "dotdot").await.unwrap();
    close_session(session).await;

    assert!(matches!(events.last(), Some(AgentEvent::Completed { .. })));
    assert!(!outside.path().join("pwned.txt").exists());
    let replies = reverse_rpc_replies(&rpc_log);
    assert_eq!(replies.len(), 3);
    assert_eq!(
        replies[0].pointer("/reply/error/code"),
        Some(&json!(-32000))
    );
    assert_eq!(
        replies[1].pointer("/reply/error/code"),
        Some(&json!(-32000))
    );
    assert!(replies[1].pointer("/reply/result/content").is_none());
    assert_eq!(
        replies[2].pointer("/reply/result/outcome/optionId"),
        Some(&json!("reject_1"))
    );
}

fn subject_permission_script(
    allowed_file: &std::path::Path,
    blocked_file: &std::path::Path,
) -> serde_json::Value {
    let opts = json!([
        { "optionId": "allow_1", "name": "Allow", "kind": "allow_once" },
        { "optionId": "reject_1", "name": "Reject", "kind": "reject_once" }
    ]);
    let entry = |path: &std::path::Path| {
        json!({
            "method": "session/request_permission",
            "params": {
                "sessionId": "s1",
                "subject": {
                    "type": "tool_call",
                    "toolCall": { "kind": "edit", "locations": [{ "path": path.display().to_string() }] }
                },
                "options": opts
            }
        })
    };
    json!([{
        "client_requests": [entry(allowed_file), entry(blocked_file)],
        "outcome": { "type": "completed", "summary": "subject checked" }
    }])
}

#[tokio::test]
async fn v2_subject_tool_call_permission_unwraps_for_allow_and_deny() {
    let dir = tempfile::tempdir().unwrap();
    let script = subject_permission_script(
        &dir.path().join("src/ok.txt"),
        &dir.path().join("secret/blocked.txt"),
    );
    let script_path = write_script(dir.path(), &script);
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([(
        "ACP_STUB_PROTOCOL_MODE".into(),
        "v2".into(),
    )]));
    let broker = RecordingBroker::denying(&["secret/"], &[]);
    let mut session = driver
        .open_session(base_request(dir.path(), &script_path, &rpc_log), broker)
        .await
        .unwrap();
    let events = run_turn(&mut *session, "subject permission").await.unwrap();
    close_session(session).await;

    assert!(matches!(events.last(), Some(AgentEvent::Completed { .. })));
    let replies = reverse_rpc_replies(&rpc_log);
    assert_eq!(replies.len(), 2);
    assert_eq!(
        replies[0].pointer("/reply/result/outcome/optionId"),
        Some(&json!("allow_1"))
    );
    assert_eq!(
        replies[1].pointer("/reply/result/outcome/optionId"),
        Some(&json!("reject_1"))
    );
}
