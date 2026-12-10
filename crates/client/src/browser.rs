//! Browser transport framing for [`crate::core::ClientCore`] compiling cleanly
//! on `wasm32-unknown-unknown` and native test hosts.

use serde::{de::DeserializeOwned, Serialize};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::rpc::{parse_frame, RpcFrame};
use yunta_protocol::views::RunViewSurface;

use crate::core::ClientCore;

/// Prepared HTTP POST payload ready for browser `fetch()` delivery to `/rpc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserFetchRequest {
    pub url: String,
    pub authorization: String,
    pub surface_header: &'static str,
    pub body_json: String,
}

/// Browser-side JSON-RPC 2.0 client state pairing [`ClientCore`] with bearer auth.
pub struct BrowserClient {
    core: ClientCore,
    rpc_url: String,
    bearer_token: String,
}

impl BrowserClient {
    /// Creates a new browser RPC client targeting `base_url` (for example `""` for same-origin).
    #[must_use]
    pub fn new(base_url: &str, bearer_token: impl Into<String>) -> Self {
        let trimmed = base_url.trim_end_matches('/');
        let rpc_url = if trimmed.is_empty() {
            "/rpc".to_string()
        } else {
            format!("{trimmed}/rpc")
        };
        Self {
            core: ClientCore::new("yunta-web", env!("CARGO_PKG_VERSION"), RunViewSurface::Web),
            rpc_url,
            bearer_token: bearer_token.into(),
        }
    }

    /// Builds a `POST /rpc` fetch request for `method` with typed `params`.
    pub fn prepare_call<P: Serialize>(
        &mut self,
        method: &str,
        params: &P,
    ) -> Result<BrowserFetchRequest, ProtocolError> {
        let raw_params = serde_json::to_value(params)
            .map_err(|e| ProtocolError::invalid("serialize_params", e.to_string()))?;
        let req = self.core.build_raw_request(method, raw_params);
        let body_json = serde_json::to_string(&req)
            .map_err(|e| ProtocolError::invalid("serialize_request", e.to_string()))?;
        Ok(BrowserFetchRequest {
            url: self.rpc_url.clone(),
            authorization: format!("Bearer {}", self.bearer_token),
            surface_header: "web",
            body_json,
        })
    }

    /// Parses a JSON-RPC response body returned by `fetch()` into typed result `R`.
    pub fn decode_response<R: DeserializeOwned>(body: &[u8]) -> Result<R, ProtocolError> {
        let val = match parse_frame(body)? {
            RpcFrame::Response(resp) => ClientCore::unwrap_response(resp)?,
            _ => {
                return Err(ProtocolError::new(
                    ErrorCode::Internal,
                    Some("unexpected_frame"),
                    "expected JSON-RPC response frame",
                ));
            }
        };
        serde_json::from_value(val)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn browser_client_frames_same_origin_rpc_and_decodes_result() {
        let mut client = BrowserClient::new("", "ytk_web_session");
        let req = client
            .prepare_call("workflow.list", &json!({}))
            .expect("prepare");
        assert_eq!(req.url, "/rpc");
        assert_eq!(req.authorization, "Bearer ytk_web_session");
        assert_eq!(req.surface_header, "web");
        assert!(req.body_json.contains("\"method\":\"workflow.list\""));

        let decoded: serde_json::Value =
            BrowserClient::decode_response(br#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#)
                .expect("decode");
        assert_eq!(decoded, json!({"ok": true}));
    }
}
