//! Bidirectional `stream-json` control-protocol tests for `ClaudeControlDriver`:
//! `can_use_tool` routed through `PolicyBroker`, symlink/protected/register
//! checks, `ToolUse`/`on_file_written` denial and error gating, `hook_callback`,
//! `elicitation`, and unsupported control subtypes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use serde_json::json;
use yunta_adapters::ClaudeControlDriver;
use yunta_core::port::{
    AgentEvent, AgentSession, CommandDecision, PermissionProfile, PolicyBroker, ProviderRuntime,
    SessionOpenRequest, WriteDecision,
};
use yunta_core::{EditSandbox, ProviderConfig, ProviderProtocol, SessionId};
use yunta_testkit_core::adapter::{allow_all_broker, confine, request, run_turn};

use super::stub_path;

type CommandCheck = (SessionId, String, Vec<String>, PathBuf);

struct RecordingBroker {
    deny_write_substrings: Vec<String>,
    deny_commands: Vec<String>,
    write_checks: Mutex<Vec<(SessionId, Vec<PathBuf>)>>,
    command_checks: Mutex<Vec<CommandCheck>>,
    written_files: Mutex<Vec<(SessionId, Vec<PathBuf>)>>,
}

impl RecordingBroker {
    fn denying(write_substrs: &[&str], cmds: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            deny_write_substrings: write_substrs.iter().map(|s| s.to_string()).collect(),
            deny_commands: cmds.iter().map(|s| s.to_string()).collect(),
            write_checks: Mutex::new(Vec::new()),
            command_checks: Mutex::new(Vec::new()),
            written_files: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl PolicyBroker for RecordingBroker {
    async fn authorize_write(&self, session: &SessionId, paths: &[PathBuf]) -> WriteDecision {
        self.write_checks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((session.clone(), paths.to_vec()));
        for path in paths {
            let s = path.display().to_string();
            if self.deny_write_substrings.iter().any(|bad| s.contains(bad)) {
                let refusal = format!("yunta: write refused: {s}");
                return WriteDecision::Deny { reason: refusal };
            }
        }
        WriteDecision::Allow
    }

    async fn authorize_command(
        &self,
        session: &SessionId,
        command: &str,
        args: &[String],
        cwd: &Path,
    ) -> CommandDecision {
        self.command_checks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((
                session.clone(),
                command.to_string(),
                args.to_vec(),
                cwd.to_path_buf(),
            ));
        if self.deny_commands.iter().any(|bad| command.contains(bad)) {
            return CommandDecision::Deny {
                reason: "command denied by test broker".to_string(),
            };
        }
        CommandDecision::Allow
    }

    async fn on_file_written(&self, session: &SessionId, paths: &[PathBuf]) {
        self.written_files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((session.clone(), paths.to_vec()));
    }
}

pub(super) fn driver() -> ClaudeControlDriver {
    ClaudeControlDriver::new(&ProviderConfig {
        protocol: Some(ProviderProtocol::ClaudeControl),
        command: Some(stub_path()),
        ..Default::default()
    })
}

pub(super) fn write_script(dir: &Path, script: &serde_json::Value) -> PathBuf {
    let path = dir.join("claude-script.json");
    std::fs::write(&path, serde_json::to_vec_pretty(script).unwrap()).unwrap();
    path
}

pub(super) fn base_request(dir: &Path, script_path: &Path, rpc_log: &Path) -> SessionOpenRequest {
    let mut req = request(dir.to_path_buf());
    req.env.plain.insert(
        "CLAUDE_STUB_SCRIPT_FILE".to_string(),
        script_path.display().to_string(),
    );
    req.env.plain.insert(
        "CLAUDE_STUB_RPC_LOG_FILE".to_string(),
        rpc_log.display().to_string(),
    );
    req
}

pub(super) fn read_rpc_log(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn reverse_rpc_replies(rpc_log: &Path) -> Vec<serde_json::Value> {
    read_rpc_log(rpc_log)
        .into_iter()
        .filter(|e| e.get("direction").and_then(|v| v.as_str()) == Some("reverse_rpc_reply"))
        .collect()
}

pub(super) async fn close_session(mut session: Box<dyn AgentSession>) {
    session.kill().await.unwrap();
    session.release().await.unwrap();
}

fn control_tools_pre_lines() -> Vec<serde_json::Value> {
    vec![json!({
        "type": "assistant",
        "message": {
            "id": "msg-tools",
            "content": [
                { "type": "tool_use", "id": "tu-write-ok", "name": "Write", "input": { "file_path": "src/ok.txt", "content": "ok" } },
                { "type": "tool_use", "id": "tu-edit-denied", "name": "Edit", "input": { "file_path": "secret/bad.txt" } },
                { "type": "tool_use", "id": "tu-nb-failed", "name": "NotebookEdit", "input": { "notebook_path": "src/nb.ipynb" } },
                { "type": "tool_use", "id": "tu-bash-ok", "name": "Bash", "input": { "command": "cargo test" } },
                { "type": "tool_use", "id": "tu-bash-sudo", "name": "Bash", "input": { "command": "sudo rm -rf /" } },
                { "type": "tool_use", "id": "tu-mcp-run", "name": "mcp__yunta-run__yunta_check_artifact", "input": {} },
                { "type": "tool_use", "id": "tu-mcp-fail", "name": "mcp__yunta-run__yunta_submit_questions", "input": {} }
            ]
        }
    })]
}

fn control_tools_requests() -> Vec<serde_json::Value> {
    vec![
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "Write", "tool_use_id": "tu-write-ok", "input": { "file_path": "src/ok.txt" } } }),
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "Edit", "tool_use_id": "tu-edit-denied", "input": { "file_path": "secret/bad.txt" } } }),
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "MultiEdit", "tool_use_id": "tu-multi-ok", "input": { "file_path": "src/multi.rs" } } }),
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "NotebookEdit", "tool_use_id": "tu-nb-failed", "input": { "notebook_path": "src/nb.ipynb" } } }),
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "tu-bash-ok", "input": { "command": "cargo test" } } }),
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "tu-bash-sudo", "input": { "command": "sudo rm -rf /" } } }),
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "tu-bash-nosbx", "input": { "command": "echo hi", "dangerouslyDisableSandbox": true } } }),
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "tu-bash-empty", "input": { "command": "   " } } }),
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "Read", "tool_use_id": "tu-read", "input": { "file_path": "src/lib.rs" } } }),
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "WebFetch", "tool_use_id": "tu-web", "input": { "url": "https://example.com" } } }),
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "mcp__yunta-run__yunta_check_artifact", "tool_use_id": "tu-mcp-run", "input": {} } }),
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "tool_use_id": "tu-ask", "input": {} } }),
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "mcp__other__custom", "tool_use_id": "tu-other-mcp", "input": {} } }),
        json!({ "request": { "subtype": "hook_callback", "callback_id": "cb-1", "input": {} } }),
        json!({ "request": { "subtype": "elicitation", "mcp_server_name": "other", "message": "ask" } }),
        json!({ "request": { "subtype": "no_such_control_subtype" } }),
    ]
}

fn control_tools_post_lines() -> Vec<serde_json::Value> {
    vec![json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [
                { "type": "tool_result", "tool_use_id": "tu-write-ok", "is_error": false, "content": "wrote" },
                { "type": "tool_result", "tool_use_id": "tu-edit-denied", "is_error": false, "content": "denied" },
                { "type": "tool_result", "tool_use_id": "tu-nb-failed", "is_error": true, "content": "disk error" },
                { "type": "tool_result", "tool_use_id": "tu-bash-ok", "is_error": false, "content": "ok" },
                { "type": "tool_result", "tool_use_id": "tu-bash-sudo", "is_error": true, "content": "denied" },
                { "type": "tool_result", "tool_use_id": "tu-mcp-run", "is_error": false, "content": "ok" },
                { "type": "tool_result", "tool_use_id": "tu-mcp-fail", "is_error": true, "content": "rejected" }
            ]
        }
    })]
}

fn assert_control_replies(replies: &[serde_json::Value]) {
    assert_eq!(replies.len(), 16);
    let behaviors = [
        "allow", "deny", "allow", "allow", "allow", "deny", "deny", "deny", "allow", "deny",
        "allow", "deny", "deny",
    ];
    for (idx, expected) in behaviors.iter().enumerate() {
        let resp = replies[idx].pointer("/reply/response/response").unwrap();
        assert_eq!(
            resp.get("behavior").and_then(|v| v.as_str()),
            Some(*expected),
            "reply[{idx}] = {resp:?}"
        );
        assert!(resp.get("toolName").is_none(), "reply[{idx}] = {resp:?}");
        if *expected == "deny" {
            let msg = resp.get("message").and_then(|v| v.as_str());
            assert!(
                msg.is_some_and(|m| !m.is_empty()),
                "reply[{idx}] = {resp:?}"
            );
            assert_eq!(
                resp.get("interrupt"),
                Some(&json!(false)),
                "reply[{idx}] = {resp:?}"
            );
        }
    }
    assert_eq!(
        replies[13].pointer("/reply/response/subtype"),
        Some(&json!("success"))
    );
    assert_eq!(
        replies[14].pointer("/reply/response/response/action"),
        Some(&json!("decline"))
    );
    assert_eq!(
        replies[15].pointer("/reply/response/subtype"),
        Some(&json!("error"))
    );
}

fn assert_gated_events(events: &[AgentEvent], broker: &RecordingBroker, dir: &Path) {
    let tool_uses: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolUse { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_uses, vec!["Write", "Bash", "yunta_check_artifact"]);
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::RunToolRejected {
            tool: yunta_core::RunTool::Submit(yunta_core::ArtifactKind::Questions)
        }
    )));
    let written = broker.written_files.lock().unwrap();
    assert_eq!(written.len(), 1);
    assert_eq!(
        written[0].1,
        vec![std::fs::canonicalize(dir).unwrap().join("src/ok.txt")]
    );
}

#[tokio::test]
async fn can_use_tool_routes_policy_broker_and_gates_tool_use_and_on_file_written() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(
        dir.path(),
        &json!([{
            "pre_lines": control_tools_pre_lines(),
            "control_requests": control_tools_requests(),
            "lines": control_tools_post_lines(),
            "outcome": { "type": "completed", "summary": "done" }
        }]),
    );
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
    let events = run_turn(&mut *session, "exercise control").await.unwrap();
    close_session(session).await;

    assert_control_replies(&reverse_rpc_replies(&rpc_log));
    assert_gated_events(&events, &broker, dir.path());
}

#[cfg(unix)]
fn build_symlink_and_protected_requests(outside: &Path) -> Vec<serde_json::Value> {
    let outside_path = outside.join("x.txt").display().to_string();
    let targets = [
        ("tu-1", "src/escape/pwned.txt"),
        ("tu-2", "src/escape/../pwned.txt"),
        ("tu-3", "src/leaf.txt"),
        ("tu-4", ".claude/settings.json"),
        ("tu-5", ".mcp.json"),
        ("tu-6", ".git/hooks/pre-commit"),
        ("tu-7", outside_path.as_str()),
    ];
    targets
        .into_iter()
        .map(|(id, p)| {
            json!({
                "request": {
                    "subtype": "can_use_tool",
                    "tool_name": "Write",
                    "tool_use_id": id,
                    "input": { "file_path": p }
                }
            })
        })
        .collect()
}

#[cfg(unix)]
#[tokio::test]
async fn can_use_tool_blocks_symlinks_protected_trees_git_register_and_outside_roots() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(outside.path().join("sub")).unwrap();
    for sub in ["src", ".claude", ".git"] {
        std::fs::create_dir_all(dir.path().join(sub)).unwrap();
    }
    std::os::unix::fs::symlink(outside.path().join("sub"), dir.path().join("src/escape")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("leaf.txt"),
        dir.path().join("src/leaf.txt"),
    )
    .unwrap();

    let creqs = build_symlink_and_protected_requests(outside.path());
    let script_path = write_script(
        dir.path(),
        &json!([{ "control_requests": creqs, "outcome": { "type": "completed" } }]),
    );
    let rpc_log = dir.path().join("rpc.jsonl");
    let mut req = base_request(dir.path(), &script_path, &rpc_log);
    req.confinement.protected =
        Arc::new(yunta_core::protected::Protected::with_agent_config(&[], &[], &[]).unwrap());

    let mut session = driver()
        .open_session(req, allow_all_broker())
        .await
        .unwrap();
    let events = run_turn(&mut *session, "adversarial").await.unwrap();
    close_session(session).await;

    assert!(matches!(events.last(), Some(AgentEvent::Completed { .. })));
    let replies = reverse_rpc_replies(&rpc_log);
    assert_eq!(replies.len(), 7);
    for (idx, reply) in replies.iter().enumerate() {
        assert_eq!(
            reply.pointer("/reply/response/response/behavior"),
            Some(&json!("deny")),
            "reply[{idx}] = {reply:?}"
        );
    }
}

#[tokio::test]
async fn can_use_tool_allows_skill_and_mcp_resource_tools_under_full_profile() {
    let dir = tempfile::tempdir().unwrap();
    let creqs = [
        ("tu-skill", "Skill", json!({ "skill": "grill" })),
        ("tu-list", "ListMcpResourcesTool", json!({ "server": "yunta-run" })),
        (
            "tu-read",
            "ReadMcpResourceTool",
            json!({ "server": "yunta-run", "uri": "skill://grill/SKILL.md" }),
        ),
        ("tu-unknown", "UnknownCustomTool", json!({})),
    ]
    .into_iter()
    .map(|(id, name, input)| {
        json!({ "request": { "subtype": "can_use_tool", "tool_name": name, "tool_use_id": id, "input": input } })
    })
    .collect::<Vec<_>>();
    let script_path = write_script(
        dir.path(),
        &json!([{ "control_requests": creqs, "outcome": { "type": "completed" } }]),
    );
    let rpc_log = dir.path().join("rpc.jsonl");
    let mut req = base_request(dir.path(), &script_path, &rpc_log);
    confine(
        &mut req,
        PermissionProfile::Full,
        EditSandbox::default(),
        false,
        true,
    )
    .unwrap();

    let broker = allow_all_broker();
    let mut session = driver().open_session(req, broker).await.unwrap();
    let events = run_turn(&mut *session, "skills").await.unwrap();
    close_session(session).await;
    assert!(matches!(events.last(), Some(AgentEvent::Completed { .. })));

    let replies = reverse_rpc_replies(&rpc_log);
    let behaviors: Vec<_> = replies
        .iter()
        .map(|r| {
            r.pointer("/reply/response/response/behavior")
                .and_then(|v| v.as_str())
        })
        .collect();
    assert_eq!(
        behaviors,
        vec![Some("allow"), Some("allow"), Some("allow"), Some("deny")]
    );
}
