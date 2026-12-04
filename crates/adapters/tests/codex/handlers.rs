//! Reverse-RPC approval correlation, PolicyBroker enforcement, symlink escape
//! denial, fail-closed permissions/tools, and `on_file_written` tests.

use serde_json::json;
use yunta_core::port::{AgentEvent, PermissionProfile, ProviderRuntime};
use yunta_core::EditSandbox;
use yunta_testkit_core::adapter::{allow_all_broker, confine, run_turn};

use super::{base_request, close_session, driver, read_rpc_log, write_script, RecordingBroker};

fn reverse_rpc_replies(rpc_log: &std::path::Path) -> Vec<serde_json::Value> {
    read_rpc_log(rpc_log)
        .into_iter()
        .filter(|e| e.get("direction").and_then(|v| v.as_str()) == Some("reverse_rpc_reply"))
        .collect()
}

fn approvals_pre_notifications() -> Vec<serde_json::Value> {
    vec![
        json!({
            "method": "item/started",
            "params": {
                "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "startedAtMs": 100,
                "item": { "id": "fc-ok", "type": "fileChange", "changes": [{ "path": "src/ok.txt", "kind": { "type": "add" }, "diff": "" }], "status": "inProgress" }
            }
        }),
        json!({
            "method": "item/started",
            "params": {
                "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "startedAtMs": 101,
                "item": { "id": "fc-blocked", "type": "fileChange", "changes": [{ "path": "secret/bad.txt", "kind": { "type": "add" }, "diff": "" }], "status": "inProgress" }
            }
        }),
        json!({
            "method": "item/fileChange/patchUpdated",
            "params": {
                "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "fc-updated",
                "changes": [{ "path": "src/old.txt", "kind": { "type": "update", "move_path": "secret/moved.txt" }, "diff": "" }]
            }
        }),
    ]
}

fn approvals_command_requests() -> Vec<serde_json::Value> {
    vec![
        json!({ "id": "str-req-1", "method": "item/commandExecution/requestApproval", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "cmd-1", "startedAtMs": 102, "command": "cargo test", "cwd": "{CWD}" } }),
        json!({ "method": "item/commandExecution/requestApproval", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "cmd-2", "startedAtMs": 103, "command": "sudo rm -rf /", "cwd": "{CWD}" } }),
        json!({ "method": "item/commandExecution/requestApproval", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "cmd-3", "startedAtMs": 104, "command": "curl https://example.com", "additionalPermissions": { "network": { "enabled": true } } } }),
        json!({ "method": "item/commandExecution/requestApproval", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "cmd-4", "startedAtMs": 105, "command": "echo hi", "additionalPermissions": { "fileSystem": { "write": ["/etc/passwd"] } } } }),
    ]
}

fn approvals_file_and_fail_closed_requests() -> Vec<serde_json::Value> {
    vec![
        json!({ "method": "item/fileChange/requestApproval", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "fc-ok", "startedAtMs": 106, "grantRoot": "/etc" } }),
        json!({ "method": "item/fileChange/requestApproval", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "fc-blocked", "startedAtMs": 107 } }),
        json!({ "method": "item/fileChange/requestApproval", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "fc-updated", "startedAtMs": 108 } }),
        json!({ "method": "item/fileChange/requestApproval", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "fc-missing", "startedAtMs": 109 } }),
        json!({ "method": "item/permissions/requestApproval", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "perm-1", "startedAtMs": 110, "cwd": "{CWD}", "permissions": { "network": { "enabled": true } } } }),
        json!({ "method": "item/tool/call", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "callId": "tc-1", "tool": "custom", "arguments": {} } }),
        json!({ "method": "item/tool/requestUserInput", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "ui-1", "isBlocking": true, "questions": [] } }),
        json!({ "method": "mcpServer/elicitation/request", "params": { "serverName": "other", "message": "ask" } }),
    ]
}

fn approvals_script() -> serde_json::Value {
    let mut reqs = approvals_command_requests();
    reqs.extend(approvals_file_and_fail_closed_requests());
    json!([{
        "pre_notifications": approvals_pre_notifications(),
        "client_requests": reqs,
        "notifications": [
            { "method": "item/completed", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "completedAtMs": 120, "item": { "id": "fc-blocked", "type": "fileChange", "changes": [{ "path": "secret/bad.txt", "kind": { "type": "add" }, "diff": "" }], "status": "declined" } } },
            { "method": "item/completed", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "completedAtMs": 121, "item": { "id": "fc-ok", "type": "fileChange", "changes": [{ "path": "src/ok.txt", "kind": { "type": "add" }, "diff": "" }], "status": "completed" } } }
        ],
        "outcome": { "type": "completed" }
    }])
}

fn assert_approval_replies(replies: &[serde_json::Value]) {
    assert_eq!(replies.len(), 12);
    assert_eq!(replies[0].pointer("/reply/id"), Some(&json!("str-req-1")));
    for (idx, expected) in [
        "accept", "decline", "decline", "decline", "accept", "decline", "decline", "decline",
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(
            replies[idx].pointer("/reply/result/decision"),
            Some(&json!(expected)),
            "reply[{idx}] = {:?}",
            replies[idx]
        );
    }
    assert_eq!(
        replies[8].pointer("/reply/result/permissions"),
        Some(&json!({}))
    );
    assert_eq!(
        replies[9].pointer("/reply/result/success"),
        Some(&json!(false))
    );
    assert_eq!(
        replies[10].pointer("/reply/result/answers"),
        Some(&json!({}))
    );
    assert_eq!(
        replies[11].pointer("/reply/result/action"),
        Some(&json!("decline"))
    );
}

#[tokio::test]
async fn command_and_file_approvals_correlate_item_started_and_notify_on_file_written() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(dir.path(), &approvals_script());
    let rpc_log = dir.path().join("rpc.jsonl");
    let broker = RecordingBroker::denying(&["secret/"], &["sudo"]);
    let mut req = base_request(dir.path(), &script_path, &rpc_log);
    confine(
        &mut req,
        PermissionProfile::Edit,
        EditSandbox::default(),
        false,
        false,
    )
    .unwrap();

    let mut session = driver().open_session(req, broker.clone()).await.unwrap();
    let events = run_turn(&mut *session, "exercise approvals").await.unwrap();
    close_session(session).await;

    assert!(matches!(events.last(), Some(AgentEvent::Completed { .. })));
    assert_approval_replies(&reverse_rpc_replies(&rpc_log));

    let written = broker.written_files.lock().unwrap();
    assert_eq!(written.len(), 1);
    assert_eq!(
        written[0].1,
        vec![std::fs::canonicalize(dir.path())
            .unwrap()
            .join("src/ok.txt")]
    );
}

#[cfg(unix)]
fn symlink_and_protected_script(outside: &std::path::Path) -> serde_json::Value {
    let items = [
        ("fc-sym-dir", "src/escape/pwned.txt".to_string()),
        ("fc-dotdot", "src/escape/../pwned.txt".to_string()),
        ("fc-leaf", "src/leaf.txt".to_string()),
        ("fc-protected", ".codex/config.toml".to_string()),
        ("fc-git", ".git/hooks/pre-commit".to_string()),
        ("fc-outside", outside.join("x.txt").display().to_string()),
    ];
    let pre_notifications: Vec<_> = items
        .iter()
        .enumerate()
        .map(|(i, (id, path))| {
            json!({
                "method": "item/started",
                "params": {
                    "threadId": "{THREAD_ID}",
                    "turnId": "{TURN_ID}",
                    "startedAtMs": i + 1,
                    "item": { "id": id, "type": "fileChange", "changes": [{ "path": path, "kind": { "type": "add" }, "diff": "" }], "status": "inProgress" }
                }
            })
        })
        .collect();
    let client_requests: Vec<_> = items
        .iter()
        .enumerate()
        .map(|(i, (id, _))| {
            json!({
                "method": "item/fileChange/requestApproval",
                "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": id, "startedAtMs": i + 10 }
            })
        })
        .collect();
    json!([{
        "pre_notifications": pre_notifications,
        "client_requests": client_requests,
        "outcome": { "type": "completed" }
    }])
}

#[cfg(unix)]
#[tokio::test]
async fn file_change_approval_blocks_symlinks_protected_trees_git_register_and_outside_roots() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(outside.path().join("sub")).unwrap();
    for sub in ["src", ".codex", ".git"] {
        std::fs::create_dir_all(dir.path().join(sub)).unwrap();
    }
    std::os::unix::fs::symlink(outside.path().join("sub"), dir.path().join("src/escape")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("leaf.txt"),
        dir.path().join("src/leaf.txt"),
    )
    .unwrap();

    let script_path = write_script(dir.path(), &symlink_and_protected_script(outside.path()));
    let rpc_log = dir.path().join("rpc.jsonl");
    let mut req = base_request(dir.path(), &script_path, &rpc_log);
    req.confinement.protected = std::sync::Arc::new(
        yunta_core::protected::Protected::with_agent_config(&[], &[], &[]).unwrap(),
    );

    let mut session = driver()
        .open_session(req, allow_all_broker())
        .await
        .unwrap();
    let events = run_turn(&mut *session, "adversarial").await.unwrap();
    close_session(session).await;

    assert!(matches!(events.last(), Some(AgentEvent::Completed { .. })));
    let replies = reverse_rpc_replies(&rpc_log);
    assert_eq!(replies.len(), 6);
    for (idx, reply) in replies.iter().enumerate() {
        assert_eq!(
            reply.pointer("/reply/result/decision"),
            Some(&json!("decline")),
            "reply[{idx}] = {reply:?}"
        );
    }
}

fn mixed_malformed_script() -> serde_json::Value {
    let items = [
        (
            "fc-rename",
            json!([{ "path": "src/ok.txt", "kind": { "type": "add" }, "diff": "" }, { "path": "../escape.txt", "kind": { "type": "rename", "to": "../escape.txt" }, "diff": "" }]),
        ),
        (
            "fc-empty",
            json!([{ "path": "src/ok.txt", "kind": { "type": "add" }, "diff": "" }, { "path": "  ", "kind": { "type": "add" }, "diff": "" }]),
        ),
        (
            "fc-empty-move",
            json!([{ "path": "src/ok.txt", "kind": { "type": "add" }, "diff": "" }, { "path": "src/a.txt", "kind": { "type": "update", "move_path": "" }, "diff": "" }]),
        ),
        (
            "fc-poison",
            json!([{ "path": "src/ok.txt", "kind": { "type": "add" }, "diff": "" }]),
        ),
        (
            "fc-legacy-bad",
            json!([{ "path": "src/ok.txt", "kind": { "type": "add" }, "diff": "" }, { "path": "../escape.txt", "kind": "add", "diff": "" }]),
        ),
        (
            "fc-legacy-ok",
            json!([{ "path": "src/ok.txt", "kind": { "type": "add" }, "diff": "" }, { "path": "src/also.txt", "kind": "add", "diff": "" }]),
        ),
    ];
    let mut pre: Vec<_> = items
        .iter()
        .map(|(id, ch)| json!({ "method": "item/started", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "item": { "id": id, "type": "fileChange", "changes": ch, "status": "inProgress" } } }))
        .collect();
    pre.push(json!({ "method": "item/fileChange/patchUpdated", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "fc-poison", "changes": [{ "path": "src/ok.txt", "kind": 123, "diff": "" }] } }));
    let reqs: Vec<_> = items
        .iter()
        .map(|(id, _)| json!({ "method": "item/fileChange/requestApproval", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": id } }))
        .collect();
    json!([{
        "pre_notifications": pre,
        "client_requests": reqs,
        "notifications": [{ "method": "item/completed", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "item": { "id": "fc-poison", "type": "fileChange", "changes": [], "status": "completed" } } }],
        "outcome": { "type": "completed" }
    }])
}

#[tokio::test]
async fn file_change_approval_declines_mixed_malformed_empty_and_poisoned_batches() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(dir.path(), &mixed_malformed_script());
    let rpc_log = dir.path().join("rpc.jsonl");
    let broker = RecordingBroker::denying(&["secret/"], &[]);
    let mut req = base_request(dir.path(), &script_path, &rpc_log);
    confine(
        &mut req,
        PermissionProfile::Edit,
        EditSandbox::default(),
        false,
        false,
    )
    .unwrap();

    let mut session = driver().open_session(req, broker.clone()).await.unwrap();
    let _ = run_turn(&mut *session, "mixed batches").await.unwrap();
    close_session(session).await;

    let replies = reverse_rpc_replies(&rpc_log);
    assert_eq!(replies.len(), 6);
    for (idx, expected) in [
        "decline", "decline", "decline", "decline", "decline", "accept",
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(
            replies[idx].pointer("/reply/result/decision"),
            Some(&json!(expected)),
            "reply[{idx}] = {:?}",
            replies[idx]
        );
    }
    assert!(broker.written_files.lock().unwrap().is_empty());
}

async fn run_command_approval_cases(
    network: bool,
    reqs: Vec<serde_json::Value>,
) -> Vec<serde_json::Value> {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(
        dir.path(),
        &json!([{ "client_requests": reqs, "outcome": { "type": "completed" } }]),
    );
    let rpc_log = dir.path().join("rpc.jsonl");
    let mut req = base_request(dir.path(), &script_path, &rpc_log);
    confine(
        &mut req,
        PermissionProfile::Edit,
        EditSandbox::default(),
        false,
        network,
    )
    .unwrap();
    let mut session = driver()
        .open_session(req, allow_all_broker())
        .await
        .unwrap();
    let _ = run_turn(&mut *session, "net approvals").await.unwrap();
    close_session(session).await;
    reverse_rpc_replies(&rpc_log)
}

#[tokio::test]
async fn command_approval_declines_network_context_amendments_human_and_malformed_perms() {
    let closed_reqs = vec![
        json!({ "method": "item/commandExecution/requestApproval", "params": { "command": "curl https://evil.com", "cwd": "{CWD}", "networkApprovalContext": { "host": "evil.com", "protocol": "https" } } }),
        json!({ "method": "item/commandExecution/requestApproval", "params": { "command": "curl https://evil.com", "cwd": "{CWD}", "proposedNetworkPolicyAmendments": [{ "action": "allow", "host": "evil.com" }] } }),
        json!({ "method": "item/commandExecution/requestApproval", "params": { "command": "echo hi", "cwd": "{CWD}", "kind": "humanCommand" } }),
        json!({ "method": "item/commandExecution/requestApproval", "params": { "command": "echo hi", "cwd": "{CWD}", "additionalPermissions": true } }),
        json!({ "method": "item/commandExecution/requestApproval", "params": { "command": "echo hi", "cwd": "{CWD}", "additionalPermissions": { "fileSystem": { "write": "/etc/passwd" } } } }),
        json!({ "method": "item/commandExecution/requestApproval", "params": { "command": "echo hi", "cwd": "{CWD}", "additionalPermissions": { "network": { "enabled": "yes" } } } }),
    ];
    let closed_replies = run_command_approval_cases(false, closed_reqs).await;
    assert_eq!(closed_replies.len(), 6);
    for (idx, reply) in closed_replies.iter().enumerate() {
        assert_eq!(
            reply.pointer("/reply/result/decision"),
            Some(&json!("decline")),
            "closed[{idx}] = {reply:?}"
        );
    }

    let open_reqs = vec![
        json!({ "method": "item/commandExecution/requestApproval", "params": { "command": "curl https://api.example.com", "cwd": "{CWD}", "networkApprovalContext": { "host": "api.example.com", "protocol": "https" } } }),
        json!({ "method": "item/commandExecution/requestApproval", "params": { "command": "curl https://api.example.com", "cwd": "{CWD}", "proposedNetworkPolicyAmendments": [{ "action": "allow", "host": "api.example.com" }] } }),
    ];
    let open_replies = run_command_approval_cases(true, open_reqs).await;
    assert_eq!(open_replies.len(), 2);
    for (idx, reply) in open_replies.iter().enumerate() {
        assert_eq!(
            reply.pointer("/reply/result/decision"),
            Some(&json!("accept")),
            "open[{idx}] = {reply:?}"
        );
    }
}

#[tokio::test]
async fn command_approval_declines_non_explicit_false_network_objects_under_network_false() {
    let reqs = vec![
        json!({ "method": "item/commandExecution/requestApproval", "params": { "command": "echo ok", "cwd": "{CWD}", "additionalPermissions": { "network": {} } } }),
        json!({ "method": "item/commandExecution/requestApproval", "params": { "command": "echo ok", "cwd": "{CWD}", "additionalPermissions": { "network": { "enabled": null } } } }),
        json!({ "method": "item/commandExecution/requestApproval", "params": { "command": "echo ok", "cwd": "{CWD}", "additionalPermissions": { "network": { "allowedDomains": ["evil.com"] } } } }),
        json!({ "method": "item/commandExecution/requestApproval", "params": { "command": "echo ok", "cwd": "{CWD}", "additionalPermissions": { "network": { "enabled": false, "allowedDomains": ["evil.com"] } } } }),
        json!({ "method": "item/commandExecution/requestApproval", "params": { "command": "echo ok", "cwd": "{CWD}", "additionalPermissions": { "network": { "enabled": false } } } }),
    ];
    let replies = run_command_approval_cases(false, reqs).await;
    assert_eq!(replies.len(), 5);
    for (idx, expected) in ["decline", "decline", "decline", "decline", "accept"]
        .iter()
        .enumerate()
    {
        assert_eq!(
            replies[idx].pointer("/reply/result/decision"),
            Some(&json!(expected)),
            "reply[{idx}] = {:?}",
            replies[idx]
        );
    }
}
