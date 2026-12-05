//! `ProviderRuntime` forwarding for [`ClaudeCodeAdapter`].

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use yunta_core::port::{
    AgentSession, PolicyBroker, ProbeReport, ProviderRuntime, SessionOpenRequest,
};
use yunta_core::process::SearchPath;
use yunta_core::{
    Capabilities, EditSandbox, ProviderId, Result, ScopeGlob, SessionId, TieredCapabilities,
};

use super::ClaudeCodeAdapter;
use crate::driver::ProtocolDriver;

#[async_trait]
impl ProviderRuntime for ClaudeCodeAdapter {
    fn id(&self) -> &ProviderId {
        ProtocolDriver::id(self)
    }

    fn capabilities(&self) -> Capabilities {
        ProtocolDriver::tiered_capabilities(self).minimum
    }

    fn tiered_capabilities(&self) -> TieredCapabilities {
        ProtocolDriver::tiered_capabilities(self)
    }

    async fn probe(&self, search_path: &SearchPath) -> Result<ProbeReport> {
        ProtocolDriver::probe(self, search_path).await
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

    async fn resume_session(
        &self,
        session: &SessionId,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        ProtocolDriver::resume_session(self, session, req, broker).await
    }
}
