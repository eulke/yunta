//! Persistent Claude Code control driver over `claude --print --input-format
//! stream-json --output-format stream-json --verbose --permission-prompt-tool
//! stdio --permission-mode default`.
//!
//! Replaces one-shot `-p` invocations and `.claude/skills` worktree symlinks
//! with a persistent bidirectional control session: runs the `initialize`
//! handshake, streams `user` turns over stdin, routes `can_use_tool` permission
//! checks through [`PolicyBroker`], gates `ToolUse` and `on_file_written` on
//! confirmed `tool_result` frames, and delivers skills via an isolated skill
//! bundle in `scratch_dir`, `--append-system-prompt-file`, and `yunta-run` MCP
//! resources.

mod handlers;
mod handshake;
mod launch;
mod parse;
mod permissions;
mod router;
mod session;
mod wire;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use yunta_core::port::session::SessionEnv;
use yunta_core::port::{
    AgentSession, PolicyBroker, ProbeReport, ProviderRuntime, SessionOpenRequest,
};
use yunta_core::process::{subprocess, SearchPath};
use yunta_core::{
    AdapterError, Capabilities, CliConfig, EditSandbox, FenceLevel, ProviderConfig, ProviderId,
    ProviderProtocol, Result, ScopeGlob, SessionId, TieredCapabilities, ToolNaming,
};

use crate::driver::ProtocolDriver;
use crate::session::typed_settings;
use handshake::OpenMode;
use session::{ClaudeControlSession, OpenSpec};

/// Default provider id registered for Claude Code.
pub static ID: ProviderId = ProviderId::from_static("claude-code");

/// Known keys accepted in `providers.<id>.settings` for Claude providers.
pub(crate) const KNOWN_SETTINGS: &[&str] = &["sandbox"];

/// Typed `settings:` accepted by [`ClaudeControlDriver`].
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ClaudeSettings {
    sandbox: Option<EditSandbox>,
}

impl ClaudeSettings {
    fn read(id: &ProviderId, config: &ProviderConfig) -> Result<Self> {
        typed_settings(id, config.settings.as_ref(), KNOWN_SETTINGS)
    }
}

/// Persistent bidirectional `stream-json` driver speaking the Claude control protocol.
pub struct ClaudeControlDriver {
    id: ProviderId,
    binary: PathBuf,
    raw: ProviderConfig,
    settings: Result<ClaudeSettings>,
}

impl ClaudeControlDriver {
    /// Constructs a [`ClaudeControlDriver`] under the default [`ID`] (`"claude-code"`).
    pub fn new(config: &ProviderConfig) -> Self {
        Self::with_id(ID.clone(), config)
    }

    /// Constructs a [`ClaudeControlDriver`] for `id` and `config`.
    pub fn with_id(id: ProviderId, config: &ProviderConfig) -> Self {
        Self {
            binary: config
                .command
                .clone()
                .unwrap_or_else(|| PathBuf::from("claude")),
            settings: ClaudeSettings::read(&id, config),
            id,
            raw: config.clone(),
        }
    }

    fn minimum_capabilities() -> Capabilities {
        Capabilities {
            resume_session: true,
            fence: FenceLevel::ToolCalls,
            permission_profiles: true,
            custom_agents: true,
            usage_reporting: true,
            skills: true,
            run_tools: true,
            network_isolation: true,
            tool_naming: ToolNaming::McpPrefixed,
            mid_session_token_cap: true,
        }
    }

    fn session_env(&self, req: &SessionOpenRequest) -> SessionEnv {
        let mut env = req.env.clone();
        for (key, value) in &self.raw.env {
            env.plain
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
        if req.cli_config == CliConfig::Isolated {
            // Preserve OAuth Keychain lookup when HOME is overridden without
            // setting CLAUDE_CONFIG_DIR (hashing CLAUDE_CONFIG_DIR breaks login).
            if cfg!(target_os = "macos")
                && !env.plain.contains_key("CLAUDE_CONFIG_DIR")
                && !env.plain.contains_key("CLAUDE_SECURESTORAGE_CONFIG_DIR")
                && (env.plain.contains_key("HOME") || req.home.is_some())
            {
                env.plain
                    .insert("CLAUDE_SECURESTORAGE_CONFIG_DIR".to_string(), String::new());
            }
            if let (Some(src_home), Some(dst_home)) = (&req.home, env.plain.get("HOME")) {
                if src_home != Path::new(dst_home) {
                    let src_creds = src_home.join(".claude").join(".credentials.json");
                    let dst_dir = Path::new(dst_home).join(".claude");
                    let dst_creds = dst_dir.join(".credentials.json");
                    if src_creds.is_file()
                        && !dst_creds.exists()
                        && std::fs::create_dir_all(&dst_dir).is_ok()
                    {
                        // best-effort: preserve Linux OAuth credentials when HOME is isolated
                        let _ = std::fs::copy(&src_creds, &dst_creds);
                    }
                }
            }
        }
        env
    }

    async fn open_with(
        &self,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
        mode: OpenMode<'_>,
    ) -> Result<Box<dyn AgentSession>> {
        ClaudeSettings::read(&self.id, &self.raw).map_err(|unreadable| {
            AdapterError::UnreadableSettings {
                adapter: self.id.clone(),
                detail: unreadable.to_string(),
            }
        })?;
        let sandbox = permissions::settings(&req.confinement, &req.cwd).map_err(|source| {
            AdapterError::FenceUnbuildable {
                adapter: self.id.clone(),
                source,
            }
        })?;
        launch::stage_scratch(&self.id, &req)?;
        let resume = match &mode {
            OpenMode::New => None,
            OpenMode::Resume(sid) => Some(*sid),
        };
        let args = launch::launch_args(&self.raw, &req, resume, sandbox);
        let env = self.session_env(&req);
        ClaudeControlSession::open(OpenSpec {
            id: self.id.clone(),
            binary: self.binary.clone(),
            args,
            env,
            req,
            minimum: Self::minimum_capabilities(),
            broker,
            mode,
        })
        .await
    }
}

#[async_trait]
impl ProtocolDriver for ClaudeControlDriver {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    fn protocol(&self) -> ProviderProtocol {
        ProviderProtocol::ClaudeControl
    }

    fn tiered_capabilities(&self) -> TieredCapabilities {
        TieredCapabilities::fixed(Self::minimum_capabilities())
    }

    fn own_config(&self) -> Vec<ScopeGlob> {
        let mut paths: Vec<ScopeGlob> = [".claude/**", ".mcp.json"]
            .into_iter()
            .filter_map(|tree| tree.parse().ok())
            .collect();
        for glob in &self.raw.protected_paths {
            if !paths.contains(glob) {
                paths.push(glob.clone());
            }
        }
        paths
    }

    fn edit_sandbox(&self) -> EditSandbox {
        self.settings
            .as_ref()
            .ok()
            .and_then(|s| s.sandbox)
            .unwrap_or_default()
    }

    fn staged_paths(&self, _req: &SessionOpenRequest) -> Vec<PathBuf> {
        Vec::new()
    }

    fn service_vars(&self) -> &'static [&'static str] {
        &[
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
            "ANTHROPIC_BASE_URL",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
        ]
    }

    fn validate_settings(&self) -> Result<()> {
        ClaudeSettings::read(&self.id, &self.raw).map(|_| ())
    }

    async fn probe(&self, search_path: &SearchPath) -> Result<ProbeReport> {
        if let Err(e) = &self.settings {
            return Err(AdapterError::Adapter {
                adapter: self.id.clone(),
                message: e.to_string(),
            });
        }
        Ok(subprocess::probe_version(&self.binary, search_path).await)
    }

    async fn reachable(
        &self,
        req: &SessionOpenRequest,
        shell: &BTreeMap<String, String>,
    ) -> Option<bool> {
        let routed = ["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX"]
            .into_iter()
            .any(|name| crate::reach::var(req, shell, name).is_some_and(|value| value != "0"));
        if routed {
            return None;
        }
        crate::reach::answers(req, shell, "ANTHROPIC_BASE_URL", "api.anthropic.com").await
    }

    async fn open_session(
        &self,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        self.open_with(req, broker, OpenMode::New).await
    }

    async fn resume_session(
        &self,
        session: &SessionId,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        self.open_with(req, broker, OpenMode::Resume(session)).await
    }
}

#[async_trait]
impl ProviderRuntime for ClaudeControlDriver {
    fn id(&self) -> &ProviderId {
        ProtocolDriver::id(self)
    }

    fn capabilities(&self) -> Capabilities {
        ProtocolDriver::tiered_capabilities(self).effective()
    }

    fn tiered_capabilities(&self) -> TieredCapabilities {
        ProtocolDriver::tiered_capabilities(self)
    }

    fn staged_paths(&self, req: &SessionOpenRequest) -> Vec<PathBuf> {
        ProtocolDriver::staged_paths(self, req)
    }

    fn own_config(&self) -> Vec<ScopeGlob> {
        ProtocolDriver::own_config(self)
    }

    fn edit_sandbox(&self) -> EditSandbox {
        ProtocolDriver::edit_sandbox(self)
    }

    fn service_vars(&self) -> &'static [&'static str] {
        ProtocolDriver::service_vars(self)
    }

    fn validate_settings(&self) -> Result<()> {
        ProtocolDriver::validate_settings(self)
    }

    async fn probe(&self, search_path: &SearchPath) -> Result<ProbeReport> {
        ProtocolDriver::probe(self, search_path).await
    }

    async fn reachable(
        &self,
        req: &SessionOpenRequest,
        shell: &BTreeMap<String, String>,
    ) -> Option<bool> {
        ProtocolDriver::reachable(self, req, shell).await
    }

    async fn open_session(
        &self,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        ProtocolDriver::open_session(self, req, broker).await
    }

    async fn load_session(
        &self,
        session: &SessionId,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        ProtocolDriver::load_session(self, session, req, broker).await
    }

    async fn resume_session(
        &self,
        session: &SessionId,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        ProtocolDriver::resume_session(self, session, req, broker).await
    }
}
