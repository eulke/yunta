//! RFC-compliant JSON-RPC 2.0 line-framed message types and single-pass parser.

use jsonrpsee_types::params::TwoPointZero;
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};

use crate::error::{ErrorCode, ProtocolError};

/// Maximum JSON-RPC single-frame size accepted by local and remote transports (16 MiB).
pub const MAX_RPC_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// JSON-RPC 2.0 request/response identifier (`null`, signed integer, or string).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum RpcId {
    Null,
    Number(i64),
    Text(String),
}

/// Outgoing or incoming JSON-RPC 2.0 request frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RpcRequest {
    pub jsonrpc: String,
    pub id: RpcId,
    pub method: String,
    #[serde(default = "default_params")]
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
        let message = err.problem.clone();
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
    #[serde(default = "default_params")]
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

fn default_params() -> Value {
    json!({})
}

/// Distinguishes omitted JSON keys from keys explicitly set to `null`.
#[derive(Default)]
enum Presence<T> {
    #[default]
    Absent,
    Present(T),
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Presence<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Self::Present)
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WireVersion {
    Supported(TwoPointZero),
    Unsupported(serde::de::IgnoredAny),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WireError {
    Structured(RpcErrorObject),
    Other {
        code: i64,
        #[serde(rename = "message")]
        _message: String,
        data: Value,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireFrame {
    #[serde(default)]
    jsonrpc: Presence<WireVersion>,
    #[serde(default)]
    id: Presence<RpcId>,
    #[serde(default)]
    method: Presence<String>,
    #[serde(default)]
    params: Presence<Value>,
    #[serde(default)]
    result: Presence<Value>,
    #[serde(default)]
    error: Presence<WireError>,
}

fn invalid_frame() -> ProtocolError {
    ProtocolError::invalid(
        "invalid_frame",
        "The message is not a valid JSON-RPC frame.",
    )
    .with_fix("Send a JSON-RPC 2.0 request, response, or notification.")
}

fn validate_structured_params(params: Presence<Value>) -> Result<Value, ProtocolError> {
    match params {
        Presence::Absent => Ok(json!({})),
        Presence::Present(val @ (Value::Object(_) | Value::Array(_))) => Ok(val),
        Presence::Present(_) => Err(ProtocolError::invalid(
            "invalid_params",
            "JSON-RPC 2.0 `params` is not a JSON object or array",
        )
        .with_fix("Send `params` as a JSON object or array.")),
    }
}

/// Parses one JSON-RPC 2.0 line frame in a single pass, enforcing
/// [`MAX_RPC_FRAME_BYTES`], exact `jsonrpc: "2.0"`, structured `params`,
/// signed/null/string `id`, and mutually exclusive `result`/`error`.
pub fn parse_frame(raw: &[u8]) -> Result<RpcFrame, ProtocolError> {
    if raw.len() > MAX_RPC_FRAME_BYTES {
        return Err(ProtocolError::invalid(
            "frame_too_large",
            "JSON-RPC payload exceeds the 16 MiB frame limit",
        )
        .with_fix("Reduce the JSON-RPC payload size below 16 MiB."));
    }
    let wire: WireFrame = serde_json::from_slice(raw).map_err(|error| {
        if error.is_syntax() || error.is_eof() {
            ProtocolError::invalid("malformed_json", "The RPC message contains invalid JSON.")
                .with_fix("Send a complete JSON object.")
        } else {
            invalid_frame()
        }
    })?;

    if !matches!(wire.jsonrpc, Presence::Present(WireVersion::Supported(_))) {
        return Err(ProtocolError::invalid(
            "invalid_jsonrpc_version",
            "The message is missing the JSON-RPC version or uses an unsupported one.",
        )
        .with_fix(r#"Set `jsonrpc` to `"2.0"`."#));
    }

    match (wire.method, wire.id, wire.result, wire.error) {
        // Request: method + id, no result/error.
        (Presence::Present(method), Presence::Present(id), Presence::Absent, Presence::Absent) => {
            let params = validate_structured_params(wire.params)?;
            Ok(RpcFrame::Request(RpcRequest {
                jsonrpc: "2.0".to_string(),
                id,
                method,
                params,
            }))
        }
        // Notification: method without id, no result/error.
        (Presence::Present(method), Presence::Absent, Presence::Absent, Presence::Absent) => {
            let params = validate_structured_params(wire.params)?;
            Ok(RpcFrame::Notification(RpcNotification {
                jsonrpc: "2.0".to_string(),
                method,
                params,
            }))
        }
        // Invalid request/notification carrying response fields.
        (Presence::Present(_), _, _, _) => Err(ProtocolError::invalid(
            "invalid_request",
            "JSON-RPC request or notification contains response fields (`result` or `error`)",
        )
        .with_fix("Omit `result` and `error` from requests and notifications.")),
        // Success response: id + result, no method/error/params.
        (Presence::Absent, Presence::Present(id), Presence::Present(result), Presence::Absent) => {
            if !matches!(wire.params, Presence::Absent) {
                return Err(ProtocolError::invalid(
                    "invalid_response",
                    "JSON-RPC response contains `params`",
                )
                .with_fix("Omit `params` from JSON-RPC responses."));
            }
            Ok(RpcFrame::Response(RpcResponse {
                jsonrpc: "2.0".to_string(),
                id,
                result: Some(result),
                error: None,
            }))
        }
        // Error response: id + error, no method/result/params.
        (Presence::Absent, Presence::Present(id), Presence::Absent, Presence::Present(error)) => {
            if !matches!(wire.params, Presence::Absent) {
                return Err(ProtocolError::invalid(
                    "invalid_response",
                    "JSON-RPC response contains `params`",
                )
                .with_fix("Omit `params` from JSON-RPC responses."));
            }
            let response = match error {
                WireError::Structured(error) => RpcResponse {
                    jsonrpc: "2.0".to_string(),
                    id,
                    result: None,
                    error: Some(error),
                },
                // A daemon can refuse initialize before it knows the client's error format.
                WireError::Other { code, data, .. }
                    if code == ErrorCode::Incompatible.json_rpc_code()
                        && data.get("code").and_then(Value::as_str)
                            == Some(ErrorCode::Incompatible.as_str())
                        && data.get("rule").and_then(Value::as_str) == Some("protocol_version")
                        && data.get("problem").is_none()
                        && data.get("fix").is_some_and(Value::is_string) =>
                {
                    RpcResponse::err(
                        id,
                        ProtocolError::version_mismatch(
                            "The client and daemon use different protocol versions.",
                        ),
                    )
                }
                WireError::Other { .. } => return Err(invalid_frame()),
            };
            Ok(RpcFrame::Response(response))
        }
        // Invalid response: both result and error, or neither.
        (Presence::Absent, Presence::Present(_), Presence::Present(_), Presence::Present(_)) => {
            Err(ProtocolError::invalid(
                "invalid_response",
                "JSON-RPC response contains both `result` and `error`",
            )
            .with_fix("Include either `result` or `error`, not both."))
        }
        (Presence::Absent, Presence::Present(_), Presence::Absent, Presence::Absent) => {
            Err(ProtocolError::invalid(
                "invalid_response",
                "JSON-RPC response contains neither `result` nor `error`",
            )
            .with_fix("Include either `result` or `error` in the response."))
        }
        // Neither method nor id.
        (Presence::Absent, Presence::Absent, _, _) => Err(ProtocolError::invalid(
            "invalid_frame",
            "JSON-RPC frame carries neither `method` nor `id`",
        )
        .with_fix("Include `method` or `id` in the JSON-RPC frame.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn malformed_frames_explain_what_to_send_without_quoting_parser_diagnostics() {
        for (frame, rule) in [
            (r#"{"jsonrpc":"2.0","method":"ping","#, "malformed_json"),
            (r#"{"jsonrpc":"2.0","private_field":1}"#, "invalid_frame"),
            (
                r#"{"jsonrpc":2,"method":"ping"}"#,
                "invalid_jsonrpc_version",
            ),
        ] {
            let error = parse_frame(frame.as_bytes()).unwrap_err();
            assert_eq!(error.rule.as_deref(), Some(rule));
            assert!(!error.problem.contains("line 1"), "{error}");
            assert!(!error.problem.contains("private_field"), "{error}");
            assert!(error.fix.is_some(), "{error}");
        }
    }

    #[test]
    fn incomplete_errors_cannot_claim_a_protocol_version_mismatch() {
        for data in [
            json!(null),
            json!({"rule": "protocol_version", "fix": "upgrade"}),
            json!({"code": "incompatible", "fix": "upgrade"}),
            json!({"code": "incompatible", "rule": "protocol_version", "fix": false}),
            json!({"code": "incompatible", "rule": "protocol_version", "fix": "upgrade", "problem": null}),
        ] {
            let frame = json!({
                "jsonrpc": "2.0", "id": 1,
                "error": {"code": -32006, "message": "upgrade", "data": data},
            });
            let error = parse_frame(&serde_json::to_vec(&frame).unwrap()).unwrap_err();
            assert_eq!(error.rule.as_deref(), Some("invalid_frame"), "{frame}");
        }
    }

    #[test]
    fn roundtrips_request_response_and_notification() {
        let req = RpcRequest::new(RpcId::Number(1), "daemon.status", json!({}));
        let bytes = serde_json::to_vec(&req).unwrap();
        assert_eq!(parse_frame(&bytes).unwrap(), RpcFrame::Request(req));

        let resp = RpcResponse::ok(RpcId::Number(1), json!({"ok": true}));
        let rbytes = serde_json::to_vec(&resp).unwrap();
        assert_eq!(parse_frame(&rbytes).unwrap(), RpcFrame::Response(resp));

        let notif = RpcNotification::new("event", json!({"topic": "runs"}));
        let nbytes = serde_json::to_vec(&notif).unwrap();
        assert_eq!(parse_frame(&nbytes).unwrap(), RpcFrame::Notification(notif));
    }

    #[test]
    fn rfc_wire_compliance_handles_null_and_negative_ids_result_null_and_exclusivity() {
        // Explicit `id: null` is a Request (not a Notification).
        let null_req = br#"{"jsonrpc":"2.0","id":null,"method":"daemon.status"}"#;
        assert_eq!(
            parse_frame(null_req).unwrap(),
            RpcFrame::Request(RpcRequest::new(RpcId::Null, "daemon.status", json!({})))
        );

        // Negative integer request IDs are valid JSON-RPC 2.0 IDs.
        let neg_req = br#"{"jsonrpc":"2.0","id":-7,"method":"run.list","params":[]}"#;
        assert_eq!(
            parse_frame(neg_req).unwrap(),
            RpcFrame::Request(RpcRequest::new(RpcId::Number(-7), "run.list", json!([])))
        );

        // Response with `result: null` and `id: null` is valid.
        let null_res = br#"{"jsonrpc":"2.0","id":null,"result":null}"#;
        assert_eq!(
            parse_frame(null_res).unwrap(),
            RpcFrame::Response(RpcResponse::ok(RpcId::Null, Value::Null))
        );

        // Response with BOTH `result` and `error` must be rejected.
        let err_obj = serde_json::to_string(&RpcErrorObject {
            code: -32600,
            message: "bad".into(),
            data: ProtocolError::invalid("bad", "fix"),
        })
        .unwrap();
        let both = format!(r#"{{"jsonrpc":"2.0","id":1,"result":true,"error":{err_obj}}}"#);
        let err = parse_frame(both.as_bytes()).unwrap_err();
        assert_eq!(err.rule.as_deref(), Some("invalid_response"));

        // Response with NEITHER `result` nor `error` must be rejected.
        let neither = br#"{"jsonrpc":"2.0","id":1}"#;
        assert_eq!(
            parse_frame(neither).unwrap_err().rule.as_deref(),
            Some("invalid_response")
        );

        // Non-structured primitive `params` must be rejected by the JSON-RPC 2.0 specification.
        for bad_params in [
            br#"{"jsonrpc":"2.0","id":1,"method":"ping","params":42}"#.as_slice(),
            br#"{"jsonrpc":"2.0","id":1,"method":"ping","params":"text"}"#.as_slice(),
            br#"{"jsonrpc":"2.0","id":1,"method":"ping","params":true}"#.as_slice(),
            br#"{"jsonrpc":"2.0","id":1,"method":"ping","params":null}"#.as_slice(),
        ] {
            assert_eq!(
                parse_frame(bad_params).unwrap_err().rule.as_deref(),
                Some("invalid_params")
            );
        }

        // Fractional float IDs must be rejected.
        let float_id = br#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#;
        assert!(parse_frame(float_id).is_err());

        // Missing or wrong `jsonrpc` version must return `invalid_jsonrpc_version`.
        let wrong_ver = br#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#;
        assert_eq!(
            parse_frame(wrong_ver).unwrap_err().rule.as_deref(),
            Some("invalid_jsonrpc_version")
        );

        // Unknown top-level fields must return `invalid_frame`, never `invalid_jsonrpc_version`.
        let unknown_field = br#"{"jsonrpc":"2.0","id":1,"method":"ping","extra":1}"#;
        assert_eq!(
            parse_frame(unknown_field).unwrap_err().rule.as_deref(),
            Some("invalid_frame")
        );
    }

    proptest! {
        #[test]
        fn parse_frame_never_panics_on_arbitrary_bytes(data in proptest::collection::vec(any::<u8>(), 0..512)) {
            let _ = parse_frame(&data);
        }
    }
}
