//! Local Unix domain socket transport for [`crate::core::ClientCore`] with
//! full-duplex request multiplexing and push subscription delivery.

#[cfg(unix)]
use std::collections::HashMap;
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use futures_util::StreamExt;
#[cfg(unix)]
use serde::{de::DeserializeOwned, Serialize};
#[cfg(unix)]
use tokio::io::AsyncWriteExt;
#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(unix)]
use tokio::sync::{broadcast, mpsc, oneshot, watch, Notify};
#[cfg(unix)]
use tokio_util::codec::{FramedRead, LinesCodec};
#[cfg(unix)]
use yunta_protocol::error::{ErrorCode, ProtocolError};
#[cfg(unix)]
use yunta_protocol::methods::{InitializeResult, Method, SubscribeParams, SubscribeResult};
#[cfg(unix)]
use yunta_protocol::rpc::{
    parse_frame, RpcFrame, RpcId, RpcNotification, RpcResponse, MAX_RPC_FRAME_BYTES,
};

#[cfg(unix)]
use crate::core::ClientCore;

/// Capacity of the client-side broadcast channel for server-pushed notifications.
#[cfg(unix)]
const CLIENT_NOTIFICATION_CAPACITY: usize = 256;

/// Number of 50 ms socket-connect attempts while waiting for an auto-started local daemon (`5.0 s` total).
#[cfg(unix)]
const LOCAL_DAEMON_POLL_ATTEMPTS: usize = 100;

/// Poll iteration at which auto-start retries spawning once if the first child raced a shutting-down daemon's lock (`400 ms`).
#[cfg(unix)]
const LOCAL_DAEMON_RETRY_ATTEMPT: usize = 8;

/// Interval in milliseconds between socket-connect polls during local daemon auto-start.
#[cfg(unix)]
const LOCAL_DAEMON_POLL_INTERVAL_MS: u64 = 50;

#[cfg(unix)]
struct SocketClientInner {
    core: Mutex<ClientCore>,
    server_info: InitializeResult,
    write_tx: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<HashMap<RpcId, oneshot::Sender<RpcResponse>>>>,
    notifications_tx: broadcast::Sender<RpcNotification>,
    closed: Arc<AtomicBool>,
    closed_tx: watch::Sender<bool>,
    reader_task: tokio::task::JoinHandle<()>,
    writer_task: tokio::task::JoinHandle<()>,
}

#[cfg(unix)]
impl Drop for SocketClientInner {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        // best-effort: notify disconnect watchers if any receivers remain.
        let _ = self.closed_tx.send(true);
        self.reader_task.abort();
        self.writer_task.abort();
    }
}

/// Full-duplex line-framed JSON-RPC 2.0 client connected to the local daemon Unix socket.
///
/// Concurrent RPC requests are multiplexed by [`RpcId`] while server-pushed
/// [`RpcNotification`] frames flow independently into [`Self::subscribe_notifications`].
#[cfg(unix)]
#[derive(Clone)]
pub struct UnixSocketClient {
    inner: Arc<SocketClientInner>,
}

#[cfg(unix)]
impl UnixSocketClient {
    /// Connects to `socket_path` and completes the `initialize` handshake.
    pub async fn connect(
        socket_path: &Path,
        client_name: &str,
        client_version: &str,
        surface: yunta_protocol::views::RunViewSurface,
    ) -> Result<Self, ProtocolError> {
        let stream = UnixStream::connect(socket_path).await.map_err(|e| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("daemon_unreachable"),
                format!(
                    "cannot connect to daemon at `{}`: {e}",
                    socket_path.display()
                ),
            )
        })?;
        let (read_half, mut write_half) = stream.into_split();
        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<String>();
        let (notifications_tx, _) = broadcast::channel(CLIENT_NOTIFICATION_CAPACITY);
        let pending: Arc<Mutex<HashMap<RpcId, oneshot::Sender<RpcResponse>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let (closed_tx, _) = watch::channel(false);
        let close_notify = Arc::new(Notify::new());

        let closed_writer = Arc::clone(&closed);
        let closed_tx_writer = closed_tx.clone();
        let pending_writer = Arc::clone(&pending);
        let notify_writer = Arc::clone(&close_notify);
        let writer_task = tokio::spawn(async move {
            loop {
                if closed_writer.load(Ordering::SeqCst) {
                    break;
                }
                tokio::select! {
                    biased;
                    () = notify_writer.notified() => break,
                    maybe_line = write_rx.recv() => {
                        let Some(line) = maybe_line else { break; };
                        if write_half.write_all(line.as_bytes()).await.is_err()
                            || write_half.flush().await.is_err()
                        {
                            break;
                        }
                    }
                }
            }
            closed_writer.store(true, Ordering::SeqCst);
            // best-effort: broadcast socket close to lifecycle watchers.
            let _ = closed_tx_writer.send(true);
            fail_all_pending(&pending_writer, "daemon socket write failed");
        });

        let pending_reader = Arc::clone(&pending);
        let notif_reader = notifications_tx.clone();
        let closed_reader = Arc::clone(&closed);
        let closed_tx_reader = closed_tx.clone();
        let notify_reader = Arc::clone(&close_notify);
        let reader_task = tokio::spawn(async move {
            let mut lines = FramedRead::new(
                read_half,
                LinesCodec::new_with_max_length(MAX_RPC_FRAME_BYTES),
            );
            while let Some(Ok(line)) = lines.next().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match parse_frame(trimmed.as_bytes()) {
                    Ok(RpcFrame::Response(resp)) => {
                        let waiter = pending_reader
                            .lock()
                            .ok()
                            .and_then(|mut map| map.remove(&resp.id));
                        if let Some(tx) = waiter {
                            // best-effort: caller may have cancelled its await.
                            let _ = tx.send(resp);
                        }
                    }
                    Ok(RpcFrame::Notification(notif)) => {
                        // best-effort: caller may not have active notification listeners yet.
                        let _ = notif_reader.send(notif);
                    }
                    Ok(RpcFrame::Request(_)) | Err(_) => {}
                }
            }
            closed_reader.store(true, Ordering::SeqCst);
            // best-effort: broadcast socket close to lifecycle watchers immediately on EOF.
            let _ = closed_tx_reader.send(true);
            fail_all_pending(&pending_reader, "daemon closed connection before replying");
            notify_reader.notify_one();
        });

        let mut core = ClientCore::new(client_name, client_version, surface);
        let init_req = core.build_initialize()?;
        let placeholder_info = InitializeResult {
            protocol_version: yunta_protocol::methods::PROTOCOL_VERSION,
            server_version: String::new(),
            capabilities: Vec::new(),
            actor_id: String::new(),
            role: yunta_protocol::methods::Role::Admin,
            build_id: None,
            exe_path: None,
        };
        let client = Self {
            inner: Arc::new(SocketClientInner {
                core: Mutex::new(core),
                server_info: placeholder_info,
                write_tx,
                pending,
                notifications_tx,
                closed,
                closed_tx,
                reader_task,
                writer_task,
            }),
        };
        let init_resp = client.send_raw(init_req).await?;
        let parsed: InitializeResult = serde_json::from_value(init_resp).map_err(|e| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("invalid_initialize_response"),
                e.to_string(),
            )
        })?;
        // Rebuild inner with the parsed handshake result cleanly (single owner before returning).
        let mut inner = Arc::try_unwrap(client.inner).map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("socket_client_init"),
                "client reference escaped during initialize",
            )
        })?;
        inner.server_info = parsed;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Returns the [`InitializeResult`] advertised by the daemon during handshake.
    #[must_use]
    pub fn server_info(&self) -> &InitializeResult {
        &self.inner.server_info
    }

    /// Returns `true` when the underlying Unix socket connection has closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    /// Subscribes to socket close state transitions (`false -> true` on EOF or drop).
    #[must_use]
    pub fn subscribe_closed(&self) -> watch::Receiver<bool> {
        self.inner.closed_tx.subscribe()
    }

    /// Subscribes to server-pushed [`RpcNotification`] frames received over this connection.
    #[must_use]
    pub fn subscribe_notifications(&self) -> broadcast::Receiver<RpcNotification> {
        self.inner.notifications_tx.subscribe()
    }

    /// Calls `subscribe` for `topic` (with optional `since_revision` resume cursor).
    pub async fn subscribe(
        &self,
        topic: &str,
        since_revision: Option<u64>,
    ) -> Result<SubscribeResult, ProtocolError> {
        let params = SubscribeParams {
            topic: topic.to_string(),
            since_revision,
        };
        self.call("subscribe", &params).await
    }

    /// Calls `unsubscribe` for `topic`.
    pub async fn unsubscribe(&self, topic: &str) -> Result<SubscribeResult, ProtocolError> {
        let params = SubscribeParams {
            topic: topic.to_string(),
            since_revision: None,
        };
        self.call("unsubscribe", &params).await
    }

    /// Calls `method` with typed `params` and deserializes the typed response `R`.
    pub async fn call<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<R, ProtocolError> {
        let raw_params = serde_json::to_value(params)
            .map_err(|e| ProtocolError::invalid("serialize_params", e.to_string()))?;
        let val = self.call_raw(method, raw_params).await?;
        serde_json::from_value(val)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string()))
    }

    /// Calls `method` with raw JSON params and returns the raw JSON result value.
    pub async fn call_raw(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, ProtocolError> {
        let req = self
            .inner
            .core
            .lock()
            .map_err(|_| {
                ProtocolError::new(ErrorCode::Internal, Some("lock"), "client lock poisoned")
            })?
            .build_raw_request(method, params);
        self.send_raw(req).await
    }

    async fn send_raw(
        &self,
        req: yunta_protocol::rpc::RpcRequest,
    ) -> Result<serde_json::Value, ProtocolError> {
        let mut line = serde_json::to_string(&req)
            .map_err(|e| ProtocolError::invalid("serialize_request", e.to_string()))?;
        line.push('\n');

        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut map = self.inner.pending.lock().map_err(|_| {
                ProtocolError::new(ErrorCode::Internal, Some("lock"), "pending lock poisoned")
            })?;
            // Check `closed` inside the `pending` lock so `fail_all_pending` cannot
            // drain the map before this entry is inserted (eliminating hang races).
            if self.inner.closed.load(Ordering::SeqCst) {
                return Err(ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("daemon_closed"),
                    "daemon connection is closed",
                ));
            }
            map.insert(req.id.clone(), resp_tx);
        }

        if self.inner.write_tx.send(line).is_err() {
            if let Ok(mut map) = self.inner.pending.lock() {
                map.remove(&req.id);
            }
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("daemon_closed"),
                "daemon writer task is closed",
            ));
        }

        let resp = resp_rx.await.map_err(|_| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("daemon_disconnected"),
                "daemon closed connection before replying",
            )
        })?;
        ClientCore::unwrap_response(resp)
    }
}

#[cfg(unix)]
fn fail_all_pending(pending: &Mutex<HashMap<RpcId, oneshot::Sender<RpcResponse>>>, message: &str) {
    let entries: Vec<(RpcId, oneshot::Sender<RpcResponse>)> = pending
        .lock()
        .map(|mut map| map.drain().collect())
        .unwrap_or_default();
    for (id, tx) in entries {
        // best-effort: notify all waiting callers that the connection dropped.
        let _ = tx.send(RpcResponse::err(
            id,
            ProtocolError::new(ErrorCode::Unavailable, Some("daemon_disconnected"), message),
        ));
    }
}

/// Default local daemon Unix socket path (`$YUNTA_SOCKET`, else `~/.yunta/daemon.sock`).
#[cfg(unix)]
#[must_use]
pub fn default_socket_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("YUNTA_SOCKET") {
        if !explicit.is_empty() {
            return PathBuf::from(explicit);
        }
    }
    if let Some(dirs) = directories::BaseDirs::new() {
        return dirs.home_dir().join(".yunta").join("daemon.sock");
    }
    std::env::temp_dir().join("yunta-daemon.sock")
}

/// Returns `true` when `err` represents a transport drop safe to reconnect and retry for `method`.
///
/// Requests that failed before leaving the client process (`daemon_closed`) are safe to retry once
/// for any method. Drops after transmission (`daemon_disconnected`) are retried strictly for
/// read-only methods so non-idempotent mutations (`run.start`, `decision.resolve`, `run.grant`,
/// etc.) are never duplicated.
#[cfg(unix)]
#[must_use]
pub fn should_retry_on_reconnect(method: Method, err: &ProtocolError) -> bool {
    if err.code != ErrorCode::Unavailable {
        return false;
    }
    match err.rule.as_deref() {
        Some("daemon_closed") => true,
        Some("daemon_disconnected") => is_read_only_method(method),
        _ => false,
    }
}

/// Returns `true` when `method` is strictly read-only and idempotent to replay on reconnect.
#[cfg(unix)]
#[must_use]
pub const fn is_read_only_method(method: Method) -> bool {
    matches!(
        method,
        Method::RunPreflight
            | Method::RunGet
            | Method::RunList
            | Method::RunEvents
            | Method::RunReceipt
            | Method::RunStats
            | Method::RunVerify
            | Method::DecisionList
            | Method::DecisionGet
            | Method::WorkflowList
            | Method::WorkflowGet
            | Method::WorkflowCheck
            | Method::WorkflowGraph
            | Method::DocumentShape
            | Method::ProjectList
            | Method::ProjectGet
            | Method::PackList
            | Method::ProviderList
            | Method::ProviderModels
            | Method::ProviderStatus
            | Method::ConfigGet
            | Method::ConfigCheck
            | Method::DaemonStatus
            | Method::DaemonDiagnose
            | Method::TokenList
            | Method::ScheduleList
            | Method::EventsSince
            | Method::WebhookList
            | Method::PolicyStatus
            | Method::AuditExport
            | Method::WorkspacePreview
            | Method::KnowledgeSources
            | Method::KnowledgeResolve
            | Method::KnowledgeSearch
            | Method::KnowledgeGet
            | Method::AdoptionStatus
            | Method::MetricsSummary
            | Method::MetricsFlaky
            | Method::MetricsExport
            | Method::LearningSignals
            | Method::LearningProposals
            | Method::MergeQueueStatus
            | Method::MergeQueueVerify
            | Method::InitiativeCheck
            | Method::InitiativeGet
            | Method::InitiativeList
    )
}

#[cfg(unix)]
fn reap_child_in_background(mut child: std::process::Child) {
    // best-effort: reap exited children on a detached thread so long-lived hosts leave zero zombies.
    let _ = std::thread::Builder::new()
        .name("yunta-child-reaper".to_string())
        .spawn(move || {
            // best-effort: wait solely to reap the OS exit status.
            let _ = child.wait();
        });
}

#[cfg(unix)]
fn resolve_yunta_binary(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Ok(env_bin) = std::env::var("YUNTA_BIN") {
        if !env_bin.is_empty() {
            return PathBuf::from(env_bin);
        }
    }
    if let Ok(cur) = std::env::current_exe() {
        if cur.file_name().and_then(|n| n.to_str()) == Some("yunta") {
            return cur;
        }
        if let Some(dir) = cur.parent() {
            let sibling = dir.join("yunta");
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    PathBuf::from("yunta")
}

#[cfg(unix)]
fn spawn_local_daemon_process(
    exe: &Path,
    socket_path: &Path,
    idle_exit: &str,
) -> std::io::Result<()> {
    let mut cmd = std::process::Command::new(exe);
    cmd.args([
        "daemon",
        "start",
        "--socket",
        &socket_path.to_string_lossy(),
        "--idle-exit",
        idle_exit,
    ])
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null());
    let child = cmd.spawn()?;
    reap_child_in_background(child);
    Ok(())
}

/// Ensures a local Yunta daemon is listening on `socket_path`, probing with a real
/// `UnixStream::connect` and auto-spawning `yunta daemon start --idle-exit <idle_exit>`
/// when unreachable (`NotFound` / `ConnectionRefused`).
///
/// Concurrent auto-starts safely converge on one daemon via `<socket>.lock`, and a single
/// mid-poll retry handles racing a shutting-down daemon that still held the lock briefly.
#[cfg(unix)]
pub async fn ensure_local_daemon_running(
    socket_path: &Path,
    yunta_bin: Option<&Path>,
    idle_exit: &str,
) -> Result<(), ProtocolError> {
    use std::io::ErrorKind;

    match UnixStream::connect(socket_path).await {
        Ok(_) => return Ok(()),
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) => {}
        Err(err) => {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("daemon_unreachable"),
                format!(
                    "cannot connect to daemon at `{}`: {err}",
                    socket_path.display()
                ),
            ));
        }
    }

    let exe = resolve_yunta_binary(yunta_bin);
    spawn_local_daemon_process(&exe, socket_path, idle_exit).map_err(|err| {
        ProtocolError::new(
            ErrorCode::Unavailable,
            Some("daemon_spawn_failed"),
            format!(
                "failed to auto-start `{}` for `{}`: {err}",
                exe.display(),
                socket_path.display()
            ),
        )
    })?;

    for attempt in 0..LOCAL_DAEMON_POLL_ATTEMPTS {
        if UnixStream::connect(socket_path).await.is_ok() {
            return Ok(());
        }
        if attempt == LOCAL_DAEMON_RETRY_ATTEMPT {
            // best-effort: retry once if the first spawn raced a shutting-down daemon's lock.
            let _ = spawn_local_daemon_process(&exe, socket_path, idle_exit);
        }
        tokio::time::sleep(Duration::from_millis(LOCAL_DAEMON_POLL_INTERVAL_MS)).await;
    }

    Err(ProtocolError::new(
        ErrorCode::Unavailable,
        Some("daemon_start_timeout"),
        format!(
            "timed out waiting for local daemon at `{}`",
            socket_path.display()
        ),
    ))
}

#[cfg(unix)]
fn split_shell_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in input.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if !in_single => escaped = true,
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            c if c.is_whitespace() && !in_single && !in_double => {
                if !cur.is_empty() {
                    words.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

/// Splits an `$EDITOR` / `$VISUAL` command string (supporting single/double quotes and escaped
/// spaces) into `(program, argv)` targeting `path` at optional 1-based `line`.
#[cfg(unix)]
#[must_use]
pub fn build_editor_command_args(
    editor: &str,
    path: &Path,
    line: Option<u32>,
) -> Option<(String, Vec<String>)> {
    let mut parts = split_shell_words(editor).into_iter();
    let program = parts.next()?;
    let mut args: Vec<String> = parts.collect();
    let base = Path::new(&program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program.as_str())
        .to_ascii_lowercase();
    let path_str = path.to_string_lossy().to_string();
    match (base.as_str(), line) {
        ("code" | "code-insiders" | "cursor" | "codium", Some(ln)) => {
            args.push("--goto".to_string());
            args.push(format!("{path_str}:{ln}"));
        }
        ("zed" | "subl" | "sublime_text" | "hx" | "helix", Some(ln)) => {
            args.push(format!("{path_str}:{ln}"));
        }
        ("vim" | "nvim" | "vi" | "nano" | "emacs" | "emacsclient" | "kak", Some(ln)) => {
            args.push(format!("+{ln}"));
            args.push("--".to_string());
            args.push(path_str);
        }
        ("vim" | "nvim" | "vi" | "nano" | "emacs" | "emacsclient" | "kak", None) => {
            args.push("--".to_string());
            args.push(path_str);
        }
        _ => {
            args.push(path_str);
        }
    }
    Some((program, args))
}

/// Opens an existing local file or worktree directory `path` (at optional `line` for files) in
/// the user's `$VISUAL` / `$EDITOR` (falling back to the OS opener `open` on macOS or `xdg-open`
/// on Linux).
///
/// Canonicalizes `path` before invoking the editor so the resolved path is guaranteed absolute
/// (starting with `/`, preventing leading-`-` flag injection) and reaps the child process in the
/// background so zero zombie processes accumulate.
#[cfg(unix)]
pub fn open_in_local_editor(path: &Path, line: Option<u32>) -> Result<String, ProtocolError> {
    if !path.exists() {
        return Err(ProtocolError::not_found(
            "file",
            path.to_string_lossy().as_ref(),
        ));
    }
    let canonical = std::fs::canonicalize(path).map_err(|err| {
        ProtocolError::new(
            ErrorCode::Invalid,
            Some("invalid_local_path"),
            format!("cannot resolve `{}`: {err}", path.display()),
        )
    })?;
    let effective_line = if canonical.is_file() { line } else { None };
    let configured = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
    let (program, args) = if let Some(ed) = configured {
        build_editor_command_args(&ed, &canonical, effective_line).ok_or_else(|| {
            ProtocolError::invalid("editor_config", "configured $EDITOR command is empty")
        })?
    } else {
        #[cfg(target_os = "macos")]
        let fallback = "open";
        #[cfg(not(target_os = "macos"))]
        let fallback = "xdg-open";
        (
            fallback.to_string(),
            vec![canonical.to_string_lossy().to_string()],
        )
    };
    let mut cmd = std::process::Command::new(&program);
    cmd.args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let child = cmd.spawn().map_err(|err| {
        ProtocolError::new(
            ErrorCode::Unavailable,
            Some("editor_launch_failed"),
            format!(
                "failed to launch `{program}` for `{}`: {err}",
                canonical.display()
            ),
        )
    })?;
    reap_child_in_background(child);
    Ok(format!("Opened {} in {program}", canonical.display()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn build_editor_command_args_formats_line_flags_quotes_and_option_terminator() {
        let p = Path::new("/tmp/src/lib.rs");
        assert_eq!(
            build_editor_command_args("code --reuse-window", p, Some(42)),
            Some((
                "code".into(),
                vec![
                    "--reuse-window".into(),
                    "--goto".into(),
                    "/tmp/src/lib.rs:42".into()
                ]
            ))
        );
        assert_eq!(
            build_editor_command_args(
                "\"/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code\" -w",
                p,
                Some(7)
            ),
            Some((
                "/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code".into(),
                vec!["-w".into(), "--goto".into(), "/tmp/src/lib.rs:7".into()]
            ))
        );
        assert_eq!(
            build_editor_command_args("zed", p, Some(15)),
            Some(("zed".into(), vec!["/tmp/src/lib.rs:15".into()]))
        );
        assert_eq!(
            build_editor_command_args("nvim", p, Some(9)),
            Some((
                "nvim".into(),
                vec!["+9".into(), "--".into(), "/tmp/src/lib.rs".into()]
            ))
        );
        assert_eq!(
            build_editor_command_args("vim", p, None),
            Some(("vim".into(), vec!["--".into(), "/tmp/src/lib.rs".into()]))
        );
        assert_eq!(
            build_editor_command_args("my-editor", p, Some(9)),
            Some(("my-editor".into(), vec!["/tmp/src/lib.rs".into()]))
        );
        assert_eq!(build_editor_command_args("   ", p, None), None);
    }

    #[test]
    fn open_in_local_editor_rejects_missing_file_and_canonicalizes_leading_dash_names() {
        let err = open_in_local_editor(Path::new("/nonexistent/yunta/file.rs"), Some(1))
            .expect_err("missing file must fail");
        assert_eq!(err.code, ErrorCode::NotFound);

        let dir = std::env::temp_dir().join(format!("yunta-ed-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let tricky = dir.join("-c!echo");
        std::fs::write(&tricky, "hello").expect("write tricky file");
        let canon = std::fs::canonicalize(&tricky).expect("canonicalize tricky file");
        assert!(
            canon.to_string_lossy().starts_with('/'),
            "canonical path must be absolute and never start with `-`: {}",
            canon.display()
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn should_retry_on_reconnect_blocks_non_idempotent_disconnect_retries() {
        let closed = ProtocolError::new(ErrorCode::Unavailable, Some("daemon_closed"), "closed");
        let disconnected = ProtocolError::new(
            ErrorCode::Unavailable,
            Some("daemon_disconnected"),
            "disconnected",
        );
        assert!(should_retry_on_reconnect(Method::RunStart, &closed));
        assert!(!should_retry_on_reconnect(Method::RunStart, &disconnected));
        assert!(!should_retry_on_reconnect(
            Method::DecisionResolve,
            &disconnected
        ));
        assert!(!should_retry_on_reconnect(Method::RunGrant, &disconnected));
        assert!(should_retry_on_reconnect(Method::RunList, &disconnected));
        assert!(should_retry_on_reconnect(
            Method::WorkflowList,
            &disconnected
        ));
    }
}
