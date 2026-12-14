//! Transport-free Yunta protocol client core.
//!
//! Compiles cleanly for `wasm32-unknown-unknown` with zero async runtime or I/O
//! dependencies. Manages handshake framing, monotonic RPC request ids, and
//! subscription revision-gap detection.

use std::collections::BTreeMap;

use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{InitializeParams, PROTOCOL_VERSION};
use yunta_protocol::rpc::{RpcId, RpcRequest, RpcResponse};

/// Transport-free client state machine shared across CLI, TUI, MCP, Web, and Desktop.
#[derive(Debug, Clone)]
pub struct ClientCore {
    client_name: String,
    client_version: String,
    surface: yunta_protocol::methods::InitializeParams,
    next_id: i64,
    last_seen_revisions: BTreeMap<String, u64>,
}

impl ClientCore {
    /// Creates a new transport-free [`ClientCore`] for `surface`.
    pub fn new(
        client_name: impl Into<String>,
        client_version: impl Into<String>,
        surface: yunta_protocol::views::RunViewSurface,
    ) -> Self {
        let name = client_name.into();
        let version = client_version.into();
        let init = InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            client_name: name.clone(),
            client_version: version.clone(),
            surface,
            project_root: None,
        };
        Self {
            client_name: name,
            client_version: version,
            surface: init,
            next_id: 1,
            last_seen_revisions: BTreeMap::new(),
        }
    }

    /// Attaches an optional local project root to the `initialize` handshake parameters
    /// (used exclusively by local Unix socket clients).
    #[must_use]
    pub fn with_project_root(mut self, project_root: Option<String>) -> Self {
        self.surface.project_root = project_root;
        self
    }

    /// Returns the client name advertised in `initialize`.
    pub fn client_name(&self) -> &str {
        &self.client_name
    }

    /// Returns the client build version advertised in `initialize`.
    pub fn client_version(&self) -> &str {
        &self.client_version
    }

    /// Builds the initial `initialize` JSON-RPC request frame.
    pub fn build_initialize(&mut self) -> Result<RpcRequest, ProtocolError> {
        let id = self.next_rpc_id();
        let params = yunta_protocol::to_value_checked(&self.surface)?;
        Ok(RpcRequest::new(id, "initialize", params))
    }

    /// Builds a JSON-RPC request frame for `method` with already-encoded JSON `params`.
    pub fn build_raw_request(
        &mut self,
        method: &str,
        params: yunta_protocol::JsonValue,
    ) -> RpcRequest {
        let id = self.next_rpc_id();
        RpcRequest::new(id, method, params)
    }

    /// Extracts the successful JSON result payload or returns the structured [`ProtocolError`].
    pub fn unwrap_response(resp: RpcResponse) -> Result<yunta_protocol::JsonValue, ProtocolError> {
        if let Some(err) = resp.error {
            return Err(err.data);
        }
        Ok(resp.result.unwrap_or(yunta_protocol::JsonValue::Null))
    }

    /// Returns the highest recorded revision for `run_id`, if any.
    #[must_use]
    pub fn last_revision(&self, run_id: &str) -> Option<u64> {
        self.last_seen_revisions.get(run_id).copied()
    }

    /// Records a received `revision` for `run_id` and returns `true` if a revision gap
    /// was detected (meaning the caller should fetch a fresh `run.get` snapshot).
    pub fn record_revision(&mut self, run_id: &str, revision: u64) -> bool {
        let gap = self
            .last_seen_revisions
            .get(run_id)
            .is_some_and(|&prev| revision > prev.saturating_add(1));
        self.last_seen_revisions
            .insert(run_id.to_string(), revision);
        gap
    }

    fn next_rpc_id(&mut self) -> RpcId {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        RpcId::Number(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_subscription_revision_gaps_without_io() {
        let mut core = ClientCore::new(
            "yunta-test",
            "0.1.0",
            yunta_protocol::views::RunViewSurface::Cli,
        );
        let init = core.build_initialize().unwrap();
        assert_eq!(init.method, "initialize");

        assert!(!core.record_revision("r1", 1));
        assert!(!core.record_revision("r1", 2));
        assert!(core.record_revision("r1", 5));
        assert!(!core.record_revision("r1", 6));
    }
}
