//! Concurrent Claude `control_request` reverse-RPC handlers routed through [`PolicyBroker`].

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use serde_json::{json, Value};
use tokio::task::AbortHandle;
use yunta_core::port::{CommandDecision, PolicyBroker};
use yunta_core::{Confinement, RunTool, SessionId, ToolNaming};

use super::wire::{control_response_err_line, control_response_ok_line};
use crate::driver::policy::authorize_write_paths_checked;

/// Fallback session id used only if a synthetic stream invokes a control handler
/// before `system/init` delivers the session id.
const PENDING_SESSION_ID: &str = "pending-session";

/// Error code emitted in `control_response` for unsupported `control_request` subtypes.
const ERR_UNSUPPORTED_REQUEST: &str = "unsupported_request";

/// Shared context for all CLI-to-host control requests of one session.
pub(super) struct HandlerCtx {
    session_id: RwLock<SessionId>,
    pub cwd: PathBuf,
    pub confinement: Confinement,
    pub broker: Arc<dyn PolicyBroker>,
    denied_tool_uses: Mutex<HashSet<String>>,
    active_handlers: Mutex<HashMap<String, AbortHandle>>,
}

impl HandlerCtx {
    pub(super) fn new(
        session_id: Option<SessionId>,
        cwd: PathBuf,
        confinement: Confinement,
        broker: Arc<dyn PolicyBroker>,
    ) -> Self {
        Self {
            session_id: RwLock::new(
                session_id.unwrap_or_else(|| SessionId::from_static(PENDING_SESSION_ID)),
            ),
            cwd,
            confinement,
            broker,
            denied_tool_uses: Mutex::new(HashSet::new()),
            active_handlers: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn session_id(&self) -> SessionId {
        self.session_id
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn set_session_id(&self, id: &SessionId) {
        *self
            .session_id
            .write()
            .unwrap_or_else(PoisonError::into_inner) = id.clone();
    }

    pub(super) fn mark_tool_denied(&self, tool_use_id: &str) {
        self.denied_tool_uses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(tool_use_id.to_string());
    }

    pub(super) fn is_tool_denied(&self, tool_use_id: &str) -> bool {
        self.denied_tool_uses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(tool_use_id)
    }

    pub(super) fn register_handler(&self, request_id: String, abort: AbortHandle) {
        self.active_handlers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(request_id, abort);
    }

    pub(super) fn finish_handler(&self, request_id: &str) -> bool {
        self.active_handlers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(request_id)
            .is_some()
    }

    pub(super) fn cancel_handler(&self, request_id: &str) {
        if let Some(abort) = self
            .active_handlers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(request_id)
        {
            abort.abort();
        }
    }
}

/// Dispatches one CLI-to-host `control_request` and returns its serialized `control_response` line.
pub(super) async fn dispatch(
    ctx: Arc<HandlerCtx>,
    request_id: String,
    subtype: String,
    request: Value,
) -> String {
    match subtype.as_str() {
        "can_use_tool" => {
            let body = handle_can_use_tool(&ctx, &request).await;
            control_response_ok_line(&request_id, body)
        }
        "hook_callback" => control_response_ok_line(&request_id, json!({})),
        "elicitation" => control_response_ok_line(&request_id, json!({ "action": "decline" })),
        _ => control_response_err_line(
            &request_id,
            &format!("unsupported control request subtype: {subtype}"),
            Some(ERR_UNSUPPORTED_REQUEST),
        ),
    }
}

async fn handle_can_use_tool(ctx: &HandlerCtx, request: &Value) -> Value {
    let tool_name = request
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let input = request.get("input").unwrap_or(&Value::Null);
    let tool_use_id = request.get("tool_use_id").and_then(Value::as_str);

    let decision = evaluate_tool_permission(ctx, tool_name, input).await;
    match decision {
        Ok(()) => allow_body(tool_use_id),
        Err(reason) => {
            if let Some(id) = tool_use_id {
                ctx.mark_tool_denied(id);
            }
            deny_body(&reason, tool_use_id)
        }
    }
}

async fn evaluate_tool_permission(
    ctx: &HandlerCtx,
    tool_name: &str,
    input: &Value,
) -> std::result::Result<(), String> {
    match tool_name {
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => {
            let paths = extract_write_paths(tool_name, input)?;
            let sid = ctx.session_id();
            authorize_write_paths_checked(&sid, &ctx.cwd, &ctx.confinement, &ctx.broker, &paths)
                .await
        }
        "Bash" | "PowerShell" => authorize_shell_tool(ctx, input).await,
        "Read"
        | "Glob"
        | "Grep"
        | "LS"
        | "Skill"
        | "ListMcpResourcesTool"
        | "ReadMcpResourceTool" => Ok(()),
        "WebFetch" | "WebSearch" => {
            if ctx.confinement.network {
                Ok(())
            } else {
                Err("network access is disabled by session confinement".to_string())
            }
        }
        _ if RunTool::from_called(tool_name, ToolNaming::McpPrefixed).is_some() => Ok(()),
        _ => Err(format!("tool `{tool_name}` is not permitted")),
    }
}

fn extract_write_paths(
    tool_name: &str,
    input: &Value,
) -> std::result::Result<Vec<PathBuf>, String> {
    let raw = if tool_name == "NotebookEdit" {
        input
            .get("notebook_path")
            .and_then(Value::as_str)
            .or_else(|| input.get("file_path").and_then(Value::as_str))
            .or_else(|| input.get("path").and_then(Value::as_str))
    } else {
        input
            .get("file_path")
            .and_then(Value::as_str)
            .or_else(|| input.get("path").and_then(Value::as_str))
    };
    let path = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing target path for `{tool_name}`"))?;
    Ok(vec![PathBuf::from(path)])
}

async fn authorize_shell_tool(ctx: &HandlerCtx, input: &Value) -> std::result::Result<(), String> {
    if input
        .get("dangerouslyDisableSandbox")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Err("refusing command with dangerouslyDisableSandbox enabled".to_string());
    }
    let command = input
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .ok_or_else(|| "missing or empty shell command".to_string())?;
    let sid = ctx.session_id();
    match ctx
        .broker
        .authorize_command(&sid, command, &[], &ctx.cwd)
        .await
    {
        CommandDecision::Allow => Ok(()),
        CommandDecision::Deny { reason } => Err(reason),
    }
}

fn allow_body(tool_use_id: Option<&str>) -> Value {
    let mut body = json!({ "behavior": "allow" });
    if let (Some(id), Some(map)) = (tool_use_id, body.as_object_mut()) {
        map.insert("toolUseID".into(), json!(id));
    }
    body
}

fn deny_body(reason: &str, tool_use_id: Option<&str>) -> Value {
    let mut body = json!({
        "behavior": "deny",
        "message": reason,
        "interrupt": false,
    });
    if let (Some(id), Some(map)) = (tool_use_id, body.as_object_mut()) {
        map.insert("toolUseID".into(), json!(id));
    }
    body
}
