//! Codex App Server JSON-RPC wire types, tolerant framing, and outbound builders.
//!
//! `codex app-server` omits `"jsonrpc": "2.0"` on outgoing frames and uses
//! either integer or string request identifiers, so [`parse_incoming`] accepts
//! frames with or without `"jsonrpc"` and preserves [`Value`] request ids.

use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{json, Map, Value};
use yunta_core::fence::lexical_absolute;
use yunta_core::port::{RunToolsEndpoint, SessionOpenRequest};
use yunta_core::process::mark::MARK_VAR;
use yunta_core::{AdapterError, Commands, ModelName, ProviderId, Result, SessionId, Unbuildable};

use super::{PERMISSION_PROFILE, TOKEN_VAR};
use crate::driver::policy::OsConfinement;

/// JSON-RPC error code when a server-to-client method is not supported.
pub(super) const ERR_METHOD_NOT_FOUND: i64 = -32601;

/// JSON-RPC error code when incoming parameters fail validation.
pub(super) const ERR_INVALID_PARAMS: i64 = -32602;

/// JSON-RPC fallback error code when an error object omits a numeric code.
pub(super) const ERR_INTERNAL: i64 = -32000;

/// Client version string advertised in `initialize`.
const CLIENT_VERSION: &str = "0.0.7";

/// Directory under a writable checkout that Codex treats as read-only unless named writable.
const AGENTS_DIR: &str = ".agents";

/// Parsed JSON-RPC error object.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct RpcError {
    pub code: i64,
    pub message: String,
}

/// Incoming JSON-RPC frame decoded from one stdout line.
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

/// Decodes one stdout JSON line; tolerates omitted `"jsonrpc": "2.0"` and
/// returns `None` for non-JSON or unrecognized lines.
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
    let id = obj
        .get("id")
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse::<u64>().ok()))?;
    if let Some(err_val) = obj.get("error").filter(|v| !v.is_null()) {
        let error = serde_json::from_value::<RpcError>(err_val.clone()).unwrap_or(RpcError {
            code: ERR_INTERNAL,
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

/// Encodes a JSON-RPC request line.
pub(super) fn request_line(id: u64, method: &str, params: Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
    .to_string()
}

/// Encodes a JSON-RPC notification line without `params`.
pub(super) fn notification_line_bare(method: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "method": method,
    })
    .to_string()
}

/// Encodes a JSON-RPC success response line echoing `id`.
pub(super) fn response_ok_line(id: &Value, result: Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
    .to_string()
}

/// Encodes a JSON-RPC error response line echoing `id`.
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

/// Builds `initialize` parameters enabling experimental API fields needed for
/// named permission profiles and extra skill roots.
pub(super) fn initialize_params() -> Value {
    json!({
        "clientInfo": {
            "name": "yunta",
            "title": "Yunta",
            "version": CLIENT_VERSION,
        },
        "capabilities": {
            "experimentalApi": true,
        },
    })
}

/// Builds `skills/extraRoots/set` parameters from `skills`, resolving relative
/// entries against `cwd`.
pub(super) fn skills_extra_roots_params(req: &SessionOpenRequest) -> Value {
    let roots: Vec<String> = req
        .skills
        .iter()
        .map(|skill| lexical_absolute(&req.cwd, skill).display().to_string())
        .collect();
    json!({ "extraRoots": roots })
}

/// Builds `thread/start` or `thread/resume` parameters from `req`.
///
/// When `os` enforces both filesystem confinement and the session's network
/// policy (`os.filesystem && (req.confinement.network || os.network)`),
/// `yunta-sandbox` confines the process at the OS level, so Codex receives
/// `sandbox: "danger-full-access"` (preventing nested sandboxes) with
/// `approvalPolicy: "untrusted"` so `PolicyBroker` remains active. Otherwise,
/// on a confined session (including Linux when `bwrap` omits `--unshare-net`
/// for loopback MCP or when `bwrap` is unavailable), Codex's own
/// `yunta-session` profile enforces command and network confinement.
pub(super) fn thread_params(
    id: &ProviderId,
    req: &SessionOpenRequest,
    resume: Option<&SessionId>,
    os: OsConfinement,
) -> Result<Value> {
    if req.confinement.commands == Commands::Unconfined && !req.confinement.network {
        return Err(AdapterError::FenceUnbuildable {
            adapter: id.clone(),
            source: Unbuildable::NetworkUnclosable,
        });
    }

    let mut params = Map::new();
    params.insert("cwd".into(), json!(req.cwd.display().to_string()));
    params.insert("approvalPolicy".into(), json!("untrusted"));

    if let Some(sid) = resume {
        params.insert("threadId".into(), json!(sid.as_str()));
    } else {
        params.insert("ephemeral".into(), json!(false));
    }

    if let Some(model) = &req.model {
        params.insert("model".into(), json!(model.as_str()));
    }
    if let Some(agent) = &req.agent {
        params.insert("developerInstructions".into(), json!(agent.instructions));
    }

    let mut config = build_thread_config(req);
    let os_handles_confinement = os.filesystem && (req.confinement.network || os.network);
    if req.confinement.commands == Commands::Confined && !os_handles_confinement {
        params.insert("permissions".into(), json!(PERMISSION_PROFILE));
        let mut perms = Map::new();
        perms.insert(PERMISSION_PROFILE.into(), build_permission_profile(req));
        config.insert("permissions".into(), Value::Object(perms));
    } else {
        params.insert("sandbox".into(), json!("danger-full-access"));
    }

    params.insert("config".into(), Value::Object(config));
    Ok(Value::Object(params))
}

fn build_thread_config(req: &SessionOpenRequest) -> Map<String, Value> {
    let mut config = Map::new();
    if let Some(effort) = req.effort {
        config.insert("model_reasoning_effort".into(), json!(effort.as_str()));
    }

    let mut env_set = Map::new();
    env_set.insert(MARK_VAR.into(), json!(req.mark.as_str()));
    config.insert("shell_environment_policy".into(), json!({ "set": env_set }));

    if let Some(endpoint) = &req.run_tools_endpoint {
        let server_name = RunToolsEndpoint::SERVER_NAME;
        let mut server = Map::new();
        server.insert("url".into(), json!(endpoint.url));
        server.insert("bearer_token_env_var".into(), json!(TOKEN_VAR));
        server.insert("default_tools_approval_mode".into(), json!("approve"));
        server.insert(
            "tool_timeout_sec".into(),
            json!(RunToolsEndpoint::call_timeout(&req.budget).as_secs_f64()),
        );
        let mut mcp_servers = Map::new();
        mcp_servers.insert(server_name.into(), Value::Object(server));
        config.insert("mcp_servers".into(), Value::Object(mcp_servers));
    }

    config
}

fn build_permission_profile(req: &SessionOpenRequest) -> Value {
    let conf = &req.confinement;
    let writes = conf.writes_worktree();
    let base = if writes { ":workspace" } else { ":read-only" };

    let mut fs = Map::new();
    fs.insert(":tmpdir".into(), json!("write"));
    fs.insert(":slash_tmp".into(), json!("write"));
    fs.insert(
        req.cwd.display().to_string(),
        json!(if writes { "write" } else { "read" }),
    );
    if writes {
        fs.insert(
            req.cwd.join(AGENTS_DIR).display().to_string(),
            json!("write"),
        );
    }
    for root in &conf.roots {
        fs.insert(root.display().to_string(), json!("write"));
    }
    for tree in conf.protected_trees(&req.cwd) {
        fs.insert(tree.display().to_string(), json!("read"));
    }

    json!({
        "extends": base,
        "filesystem": Value::Object(fs),
        "network": { "enabled": conf.network },
    })
}

/// Builds `turn/start` parameters including text input and `SkillUserInput`
/// entries for skill directories holding `SKILL.md` on disk.
pub(super) fn turn_start_params(
    session_id: &SessionId,
    prompt: &str,
    req: &SessionOpenRequest,
) -> Value {
    let mut input = vec![json!({
        "type": "text",
        "text": prompt,
    })];
    for skill_dir in &req.skills {
        let abs_dir = lexical_absolute(&req.cwd, skill_dir);
        let skill_md = abs_dir.join("SKILL.md");
        if skill_md.is_file() {
            let name = abs_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("skill");
            input.push(json!({
                "type": "skill",
                "name": name,
                "path": skill_md.display().to_string(),
            }));
        }
    }

    let mut params = Map::new();
    params.insert("threadId".into(), json!(session_id.as_str()));
    params.insert("input".into(), Value::Array(input));
    if let Some(model) = &req.model {
        params.insert("model".into(), json!(model.as_str()));
    }
    if let Some(effort) = req.effort {
        params.insert("effort".into(), json!(effort.as_str()));
    }
    params.insert("approvalPolicy".into(), json!("untrusted"));
    Value::Object(params)
}

/// Extracts `(SessionId, Option<ModelName>)` from `thread/start` or `thread/resume` result.
pub(super) fn parse_thread_response(
    id: &ProviderId,
    method: &str,
    result: &Value,
) -> Result<(SessionId, Option<ModelName>)> {
    let tid = result
        .pointer("/thread/id")
        .and_then(Value::as_str)
        .ok_or_else(|| AdapterError::Adapter {
            adapter: id.clone(),
            message: format!("Codex `{method}` response omitted `thread.id`"),
        })?;
    let session_id = tid
        .parse::<SessionId>()
        .map_err(|e| AdapterError::Adapter {
            adapter: id.clone(),
            message: format!("Codex `{method}` returned malformed `thread.id`: {e}"),
        })?;
    let model = result
        .get("model")
        .and_then(Value::as_str)
        .or_else(|| result.pointer("/thread/model").and_then(Value::as_str))
        .and_then(|s| s.parse::<ModelName>().ok());
    Ok((session_id, model))
}

/// One file update entry from `FileChangeThreadItem` or `item/fileChange/patchUpdated`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FileUpdateChange {
    pub path: String,
    pub kind: PatchChangeKind,
}

/// Kind of patch change inside [`FileUpdateChange`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PatchChangeKind {
    Add,
    Delete,
    Update { move_path: Option<String> },
}

impl<'de> Deserialize<'de> for PatchChangeKind {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "camelCase")]
        enum TaggedKind {
            Add,
            Delete,
            Update {
                #[serde(default, rename = "move_path", alias = "movePath")]
                move_path: Option<String>,
            },
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        enum LegacyKind {
            Add,
            Delete,
            Update,
        }
        let val = Value::deserialize(deserializer)?;
        if val.is_string() {
            return match serde_json::from_value::<LegacyKind>(val)
                .map_err(serde::de::Error::custom)?
            {
                LegacyKind::Add => Ok(Self::Add),
                LegacyKind::Delete => Ok(Self::Delete),
                LegacyKind::Update => Ok(Self::Update { move_path: None }),
            };
        }
        match serde_json::from_value::<TaggedKind>(val).map_err(serde::de::Error::custom)? {
            TaggedKind::Add => Ok(Self::Add),
            TaggedKind::Delete => Ok(Self::Delete),
            TaggedKind::Update { move_path } => Ok(Self::Update { move_path }),
        }
    }
}

impl FileUpdateChange {
    /// Collects all target paths touched by this change (`path` and optional `move_path`).
    pub(super) fn target_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if !self.path.trim().is_empty() {
            paths.push(PathBuf::from(&self.path));
        }
        if let PatchChangeKind::Update {
            move_path: Some(move_path),
        } = &self.kind
        {
            if !move_path.trim().is_empty() {
                paths.push(PathBuf::from(move_path));
            }
        }
        paths
    }
}

/// Parses `changes` array from a `fileChange` thread item or `patchUpdated` notification,
/// failing closed on any non-array, malformed entry, or empty path.
pub(super) fn parse_file_changes(
    value: &Value,
) -> std::result::Result<Vec<FileUpdateChange>, String> {
    let arr = value
        .as_array()
        .ok_or_else(|| "fileChange `changes` must be a JSON array".to_string())?;
    let mut parsed = Vec::with_capacity(arr.len());
    for (idx, entry) in arr.iter().enumerate() {
        let change: FileUpdateChange = serde_json::from_value(entry.clone())
            .map_err(|e| format!("invalid fileChange entry[{idx}]: {e}"))?;
        if change.path.trim().is_empty() {
            return Err(format!("empty path in fileChange entry[{idx}]"));
        }
        if let PatchChangeKind::Update {
            move_path: Some(ref mp),
        } = change.kind
        {
            if mp.trim().is_empty() {
                return Err(format!("empty move_path in fileChange entry[{idx}]"));
            }
        }
        parsed.push(change);
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests;
