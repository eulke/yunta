//! Concurrent Codex App Server reverse-RPC handlers routed through [`PolicyBroker`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{json, Value};
use yunta_core::port::{CommandDecision, PolicyBroker};
use yunta_core::{Confinement, SessionId};

use crate::driver::policy::authorize_write_paths;

use super::wire::{
    response_err_line, response_ok_line, FileUpdateChange, ERR_INVALID_PARAMS, ERR_METHOD_NOT_FOUND,
};

type RpcResult = std::result::Result<Value, (i64, String)>;
type FileChangeKey = (String, String, String);
type FileChangeEntry = std::result::Result<Vec<FileUpdateChange>, String>;

/// Shared context for all server-to-client approval and tool requests of one session.
pub(super) struct HandlerCtx {
    pub session_id: SessionId,
    pub cwd: PathBuf,
    pub confinement: Confinement,
    pub broker: Arc<dyn PolicyBroker>,
    pub pending_file_changes: Mutex<HashMap<FileChangeKey, FileChangeEntry>>,
}

impl HandlerCtx {
    pub(super) fn new(
        session_id: SessionId,
        cwd: PathBuf,
        confinement: Confinement,
        broker: Arc<dyn PolicyBroker>,
    ) -> Self {
        Self {
            session_id,
            cwd,
            confinement,
            broker,
            pending_file_changes: Mutex::new(HashMap::new()),
        }
    }

    /// Records or updates `changes` for `(thread_id, turn_id, item_id)` from
    /// `item/started` or `item/fileChange/patchUpdated`.
    pub(super) fn record_file_changes(
        &self,
        thread_id: String,
        turn_id: String,
        item_id: String,
        changes: FileChangeEntry,
    ) {
        let mut guard = self
            .pending_file_changes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.insert((thread_id, turn_id, item_id), changes);
    }

    /// Removes and returns valid cached changes for `(thread_id, turn_id, item_id)`.
    pub(super) fn take_file_changes(
        &self,
        thread_id: &str,
        turn_id: &str,
        item_id: &str,
    ) -> Option<Vec<FileUpdateChange>> {
        let mut guard = self
            .pending_file_changes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard
            .remove(&(
                thread_id.to_string(),
                turn_id.to_string(),
                item_id.to_string(),
            ))
            .and_then(std::result::Result::ok)
    }

    /// Drops any uncompleted `fileChange` entries belonging to `(thread_id, turn_id)`.
    pub(super) fn clear_turn_file_changes(&self, thread_id: &str, turn_id: &str) {
        let mut guard = self
            .pending_file_changes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.retain(|(tid, turn, _), _| tid != thread_id || turn != turn_id);
    }

    fn get_file_changes(
        &self,
        thread_id: &str,
        turn_id: &str,
        item_id: &str,
    ) -> Option<FileChangeEntry> {
        let guard = self
            .pending_file_changes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard
            .get(&(
                thread_id.to_string(),
                turn_id.to_string(),
                item_id.to_string(),
            ))
            .cloned()
    }
}

/// Dispatches one server-to-client RPC request and returns the serialized JSON-RPC response line.
pub(super) async fn dispatch(
    ctx: Arc<HandlerCtx>,
    id: Value,
    method: String,
    params: Value,
) -> String {
    let outcome = match method.as_str() {
        "item/commandExecution/requestApproval" => handle_command_approval(&ctx, &params).await,
        "item/fileChange/requestApproval" => handle_file_change_approval(&ctx, &params).await,
        "item/permissions/requestApproval" => Ok(json!({ "permissions": {} })),
        "item/tool/call" => Ok(json!({
            "success": false,
            "contentItems": [{
                "type": "inputText",
                "text": "dynamic tool calls are not supported",
            }],
        })),
        "item/tool/requestUserInput" => Ok(json!({ "answers": {} })),
        "mcpServer/elicitation/request" => Ok(json!({ "action": "decline" })),
        _ => Err((ERR_METHOD_NOT_FOUND, format!("unknown method `{method}`"))),
    };
    match outcome {
        Ok(result) => response_ok_line(&id, result),
        Err((code, message)) => response_err_line(&id, code, &message),
    }
}

async fn handle_command_approval(ctx: &HandlerCtx, params: &Value) -> RpcResult {
    if escalates_beyond_confinement(ctx, params) {
        return Ok(json!({ "decision": "decline" }));
    }
    let Some(command) = params
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|c| !c.is_empty())
    else {
        return Ok(json!({ "decision": "decline" }));
    };
    let cmd_cwd = params
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| ctx.cwd.clone());
    let decision = match ctx
        .broker
        .authorize_command(&ctx.session_id, command, &[], &cmd_cwd)
        .await
    {
        CommandDecision::Allow => "accept",
        CommandDecision::Deny { .. } => "decline",
    };
    Ok(json!({ "decision": decision }))
}

fn escalates_beyond_confinement(ctx: &HandlerCtx, params: &Value) -> bool {
    if params.get("kind").and_then(Value::as_str) == Some("humanCommand") {
        return true;
    }
    let perms = params.get("additionalPermissions").filter(|v| !v.is_null());
    escalates_network(ctx, params, perms) || escalates_filesystem(perms)
}

fn escalates_network(ctx: &HandlerCtx, params: &Value, perms: Option<&Value>) -> bool {
    if ctx.confinement.network {
        return false;
    }
    if params
        .get("networkApprovalContext")
        .is_some_and(|v| !v.is_null())
    {
        return true;
    }
    if params
        .get("proposedNetworkPolicyAmendments")
        .filter(|v| !v.is_null())
        .is_some_and(|v| v.as_array().is_none_or(|a| !a.is_empty()))
    {
        return true;
    }
    let Some(net) = perms
        .and_then(|p| p.get("network"))
        .filter(|v| !v.is_null())
    else {
        return false;
    };
    net.as_object().is_none_or(|obj| {
        obj.get("enabled")
            .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false))
    })
}

fn escalates_filesystem(perms: Option<&Value>) -> bool {
    let Some(perms) = perms else {
        return false;
    };
    let Some(perms_obj) = perms.as_object() else {
        return true;
    };
    let Some(fs) = perms_obj.get("fileSystem").filter(|v| !v.is_null()) else {
        return false;
    };
    let Some(fs_obj) = fs.as_object() else {
        return true;
    };
    if fs_obj
        .get("write")
        .filter(|v| !v.is_null())
        .is_some_and(|w| w.as_array().is_none_or(|arr| !arr.is_empty()))
    {
        return true;
    }
    fs_obj
        .get("entries")
        .filter(|v| !v.is_null())
        .is_some_and(|e| {
            e.as_array().is_none_or(|entries| {
                entries
                    .iter()
                    .any(|entry| entry.get("access").and_then(Value::as_str) != Some("read"))
            })
        })
}

async fn handle_file_change_approval(ctx: &HandlerCtx, params: &Value) -> RpcResult {
    let thread_id = params
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or_else(|| (ERR_INVALID_PARAMS, "missing `threadId`".to_string()))?;
    let turn_id = params
        .get("turnId")
        .and_then(Value::as_str)
        .ok_or_else(|| (ERR_INVALID_PARAMS, "missing `turnId`".to_string()))?;
    let item_id = params
        .get("itemId")
        .and_then(Value::as_str)
        .ok_or_else(|| (ERR_INVALID_PARAMS, "missing `itemId`".to_string()))?;

    let changes = match ctx.get_file_changes(thread_id, turn_id, item_id) {
        Some(Ok(changes)) => changes,
        Some(Err(reason)) => {
            tracing::warn!(%reason, item_id, "declining malformed fileChange approval");
            return Ok(json!({ "decision": "decline" }));
        }
        None => return Ok(json!({ "decision": "decline" })),
    };
    let paths: Vec<PathBuf> = changes
        .iter()
        .flat_map(FileUpdateChange::target_paths)
        .collect();
    if paths.is_empty() {
        return Ok(json!({ "decision": "decline" }));
    }
    let allowed = authorize_write_paths(
        &ctx.session_id,
        &ctx.cwd,
        &ctx.confinement,
        &ctx.broker,
        &paths,
    )
    .await;
    Ok(json!({
        "decision": if allowed { "accept" } else { "decline" }
    }))
}
