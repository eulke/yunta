//! Comprehensive integration tests for [`yunta_adapters::AcpDriver`]:
//! v2/v1 `initialize` negotiation, `session/{new,load,resume}`, multi-turn
//! `session/prompt` & `session/cancel`, `PolicyBroker` reverse RPCs,
//! `terminal/*` process-group cleanup, `BrokenPipe`, and idempotent lifecycle.

mod handlers;
mod hardening;
mod lifecycle;
mod negotiation;
mod terminal;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use yunta_adapters::AcpDriver;
use yunta_core::port::{
    AgentSession, CommandDecision, PolicyBroker, ProviderRuntime, RunToolsEndpoint,
    SessionOpenRequest, WriteDecision,
};
use yunta_core::{ProviderConfig, ProviderId, Secret, SessionId};
use yunta_testkit_core::adapter::request;
use yunta_testkit_core::stubs;

type CommandCheck = (SessionId, String, Vec<String>, PathBuf);

/// PolicyBroker recording every call and enforcing configurable deny rules.
pub(super) struct RecordingBroker {
    pub deny_write_substrings: Vec<String>,
    pub deny_commands: Vec<String>,
    pub write_checks: Mutex<Vec<(SessionId, Vec<PathBuf>)>>,
    pub command_checks: Mutex<Vec<CommandCheck>>,
    pub written_files: Mutex<Vec<(SessionId, Vec<PathBuf>)>>,
}

impl RecordingBroker {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            deny_write_substrings: Vec::new(),
            deny_commands: Vec::new(),
            write_checks: Mutex::new(Vec::new()),
            command_checks: Mutex::new(Vec::new()),
            written_files: Mutex::new(Vec::new()),
        })
    }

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

pub(super) fn acp_driver(env: HashMap<String, String>) -> AcpDriver {
    AcpDriver::new(
        ProviderId::from("kimi-acp"),
        &ProviderConfig {
            protocol: Some(yunta_core::ProviderProtocol::Acp),
            command: Some(stubs::acp()),
            env: env.into_iter().collect(),
            ..Default::default()
        },
    )
}

pub(super) fn write_script(dir: &Path, script: &serde_json::Value) -> PathBuf {
    let path = dir.join("acp-script.json");
    std::fs::write(&path, serde_json::to_vec_pretty(script).unwrap()).unwrap();
    path
}

pub(super) fn base_request(dir: &Path, script_path: &Path, rpc_log: &Path) -> SessionOpenRequest {
    let mut req = request(dir.to_path_buf());
    req.env.plain.insert(
        "ACP_STUB_SCRIPT_FILE".to_string(),
        script_path.display().to_string(),
    );
    req.env.plain.insert(
        "ACP_STUB_RPC_LOG_FILE".to_string(),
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

pub(super) fn endpoint(token: &str) -> RunToolsEndpoint {
    RunToolsEndpoint {
        url: "http://127.0.0.1:43210/mcp".to_string(),
        token: Secret::new(token.to_string()),
    }
}

pub(super) async fn close_session(mut session: Box<dyn AgentSession>) {
    session.kill().await.unwrap();
    session.release().await.unwrap();
}

pub(super) async fn open_v2_session(
    dir: &Path,
    script: &serde_json::Value,
    extra_env: Vec<(&str, String)>,
) -> (AcpDriver, Box<dyn AgentSession>) {
    let script_path = write_script(dir, script);
    let rpc_log = dir.join("rpc.jsonl");
    let mut env = HashMap::from([("ACP_STUB_PROTOCOL_MODE".into(), "v2".into())]);
    for (k, v) in extra_env {
        env.insert(k.into(), v);
    }
    let driver = acp_driver(env);
    let session = driver
        .open_session(
            base_request(dir, &script_path, &rpc_log),
            RecordingBroker::new(),
        )
        .await
        .unwrap();
    (driver, session)
}

pub(super) fn reverse_rpc_replies(rpc_log: &Path) -> Vec<serde_json::Value> {
    read_rpc_log(rpc_log)
        .into_iter()
        .filter(|e| e.get("direction").and_then(|v| v.as_str()) == Some("reverse_rpc_reply"))
        .collect()
}
