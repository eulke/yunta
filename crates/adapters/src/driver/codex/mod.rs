//! Persistent Codex App Server driver over `codex app-server --stdio` JSON-RPC.
//!
//! Replaces one-shot `codex exec` invocations with a persistent session
//! runtime: negotiates `initialize` (`experimentalApi: true`) and `initialized`,
//! registers skill directories via `skills/extraRoots/set` without worktree
//! symlinks, opens or resumes threads via `thread/start` and `thread/resume`,
//! executes turns via `turn/start` and `turn/interrupt`, routes command and file
//! approvals through [`PolicyBroker`], and converts cumulative
//! `thread/tokenUsage/updated` notifications into incremental deltas so token
//! caps enforce mid-session.

mod handlers;
mod handshake;
mod parse;
mod router;
mod session;
mod wire;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use yunta_core::port::{
    AgentSession, PolicyBroker, ProbeReport, ProviderRuntime, SessionOpenRequest,
};
use yunta_core::process::subprocess;
use yunta_core::process::SearchPath;
use yunta_core::{
    AdapterError, Capabilities, CliConfig, Commands, EditSandbox, FenceLevel, ProviderConfig,
    ProviderId, ProviderProtocol, Result, ScopeGlob, SessionId, TieredCapabilities, ToolNaming,
    Unbuildable,
};

use crate::driver::ProtocolDriver;
use crate::session::typed_settings;
use handshake::OpenMode;
use session::{CodexAppServerSession, OpenSpec};

/// Default provider id registered for Codex.
pub static ID: ProviderId = ProviderId::from_static("codex");

/// Known keys accepted in `providers.<id>.settings` for Codex providers.
pub(crate) const KNOWN_SETTINGS: &[&str] = &["sandbox"];

/// Environment variable carrying the per-run `yunta-run` MCP bearer token.
pub(super) const TOKEN_VAR: &str = "YUNTA_RUN_TOOLS_TOKEN";

/// Named Codex permission profile applied to confined sessions.
pub(super) const PERMISSION_PROFILE: &str = "yunta-session";

/// Checkout-relative skills tree owned by Codex when present in a worktree.
const SKILLS_MOUNT: &str = ".agents/skills";

/// Lowest Codex CLI `(major, minor, patch)` version measured to support the
/// session permission profile keys; `probe()` rejects older versions.
const VERSION_FLOOR: (u64, u64, u64) = (0, 157, 0);

/// Typed `settings:` accepted by [`CodexAppServerDriver`].
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct CodexSettings {
    sandbox: Option<EditSandbox>,
}

impl CodexSettings {
    fn read(id: &ProviderId, config: &ProviderConfig) -> Result<Self> {
        typed_settings(id, config.settings.as_ref(), KNOWN_SETTINGS)
    }
}

/// Persistent JSON-RPC stdio driver speaking the Codex App Server protocol.
pub struct CodexAppServerDriver {
    id: ProviderId,
    binary: PathBuf,
    raw: ProviderConfig,
    settings: Result<CodexSettings>,
}

impl CodexAppServerDriver {
    /// Constructs a [`CodexAppServerDriver`] under the default [`ID`] (`"codex"`).
    pub fn new(config: &ProviderConfig) -> Self {
        Self::with_id(ID.clone(), config)
    }

    /// Constructs a [`CodexAppServerDriver`] for `id` and `config`.
    pub fn with_id(id: ProviderId, config: &ProviderConfig) -> Self {
        Self {
            binary: config
                .command
                .clone()
                .unwrap_or_else(|| PathBuf::from("codex")),
            settings: CodexSettings::read(&id, config),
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
            mid_session_token_cap: true,
            tool_naming: ToolNaming::McpPrefixedUnderscored,
        }
    }

    fn merged_env(
        &self,
        req: &SessionOpenRequest,
    ) -> Result<yunta_core::port::session::SessionEnv> {
        let mut env = req.env.clone();
        for (k, v) in &self.raw.env {
            env.plain.entry(k.clone()).or_insert_with(|| v.clone());
        }
        if let Some(endpoint) = &req.run_tools_endpoint {
            env.secret
                .insert(TOKEN_VAR.to_string(), endpoint.token.clone());
        }
        // `cli_config: isolated` isolates `$CODEX_HOME` (copying `auth.json`
        // from `HOME`) while keeping `$HOME` intact so toolchains stay usable;
        // host-level `$HOME/.agents/skills` discovery sits outside `CODEX_HOME`.
        if req.cli_config == CliConfig::Isolated && !env.plain.contains_key("CODEX_HOME") {
            let isolated_home = req.scratch_dir.join("codex-home");
            std::fs::create_dir_all(&isolated_home).map_err(|e| AdapterError::Adapter {
                adapter: self.id.clone(),
                message: format!("failed to create isolated CODEX_HOME: {e}"),
            })?;
            let home = env
                .plain
                .get("HOME")
                .map(PathBuf::from)
                .or_else(|| req.home.clone());
            if let Some(home) = home {
                let src_auth = home.join(".codex").join("auth.json");
                let dst_auth = isolated_home.join("auth.json");
                if src_auth.is_file() && !dst_auth.exists() {
                    // best-effort: preserve auth credentials when HOME is supplied
                    let _ = std::fs::copy(&src_auth, &dst_auth);
                }
            }
            env.plain.insert(
                "CODEX_HOME".to_string(),
                isolated_home.display().to_string(),
            );
        }
        Ok(env)
    }

    async fn open_with(
        &self,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
        mode: OpenMode<'_>,
    ) -> Result<Box<dyn AgentSession>> {
        CodexSettings::read(&self.id, &self.raw).map_err(|unreadable| {
            AdapterError::UnreadableSettings {
                adapter: self.id.clone(),
                detail: unreadable.to_string(),
            }
        })?;
        if req.confinement.commands == Commands::Unconfined && !req.confinement.network {
            return Err(AdapterError::FenceUnbuildable {
                adapter: self.id.clone(),
                source: Unbuildable::NetworkUnclosable,
            });
        }
        let mut args = vec!["app-server".to_string(), "--stdio".to_string()];
        args.extend(self.raw.args.iter().cloned());
        let env = self.merged_env(&req)?;
        CodexAppServerSession::open(OpenSpec {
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
impl ProtocolDriver for CodexAppServerDriver {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    fn protocol(&self) -> ProviderProtocol {
        ProviderProtocol::CodexAppServer
    }

    fn tiered_capabilities(&self) -> TieredCapabilities {
        TieredCapabilities {
            minimum: Self::minimum_capabilities(),
            negotiated: None,
        }
    }

    fn own_config(&self) -> Vec<ScopeGlob> {
        let mut paths: Vec<ScopeGlob> = [".codex/**".to_string(), format!("{SKILLS_MOUNT}/**")]
            .iter()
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
            "OPENAI_BASE_URL",
        ]
    }

    fn validate_settings(&self) -> Result<()> {
        CodexSettings::read(&self.id, &self.raw).map(|_| ())
    }

    async fn probe(&self, search_path: &SearchPath) -> Result<ProbeReport> {
        if let Err(e) = &self.settings {
            return Err(AdapterError::Adapter {
                adapter: self.id.clone(),
                message: e.to_string(),
            });
        }
        Ok(held_to_floor(
            subprocess::probe_version(&self.binary, search_path).await,
        ))
    }

    async fn reachable(
        &self,
        req: &SessionOpenRequest,
        shell: &BTreeMap<String, String>,
    ) -> Option<bool> {
        crate::reach::answers(req, shell, "OPENAI_BASE_URL", "api.openai.com").await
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
impl ProviderRuntime for CodexAppServerDriver {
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

fn held_to_floor(report: ProbeReport) -> ProbeReport {
    match report {
        ProbeReport::Healthy { version } => {
            match floor_shortfall(version.as_deref().unwrap_or_default()) {
                Some(diagnostic) => ProbeReport::Unhealthy { diagnostic },
                None => ProbeReport::Healthy { version },
            }
        }
        unhealthy => unhealthy,
    }
}

fn floor_shortfall(reported: &str) -> Option<String> {
    let Some(found) = reported_version(reported) else {
        return Some(format!(
            "the Codex CLI reports `{reported}`, which does not read as a version number"
        ));
    };
    if found >= VERSION_FLOOR {
        return None;
    }
    let (major, minor, patch) = VERSION_FLOOR;
    Some(format!(
        "the Codex CLI reports `{reported}`, older than {major}.{minor}.{patch}, \
         the lowest version that honors the session profile"
    ))
}

fn reported_version(reported: &str) -> Option<(u64, u64, u64)> {
    let numbers = reported
        .split_whitespace()
        .last()?
        .split('.')
        .map(|part| part.parse::<u64>().ok())
        .collect::<Option<Vec<u64>>>()?;
    match numbers.as_slice() {
        [major, minor, patch] => Some((*major, *minor, *patch)),
        _ => None,
    }
}
