//! ACP `terminal/*` client RPC handlers with `PolicyBroker` command
//! authorization, bounded output capture, and `SessionMark`/pgid cleanup.

mod cwd;

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::sync::watch;
use tokio::task::AbortHandle;
use yunta_core::port::session::SessionEnv;
use yunta_core::port::{CommandDecision, PolicyBroker};
use yunta_core::process::group::force_kill_group;
use yunta_core::process::mark::{SessionMark, MARK_VAR};
use yunta_core::process::signal::{signal_group, Signal};
use yunta_core::process::SearchPath;
use yunta_core::{Confinement, Pid, SessionId};
use yunta_sandbox::{SandboxOptions, SandboxPolicy};

use super::wire::{NameValue, ERR_INVALID_PARAMS, ERR_POLICY_DENIED, ERR_RESOURCE_NOT_FOUND};
pub(super) use cwd::resolve_terminal_cwd;

/// Default capture limit (1 MiB) for `terminal/create` when `outputByteLimit` is omitted.
const DEFAULT_TERMINAL_OUTPUT_LIMIT: usize = 1024 * 1024;
/// Chunk size for reading terminal stdout/stderr pipes without large stack buffers.
const TERMINAL_READ_CHUNK: usize = 4096;

pub(super) type RpcResult = std::result::Result<Value, (i64, String)>;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TerminalExitStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signal: Option<String>,
}

struct TerminalBuffer {
    bytes: Vec<u8>,
    truncated: bool,
    limit: usize,
}

impl TerminalBuffer {
    fn push(&mut self, chunk: &[u8]) {
        if self.bytes.len() >= self.limit {
            if !chunk.is_empty() {
                self.truncated = true;
            }
            return;
        }
        let room = self.limit.saturating_sub(self.bytes.len());
        if chunk.len() > room {
            if let Some(slice) = chunk.get(..room) {
                self.bytes.extend_from_slice(slice);
            }
            self.truncated = true;
        } else {
            self.bytes.extend_from_slice(chunk);
        }
    }
}

pub(super) struct TerminalHandle {
    pub pgid: Pid,
    output: Arc<Mutex<TerminalBuffer>>,
    exit_rx: watch::Receiver<Option<TerminalExitStatus>>,
    waiter: AbortHandle,
}

/// Registry of live spawned terminals owned by one ACP session.
pub(super) struct TerminalRegistry {
    entries: Mutex<HashMap<String, Arc<TerminalHandle>>>,
    next_id: AtomicU64,
}

impl TerminalRegistry {
    pub(super) fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        }
    }

    pub(super) async fn kill_all(&self) {
        let handles: Vec<Arc<TerminalHandle>> = {
            let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            map.drain().map(|(_, handle)| handle).collect()
        };
        for handle in handles {
            handle.waiter.abort();
            // best-effort: terminal process group may have already exited before kill_all
            let _ = force_kill_group(handle.pgid).await;
        }
    }
}

impl Drop for TerminalRegistry {
    fn drop(&mut self) {
        let handles: Vec<Arc<TerminalHandle>> = {
            let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            map.drain().map(|(_, handle)| handle).collect()
        };
        for handle in handles {
            handle.waiter.abort();
            if let Err(err) = signal_group(handle.pgid, Signal::SIGKILL) {
                tracing::debug!(pgid = %handle.pgid, %err, "failed to kill terminal group on drop");
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TerminalCreateParams {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    env: Vec<NameValue>,
    #[serde(default)]
    output_byte_limit: Option<usize>,
}

pub(super) struct TerminalEnv<'a> {
    pub session_id: &'a SessionId,
    pub cwd: &'a PathBuf,
    pub env: &'a SessionEnv,
    pub mark: &'a SessionMark,
    pub confinement: &'a Confinement,
    pub search_path: &'a SearchPath,
    pub broker: &'a Arc<dyn PolicyBroker>,
    pub registry: &'a TerminalRegistry,
}

pub(super) async fn create(ctx: TerminalEnv<'_>, params: &Value) -> RpcResult {
    let req: TerminalCreateParams = serde_json::from_value(params.clone()).map_err(|e| {
        (
            ERR_INVALID_PARAMS,
            format!("invalid terminal/create params: {e}"),
        )
    })?;
    let term_cwd = resolve_terminal_cwd(ctx.cwd, ctx.confinement, req.cwd.as_deref())?;
    if let CommandDecision::Deny { reason } = ctx
        .broker
        .authorize_command(ctx.session_id, &req.command, &req.args, &term_cwd)
        .await
    {
        return Err((ERR_POLICY_DENIED, reason));
    }

    let (mut child, raw_pid) = spawn_terminal_child(&ctx, &req, &term_cwd)?;
    let limit = req
        .output_byte_limit
        .unwrap_or(DEFAULT_TERMINAL_OUTPUT_LIMIT);
    let buffer = Arc::new(Mutex::new(TerminalBuffer {
        bytes: Vec::new(),
        truncated: false,
        limit,
    }));
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (exit_tx, exit_rx) = watch::channel(None);
    let waiter = spawn_terminal_waiter(child, stdout, stderr, Arc::clone(&buffer), exit_tx);
    let terminal_id = register_terminal(ctx.registry, raw_pid, buffer, exit_rx, waiter);
    Ok(json!({ "terminalId": terminal_id }))
}

fn register_terminal(
    registry: &TerminalRegistry,
    pgid: Pid,
    output: Arc<Mutex<TerminalBuffer>>,
    exit_rx: watch::Receiver<Option<TerminalExitStatus>>,
    waiter: AbortHandle,
) -> String {
    let terminal_id = format!("term-{}", registry.next_id.fetch_add(1, Ordering::Relaxed));
    let handle = Arc::new(TerminalHandle {
        pgid,
        output,
        exit_rx,
        waiter,
    });
    registry
        .entries
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(terminal_id.clone(), handle);
    terminal_id
}

fn wrap_terminal_command(
    ctx: &TerminalEnv<'_>,
    req: &TerminalCreateParams,
) -> std::result::Result<(PathBuf, Vec<String>), (i64, String)> {
    let policy = SandboxPolicy::from_confinement(
        ctx.confinement,
        SandboxOptions {
            cwd: ctx.cwd.clone(),
            extra_writable: Vec::new(),
            extra_readable: Vec::new(),
            allow_loopback: false,
        },
    )
    .map_err(|e| {
        (
            ERR_POLICY_DENIED,
            format!("failed to confine terminal: {e}"),
        )
    })?;
    let program = ctx
        .search_path
        .find(&req.command)
        .unwrap_or_else(|| PathBuf::from(&req.command));
    let wrapped = policy
        .wrap_parts_or_degrade(&program, &req.args, ctx.search_path)
        .map_err(|e| {
            (
                ERR_POLICY_DENIED,
                format!("failed to confine terminal: {e}"),
            )
        })?;
    if let Some(reason) = &wrapped.degraded {
        tracing::warn!(
            command = %req.command,
            reason = %reason,
            "OS sandbox unavailable for ACP terminal; continuing with degraded confinement"
        );
    }
    Ok((wrapped.program, wrapped.args))
}

fn terminal_command(
    program: &std::path::Path,
    args: &[String],
    term_cwd: &PathBuf,
    env: &SessionEnv,
    req_env: &[NameValue],
    mark: &SessionMark,
) -> std::process::Command {
    let mut std_cmd = std::process::Command::new(program);
    std_cmd
        .args(args)
        .current_dir(term_cwd)
        .envs(&env.plain)
        .envs(env.secret.iter().map(|(k, v)| (k, v.expose())))
        .envs(
            req_env
                .iter()
                .filter(|kv| kv.name != MARK_VAR)
                .map(|kv| (&kv.name, &kv.value)),
        )
        .env(MARK_VAR, mark.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        std_cmd.process_group(0);
    }
    std_cmd
}

fn spawn_terminal_child(
    ctx: &TerminalEnv<'_>,
    req: &TerminalCreateParams,
    term_cwd: &PathBuf,
) -> std::result::Result<(tokio::process::Child, Pid), (i64, String)> {
    let (wrapped_program, wrapped_args) = wrap_terminal_command(ctx, req)?;
    let std_cmd = terminal_command(
        &wrapped_program,
        &wrapped_args,
        term_cwd,
        ctx.env,
        &req.env,
        ctx.mark,
    );
    let child = tokio::process::Command::from(std_cmd)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| (ERR_POLICY_DENIED, format!("failed to spawn terminal: {e}")))?;
    let raw_pid = child
        .id()
        .and_then(|id| Pid::try_from(id).ok())
        .ok_or_else(|| {
            (
                ERR_POLICY_DENIED,
                "terminal exited before pid capture".to_string(),
            )
        })?;
    Ok((child, raw_pid))
}

fn spawn_terminal_waiter(
    mut child: tokio::process::Child,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    buffer: Arc<Mutex<TerminalBuffer>>,
    exit_tx: watch::Sender<Option<TerminalExitStatus>>,
) -> AbortHandle {
    tokio::spawn(async move {
        let out_task = stdout.map(|pipe| spawn_pipe_collector(pipe, Arc::clone(&buffer)));
        let err_task = stderr.map(|pipe| spawn_pipe_collector(pipe, buffer));
        let status = child.wait().await;
        if let Some(task) = out_task {
            // best-effort: pipe collector drains stdout until EOF or abort
            let _ = task.await;
        }
        if let Some(task) = err_task {
            // best-effort: pipe collector drains stderr until EOF or abort
            let _ = task.await;
        }
        let exit = match status {
            Ok(st) => exit_status_of(st),
            Err(_) => TerminalExitStatus {
                exit_code: None,
                signal: None,
            },
        };
        // best-effort: exit watcher may already be closed if no caller awaits wait_for_exit
        let _ = exit_tx.send(Some(exit));
    })
    .abort_handle()
}

fn spawn_pipe_collector<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    mut pipe: R,
    buffer: Arc<Mutex<TerminalBuffer>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut chunk = [0u8; TERMINAL_READ_CHUNK];
        loop {
            match pipe.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Some(slice) = chunk.get(..n) {
                        buffer
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(slice);
                    }
                }
            }
        }
    })
}

fn exit_status_of(status: std::process::ExitStatus) -> TerminalExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return TerminalExitStatus {
                exit_code: None,
                signal: Some(sig.to_string()),
            };
        }
    }
    TerminalExitStatus {
        exit_code: status.code(),
        signal: None,
    }
}

fn terminal_id_param(params: &Value) -> std::result::Result<&str, (i64, String)> {
    params
        .get("terminalId")
        .and_then(Value::as_str)
        .ok_or_else(|| (ERR_INVALID_PARAMS, "missing `terminalId`".to_string()))
}

fn lookup_terminal(
    registry: &TerminalRegistry,
    terminal_id: &str,
) -> std::result::Result<Arc<TerminalHandle>, (i64, String)> {
    registry
        .entries
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(terminal_id)
        .cloned()
        .ok_or_else(|| {
            (
                ERR_RESOURCE_NOT_FOUND,
                format!("unknown terminal `{terminal_id}`"),
            )
        })
}

pub(super) fn output(registry: &TerminalRegistry, params: &Value) -> RpcResult {
    let terminal_id = terminal_id_param(params)?;
    let handle = lookup_terminal(registry, terminal_id)?;
    let (output, truncated) = {
        let buf = handle.output.lock().unwrap_or_else(PoisonError::into_inner);
        (
            String::from_utf8_lossy(&buf.bytes).into_owned(),
            buf.truncated,
        )
    };
    let exit_status = handle.exit_rx.borrow().clone();
    Ok(json!({
        "output": output,
        "truncated": truncated,
        "exitStatus": exit_status,
    }))
}

pub(super) async fn wait_for_exit(registry: &TerminalRegistry, params: &Value) -> RpcResult {
    let terminal_id = terminal_id_param(params)?;
    let handle = lookup_terminal(registry, terminal_id)?;
    let mut rx = handle.exit_rx.clone();
    loop {
        if let Some(status) = rx.borrow_and_update().clone() {
            return serde_json::to_value(status)
                .map_err(|e| (ERR_POLICY_DENIED, format!("serialize exit status: {e}")));
        }
        if rx.changed().await.is_err() {
            return Ok(json!({}));
        }
    }
}

pub(super) async fn kill(registry: &TerminalRegistry, params: &Value) -> RpcResult {
    let terminal_id = terminal_id_param(params)?;
    let handle = lookup_terminal(registry, terminal_id)?;
    // best-effort: terminal process group may have already exited
    let _ = force_kill_group(handle.pgid).await;
    Ok(json!({}))
}

pub(super) async fn release(registry: &TerminalRegistry, params: &Value) -> RpcResult {
    let terminal_id = terminal_id_param(params)?;
    let handle = registry
        .entries
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(terminal_id)
        .ok_or_else(|| {
            (
                ERR_RESOURCE_NOT_FOUND,
                format!("unknown terminal `{terminal_id}`"),
            )
        })?;
    handle.waiter.abort();
    // best-effort: terminal process group may have already exited before release
    let _ = force_kill_group(handle.pgid).await;
    Ok(json!({}))
}

#[cfg(test)]
mod tests;
