//! Generic Agent Client Protocol (ACP) driver over persistent JSON-RPC 2.0 stdio.
//!
//! Negotiates ACP v2 with automatic fallback to v1 on `-32022` / `-32602`,
//! configures the per-run `yunta-run` HTTP MCP server via `session/new`,
//! supports `session/load` and `session/resume`, streams `session/prompt` and
//! `session/cancel`, and mediates `session/request_permission`, `fs/*`, and
//! `terminal/*` requests through [`PolicyBroker`].

mod handlers;
mod handshake;
mod parse;
mod router;
mod session;
mod terminal;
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
    AdapterError, Capabilities, EditSandbox, FenceLevel, ProviderConfig, ProviderId,
    ProviderProtocol, Result, ScopeGlob, SessionId, TieredCapabilities, ToolNaming,
};

use crate::driver::ProtocolDriver;
use crate::session::typed_settings;
use handshake::OpenMode;
use session::{AcpSession, OpenSpec};

/// Known keys accepted in `providers.<id>.settings` for ACP providers.
pub(crate) const KNOWN_SETTINGS: &[&str] = &["sandbox", "tool_naming"];

/// Typed `settings:` accepted by [`AcpDriver`].
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct AcpSettings {
    sandbox: Option<EditSandbox>,
    tool_naming: Option<ToolNaming>,
}

impl AcpSettings {
    fn read(id: &ProviderId, config: &ProviderConfig) -> Result<Self> {
        typed_settings(id, config.settings.as_ref(), KNOWN_SETTINGS)
    }
}

/// Persistent JSON-RPC 2.0 stdio driver speaking the Agent Client Protocol.
pub struct AcpDriver {
    id: ProviderId,
    raw: ProviderConfig,
    settings: Result<AcpSettings>,
}

impl AcpDriver {
    /// Constructs an [`AcpDriver`] for `id` and `config`.
    pub fn new(id: ProviderId, config: &ProviderConfig) -> Self {
        let settings = AcpSettings::read(&id, config);
        Self {
            id,
            raw: config.clone(),
            settings,
        }
    }

    fn minimum_capabilities(&self) -> Capabilities {
        let tool_naming = self
            .settings
            .as_ref()
            .ok()
            .and_then(|s| s.tool_naming)
            .unwrap_or(ToolNaming::McpPrefixed);
        Capabilities {
            resume_session: true,
            fence: FenceLevel::ToolCalls,
            permission_profiles: true,
            custom_agents: true,
            usage_reporting: true,
            skills: true,
            run_tools: true,
            network_isolation: false,
            mid_session_token_cap: true,
            tool_naming,
        }
    }

    fn require_command(&self) -> Result<PathBuf> {
        self.raw
            .command
            .clone()
            .ok_or_else(|| AdapterError::Adapter {
                adapter: self.id.clone(),
                message: format!(
                    "ACP provider `{}` requires `command` in `providers.{}.command`",
                    self.id, self.id
                ),
            })
    }

    fn merged_env(&self, req: &SessionOpenRequest) -> yunta_core::port::session::SessionEnv {
        let mut env = req.env.clone();
        for (k, v) in &self.raw.env {
            env.plain.entry(k.clone()).or_insert_with(|| v.clone());
        }
        env
    }

    async fn open_with(
        &self,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
        mode: OpenMode<'_>,
    ) -> Result<Box<dyn AgentSession>> {
        AcpSettings::read(&self.id, &self.raw).map_err(|unreadable| {
            AdapterError::UnreadableSettings {
                adapter: self.id.clone(),
                detail: unreadable.to_string(),
            }
        })?;
        let binary = self.require_command()?;
        let env = self.merged_env(&req);
        AcpSession::open(OpenSpec {
            id: self.id.clone(),
            binary,
            args: self.raw.args.clone(),
            env,
            req,
            minimum: self.minimum_capabilities(),
            broker,
            mode,
        })
        .await
    }
}

#[async_trait]
impl ProtocolDriver for AcpDriver {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    fn protocol(&self) -> ProviderProtocol {
        ProviderProtocol::Acp
    }

    fn tiered_capabilities(&self) -> TieredCapabilities {
        TieredCapabilities {
            minimum: self.minimum_capabilities(),
            negotiated: None,
        }
    }

    fn own_config(&self) -> Vec<ScopeGlob> {
        self.raw.protected_paths.clone()
    }

    fn edit_sandbox(&self) -> EditSandbox {
        self.settings
            .as_ref()
            .ok()
            .and_then(|s| s.sandbox)
            .unwrap_or_default()
    }

    fn validate_settings(&self) -> Result<()> {
        AcpSettings::read(&self.id, &self.raw).map(|_| ())
    }

    async fn probe(&self, search_path: &SearchPath) -> Result<ProbeReport> {
        if let Err(e) = &self.settings {
            return Err(AdapterError::Adapter {
                adapter: self.id.clone(),
                message: e.to_string(),
            });
        }
        let Some(command) = self.raw.command.as_deref() else {
            return Ok(ProbeReport::Unhealthy {
                diagnostic: format!("ACP provider `{}` has no `command` configured", self.id),
            });
        };
        Ok(subprocess::probe_version(command, search_path).await)
    }

    async fn open_session(
        &self,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        self.open_with(req, broker, OpenMode::New).await
    }

    async fn load_session(
        &self,
        session: &SessionId,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        self.open_with(req, broker, OpenMode::Load(session)).await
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
impl ProviderRuntime for AcpDriver {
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
