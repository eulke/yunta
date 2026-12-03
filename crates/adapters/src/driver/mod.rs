//! Protocol driver abstraction and runtime factory.
//!
//! Each wire protocol (`acp`, `codex_app_server`, `claude_control`, `mock`)
//! implements [`ProtocolDriver`]. [`DriverRuntime`] bridges any
//! [`ProtocolDriver`] to [`yunta_core::port::ProviderRuntime`], and
//! [`build_runtime`] instantiates the runtime for a configured `(ProviderId,
//! &ProviderConfig)` pair.

pub mod acp;
pub mod claude;
pub mod codex;
mod policy;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use yunta_core::port::{
    AgentSession, PolicyBroker, ProbeReport, ProviderRuntime, SessionOpenRequest,
};
use yunta_core::process::SearchPath;
use yunta_core::{
    AdapterError, Capabilities, EditSandbox, Pid, ProviderConfig, ProviderId, ProviderProtocol,
    Result, ScopeGlob, SessionId, TieredCapabilities,
};

use crate::mock::{MockDriver, MockFixture};
pub use acp::AcpDriver;
pub use claude::{ClaudeControlDriver, ID as CLAUDE_CODE_ID};
pub use codex::{CodexAppServerDriver, ID as CODEX_ID};

/// Wire-protocol driver that bridges a provider configuration and
/// [`PolicyBroker`] into logical [`AgentSession`]s.
#[async_trait]
pub trait ProtocolDriver: Send + Sync {
    /// Configured identifier for this provider instance.
    fn id(&self) -> &ProviderId;

    /// Wire protocol implemented by this driver.
    fn protocol(&self) -> ProviderProtocol;

    /// Two-tier capabilities declared by this driver (`minimum` baseline and
    /// optional `negotiated` capabilities).
    fn tiered_capabilities(&self) -> TieredCapabilities;

    /// Checkout-relative configuration globs owned by this provider's CLI.
    fn own_config(&self) -> Vec<ScopeGlob> {
        Vec::new()
    }

    /// Sandbox mode applied to `edit` sessions.
    fn edit_sandbox(&self) -> EditSandbox {
        EditSandbox::default()
    }

    /// Worktree-relative paths staged by this driver for `req`.
    fn staged_paths(&self, _req: &SessionOpenRequest) -> Vec<PathBuf> {
        Vec::new()
    }

    /// Environment variable names controlling service endpoints or proxies.
    fn service_vars(&self) -> &'static [&'static str] {
        &[]
    }

    /// Validates `providers.<id>.settings` without spawning a subprocess.
    fn validate_settings(&self) -> Result<()> {
        Ok(())
    }

    /// Probes binary availability and validates provider settings without
    /// opening a session.
    async fn probe(&self, search_path: &SearchPath) -> Result<ProbeReport>;

    /// Checks whether the provider's remote service is reachable, when known.
    async fn reachable(
        &self,
        _req: &SessionOpenRequest,
        _shell: &BTreeMap<String, String>,
    ) -> Option<bool> {
        None
    }

    /// Opens a fresh logical session for `req` using `broker`.
    async fn open_session(
        &self,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>>;

    /// Loads an existing session by `session` id. Delegates to
    /// [`Self::resume_session`] by default.
    async fn load_session(
        &self,
        session: &SessionId,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        self.resume_session(session, req, broker).await
    }

    /// Resumes an existing session by `session` id.
    async fn resume_session(
        &self,
        session: &SessionId,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>>;

    /// Shuts down any runtime-wide persistent process owned by this driver.
    async fn shutdown(&mut self) -> Result<()> {
        Ok(())
    }

    /// OS process-group id of any runtime-wide persistent process.
    fn pgid(&self) -> Option<Pid> {
        None
    }
}

/// Adapts any [`ProtocolDriver`] to [`ProviderRuntime`].
pub struct DriverRuntime(Box<dyn ProtocolDriver>);

impl DriverRuntime {
    /// Wraps `driver` as a [`ProviderRuntime`].
    pub fn new(driver: impl ProtocolDriver + 'static) -> Self {
        Self(Box::new(driver))
    }
}

#[async_trait]
impl ProviderRuntime for DriverRuntime {
    fn id(&self) -> &ProviderId {
        self.0.id()
    }

    fn capabilities(&self) -> Capabilities {
        self.0.tiered_capabilities().effective()
    }

    fn tiered_capabilities(&self) -> TieredCapabilities {
        self.0.tiered_capabilities()
    }

    async fn probe(&self, search_path: &SearchPath) -> Result<ProbeReport> {
        self.0.probe(search_path).await
    }

    fn staged_paths(&self, req: &SessionOpenRequest) -> Vec<PathBuf> {
        self.0.staged_paths(req)
    }

    fn own_config(&self) -> Vec<ScopeGlob> {
        self.0.own_config()
    }

    fn edit_sandbox(&self) -> EditSandbox {
        self.0.edit_sandbox()
    }

    fn service_vars(&self) -> &'static [&'static str] {
        self.0.service_vars()
    }

    fn validate_settings(&self) -> Result<()> {
        self.0.validate_settings()
    }

    async fn reachable(
        &self,
        req: &SessionOpenRequest,
        shell: &BTreeMap<String, String>,
    ) -> Option<bool> {
        self.0.reachable(req, shell).await
    }

    async fn open_session(
        &self,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        self.0.open_session(req, broker).await
    }

    async fn load_session(
        &self,
        session: &SessionId,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        self.0.load_session(session, req, broker).await
    }

    async fn resume_session(
        &self,
        session: &SessionId,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        self.0.resume_session(session, req, broker).await
    }

    async fn shutdown(&mut self) -> Result<()> {
        self.0.shutdown().await
    }

    fn pgid(&self) -> Option<Pid> {
        self.0.pgid()
    }
}

/// Constructs a [`ProviderRuntime`] for a configured provider id and config.
pub fn build_runtime(id: ProviderId, config: &ProviderConfig) -> Result<Arc<dyn ProviderRuntime>> {
    let Some(protocol) = config.protocol else {
        return Err(AdapterError::Adapter {
            adapter: id,
            message: "provider configuration requires a `protocol` (`acp`, `codex_app_server`, \
                      `claude_control`, or `mock`)"
                .to_string(),
        });
    };
    let runtime: Arc<dyn ProviderRuntime> = match protocol {
        ProviderProtocol::Acp => Arc::new(DriverRuntime::new(AcpDriver::new(id, config))),
        ProviderProtocol::ClaudeControl => {
            Arc::new(DriverRuntime::new(ClaudeControlDriver::with_id(id, config)))
        }
        ProviderProtocol::CodexAppServer => Arc::new(DriverRuntime::new(
            CodexAppServerDriver::with_id(id, config),
        )),
        ProviderProtocol::Mock => Arc::new(DriverRuntime::new(MockDriver::with_id(
            id,
            MockFixture::empty(),
            config.clone(),
        ))),
    };
    Ok(runtime)
}
