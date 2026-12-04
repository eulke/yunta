//! ACP JSON-RPC 2.0 wire types and `initialize` capability negotiation.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use yunta_core::port::RunToolsEndpoint;
use yunta_core::{Capabilities, FenceLevel, ModelName};

/// JSON-RPC error code when the agent rejects the requested ACP protocol version.
pub(super) const ERR_UNSUPPORTED_VERSION: i64 = -32022;
/// JSON-RPC error code for invalid method parameters.
pub(super) const ERR_INVALID_PARAMS: i64 = -32602;
/// JSON-RPC error code when a method is not implemented by the agent.
pub(super) const ERR_METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC error code when a requested session, file, or terminal is missing.
pub(super) const ERR_RESOURCE_NOT_FOUND: i64 = -32002;
/// JSON-RPC parse error code for malformed incoming frames.
pub(super) const ERR_PARSE_ERROR: i64 = -32700;
/// JSON-RPC server error code returned when PolicyBroker denies an operation.
pub(super) const ERR_POLICY_DENIED: i64 = -32000;

/// ACP protocol version 1 (legacy client fs/terminal RPCs).
pub(super) const ACP_V1: u64 = 1;
/// ACP protocol version 2 (MCP-centric protocol).
pub(super) const ACP_V2: u64 = 2;

/// Parsed JSON-RPC error object.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct RpcError {
    pub code: i64,
    pub message: String,
}

/// Incoming JSON-RPC 2.0 frame decoded from one stdout line.
#[derive(Debug)]
pub(super) enum Incoming {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    Response {
        id: u64,
        outcome: std::result::Result<Value, RpcError>,
    },
}

/// Result of decoding one ACP stdout line.
#[derive(Debug)]
pub(super) enum ParsedLine {
    /// Blank line or plain-text banner that does not open JSON framing.
    Ignore,
    /// Valid JSON-RPC 2.0 frame.
    Frame(Incoming),
    /// Malformed JSON or invalid JSON-RPC frame structure.
    Invalid(String),
}

/// Decodes one stdout line, ignoring blank or plain-text banner lines and
/// rejecting malformed JSON or invalid JSON-RPC frames.
pub(super) fn parse_incoming(line: &str) -> ParsedLine {
    let trimmed = line.trim();
    if trimmed.is_empty() || !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return ParsedLine::Ignore;
    }
    let value: Value = match serde_json::from_str(trimmed) {
        Ok(val) => val,
        Err(err) => return ParsedLine::Invalid(format!("malformed ACP JSON line: {err}")),
    };
    let Some(obj) = value.as_object() else {
        return ParsedLine::Invalid("ACP stdout JSON value must be an object".to_string());
    };
    if let Some(method_val) = obj.get("method") {
        return parse_method_frame(obj, method_val);
    }
    parse_response_frame(obj)
}

fn parse_method_frame(obj: &serde_json::Map<String, Value>, method_val: &Value) -> ParsedLine {
    let Some(method) = method_val.as_str() else {
        return ParsedLine::Invalid("ACP JSON-RPC frame `method` must be a string".to_string());
    };
    let params = obj.get("params").cloned().unwrap_or(Value::Null);
    match obj.get("id").filter(|id| !id.is_null()) {
        Some(id) => ParsedLine::Frame(Incoming::Request {
            id: id.clone(),
            method: method.to_string(),
            params,
        }),
        None => ParsedLine::Frame(Incoming::Notification {
            method: method.to_string(),
            params,
        }),
    }
}

fn parse_response_frame(obj: &serde_json::Map<String, Value>) -> ParsedLine {
    let Some(id) = obj.get("id").and_then(Value::as_u64) else {
        return ParsedLine::Invalid(
            "ACP JSON-RPC frame missing `method` or numeric `id`".to_string(),
        );
    };
    if let Some(err_val) = obj.get("error").filter(|v| !v.is_null()) {
        let error = serde_json::from_value::<RpcError>(err_val.clone()).unwrap_or(RpcError {
            code: ERR_POLICY_DENIED,
            message: err_val.to_string(),
        });
        return ParsedLine::Frame(Incoming::Response {
            id,
            outcome: Err(error),
        });
    }
    if !obj.contains_key("result") && !obj.contains_key("error") {
        return ParsedLine::Invalid(
            "ACP JSON-RPC response missing `result` and `error`".to_string(),
        );
    }
    let result = obj.get("result").cloned().unwrap_or(Value::Null);
    ParsedLine::Frame(Incoming::Response {
        id,
        outcome: Ok(result),
    })
}

/// Encodes a JSON-RPC 2.0 request line.
pub(super) fn request_line(id: u64, method: &str, params: Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
    .to_string()
}

/// Encodes a JSON-RPC 2.0 notification line.
pub(super) fn notification_line(method: &str, params: Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    })
    .to_string()
}

/// Encodes a JSON-RPC 2.0 success response line echoing `id`.
pub(super) fn response_ok_line(id: &Value, result: Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
    .to_string()
}

/// Encodes a JSON-RPC 2.0 error response line echoing `id`.
pub(super) fn response_err_line(id: &Value, code: i64, message: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        },
    })
    .to_string()
}

/// Builds ACP v2 `initialize` parameters.
pub(super) fn init_v2_params(version: &str) -> Value {
    json!({
        "protocolVersion": ACP_V2,
        "info": {
            "name": "yunta",
            "version": version,
        },
        "capabilities": {},
    })
}

/// Builds ACP v1 `initialize` parameters advertising client FS and terminal RPCs.
pub(super) fn init_v1_params(version: &str) -> Value {
    json!({
        "protocolVersion": ACP_V1,
        "clientInfo": {
            "name": "yunta",
            "version": version,
        },
        "clientCapabilities": {
            "fs": {
                "readTextFile": true,
                "writeTextFile": true,
            },
            "terminal": true,
        },
    })
}

/// Result of ACP `initialize` capability negotiation.
#[derive(Debug, Clone)]
pub(super) struct NegotiatedInit {
    pub load_session: bool,
    pub session_resume: bool,
    pub capabilities: Capabilities,
}

/// Parses `initialize` response and derives Tier 2 negotiated capabilities.
pub(super) fn parse_init_result(
    value: &Value,
    minimum: Capabilities,
) -> std::result::Result<NegotiatedInit, String> {
    let protocol_version = value
        .get("protocolVersion")
        .and_then(Value::as_u64)
        .ok_or_else(|| "ACP `initialize` response omitted `protocolVersion`".to_string())?;
    if protocol_version != ACP_V1 && protocol_version != ACP_V2 {
        return Err(format!(
            "unsupported ACP protocolVersion: {protocol_version}"
        ));
    }
    let caps_obj = value
        .get("agentCapabilities")
        .or_else(|| value.get("capabilities"))
        .unwrap_or(&Value::Null);

    let load_session = caps_obj
        .get("loadSession")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let session_resume = capability_enabled(caps_obj.pointer("/sessionCapabilities/resume"))
        || capability_enabled(caps_obj.pointer("/session/resume"));
    Ok(NegotiatedInit {
        load_session,
        session_resume,
        capabilities: derive_capabilities(
            protocol_version,
            caps_obj,
            minimum,
            load_session || session_resume,
        ),
    })
}

fn bool_cap(caps: &Value, keys: &[&str], allowed: bool) -> bool {
    let flag = keys
        .iter()
        .find_map(|key| caps.get(*key))
        .and_then(Value::as_bool);
    !matches!(flag, Some(false)) && allowed
}

fn derive_capabilities(
    protocol_version: u64,
    caps_obj: &Value,
    minimum: Capabilities,
    resume_session: bool,
) -> Capabilities {
    let mcp_http = caps_obj
        .pointer("/mcpCapabilities/http")
        .or_else(|| caps_obj.pointer("/mcp/http"))
        .and_then(Value::as_bool);
    let run_tools = !matches!(mcp_http, Some(false)) && minimum.run_tools;
    let fence = if protocol_version == ACP_V1 || v2_supports_tool_fence(caps_obj) {
        minimum.fence
    } else {
        FenceLevel::None
    };
    let usage_reporting = bool_cap(
        caps_obj,
        &["usageReporting", "usage_reporting", "usage"],
        minimum.usage_reporting,
    );
    let mid_session_token_cap = bool_cap(
        caps_obj,
        &["midSessionTokenCap", "mid_session_token_cap"],
        usage_reporting && minimum.mid_session_token_cap,
    );
    let skills = bool_cap(caps_obj, &["skills"], run_tools && minimum.skills);
    let permission_profiles = bool_cap(
        caps_obj,
        &["permissionProfiles", "permission_profiles"],
        minimum.permission_profiles,
    );
    let custom_agents = bool_cap(
        caps_obj,
        &["customAgents", "custom_agents"],
        minimum.custom_agents,
    );
    let network_isolation = bool_cap(
        caps_obj,
        &["networkIsolation", "network_isolation"],
        minimum.network_isolation,
    );

    Capabilities {
        resume_session,
        fence,
        permission_profiles,
        custom_agents,
        usage_reporting,
        skills,
        run_tools,
        network_isolation,
        mid_session_token_cap,
        tool_naming: minimum.tool_naming,
    }
}

fn capability_enabled(val: Option<&Value>) -> bool {
    !matches!(val, None | Some(Value::Null) | Some(Value::Bool(false)))
}

fn v2_supports_tool_fence(caps: &Value) -> bool {
    [
        "permissions",
        "requestPermission",
        "toolCalls",
        "fs",
        "terminal",
    ]
    .iter()
    .any(|key| match (*key, caps.get(*key)) {
        ("fs", Some(Value::Object(obj))) => obj
            .get("writeTextFile")
            .is_none_or(|flag| capability_enabled(Some(flag))),
        (_, val) => capability_enabled(val),
    })
}

/// Builds the ACP `mcpServers` array for `session/new`, `session/load`, or `session/resume`.
pub(super) fn mcp_servers_value(
    endpoint: Option<&RunToolsEndpoint>,
    allow_run_tools: bool,
) -> Value {
    if !allow_run_tools {
        return json!([]);
    }
    let Some(ep) = endpoint else {
        return json!([]);
    };
    json!([{
        "type": "http",
        "name": RunToolsEndpoint::SERVER_NAME,
        "url": ep.url,
        "headers": [{
            "name": "Authorization",
            "value": format!("Bearer {}", ep.token.expose()),
        }],
    }])
}

/// Extracts an optional reported `ModelName` from `session/new` or `session/load` result.
pub(super) fn extract_model(result: &Value) -> Option<ModelName> {
    result
        .get("model")
        .and_then(Value::as_str)
        .or_else(|| {
            result
                .pointer("/models/currentModelId")
                .and_then(Value::as_str)
        })
        .and_then(|s| s.parse::<ModelName>().ok())
}

/// Header entry inside `mcpServers` or `terminal/create` `env` arrays.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub(super) struct NameValue {
    pub name: String,
    pub value: String,
}

/// Extracts file paths from ACP `locations` and `rawInput` fields.
pub(super) fn extract_locations(value: &Value) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(arr) = value.get("locations").and_then(Value::as_array) {
        for loc in arr {
            if let Some(path) = loc
                .get("path")
                .or(Some(loc))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                paths.push(PathBuf::from(path));
            }
        }
    }
    if paths.is_empty() {
        let input = value
            .get("rawInput")
            .or_else(|| value.get("input"))
            .unwrap_or(&Value::Null);
        for key in ["file_path", "notebook_path", "path", "target_path"] {
            if let Some(path) = input
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                paths.push(PathBuf::from(path));
            }
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_incoming_ignores_banners_and_rejects_malformed_json_frames() {
        assert!(matches!(parse_incoming(""), ParsedLine::Ignore));
        assert!(matches!(
            parse_incoming("ACP server listening"),
            ParsedLine::Ignore
        ));
        assert!(matches!(
            parse_incoming("{not-valid-json"),
            ParsedLine::Invalid(_)
        ));
        assert!(matches!(
            parse_incoming("[1, 2, 3]"),
            ParsedLine::Invalid(_)
        ));
        assert!(matches!(
            parse_incoming(r#"{"jsonrpc":"2.0"}"#),
            ParsedLine::Invalid(_)
        ));
        assert!(matches!(
            parse_incoming(r#"{"jsonrpc":"2.0","id":1}"#),
            ParsedLine::Invalid(_)
        ));
        assert!(matches!(
            parse_incoming(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#),
            ParsedLine::Frame(Incoming::Response { id: 1, .. })
        ));
    }

    #[test]
    fn parse_init_result_honors_permission_profiles_custom_agents_and_network_isolation() {
        let minimum = Capabilities {
            network_isolation: true,
            permission_profiles: true,
            custom_agents: true,
            ..Capabilities::default()
        };
        let off = parse_init_result(
            &json!({
                "protocolVersion": 2,
                "capabilities": {
                    "permission_profiles": false,
                    "custom_agents": false,
                    "network_isolation": false,
                }
            }),
            minimum,
        )
        .unwrap();
        assert!(!off.capabilities.permission_profiles);
        assert!(!off.capabilities.custom_agents);
        assert!(!off.capabilities.network_isolation);

        let camel_off = parse_init_result(
            &json!({
                "protocolVersion": 2,
                "capabilities": {
                    "permissionProfiles": false,
                    "customAgents": false,
                    "networkIsolation": false,
                }
            }),
            minimum,
        )
        .unwrap();
        assert!(!camel_off.capabilities.permission_profiles);
        assert!(!camel_off.capabilities.custom_agents);
        assert!(!camel_off.capabilities.network_isolation);
    }
}
