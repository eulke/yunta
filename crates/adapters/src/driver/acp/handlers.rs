//! Concurrent ACP agent-to-client RPC handlers (`session/request_permission`,
//! `fs/*`, and `terminal/*`) routed through [`PolicyBroker`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{json, Value};
use yunta_core::port::policy_broker::{resolve_canonical_with_suffix, ResolvedTarget};
use yunta_core::port::session::SessionEnv;
use yunta_core::port::{CommandDecision, PolicyBroker, WriteDecision};
use yunta_core::process::mark::SessionMark;
use yunta_core::protected::is_register;
use yunta_core::{Confinement, SessionId};

use super::terminal::{self, RpcResult, TerminalEnv, TerminalRegistry};
use super::wire::{
    extract_locations, response_err_line, response_ok_line, ERR_INVALID_PARAMS,
    ERR_METHOD_NOT_FOUND, ERR_POLICY_DENIED, ERR_RESOURCE_NOT_FOUND,
};

/// Shared context for all agent-to-client reverse RPC handlers of one session.
pub(super) struct HandlerCtx {
    pub session_id: SessionId,
    pub cwd: PathBuf,
    pub env: SessionEnv,
    pub mark: SessionMark,
    pub confinement: Confinement,
    pub readable_roots: Vec<PathBuf>,
    pub broker: Arc<dyn PolicyBroker>,
    pub terminals: TerminalRegistry,
}

impl HandlerCtx {
    pub(super) fn new(
        session_id: SessionId,
        cwd: PathBuf,
        env: SessionEnv,
        mark: SessionMark,
        confinement: Confinement,
        readable_roots: Vec<PathBuf>,
        broker: Arc<dyn PolicyBroker>,
    ) -> Self {
        Self {
            session_id,
            cwd,
            env,
            mark,
            confinement,
            readable_roots,
            broker,
            terminals: TerminalRegistry::new(),
        }
    }

    /// Force-kills every still-tracked terminal process group and clears the registry.
    pub(super) async fn kill_all_terminals(&self) {
        self.terminals.kill_all().await;
    }

    fn terminal_env(&self) -> TerminalEnv<'_> {
        TerminalEnv {
            session_id: &self.session_id,
            cwd: &self.cwd,
            env: &self.env,
            mark: &self.mark,
            confinement: &self.confinement,
            broker: &self.broker,
            registry: &self.terminals,
        }
    }
}

/// Dispatches one agent-to-client RPC request and returns the serialized JSON-RPC response line.
pub(super) async fn dispatch(
    ctx: Arc<HandlerCtx>,
    id: Value,
    method: String,
    params: Value,
) -> String {
    let outcome = match method.as_str() {
        "session/request_permission" => handle_permission(&ctx, &params).await,
        "fs/read_text_file" => handle_read_text_file(&ctx, &params).await,
        "fs/write_text_file" => handle_write_text_file(&ctx, &params).await,
        "terminal/create" => terminal::create(ctx.terminal_env(), &params).await,
        "terminal/output" => terminal::output(&ctx.terminals, &params),
        "terminal/wait_for_exit" => terminal::wait_for_exit(&ctx.terminals, &params).await,
        "terminal/kill" => terminal::kill(&ctx.terminals, &params).await,
        "terminal/release" => terminal::release(&ctx.terminals, &params).await,
        _ => Err((ERR_METHOD_NOT_FOUND, format!("unknown method `{method}`"))),
    };
    match outcome {
        Ok(result) => response_ok_line(&id, result),
        Err((code, message)) => response_err_line(&id, code, &message),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PermissionOption {
    #[serde(default)]
    option_id: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    kind: String,
}

impl PermissionOption {
    fn id_str(&self) -> Option<&str> {
        self.option_id.as_deref().or(self.id.as_deref())
    }
}

async fn handle_permission(ctx: &HandlerCtx, params: &Value) -> RpcResult {
    let options: Vec<PermissionOption> = params
        .get("options")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| (ERR_INVALID_PARAMS, format!("invalid options: {e}")))?
        .unwrap_or_default();
    let tool_call = params
        .get("toolCall")
        .or_else(|| {
            params
                .get("subject")
                .and_then(|subject| subject.get("toolCall"))
                .or_else(|| params.get("subject"))
        })
        .unwrap_or(params);
    let allow = authorize_permission_kind(ctx, tool_call).await;
    let selected = if allow {
        pick_option(&options, &["allow_once", "allow_always"])
    } else {
        pick_option(&options, &["reject_once", "reject_always"])
    };
    Ok(match selected {
        Some(option_id) => json!({ "outcome": { "outcome": "selected", "optionId": option_id } }),
        None => json!({ "outcome": { "outcome": "cancelled" } }),
    })
}

async fn authorize_permission_kind(ctx: &HandlerCtx, tool_call: &Value) -> bool {
    match tool_call.get("kind").and_then(Value::as_str) {
        Some("read" | "search" | "think") => true,
        Some("fetch") => ctx.confinement.network,
        Some("edit" | "delete" | "move" | "write") => {
            let paths = extract_locations(tool_call);
            authorize_write_paths(ctx, &paths).await
        }
        Some("execute") => authorize_execute_permission(ctx, tool_call).await,
        Some("other") | None | Some(_) => authorize_fallback_permission(ctx, tool_call).await,
    }
}

async fn authorize_fallback_permission(ctx: &HandlerCtx, tool_call: &Value) -> bool {
    let input = tool_call
        .get("rawInput")
        .or_else(|| tool_call.get("input"))
        .unwrap_or(&Value::Null);
    let has_command = input.get("command").is_some_and(|v| !v.is_null())
        || input.get("cmd").is_some_and(|v| !v.is_null());
    let paths = extract_locations(tool_call);
    if !has_command && paths.is_empty() {
        return false;
    }
    if has_command && !authorize_execute_permission(ctx, tool_call).await {
        return false;
    }
    if !paths.is_empty() && !authorize_write_paths(ctx, &paths).await {
        return false;
    }
    true
}

async fn authorize_write_paths(ctx: &HandlerCtx, paths: &[PathBuf]) -> bool {
    if paths.is_empty() || paths.iter().any(|path| path.as_os_str().is_empty()) {
        return false;
    }
    if !matches!(
        ctx.broker.authorize_write(&ctx.session_id, paths).await,
        WriteDecision::Allow
    ) {
        return false;
    }
    paths
        .iter()
        .all(|path| verify_write_target(ctx, path).is_ok())
}

fn parse_command_value(value: &Value) -> Option<(&str, Vec<String>)> {
    match value {
        Value::String(raw) => {
            let cmd = raw.trim();
            (!cmd.is_empty()).then(|| (cmd, Vec::new()))
        }
        Value::Array(items) => {
            let mut parts = items.iter().map(Value::as_str);
            let prog = parts.next()??.trim();
            if prog.is_empty() {
                return None;
            }
            let mut args = Vec::with_capacity(items.len().saturating_sub(1));
            for part in parts {
                args.push(part?.to_string());
            }
            Some((prog, args))
        }
        _ => None,
    }
}

fn parse_input_args(input: &Value) -> Option<Vec<String>> {
    let Some(raw_args) = input.get("args").filter(|v| !v.is_null()) else {
        return Some(Vec::new());
    };
    raw_args
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_string))
        .collect()
}

fn extract_execute_commands<'a>(
    input: &'a Value,
    tool_call: &'a Value,
) -> Option<Vec<(&'a str, Vec<String>)>> {
    let explicit: Vec<&'a Value> = [input.get("command"), input.get("cmd")]
        .into_iter()
        .flatten()
        .filter(|v| !v.is_null())
        .collect();
    if !explicit.is_empty() {
        return explicit.into_iter().map(parse_command_value).collect();
    }
    let title = tool_call
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(vec![(title, Vec::new())])
}

async fn authorize_execute_permission(ctx: &HandlerCtx, tool_call: &Value) -> bool {
    let input = tool_call
        .get("rawInput")
        .or_else(|| tool_call.get("input"))
        .unwrap_or(&Value::Null);
    let Some(commands) = extract_execute_commands(input, tool_call) else {
        return false;
    };
    let Some(extra_args) = parse_input_args(input) else {
        return false;
    };
    let Ok(cmd_cwd) = super::terminal::resolve_terminal_cwd(
        &ctx.cwd,
        &ctx.confinement,
        input.get("cwd").and_then(Value::as_str),
    ) else {
        return false;
    };
    for (command, mut args) in commands {
        args.extend(extra_args.iter().cloned());
        if !matches!(
            ctx.broker
                .authorize_command(&ctx.session_id, command, &args, &cmd_cwd)
                .await,
            CommandDecision::Allow
        ) {
            return false;
        }
    }
    true
}

fn pick_option<'a>(options: &'a [PermissionOption], kinds: &[&str]) -> Option<&'a str> {
    kinds.iter().find_map(|wanted| {
        options
            .iter()
            .find(|opt| opt.kind == *wanted)
            .and_then(PermissionOption::id_str)
    })
}

async fn handle_read_text_file(ctx: &HandlerCtx, params: &Value) -> RpcResult {
    let path_str = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| (ERR_INVALID_PARAMS, "missing `path`".to_string()))?;
    let path = Path::new(path_str);
    if !path.is_absolute() {
        return Err((ERR_INVALID_PARAMS, "path must be absolute".to_string()));
    }
    let line = params.get("line").and_then(Value::as_u64);
    if line == Some(0) {
        return Err((ERR_INVALID_PARAMS, "`line` is 1-based".to_string()));
    }
    let canonical_path = verify_read_target(ctx, path)?;
    let limit = params.get("limit").and_then(Value::as_u64);
    let content = tokio::fs::read_to_string(&canonical_path)
        .await
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                (
                    ERR_RESOURCE_NOT_FOUND,
                    format!("file not found: {}", path.display()),
                )
            } else {
                (ERR_POLICY_DENIED, format!("cannot read file: {err}"))
            }
        })?;
    let sliced = slice_lines(&content, line, limit);
    Ok(json!({ "content": sliced }))
}

fn verify_read_target(
    ctx: &HandlerCtx,
    path: &Path,
) -> std::result::Result<PathBuf, (i64, String)> {
    let resolved = ResolvedTarget::resolve(&ctx.cwd, path)
        .map_err(|e| (ERR_POLICY_DENIED, format!("cannot resolve read path: {e}")))?;
    if resolved.target_is_symlink {
        return Err((
            ERR_POLICY_DENIED,
            format!("refusing read through symlink: {}", path.display()),
        ));
    }
    if resolved.symlink_before_parent_dir {
        return Err((
            ERR_POLICY_DENIED,
            format!(
                "refusing read traversing parent after symlink: {}",
                path.display()
            ),
        ));
    }
    if resolved.escaped_cwd(&ctx.cwd) {
        return Err((
            ERR_POLICY_DENIED,
            format!("read path escapes worktree: {}", path.display()),
        ));
    }
    let in_cwd = resolved.canonical.starts_with(&resolved.canonical_cwd);
    let in_readable_root = ctx
        .confinement
        .roots
        .iter()
        .chain(&ctx.readable_roots)
        .filter_map(|root| resolve_canonical_with_suffix(root).ok())
        .any(|root| resolved.canonical.starts_with(&root));
    if !in_cwd && !in_readable_root {
        return Err((
            ERR_POLICY_DENIED,
            format!("read path outside session confinement: {}", path.display()),
        ));
    }
    Ok(resolved.canonical)
}

fn verify_write_target(ctx: &HandlerCtx, path: &Path) -> std::result::Result<PathBuf, String> {
    let resolved = ResolvedTarget::resolve(&ctx.cwd, path)
        .map_err(|e| format!("cannot resolve write path: {e}"))?;
    if resolved.target_is_symlink {
        return Err(format!(
            "refusing write through symlink: {}",
            path.display()
        ));
    }
    if resolved.symlink_before_parent_dir {
        return Err(format!(
            "refusing write traversing parent after symlink: {}",
            path.display()
        ));
    }
    if resolved.escaped_cwd(&ctx.cwd) {
        return Err(format!("write path escapes worktree: {}", path.display()));
    }
    if let Ok(rel) = resolved.canonical.strip_prefix(&resolved.canonical_cwd) {
        if !ctx.confinement.writes_worktree() {
            return Err(format!(
                "write path disallowed in read-only confinement: {}",
                path.display()
            ));
        }
        if ctx.confinement.protected.reason_of(rel).is_some() {
            return Err(format!("write path `{}` is protected", rel.display()));
        }
        if is_register(rel) {
            return Err(format!(
                "write path `{}` targets git register",
                rel.display()
            ));
        }
        return Ok(resolved.canonical);
    }
    let in_root = ctx
        .confinement
        .roots
        .iter()
        .filter_map(|root| resolve_canonical_with_suffix(root).ok())
        .any(|root| resolved.canonical.starts_with(&root));
    if !in_root {
        return Err(format!(
            "write path outside session confinement: {}",
            path.display()
        ));
    }
    Ok(resolved.canonical)
}

fn slice_lines(content: &str, line: Option<u64>, limit: Option<u64>) -> String {
    if line.is_none() && limit.is_none() {
        return content.to_string();
    }
    let skip = usize::try_from(line.unwrap_or(1).saturating_sub(1)).unwrap_or(usize::MAX);
    let lines = content.split_inclusive('\n').skip(skip);
    match limit {
        Some(n) => {
            let take = usize::try_from(n).unwrap_or(usize::MAX);
            lines.take(take).collect()
        }
        None => lines.collect(),
    }
}

async fn handle_write_text_file(ctx: &HandlerCtx, params: &Value) -> RpcResult {
    let path_str = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| (ERR_INVALID_PARAMS, "missing `path`".to_string()))?;
    let content = params
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| (ERR_INVALID_PARAMS, "missing `content`".to_string()))?;
    let path = PathBuf::from(path_str);
    if !path.is_absolute() {
        return Err((ERR_INVALID_PARAMS, "path must be absolute".to_string()));
    }
    if let WriteDecision::Deny { reason } = ctx
        .broker
        .authorize_write(&ctx.session_id, std::slice::from_ref(&path))
        .await
    {
        return Err((ERR_POLICY_DENIED, reason));
    }
    let canonical_path =
        verify_write_target(ctx, &path).map_err(|reason| (ERR_POLICY_DENIED, reason))?;
    if let Some(parent) = canonical_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| (ERR_POLICY_DENIED, format!("create_dir_all failed: {e}")))?;
    }
    tokio::fs::write(&canonical_path, content.as_bytes())
        .await
        .map_err(|e| (ERR_POLICY_DENIED, format!("write failed: {e}")))?;
    ctx.broker
        .on_file_written(&ctx.session_id, &[canonical_path])
        .await;
    Ok(json!({}))
}
