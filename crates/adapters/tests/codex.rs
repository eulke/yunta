//! Integration tests for [`yunta_adapters::CodexAppServerDriver`] driving
//! `crates/testkit-core/stubs/codex_app_server_stub.py`.

#[path = "codex/confinement.rs"]
mod confinement;
#[path = "codex/handlers.rs"]
mod handlers;
#[path = "codex/lifecycle.rs"]
mod lifecycle;
#[path = "codex/refusals.rs"]
mod refusals;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use yunta_adapters::{build_runtime, CodexAppServerDriver};
use yunta_core::port::{
    AgentEvent, AgentSession, CommandDecision, PermissionProfile, PolicyBroker, ProviderRuntime,
    RunToolsEndpoint, SessionOpenRequest, WriteDecision,
};
use yunta_core::process::mark::MARK_VAR;
use yunta_core::{ProviderConfig, ProviderId, ProviderProtocol, RunTool, Secret, SessionId};
use yunta_testkit_core::adapter::{
    allow_all_broker, child_pid_fifo, confine, drain, drain_for_exit, drain_turn, grandchild_pid,
    request, run_turn, turn_request, wait_until_gone, write_lines,
};
use yunta_testkit_core::stubs;

type CommandCheck = (SessionId, String, Vec<String>, PathBuf);

/// PolicyBroker recording every authorization and write callback.
pub(super) struct RecordingBroker {
    pub deny_write_substrings: Vec<String>,
    pub deny_commands: Vec<String>,
    pub write_checks: Mutex<Vec<(SessionId, Vec<PathBuf>)>>,
    pub command_checks: Mutex<Vec<CommandCheck>>,
    pub written_files: Mutex<Vec<(SessionId, Vec<PathBuf>)>>,
}

impl RecordingBroker {
    pub(super) fn denying(write_substrs: &[&str], cmds: &[&str]) -> Arc<Self> {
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
                return WriteDecision::Deny {
                    reason: "write path denied by test broker".to_string(),
                };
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

pub(super) fn stub_path() -> PathBuf {
    stubs::codex()
}

pub(super) fn driver() -> CodexAppServerDriver {
    driver_with_env(HashMap::new())
}

pub(super) fn driver_with_env(env: HashMap<String, String>) -> CodexAppServerDriver {
    CodexAppServerDriver::new(&ProviderConfig {
        protocol: Some(ProviderProtocol::CodexAppServer),
        command: Some(stub_path()),
        env: env.into_iter().collect(),
        ..Default::default()
    })
}

pub(super) fn write_script(dir: &Path, script: &serde_json::Value) -> PathBuf {
    let path = dir.join("codex-script.json");
    std::fs::write(&path, serde_json::to_vec_pretty(script).unwrap()).unwrap();
    path
}

pub(super) fn base_request(dir: &Path, script_path: &Path, rpc_log: &Path) -> SessionOpenRequest {
    let mut req = request(dir.to_path_buf());
    req.env.plain.insert(
        "CODEX_STUB_SCRIPT_FILE".to_string(),
        script_path.display().to_string(),
    );
    req.env.plain.insert(
        "CODEX_STUB_RPC_LOG_FILE".to_string(),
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

pub(super) async fn close_session(mut session: Box<dyn AgentSession>) {
    session.kill().await.unwrap();
    session.release().await.unwrap();
}

pub(super) async fn events_with(
    dir: &tempfile::TempDir,
    mut req: SessionOpenRequest,
    lines: &[&str],
) -> Vec<AgentEvent> {
    let lines = write_lines(dir.path(), "lines.jsonl", lines);
    req.env.plain.insert(
        "CODEX_STUB_LINES_FILE".to_string(),
        lines.display().to_string(),
    );
    let session = driver()
        .open_session(req, allow_all_broker())
        .await
        .unwrap();
    drain(session).await
}

pub(super) async fn events_of(lines: &[&str]) -> Vec<AgentEvent> {
    let dir = tempfile::tempdir().unwrap();
    let req = request(dir.path().to_path_buf());
    events_with(&dir, req, lines).await
}

fn handshake_script() -> serde_json::Value {
    json!([{
        "notifications": [{
            "method": "item/completed",
            "params": {
                "threadId": "{THREAD_ID}",
                "turnId": "{TURN_ID}",
                "completedAtMs": 1000,
                "item": { "id": "m1", "type": "agentMessage", "text": "hello codex" }
            }
        }],
        "outcome": { "type": "completed" }
    }])
}

fn assert_handshake_log(log: &[serde_json::Value], skill_dir: &Path) {
    let find_method = |m: &str| {
        log.iter()
            .find(|e| e.pointer("/msg/method").and_then(|v| v.as_str()) == Some(m))
    };
    assert_eq!(
        find_method("initialize")
            .unwrap()
            .pointer("/msg/params/capabilities/experimentalApi"),
        Some(&json!(true))
    );
    assert!(find_method("initialized").is_some());
    assert_eq!(
        find_method("skills/extraRoots/set")
            .unwrap()
            .pointer("/msg/params/extraRoots/0")
            .and_then(|v| v.as_str()),
        Some(skill_dir.to_string_lossy().as_ref())
    );
    assert_thread_start_and_turn_inputs(
        find_method("thread/start").unwrap(),
        find_method("turn/start").unwrap(),
        skill_dir,
    );
}

fn assert_thread_start_and_turn_inputs(
    start: &serde_json::Value,
    turn_start: &serde_json::Value,
    skill_dir: &Path,
) {
    assert_eq!(
        start.pointer("/msg/params/approvalPolicy"),
        Some(&json!("untrusted"))
    );
    assert_eq!(start.pointer("/msg/params/ephemeral"), Some(&json!(false)));
    if yunta_sandbox::probe(&yunta_core::process::SearchPath::default()).filesystem_isolation {
        assert_eq!(
            start.pointer("/msg/params/sandbox"),
            Some(&json!("danger-full-access"))
        );
        assert!(start.pointer("/msg/params/permissions").is_none());
    } else {
        assert_eq!(
            start.pointer("/msg/params/permissions"),
            Some(&json!("yunta-session"))
        );
        assert!(start.pointer("/msg/params/sandbox").is_none());
    }
    assert_eq!(
        start.pointer("/msg/params/developerInstructions"),
        Some(&json!("Review like \"Benito\"."))
    );
    assert_eq!(
        start.pointer("/msg/params/config/model_reasoning_effort"),
        Some(&json!("high"))
    );
    assert_eq!(
        start.pointer("/msg/params/config/mcp_servers/yunta-run/bearer_token_env_var"),
        Some(&json!("YUNTA_RUN_TOOLS_TOKEN"))
    );
    assert_eq!(
        start.pointer("/msg/params/config/mcp_servers/yunta-run/default_tools_approval_mode"),
        Some(&json!("approve"))
    );
    assert!(!serde_json::to_string(start)
        .unwrap()
        .contains("codex-secret-bearer-999"));
    let inputs = turn_start
        .pointer("/msg/params/input")
        .and_then(|v| v.as_array())
        .unwrap();
    assert_eq!(inputs[0]["type"], "text");
    assert_eq!(inputs[1]["type"], "skill");
    assert_eq!(inputs[1]["name"], "grill");
    assert_eq!(
        inputs[1]["path"],
        json!(skill_dir.join("SKILL.md").display().to_string())
    );
}

#[tokio::test]
async fn handshake_passes_experimental_api_skills_mcp_and_developer_instructions_without_token_leak(
) {
    let dir = tempfile::tempdir().unwrap();
    let skill_dir = dir.path().join("skills-src/grill");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), "# Grill skill\n").unwrap();
    let script_path = write_script(dir.path(), &handshake_script());
    let rpc_log = dir.path().join("rpc.jsonl");
    let token_file = dir.path().join("tok.txt");
    let drv = driver_with_env(HashMap::from([(
        "CODEX_STUB_TOKEN_FILE".into(),
        token_file.display().to_string(),
    )]));
    let mut req = base_request(dir.path(), &script_path, &rpc_log);
    req.skills = vec![skill_dir.clone()];
    req.effort = Some(yunta_core::Effort::High);
    req.agent = Some(yunta_core::agent::AgentDefinition {
        name: "benito".into(),
        instructions: "Review like \"Benito\".".into(),
    });
    req.run_tools_endpoint = Some(RunToolsEndpoint {
        url: "http://127.0.0.1:43211/mcp".to_string(),
        token: Secret::new("codex-secret-bearer-999".to_string()),
    });
    assert!(drv.staged_paths(&req).is_empty());

    let mut session = drv.open_session(req, allow_all_broker()).await.unwrap();
    let events = run_turn(&mut *session, "do work").await.unwrap();
    close_session(session).await;

    assert!(!dir.path().join(".agents").exists());
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::Note { text } if text == "hello codex")));
    assert_eq!(
        std::fs::read_to_string(&token_file).unwrap(),
        "codex-secret-bearer-999"
    );
    assert_handshake_log(&read_rpc_log(&rpc_log), &skill_dir);
}

fn token_note(total: (u64, u64, u64), last: (u64, u64, u64)) -> serde_json::Value {
    json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "{THREAD_ID}",
            "turnId": "{TURN_ID}",
            "tokenUsage": {
                "total": { "inputTokens": total.0, "cachedInputTokens": total.1, "outputTokens": total.2 },
                "last": { "inputTokens": last.0, "cachedInputTokens": last.1, "outputTokens": last.2 }
            }
        }
    })
}

fn agent_note(id: &str, text: &str) -> serde_json::Value {
    json!({
        "method": "item/completed",
        "params": {
            "threadId": "{THREAD_ID}",
            "turnId": "{TURN_ID}",
            "completedAtMs": 1000,
            "item": { "id": id, "type": "agentMessage", "text": text }
        }
    })
}

fn multi_turn_resume_script() -> serde_json::Value {
    let t1 = token_note((1000, 400, 100), (150, 50, 20));
    let t2 = token_note((1220, 480, 145), (220, 80, 45));
    json!([
        {
            "notifications": [t1.clone(), t1, agent_note("m1", "turn one")],
            "outcome": { "type": "completed" }
        },
        {
            "notifications": [t2, agent_note("m2", "turn two")],
            "outcome": { "type": "completed" }
        }
    ])
}

fn collect_usages(events: &[AgentEvent]) -> Vec<(Option<u64>, Option<u64>, Option<u64>)> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Usage {
                input_tokens,
                output_tokens,
                cached_input_tokens,
            } => Some((*input_tokens, *output_tokens, *cached_input_tokens)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn multi_turn_resume_and_incremental_token_usage_deltas() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(dir.path(), &multi_turn_resume_script());
    let rpc_log = dir.path().join("rpc.jsonl");
    let tid = SessionId::from("thread-resumed-77");

    let mut session = driver()
        .resume_session(
            &tid,
            base_request(dir.path(), &script_path, &rpc_log),
            allow_all_broker(),
        )
        .await
        .unwrap();
    assert_eq!(session.session_id(), Some(&tid));

    let ev1 = run_turn(&mut *session, "first").await.unwrap();
    let ev2 = run_turn(&mut *session, "second").await.unwrap();
    close_session(session).await;

    assert_eq!(collect_usages(&ev1), vec![(Some(150), Some(20), Some(50))]);
    assert_eq!(collect_usages(&ev2), vec![(Some(220), Some(45), Some(80))]);
    assert!(!ev2
        .iter()
        .any(|e| matches!(e, AgentEvent::SessionOpened { .. })));

    let log = read_rpc_log(&rpc_log);
    let resume_req = log
        .iter()
        .find(|e| e.pointer("/msg/method").and_then(|v| v.as_str()) == Some("thread/resume"))
        .expect("thread/resume logged");
    assert_eq!(
        resume_req.pointer("/msg/params/threadId"),
        Some(&json!("thread-resumed-77"))
    );
}

#[tokio::test]
async fn turn_cancel_sends_turn_interrupt_and_hang_falls_back_to_kill() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(dir.path(), &json!([{ "wait_for_cancel": true }]));
    let rpc_log = dir.path().join("rpc.jsonl");
    let drv = driver();
    let req = base_request(dir.path(), &script_path, &rpc_log);

    let mut session = drv.open_session(req, allow_all_broker()).await.unwrap();
    let mut turn = session.send_turn(turn_request("cancel me")).await.unwrap();
    turn.cancel().await.unwrap();
    let events = drain_turn(turn).await;
    close_session(session).await;

    assert!(matches!(events.last(), Some(AgentEvent::Failed { .. })));
    let log = read_rpc_log(&rpc_log);
    assert!(log
        .iter()
        .any(|e| e.pointer("/msg/method").and_then(|v| v.as_str()) == Some("turn/interrupt")));

    // Hung stub ignoring SIGINT falls back to SIGKILL and terminates process tree.
    let dir2 = tempfile::tempdir().unwrap();
    let pid_fifo = child_pid_fifo(dir2.path());
    let script2 = write_script(dir2.path(), &json!([{}]));
    let rpc_log2 = dir2.path().join("rpc2.jsonl");
    let drv2 = driver_with_env(HashMap::from([
        ("CODEX_STUB_HANG".into(), "1".into()),
        (
            "CODEX_STUB_CHILD_PID_FILE".into(),
            pid_fifo.display().to_string(),
        ),
    ]));
    let mut s2 = drv2
        .open_session(
            base_request(dir2.path(), &script2, &rpc_log2),
            allow_all_broker(),
        )
        .await
        .unwrap();
    let _turn = s2.send_turn(turn_request("hang")).await.unwrap();
    let child_pid: i32 = grandchild_pid(&pid_fifo).await.parse().unwrap();
    s2.interrupt().await.unwrap();
    s2.allow_exit(Duration::from_millis(50)).await;
    s2.kill().await.unwrap();
    wait_until_gone(yunta_core::Pid::try_from(child_pid).unwrap()).await;
    assert!(s2.pgid().is_none());
    s2.release().await.unwrap();
}

#[tokio::test]
async fn isolated_session_uses_scratch_codex_home_and_copies_auth_without_unsupported_flags() {
    let dir = tempfile::tempdir().unwrap();
    let fake_home = dir.path().join("user-home");
    std::fs::create_dir_all(fake_home.join(".codex")).unwrap();
    std::fs::write(fake_home.join(".codex/auth.json"), "{\"token\":\"ok\"}").unwrap();
    let env_file = dir.path().join("env.txt");
    let args_file = dir.path().join("args.txt");
    let script_path = write_script(dir.path(), &json!([{}]));
    let rpc_log = dir.path().join("rpc.jsonl");

    let mut req = base_request(dir.path(), &script_path, &rpc_log);
    req.cli_config = yunta_core::CliConfig::Isolated;
    req.env
        .plain
        .insert("HOME".into(), fake_home.display().to_string());
    req.env
        .plain
        .insert("CODEX_STUB_ENV_FILE".into(), env_file.display().to_string());
    req.env.plain.insert(
        "CODEX_STUB_ARGS_FILE".into(),
        args_file.display().to_string(),
    );

    let mut session = driver()
        .open_session(req, allow_all_broker())
        .await
        .unwrap();
    let _ = run_turn(&mut *session, "isolated").await.unwrap();
    close_session(session).await;

    let env_txt = std::fs::read_to_string(&env_file).unwrap();
    let expected_home = dir.path().join(".yunta-scratch/codex-home");
    assert!(
        env_txt.contains(&format!("CODEX_HOME={}", expected_home.display())),
        "{env_txt}"
    );
    assert_eq!(
        std::fs::read_to_string(expected_home.join("auth.json")).unwrap(),
        "{\"token\":\"ok\"}"
    );
    let args_txt = std::fs::read_to_string(&args_file).unwrap();
    assert!(!args_txt.contains("--ignore-user-config"));
    assert!(!args_txt.contains("--ignore-rules"));
}

#[tokio::test]
async fn build_runtime_configures_protected_paths() {
    let cfg = ProviderConfig {
        protocol: Some(ProviderProtocol::CodexAppServer),
        command: Some(stub_path()),
        protected_paths: vec![".custom-codex/**".parse().unwrap()],
        ..Default::default()
    };
    let runtime = build_runtime(ProviderId::from("codex"), &cfg).unwrap();
    assert_eq!(runtime.id().as_str(), "codex");
    assert!(runtime
        .own_config()
        .iter()
        .any(|g| g.as_str() == ".custom-codex/**"));
}

#[tokio::test]
async fn redacted_stderr_and_unsupported_extra_roots_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let skill_dir = dir.path().join("skills-src/s");
    std::fs::create_dir_all(&skill_dir).unwrap();
    let stderr_file = dir.path().join("stderr.txt");
    std::fs::write(&stderr_file, "fatal: bearer secret-token-abc\n").unwrap();
    let script_path = write_script(
        dir.path(),
        &json!([{ "outcome": { "type": "crash", "code": 3 } }]),
    );
    let rpc_log = dir.path().join("rpc.jsonl");
    let drv = driver_with_env(HashMap::from([
        ("CODEX_STUB_UNSUPPORTED_EXTRA_ROOTS".into(), "1".into()),
        (
            "CODEX_STUB_STDERR_FILE".into(),
            stderr_file.display().to_string(),
        ),
    ]));
    let mut req = base_request(dir.path(), &script_path, &rpc_log);
    req.skills = vec![skill_dir];
    req.run_tools_endpoint = Some(RunToolsEndpoint {
        url: "http://127.0.0.1:43212/mcp".to_string(),
        token: Secret::new("secret-token-abc".to_string()),
    });
    let session = drv.open_session(req, allow_all_broker()).await.unwrap();
    let (_events, exit) = drain_for_exit(session).await.unwrap();
    assert_eq!(
        exit.expect("SessionExit").stderr_tail,
        vec!["fatal: bearer [redacted]"]
    );
    let log = read_rpc_log(&rpc_log);
    let start = log
        .iter()
        .find(|e| e.pointer("/msg/method").and_then(|v| v.as_str()) == Some("thread/start"))
        .unwrap();
    assert!(start
        .pointer(&format!(
            "/msg/params/config/shell_environment_policy/set/{MARK_VAR}"
        ))
        .is_some());
}

fn sample_item_notifications() -> Vec<String> {
    [
        json!({ "id": "i1", "type": "commandExecution", "command": "cargo test", "commandActions": [], "cwd": "/", "status": "completed" }),
        json!({ "id": "i2", "type": "fileChange", "changes": [{ "path": "src/lib.rs", "kind": { "type": "update" }, "diff": "" }], "status": "completed" }),
        json!({ "id": "i3", "type": "mcpToolCall", "server": "yunta-run", "tool": "yunta_submit_questions", "arguments": {}, "status": "failed" }),
        json!({ "id": "i4", "type": "webSearch", "query": "codex app server schema" }),
        json!({ "id": "i5", "type": "reasoning", "summary": ["hidden"] }),
    ]
    .into_iter()
    .map(|item| {
        json!({
            "method": "item/completed",
            "params": { "threadId": "t", "turnId": "1", "completedAtMs": 1, "item": item }
        })
        .to_string()
    })
    .collect()
}

#[tokio::test]
async fn item_mapping_for_command_file_mcp_web_search_and_reasoning() {
    let lines = sample_item_notifications();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let events = events_of(&refs).await;

    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ToolUse { name, target, .. }
            if name == "command_execution" && target.display() == Some("cargo test")
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ToolUse { name, target, .. }
            if name == "file_change" && target.display() == Some("src/lib.rs")
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::RunToolRejected {
            tool: RunTool::Submit(_)
        }
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ToolUse { name, target, .. }
            if name == "web_search"
                && target.display().is_none()
                && *target.digest() == yunta_core::sha256_hex(b"codex app server schema")
    )));
    assert!(!format!("{events:?}").contains("hidden"));
}
