//! Minimal JSON-RPC 2.0 line-framed message types and defensive parser.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::ProtocolError;

/// Maximum JSON-RPC single-frame size accepted by local and remote transports (16 MiB).
pub const MAX_RPC_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// JSON-RPC 2.0 request/response identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum RpcId {
    Number(u64),
    Text(String),
}

/// Outgoing or incoming JSON-RPC 2.0 request frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RpcRequest {
    pub jsonrpc: String,
    pub id: RpcId,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl RpcRequest {
    /// Creates a JSON-RPC 2.0 request frame.
    pub fn new(id: RpcId, method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            method: method.into(),
            params,
        }
    }
}

/// JSON-RPC 2.0 error object carrying a serialized [`ProtocolError`] in `data`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RpcErrorObject {
    pub code: i64,
    pub message: String,
    pub data: ProtocolError,
}

/// JSON-RPC 2.0 response frame (exactly one of `result` or `error` is present).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RpcResponse {
    pub jsonrpc: String,
    pub id: RpcId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcErrorObject>,
}

impl RpcResponse {
    /// Builds a successful JSON-RPC 2.0 response frame.
    pub fn ok(id: RpcId, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    /// Builds a structured error JSON-RPC 2.0 response frame.
    pub fn err(id: RpcId, err: ProtocolError) -> Self {
        let code = err.code.json_rpc_code();
        let message = err.fix.clone();
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(RpcErrorObject {
                code,
                message,
                data: err,
            }),
        }
    }
}

/// Server-to-client JSON-RPC 2.0 subscription notification (no `id`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RpcNotification {
    pub jsonrpc: String,
    pub method: String,
    pub params: Value,
}

impl RpcNotification {
    /// Creates a JSON-RPC 2.0 notification frame.
    pub fn new(method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            method: method.into(),
            params,
        }
    }
}

/// Decoded wire frame from a JSON-RPC 2.0 line or WebSocket message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcFrame {
    Request(RpcRequest),
    Response(RpcResponse),
    Notification(RpcNotification),
}

/// Parses one JSON-RPC 2.0 line frame, enforcing [`MAX_RPC_FRAME_BYTES`] and `jsonrpc == "2.0"`.
pub fn parse_frame(raw: &[u8]) -> Result<RpcFrame, ProtocolError> {
    if raw.len() > MAX_RPC_FRAME_BYTES {
        return Err(ProtocolError::invalid(
            "frame_too_large",
            "reduce JSON-RPC payload below 16 MiB",
        ));
    }
    let val: Value = serde_json::from_slice(raw)
        .map_err(|e| ProtocolError::invalid("malformed_json", format!("send valid JSON: {e}")))?;
    let Some(obj) = val.as_object() else {
        return Err(ProtocolError::invalid(
            "invalid_frame",
            "JSON-RPC frame must be a JSON object",
        ));
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(ProtocolError::invalid(
            "invalid_jsonrpc_version",
            "set `jsonrpc` to `\"2.0\"`",
        ));
    }
    let has_method = obj.contains_key("method");
    let has_id = obj.contains_key("id");
    if has_method && has_id {
        let req: RpcRequest = serde_json::from_value(val).map_err(|e| {
            ProtocolError::invalid("invalid_request", format!("malformed request: {e}"))
        })?;
        Ok(RpcFrame::Request(req))
    } else if has_method {
        let notif: RpcNotification = serde_json::from_value(val).map_err(|e| {
            ProtocolError::invalid(
                "invalid_notification",
                format!("malformed notification: {e}"),
            )
        })?;
        Ok(RpcFrame::Notification(notif))
    } else if has_id {
        let resp: RpcResponse = serde_json::from_value(val).map_err(|e| {
            ProtocolError::invalid("invalid_response", format!("malformed response: {e}"))
        })?;
        Ok(RpcFrame::Response(resp))
    } else {
        Err(ProtocolError::invalid(
            "invalid_frame",
            "frame must carry `method` or `id`",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn roundtrips_request_response_and_notification() {
        let req = RpcRequest::new(RpcId::Number(1), "daemon.status", serde_json::json!({}));
        let bytes = serde_json::to_vec(&req).unwrap();
        assert_eq!(parse_frame(&bytes).unwrap(), RpcFrame::Request(req));

        let resp = RpcResponse::ok(RpcId::Number(1), serde_json::json!({"ok": true}));
        let rbytes = serde_json::to_vec(&resp).unwrap();
        assert_eq!(parse_frame(&rbytes).unwrap(), RpcFrame::Response(resp));

        let notif = RpcNotification::new("event", serde_json::json!({"topic": "runs"}));
        let nbytes = serde_json::to_vec(&notif).unwrap();
        assert_eq!(parse_frame(&nbytes).unwrap(), RpcFrame::Notification(notif));
    }

    proptest! {
        #[test]
        fn parse_frame_never_panics_on_arbitrary_bytes(data in proptest::collection::vec(any::<u8>(), 0..512)) {
            let _ = parse_frame(&data);
        }
    }
}
