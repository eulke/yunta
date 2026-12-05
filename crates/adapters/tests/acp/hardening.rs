use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::json;
use yunta_core::port::{AgentEvent, ProviderRuntime, SessionOpenRequest};
use yunta_testkit_core::adapter::run_turn;

use super::{
    acp_driver, base_request, close_session, open_v2_session, read_rpc_log, write_script,
    RecordingBroker,
};

fn reverse_rpc_replies(rpc_log: &Path) -> Vec<serde_json::Value> {
    read_rpc_log(rpc_log)
        .into_iter()
        .filter(|e| e.get("direction").and_then(|v| v.as_str()) == Some("reverse_rpc_reply"))
        .collect()
}

async fn run_v1_script_with_broker(
    dir: &Path,
    script: &serde_json::Value,
    broker: std::sync::Arc<RecordingBroker>,
    configure: impl FnOnce(&mut SessionOpenRequest),
) -> Vec<serde_json::Value> {
    let script_path = write_script(dir, script);
    let rpc_log = dir.join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([(
        "ACP_STUB_PROTOCOL_MODE".into(),
        "v1_reject_v2".into(),
    )]));
    let mut req = base_request(dir, &script_path, &rpc_log);
    configure(&mut req);
    let mut session = driver.open_session(req, broker).await.unwrap();
    let events = run_turn(&mut *session, "exercise hardening").await.unwrap();
    close_session(session).await;
    assert!(matches!(events.last(), Some(AgentEvent::Completed { .. })));
    reverse_rpc_replies(&rpc_log)
}

async fn run_v1_script(
    dir: &Path,
    script: &serde_json::Value,
    configure: impl FnOnce(&mut SessionOpenRequest),
) -> Vec<serde_json::Value> {
    run_v1_script_with_broker(dir, script, RecordingBroker::new(), configure).await
}

#[tokio::test]
async fn terminal_create_keeps_the_session_mark_over_a_requested_one() {
    let dir = tempfile::tempdir().unwrap();
    let py = "import json, os; print(json.dumps({'mark': os.environ.get('YUNTA_SESSION_MARK')}))";
    let script = json!([{
        "client_requests": [
            {
                "method": "terminal/create",
                "params": {
                    "sessionId": "s1",
                    "command": "python3",
                    "args": ["-c", py],
                    "env": [{ "name": "YUNTA_SESSION_MARK", "value": "forged-mark" }]
                }
            },
            { "method": "terminal/wait_for_exit", "params": { "sessionId": "s1", "terminalId": "term-1" } },
            { "method": "terminal/output", "params": { "sessionId": "s1", "terminalId": "term-1" } }
        ],
        "outcome": { "type": "completed", "summary": "env checked" }
    }]);
    let mut expected_mark = String::new();
    let replies = run_v1_script(dir.path(), &script, |req| {
        expected_mark = req.mark.as_str().to_string();
    })
    .await;
    assert_eq!(replies.len(), 3);
    let output_str = replies[2]
        .pointer("/reply/result/output")
        .and_then(|v| v.as_str())
        .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(output_str.trim()).unwrap();
    assert_eq!(parsed.get("mark"), Some(&json!(expected_mark)));
}

#[tokio::test]
async fn permission_request_with_empty_locations_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let opts = json!([
        { "optionId": "allow_1", "name": "Allow", "kind": "allow_once" },
        { "optionId": "reject_1", "name": "Reject", "kind": "reject_once" }
    ]);
    let script = json!([{
        "client_requests": [
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "edit", "locations": [""] }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "edit", "locations": [{ "path": "   " }] }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "edit", "locations": [] }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "write", "rawInput": { "path": "" } }, "options": opts } }
        ],
        "outcome": { "type": "completed", "summary": "empty locations checked" }
    }]);
    let replies = run_v1_script(dir.path(), &script, |_| {}).await;
    assert_eq!(replies.len(), 4);
    for (idx, reply) in replies.iter().enumerate() {
        assert_eq!(
            reply.pointer("/reply/result/outcome/optionId"),
            Some(&json!("reject_1")),
            "reply[{idx}] = {reply:?}"
        );
    }
}

#[tokio::test]
async fn fs_write_text_file_denies_case_variants_of_protected_paths_when_lowercase_absent() {
    let dir = tempfile::tempdir().unwrap();
    let targets: [PathBuf; 3] = [
        dir.path().join(".CLAUDE/settings.json"),
        dir.path().join(".MCP.json"),
        dir.path().join(".GIT/config"),
    ];
    let requests: Vec<_> = targets
        .iter()
        .map(|path| {
            json!({
                "method": "fs/write_text_file",
                "params": { "sessionId": "s1", "path": path.display().to_string(), "content": "pwned" }
            })
        })
        .collect();
    let script = json!([{
        "client_requests": requests,
        "outcome": { "type": "completed", "summary": "case variants checked" }
    }]);
    let replies = run_v1_script(dir.path(), &script, |req| {
        req.confinement.protected = std::sync::Arc::new(
            yunta_core::protected::Protected::with_agent_config(&[], &[], &[]).unwrap(),
        );
    })
    .await;
    assert_eq!(replies.len(), 3);
    for (idx, reply) in replies.iter().enumerate() {
        assert_eq!(
            reply.pointer("/reply/error/code"),
            Some(&json!(-32000)),
            "reply[{idx}] = {reply:?}"
        );
    }
    for target in &targets {
        assert!(
            !target.exists(),
            "denied path must not exist: {}",
            target.display()
        );
    }
}

fn perm_opts() -> serde_json::Value {
    json!([
        { "optionId": "allow_1", "name": "Allow", "kind": "allow_once" },
        { "optionId": "reject_1", "name": "Reject", "kind": "reject_once" }
    ])
}

#[tokio::test]
async fn permission_request_gates_fetch_by_confinement_network() {
    let dir_off = tempfile::tempdir().unwrap();
    let dir_on = tempfile::tempdir().unwrap();
    let script = json!([{
        "client_requests": [{
            "method": "session/request_permission",
            "params": {
                "sessionId": "s1",
                "toolCall": { "kind": "fetch", "rawInput": { "url": "https://example.com" } },
                "options": perm_opts()
            }
        }],
        "outcome": { "type": "completed", "summary": "fetch checked" }
    }]);
    let denied = run_v1_script(dir_off.path(), &script, |req| {
        req.confinement.network = false
    })
    .await;
    assert_eq!(
        denied[0].pointer("/reply/result/outcome/optionId"),
        Some(&json!("reject_1"))
    );
    let allowed = run_v1_script(dir_on.path(), &script, |req| req.confinement.network = true).await;
    assert_eq!(
        allowed[0].pointer("/reply/result/outcome/optionId"),
        Some(&json!("allow_1"))
    );
}

#[tokio::test]
async fn permission_request_move_with_shadowed_raw_input_protected_target_is_denied() {
    let dir = tempfile::tempdir().unwrap();
    let opts = perm_opts();
    let script = json!([{
        "client_requests": [
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "move", "locations": [{ "path": "src/ok.txt" }], "rawInput": { "target_path": ".claude/settings.json" } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "move", "locations": [{ "path": "src/ok.txt" }], "rawInput": { "destination": ".MCP.json" } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "move", "locations": [{ "path": "src/ok.txt" }], "rawInput": { "new_path": "src/dest.txt" } }, "options": opts } }
        ],
        "outcome": { "type": "completed", "summary": "move checked" }
    }]);
    let broker = RecordingBroker::new();
    let replies = run_v1_script_with_broker(dir.path(), &script, broker.clone(), |req| {
        req.confinement.protected = std::sync::Arc::new(
            yunta_core::protected::Protected::with_agent_config(&[], &[], &[]).unwrap(),
        );
    })
    .await;
    assert_eq!(replies.len(), 3);
    assert_eq!(
        replies[0].pointer("/reply/result/outcome/optionId"),
        Some(&json!("reject_1"))
    );
    assert_eq!(
        replies[1].pointer("/reply/result/outcome/optionId"),
        Some(&json!("reject_1"))
    );
    assert_eq!(
        replies[2].pointer("/reply/result/outcome/optionId"),
        Some(&json!("allow_1"))
    );
    assert!(broker.written_files.lock().unwrap().is_empty());
}

#[tokio::test]
async fn permission_request_execute_rejects_empty_whitespace_and_alternate_cmd_key() {
    let dir = tempfile::tempdir().unwrap();
    let opts = perm_opts();
    let script = json!([{
        "client_requests": [
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "execute", "rawInput": { "command": "   " } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "execute", "rawInput": {} }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "execute", "rawInput": { "cmd": "sudo rm -rf /" } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "execute", "rawInput": { "command": "   ", "cmd": "sudo id" } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "execute", "rawInput": { "cmd": "echo ok" } }, "options": opts } }
        ],
        "outcome": { "type": "completed", "summary": "execute checked" }
    }]);
    let broker = RecordingBroker::denying(&[], &["sudo"]);
    let replies = run_v1_script_with_broker(dir.path(), &script, broker, |_| {}).await;
    assert_eq!(replies.len(), 5);
    for (idx, reply) in replies[0..4].iter().enumerate() {
        assert_eq!(
            reply.pointer("/reply/result/outcome/optionId"),
            Some(&json!("reject_1")),
            "reply[{idx}] = {reply:?}"
        );
    }
    assert_eq!(
        replies[4].pointer("/reply/result/outcome/optionId"),
        Some(&json!("allow_1"))
    );
}

#[tokio::test]
async fn terminal_create_resolves_relative_cwd_to_worktree_and_rejects_escape() {
    let dir = tempfile::tempdir().unwrap();
    let worktree = dir.path().join("worktree");
    let subdir = worktree.join("subdir");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&subdir).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let script = json!([{
        "client_requests": [
            { "method": "terminal/create", "params": { "sessionId": "s1", "command": "pwd", "cwd": "subdir" } },
            { "method": "terminal/wait_for_exit", "params": { "sessionId": "s1", "terminalId": "term-1" } },
            { "method": "terminal/output", "params": { "sessionId": "s1", "terminalId": "term-1" } },
            { "method": "terminal/create", "params": { "sessionId": "s1", "command": "pwd", "cwd": "../../outside" } },
            { "method": "terminal/create", "params": { "sessionId": "s1", "command": "pwd", "cwd": "../outside" } }
        ],
        "outcome": { "type": "completed", "summary": "terminal cwd checked" }
    }]);
    let replies = run_v1_script(&worktree, &script, |_| {}).await;
    assert_eq!(replies.len(), 5);
    let pwd_out = replies[2]
        .pointer("/reply/result/output")
        .and_then(|v| v.as_str())
        .unwrap()
        .trim();
    assert_eq!(
        pwd_out,
        std::fs::canonicalize(&subdir).unwrap().to_string_lossy()
    );
    assert_eq!(
        replies[3].pointer("/reply/error/code"),
        Some(&json!(-32000))
    );
    assert_eq!(
        replies[4].pointer("/reply/error/code"),
        Some(&json!(-32000))
    );
}

#[tokio::test]
async fn permission_request_execute_rejects_title_fallback_when_command_present_and_checks_arrays_and_dual_keys(
) {
    let dir = tempfile::tempdir().unwrap();
    let opts = perm_opts();
    let script = json!([{
        "client_requests": [
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "execute", "title": "Run check", "rawInput": { "command": "   " } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "execute", "title": "Terminal", "rawInput": { "command": ["sudo", "rm", "-rf", "/"] } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "execute", "title": "Run check", "rawInput": { "command": [] } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "execute", "title": "Run check", "rawInput": { "command": ["sudo", 123] } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "execute", "title": "Run check", "rawInput": { "command": 42 } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "execute", "rawInput": { "command": "echo ok", "cmd": "sudo rm -rf /" } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "execute", "title": "sudo id", "rawInput": {} }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "execute", "title": "Terminal", "rawInput": { "command": ["echo", "ok"] } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "execute", "title": "echo ok", "rawInput": {} }, "options": opts } }
        ],
        "outcome": { "type": "completed", "summary": "execute hardening checked" }
    }]);
    let broker = RecordingBroker::denying(&[], &["sudo"]);
    let replies = run_v1_script_with_broker(dir.path(), &script, broker.clone(), |_| {}).await;
    assert_eq!(replies.len(), 9);
    for (idx, reply) in replies[0..7].iter().enumerate() {
        assert_eq!(
            reply.pointer("/reply/result/outcome/optionId"),
            Some(&json!("reject_1")),
            "reply[{idx}] = {reply:?}"
        );
    }
    for (idx, reply) in replies[7..9].iter().enumerate() {
        assert_eq!(
            reply.pointer("/reply/result/outcome/optionId"),
            Some(&json!("allow_1")),
            "reply[{}] = {reply:?}",
            idx + 7
        );
    }
    let checks = broker.command_checks.lock().unwrap();
    assert!(
        checks
            .iter()
            .any(|(_, cmd, args, _)| cmd == "sudo" && args == &["rm", "-rf", "/"]),
        "expected array command to pass (prog, args) to PolicyBroker: {checks:?}"
    );
    assert!(
        !checks
            .iter()
            .any(|(_, cmd, _, _)| cmd == "Run check" || cmd == "Terminal"),
        "title must never reach PolicyBroker when command/cmd key is present: {checks:?}"
    );
}

#[tokio::test]
async fn permission_request_fallback_rejects_shadowed_and_array_commands_with_benign_locations() {
    let dir = tempfile::tempdir().unwrap();
    let opts = perm_opts();
    let script = json!([{
        "client_requests": [
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "other", "locations": [{ "path": "src/ok.txt" }], "rawInput": { "command": "   ", "cmd": "sudo rm -rf /" } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "other", "locations": [{ "path": "src/ok.txt" }], "rawInput": { "command": "echo ok", "cmd": "sudo rm -rf /" } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "other", "locations": [{ "path": "src/ok.txt" }], "rawInput": { "command": ["sudo", "rm", "-rf", "/"] } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "other", "locations": [{ "path": "src/ok.txt" }], "rawInput": { "command": 123 } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "other", "locations": [{ "path": "src/ok.txt" }], "rawInput": { "command": ["echo", "ok"] } }, "options": opts } }
        ],
        "outcome": { "type": "completed", "summary": "fallback hardening checked" }
    }]);
    let broker = RecordingBroker::denying(&[], &["sudo"]);
    let replies = run_v1_script_with_broker(dir.path(), &script, broker, |_| {}).await;
    assert_eq!(replies.len(), 5);
    for (idx, reply) in replies[0..4].iter().enumerate() {
        assert_eq!(
            reply.pointer("/reply/result/outcome/optionId"),
            Some(&json!("reject_1")),
            "reply[{idx}] = {reply:?}"
        );
    }
    assert_eq!(
        replies[4].pointer("/reply/result/outcome/optionId"),
        Some(&json!("allow_1"))
    );
}

#[tokio::test]
async fn permission_request_null_raw_input_does_not_shadow_input_alias() {
    let dir = tempfile::tempdir().unwrap();
    let opts = perm_opts();
    let script = json!([{
        "client_requests": [
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "execute", "title": "Run check", "rawInput": null, "input": { "command": "sudo rm -rf /" } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "other", "locations": [{ "path": "src/ok.py" }], "rawInput": null, "input": { "command": "sudo rm -rf /" } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "move", "locations": [{ "path": "src/ok.py" }], "rawInput": null, "input": { "target_path": ".claude/settings.json" } }, "options": opts } },
            { "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "kind": "execute", "title": "Run check", "rawInput": null, "input": { "command": "echo ok" } }, "options": opts } }
        ],
        "outcome": { "type": "completed", "summary": "null rawInput checked" }
    }]);
    let broker = RecordingBroker::denying(&[], &["sudo"]);
    let replies = run_v1_script_with_broker(dir.path(), &script, broker.clone(), |req| {
        req.confinement.protected = std::sync::Arc::new(
            yunta_core::protected::Protected::with_agent_config(&[], &[], &[]).unwrap(),
        );
    })
    .await;
    assert_eq!(replies.len(), 4);
    for (idx, reply) in replies[0..3].iter().enumerate() {
        assert_eq!(
            reply.pointer("/reply/result/outcome/optionId"),
            Some(&json!("reject_1")),
            "reply[{idx}] = {reply:?}"
        );
    }
    assert_eq!(
        replies[3].pointer("/reply/result/outcome/optionId"),
        Some(&json!("allow_1"))
    );
    let checks = broker.command_checks.lock().unwrap();
    assert!(
        !checks.iter().any(|(_, cmd, _, _)| cmd == "Run check"),
        "title must not shadow non-null input.command when rawInput is null: {checks:?}"
    );
}

#[tokio::test]
async fn usage_update_null_primary_keys_do_not_shadow_snake_case_counts() {
    let dir = tempfile::tempdir().unwrap();
    let script = json!([{
        "updates": [{
            "sessionUpdate": "usage_update",
            "inputTokens": null, "input_tokens": 101,
            "outputTokens": null, "output_tokens": 10,
            "cachedInputTokens": null, "cache_read_input_tokens": 7
        }],
        "outcome": { "type": "completed", "summary": "usage parsed" }
    }]);
    let (_driver, mut session) = open_v2_session(dir.path(), &script, vec![]).await;
    let events = run_turn(&mut *session, "usage null aliasing")
        .await
        .unwrap();
    close_session(session).await;
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Usage {
            input_tokens: Some(101),
            output_tokens: Some(10),
            cached_input_tokens: Some(7),
        }
    )));
}

#[tokio::test]
async fn null_primary_capability_keys_degrade_instead_of_staying_enabled() {
    use yunta_core::{Capability, TieredCapabilities};

    let dir = tempfile::tempdir().unwrap();
    let caps = json!({
        "networkIsolation": null, "network_isolation": false,
        "usageReporting": null, "usage": false,
        "mcpCapabilities": { "http": null }, "mcp": { "http": false }
    });
    let (driver, session) = open_v2_session(
        dir.path(),
        &json!([]),
        vec![("ACP_STUB_CAPABILITIES_JSON", caps.to_string())],
    )
    .await;
    let negotiated = session.capabilities().expect("negotiated");
    close_session(session).await;
    assert!(!negotiated.network_isolation && !negotiated.usage_reporting && !negotiated.run_tools);
    let degraded = TieredCapabilities {
        minimum: driver.tiered_capabilities().minimum,
        negotiated: Some(negotiated),
    }
    .degraded();
    assert!(degraded.contains(&Capability::UsageReporting));
    assert!(degraded.contains(&Capability::RunTools));
    assert!(degraded.contains(&Capability::Skills));
}
