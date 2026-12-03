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

/// Decodes one stdout JSON line; returns `None` for non-JSON or unrecognized shapes.
pub(super) fn parse_incoming(line: &str) -> Option<Incoming> {
    let value: Value = serde_json::from_str(line).ok()?;
    let obj = value.as_object()?;
    if let Some(method) = obj.get("method").and_then(Value::as_str) {
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        return match obj.get("id").filter(|id| !id.is_null()) {
            Some(id) => Some(Incoming::Request {
                id: id.clone(),
                method: method.to_string(),
                params,
            }),
            None => Some(Incoming::Notification {
                method: method.to_string(),
                params,
            }),
        };
    }
    let id = obj.get("id").and_then(Value::as_u64)?;
    if let Some(err_val) = obj.get("error").filter(|v| !v.is_null()) {
        let error = serde_json::from_value::<RpcError>(err_val.clone()).unwrap_or(RpcError {
            code: ERR_POLICY_DENIED,
            message: err_val.to_string(),
        });
        return Some(Incoming::Response {
            id,
            outcome: Err(error),
        });
    }
    let result = obj.get("result").cloned().unwrap_or(Value::Null);
    Some(Incoming::Response {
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
    let usage_flag = caps_obj
        .get("usageReporting")
        .or_else(|| caps_obj.get("usage_reporting"))
        .or_else(|| caps_obj.get("usage"))
        .and_then(Value::as_bool);
    let usage_reporting = !matches!(usage_flag, Some(false)) && minimum.usage_reporting;
    let mid_flag = caps_obj
        .get("midSessionTokenCap")
        .or_else(|| caps_obj.get("mid_session_token_cap"))
        .and_then(Value::as_bool);
    let mid_session_token_cap =
        !matches!(mid_flag, Some(false)) && usage_reporting && minimum.mid_session_token_cap;
    let skills_flag = caps_obj.get("skills").and_then(Value::as_bool);
    let skills = !matches!(skills_flag, Some(false)) && run_tools && minimum.skills;

    Capabilities {
        resume_session,
        fence,
        permission_profiles: minimum.permission_profiles,
        custom_agents: minimum.custom_agents,
        usage_reporting,
        skills,
        run_tools,
        network_isolation: minimum.network_isolation,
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
            if let Some(path) = loc.get("path").or(Some(loc)).and_then(Value::as_str) {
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
            if let Some(path) = input.get(key).and_then(Value::as_str) {
                paths.push(PathBuf::from(path));
            }
        }
    }
    paths
}
