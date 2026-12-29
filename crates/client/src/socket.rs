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
use serde::{de::DeserializeOwned, Deserialize, Serialize};
#[cfg(unix)]
use tokio::io::AsyncWriteExt;
#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(unix)]
use tokio::sync::{broadcast, mpsc, oneshot, watch, Notify};
#[cfg(unix)]
use tokio_util::codec::{FramedRead, LinesCodec};
#[cfg(unix)]
use yunta_protocol::error::{rule, ErrorCode, ProtocolError};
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

/// Interval in milliseconds between socket-connect polls during local daemon auto-start.
#[cfg(unix)]
const LOCAL_DAEMON_POLL_INTERVAL_MS: u64 = 50;

/// Maximum poll iterations waiting for a stopping local daemon to release `<socket>.lock`
/// (`400 * 50 ms = 20 s`). One that stops gives its runs 5 s and its rounds, what it was asked,
/// its forge and the containers of its runs a few seconds more.
#[cfg(unix)]
const DAEMON_STOP_POLL_ATTEMPTS: usize = 400;

/// Interval in milliseconds between stop-wait polls for a local daemon.
#[cfg(unix)]
const DAEMON_STOP_POLL_MS: u64 = 50;

/// Maximum byte window read from the tail of a daemon startup log on failure (`4 KiB`).
#[cfg(unix)]
const MAX_STARTUP_LOG_TAIL_BYTES: usize = 4096;

/// Maximum trailing non-empty lines included from a daemon startup log on failure.
#[cfg(unix)]
const MAX_STARTUP_LOG_TAIL_LINES: usize = 6;

/// Maximum character length of a formatted startup log tail in an error fix message.
#[cfg(unix)]
const MAX_STARTUP_LOG_TAIL_CHARS: usize = 400;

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
        Self::connect_with_project_root(socket_path, client_name, client_version, surface, None)
            .await
    }

    /// Connects to `socket_path` and completes the `initialize` handshake with an optional
    /// local `project_root` (ignoring `/` so Finder/Dock launches never pin to filesystem root).
    pub async fn connect_with_project_root(
        socket_path: &Path,
        client_name: &str,
        client_version: &str,
        surface: yunta_protocol::views::RunViewSurface,
        project_root: Option<&Path>,
    ) -> Result<Self, ProtocolError> {
        let stream = UnixStream::connect(socket_path)
            .await
            .map_err(|e| classify_socket_connect_error(socket_path, e))?;
        Self::connect_stream_with_project_root(
            stream,
            client_name,
            client_version,
            surface,
            project_root,
        )
        .await
    }

    /// Completes the `initialize` handshake directly over an already-connected `UnixStream`
    /// without opening a second probe connection.
    pub async fn connect_stream(
        stream: UnixStream,
        client_name: &str,
        client_version: &str,
        surface: yunta_protocol::views::RunViewSurface,
    ) -> Result<Self, ProtocolError> {
        Self::connect_stream_with_project_root(stream, client_name, client_version, surface, None)
            .await
    }

    /// Completes the `initialize` handshake over `stream`, advertising an optional local
    /// `project_root` (suppressing `/` so Finder/Dock launches never send filesystem root).
    pub async fn connect_stream_with_project_root(
        stream: UnixStream,
        client_name: &str,
        client_version: &str,
        surface: yunta_protocol::views::RunViewSurface,
        project_root: Option<&Path>,
    ) -> Result<Self, ProtocolError> {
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
            fail_all_pending(
                &pending_writer,
                "Local daemon socket write failed before a reply was received.",
            );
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
                    // A malformed reply cannot be matched to a caller. Release all waiters.
                    Ok(RpcFrame::Request(_)) | Err(_) => break,
                }
            }
            closed_reader.store(true, Ordering::SeqCst);
            // best-effort: broadcast socket close to lifecycle watchers immediately on EOF.
            let _ = closed_tx_reader.send(true);
            fail_all_pending(
                &pending_reader,
                "Local daemon closed the connection before replying.",
            );
            notify_reader.notify_one();
        });

        let wire_project_root = project_root
            .and_then(local_project_root_from_cwd)
            .map(|p| p.display().to_string());
        let mut core = ClientCore::new(client_name, client_version, surface)
            .with_project_root(wire_project_root);
        let init_req = core.build_initialize()?;
        let placeholder_info = InitializeResult {
            supports_criterion_scopes: false,
            protocol_version: yunta_protocol::methods::PROTOCOL_VERSION,
            server_version: String::new(),
            capabilities: Vec::new(),
            actor_id: String::new(),
            role: yunta_protocol::methods::Role::Admin,
            build_id: None,
            exe_path: None,
            exe_fingerprint: None,
            maintenance_reason: None,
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
        let parsed: InitializeResult = serde_json::from_value(init_resp).map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("invalid_initialize_response"),
                "Local daemon returned an invalid initialize response.",
            )
            .with_fix("Restart the local daemon with `yunta daemon restart` or run `yunta doctor`.")
        })?;
        // Rebuild inner with the parsed handshake result cleanly (single owner before returning).
        let mut inner = Arc::try_unwrap(client.inner).map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("socket_client_init"),
                "Failed to initialize the local socket client.",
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
        let raw_params = serde_json::to_value(params).map_err(|_| {
            ProtocolError::invalid(
                "serialize_params",
                "Failed to encode RPC request parameters.",
            )
        })?;
        let val = self.call_raw(method, raw_params).await?;
        serde_json::from_value(val).map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("decode"),
                "Local daemon returned a response with an unexpected shape.",
            )
            .with_fix("Ensure the CLI and local daemon match (`yunta daemon restart`).")
        })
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
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some(rule::INTERNAL),
                    "Local client state became unavailable after an unexpected internal failure.",
                )
                .with_fix("Retry the command or reconnect to the local daemon.")
            })?
            .build_raw_request(method, params);
        self.send_raw(req).await
    }

    async fn send_raw(
        &self,
        req: yunta_protocol::rpc::RpcRequest,
    ) -> Result<serde_json::Value, ProtocolError> {
        let mut line = serde_json::to_string(&req).map_err(|_| {
            ProtocolError::invalid("serialize_request", "Failed to encode JSON-RPC request.")
        })?;
        line.push('\n');

        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut map = self.inner.pending.lock().map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some(rule::INTERNAL),
                    "Local client request tracker became unavailable after an unexpected internal failure.",
                )
                .with_fix("Retry the command or reconnect to the local daemon.")
            })?;
            // Check `closed` inside the `pending` lock so `fail_all_pending` cannot
            // drain the map before this entry is inserted (eliminating hang races).
            if self.inner.closed.load(Ordering::SeqCst) {
                return Err(ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some(rule::DAEMON_CLOSED),
                    "Local daemon connection is already closed.",
                )
                .with_fix("Reconnect to the local daemon and retry."));
            }
            map.insert(req.id.clone(), resp_tx);
        }

        if self.inner.write_tx.send(line).is_err() {
            if let Ok(mut map) = self.inner.pending.lock() {
                map.remove(&req.id);
            }
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::DAEMON_CLOSED),
                "Local daemon connection closed before sending the request.",
            )
            .with_fix("Reconnect to the local daemon and retry."));
        }

        let resp = resp_rx.await.map_err(|_| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::DAEMON_DISCONNECTED),
                "Local daemon closed the connection before replying.",
            )
            .with_fix("Check run status before retrying if you started or modified a run.")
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
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::DAEMON_DISCONNECTED),
                message,
            )
            .with_fix("Check run status before retrying if you started or modified a run."),
        ));
    }
}

/// Resolves the canonical local project root for `cwd` by walking ancestors to the nearest
/// `.git` directory or git worktree file, falling back to canonicalized `cwd` outside git.
#[cfg(unix)]
#[must_use]
pub fn resolve_local_project_root(cwd: &Path) -> PathBuf {
    let canonical = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    for ancestor in canonical.ancestors() {
        if std::fs::symlink_metadata(ancestor.join(".git")).is_ok() {
            return ancestor.to_path_buf();
        }
    }
    canonical
}

/// Resolves the local project root to advertise over Unix socket `initialize` from `cwd`,
/// returning `None` when `cwd` resolves to filesystem root `/` (such as macOS Finder/Dock launch).
#[cfg(unix)]
#[must_use]
pub fn local_project_root_from_cwd(cwd: &Path) -> Option<PathBuf> {
    let resolved = resolve_local_project_root(cwd);
    if resolved == Path::new("/") {
        None
    } else {
        Some(resolved)
    }
}

/// Returns `true` when `path` (or its resolved git repository root) is filesystem root `/` or
/// the user's home directory, making it unsafe as an implicit `project.init` root even when
/// `$HOME/.git` exists for a dotfiles repository.
#[cfg(unix)]
#[must_use]
pub fn is_unsafe_implicit_project_root(path: &Path) -> bool {
    let resolved = resolve_local_project_root(path);
    let canonical = std::fs::canonicalize(&resolved).unwrap_or(resolved);
    if canonical == Path::new("/") {
        return true;
    }
    let home_from_env = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p));
    if home_from_env.as_deref() == Some(canonical.as_path()) {
        return true;
    }
    let home_from_dirs = directories::BaseDirs::new()
        .map(|d| d.home_dir().to_path_buf())
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p));
    home_from_dirs.as_deref() == Some(canonical.as_path())
}

/// Default local daemon Unix socket path (`$YUNTA_SOCKET`, else `$YUNTA_HOME/daemon.sock`, else `~/.yunta/daemon.sock`).
#[cfg(unix)]
#[must_use]
pub fn default_socket_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("YUNTA_SOCKET") {
        if !explicit.is_empty() {
            return PathBuf::from(explicit);
        }
    }
    if let Ok(yunta_home) = std::env::var("YUNTA_HOME") {
        let trimmed = yunta_home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("daemon.sock");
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
            | Method::RunThread
            | Method::RunVoice
            | Method::RunPlan
            | Method::RunChanges
            | Method::SideChatGet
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
            | Method::ConfigEdit
            | Method::ConfigCheck
            | Method::DaemonStatus
            | Method::DaemonDiagnose
            | Method::MigrationPlan
            | Method::TokenList
            | Method::ScheduleList
            | Method::EventsSince
            | Method::WebhookList
            | Method::BridgeList
            | Method::IdentityList
            | Method::PolicyStatus
            | Method::AuditExport
            | Method::WorkspacePreview
            | Method::WorkspaceWorkflows
            | Method::WorkDiagnose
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

/// Computes a symlink-following filesystem metadata fingerprint (`fp:<len>:<mtime_sec>:<mtime_nsec>:<dev>:<ino>`)
/// for a binary path after stripping any Linux `" (deleted)"` suffix.
#[cfg(unix)]
#[must_use]
pub fn compute_exe_fingerprint(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let stripped = crate::strip_deleted_exe_suffix(path);
    let meta = std::fs::metadata(stripped).ok()?;
    Some(format!(
        "fp:{}:{}:{}:{}:{}",
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.dev(),
        meta.ino()
    ))
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
}

#[cfg(unix)]
fn is_bare_filename(path: &Path) -> bool {
    let mut comps = path.components();
    matches!(comps.next(), Some(std::path::Component::Normal(_))) && comps.next().is_none()
}

#[cfg(unix)]
fn resolve_bare_in_path(name: &Path) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn probe_standard_yunta_dirs() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            let candidate = PathBuf::from(home).join(".local/bin/yunta");
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    for dir in ["/opt/homebrew/bin/yunta", "/usr/local/bin/yunta"] {
        let candidate = Path::new(dir);
        if is_executable_file(candidate) {
            return Some(candidate.to_path_buf());
        }
    }
    None
}

#[cfg(unix)]
fn resolve_explicit_or_env_binary(raw: &Path) -> PathBuf {
    let stripped = crate::strip_deleted_exe_suffix(raw);
    if is_bare_filename(&stripped) {
        if let Some(found) = resolve_bare_in_path(&stripped) {
            return found;
        }
        if stripped == Path::new("yunta") {
            return probe_standard_yunta_dirs().unwrap_or_else(|| PathBuf::from("yunta"));
        }
    }
    stripped
}

/// Resolves the `yunta` executable path for local daemon identity comparison and auto-spawning.
///
/// Resolution order: explicit path -> `YUNTA_BIN` -> current executable (or sibling `yunta`) ->
/// `$PATH` -> standard user/package install directories (`$HOME/.local/bin`, `/opt/homebrew/bin`,
/// `/usr/local/bin`) for bare `"yunta"` -> fallback `"yunta"`.
#[cfg(unix)]
#[must_use]
pub fn resolve_yunta_binary(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return resolve_explicit_or_env_binary(p);
    }
    if let Ok(env_bin) = std::env::var("YUNTA_BIN") {
        let trimmed = env_bin.trim();
        if !trimmed.is_empty() {
            return resolve_explicit_or_env_binary(Path::new(trimmed));
        }
    }
    if let Ok(cur) = std::env::current_exe() {
        let stripped = crate::strip_deleted_exe_suffix(&cur);
        if stripped.file_name().and_then(|n| n.to_str()) == Some("yunta") {
            return stripped;
        }
        if let Some(dir) = stripped.parent() {
            let sibling = dir.join("yunta");
            if is_executable_file(&sibling) {
                return sibling;
            }
        }
    }
    if let Some(found) = resolve_bare_in_path(Path::new("yunta")) {
        return found;
    }
    if let Some(found) = probe_standard_yunta_dirs() {
        return found;
    }
    PathBuf::from("yunta")
}

/// Derives `<socket>.lock` beside `socket_path`.
#[cfg(unix)]
#[must_use]
pub fn daemon_lock_path_for(socket_path: &Path) -> PathBuf {
    let mut os = socket_path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

/// Derives `<socket>.spawn.lock` beside `socket_path` to serialize concurrent cold auto-starts.
#[cfg(unix)]
fn daemon_spawn_lock_path_for(socket_path: &Path) -> PathBuf {
    let mut os = socket_path.as_os_str().to_os_string();
    os.push(".spawn.lock");
    PathBuf::from(os)
}

#[cfg(unix)]
struct SpawnLockGuard {
    file: std::fs::File,
}

#[cfg(unix)]
impl Drop for SpawnLockGuard {
    fn drop(&mut self) {
        // Explicitly unlock the open file description before closing the descriptor so a
        // concurrently forked child awaiting `exec` cannot keep `<socket>.spawn.lock` held.
        // best-effort: release kernel advisory lock immediately on drop.
        let _ = self.file.unlock();
    }
}

#[cfg(unix)]
struct ReapOnDrop(Option<std::process::Child>);

#[cfg(unix)]
impl Drop for ReapOnDrop {
    fn drop(&mut self) {
        if let Some(child) = self.0.take() {
            reap_child_in_background(child);
        }
    }
}

#[cfg(unix)]
enum SpawnLockAttempt {
    Acquired(SpawnLockGuard),
    Busy,
    Unavailable,
}

/// Attempts a non-blocking exclusive kernel lock on `<socket>.spawn.lock` (`0600`) so only one
/// concurrent cold-start client spawns `yunta daemon start` while peers wait for it to bind.
#[cfg(unix)]
fn try_acquire_spawn_lock(socket_path: &Path) -> SpawnLockAttempt {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;

    let lock_path = daemon_spawn_lock_path_for(socket_path);
    if let Some(parent) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if std::fs::create_dir_all(parent).is_err() {
            return SpawnLockAttempt::Unavailable;
        }
    }
    let Ok(file) = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&lock_path)
    else {
        return SpawnLockAttempt::Unavailable;
    };
    match file.try_lock() {
        Ok(()) => SpawnLockAttempt::Acquired(SpawnLockGuard { file }),
        Err(std::fs::TryLockError::WouldBlock) => SpawnLockAttempt::Busy,
        Err(std::fs::TryLockError::Error(_)) => SpawnLockAttempt::Unavailable,
    }
}

/// Reads the PID recorded in `<socket>.lock`, if the file exists and holds valid JSON metadata.
#[cfg(unix)]
#[must_use]
pub fn read_local_daemon_lock_pid(socket_path: &Path) -> Option<u32> {
    #[derive(Deserialize)]
    struct LockPid {
        pid: u32,
    }
    let raw = std::fs::read_to_string(daemon_lock_path_for(socket_path)).ok()?;
    serde_json::from_str::<LockPid>(raw.trim())
        .ok()
        .map(|m| m.pid)
}

/// Probes whether another process currently holds the exclusive kernel lock on `<socket>.lock`.
#[cfg(unix)]
#[must_use]
pub fn is_local_daemon_lock_held(socket_path: &Path) -> bool {
    let lock_path = daemon_lock_path_for(socket_path);
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
    else {
        return false;
    };
    matches!(
        file.try_lock_shared(),
        Err(std::fs::TryLockError::WouldBlock)
    )
}

#[cfg(unix)]
fn sync_path_exists(path: &Path) -> bool {
    path.exists()
}

/// Outcome of waiting for a stopping local daemon to exit or be replaced by an OS supervisor.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonStopWait {
    /// Previous daemon released `<socket>.lock` and closed its socket cleanly.
    Stopped,
    /// A supervisor (`launchd` `KeepAlive` / `systemd` `Restart=always`) already replaced
    /// `<socket>.lock` with a new PID different from `previous_pid`.
    RespawnedBySupervisor { new_pid: u32 },
    /// Timed out waiting for stop or supervisor replacement (or aborted by caller).
    TimedOut,
}

/// Waits for a local daemon on `socket_path` to release `<socket>.lock` and close its socket,
/// or for an OS service supervisor to replace `<socket>.lock` with a new PID.
#[cfg(unix)]
pub async fn wait_for_local_daemon_stop(
    socket_path: &Path,
    previous_pid: Option<u32>,
    should_abort: impl Fn() -> bool,
) -> DaemonStopWait {
    for _ in 0..DAEMON_STOP_POLL_ATTEMPTS {
        if should_abort() {
            return DaemonStopWait::TimedOut;
        }
        let current_pid = read_local_daemon_lock_pid(socket_path);
        if let (Some(old_pid), Some(new_pid)) = (previous_pid, current_pid) {
            if new_pid != old_pid && is_local_daemon_lock_held(socket_path) {
                return DaemonStopWait::RespawnedBySupervisor { new_pid };
            }
        }
        if !is_local_daemon_lock_held(socket_path)
            && UnixStream::connect(socket_path).await.is_err()
        {
            return DaemonStopWait::Stopped;
        }
        tokio::time::sleep(Duration::from_millis(DAEMON_STOP_POLL_MS)).await;
    }
    DaemonStopWait::TimedOut
}

#[cfg(unix)]
fn safe_daemon_spawn_dir(preferred: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = preferred {
        let resolved = resolve_local_project_root(dir);
        if resolved != Path::new("/") && resolved.is_dir() {
            return Some(resolved);
        }
    }
    let cwd_is_root = std::env::current_dir()
        .ok()
        .is_some_and(|cwd| cwd == Path::new("/"));
    if cwd_is_root {
        if let Some(home) = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_dir() && p != Path::new("/"))
        {
            return Some(home);
        }
        if let Some(home) = directories::BaseDirs::new()
            .map(|d| d.home_dir().to_path_buf())
            .filter(|p| p.is_dir() && p != Path::new("/"))
        {
            return Some(home);
        }
    }
    None
}

/// Derives `<socket>.start.log` beside `socket_path` for detached auto-start diagnostics.
#[cfg(unix)]
fn daemon_start_log_path_for(socket_path: &Path) -> PathBuf {
    let mut os = socket_path.as_os_str().to_os_string();
    os.push(".start.log");
    PathBuf::from(os)
}

#[cfg(unix)]
fn open_startup_log_stdio(log_path: &Path) -> std::process::Stdio {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;

    if let Some(parent) = log_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if std::fs::create_dir_all(parent).is_err() {
            return std::process::Stdio::null();
        }
    }
    match OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(log_path)
    {
        Ok(file) => std::process::Stdio::from(file),
        Err(_) => std::process::Stdio::null(),
    }
}

#[cfg(unix)]
fn classify_socket_connect_error(socket_path: &Path, err: std::io::Error) -> ProtocolError {
    use std::io::ErrorKind;

    match err.kind() {
        ErrorKind::NotFound => ProtocolError::new(
            ErrorCode::Unavailable,
            Some(rule::DAEMON_UNREACHABLE),
            "Local daemon is not running.",
        )
        .with_fix(format!(
            "Start it with `yunta daemon start` or check socket `{}`.",
            socket_path.display()
        )),
        ErrorKind::PermissionDenied => ProtocolError::new(
            ErrorCode::Forbidden,
            Some(rule::DAEMON_PERMISSION_DENIED),
            format!(
                "Permission denied connecting to local daemon socket `{}`.",
                socket_path.display()
            ),
        )
        .with_fix(
            "Check ownership and permissions on your Yunta socket directory or run `yunta doctor`.",
        ),
        ErrorKind::ConnectionRefused => {
            if is_local_daemon_lock_held(socket_path) {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some(rule::DAEMON_UNREACHABLE),
                    "Local daemon is busy or still starting and refused the socket connection.",
                )
                .with_fix(
                    "Retry in a moment, or run `yunta doctor` if the daemon stays unreachable.",
                )
            } else {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some(rule::DAEMON_STALE_SOCKET),
                    format!(
                        "Local daemon socket `{}` is stale and no daemon is listening.",
                        socket_path.display()
                    ),
                )
                .with_fix("Run `yunta daemon start` or `yunta doctor` to clean up and restart the daemon.")
            }
        }
        kind => ProtocolError::new(
            ErrorCode::Unavailable,
            Some(rule::DAEMON_UNREACHABLE),
            format!(
                "Cannot connect to local daemon at `{}` ({}).",
                socket_path.display(),
                crate::io_kind_description(kind)
            ),
        )
        .with_fix("Run `yunta daemon start` or `yunta doctor`."),
    }
}

#[cfg(unix)]
fn classify_spawn_error(exe: &Path, err: std::io::Error) -> ProtocolError {
    use std::io::ErrorKind;

    let problem = match err.kind() {
        ErrorKind::NotFound => format!(
            "Could not find `yunta` executable `{}` to start local daemon.",
            exe.display()
        ),
        ErrorKind::PermissionDenied => format!(
            "Permission denied launching `{}` to start local daemon.",
            exe.display()
        ),
        kind => format!(
            "Failed to launch `{}` to start local daemon ({}).",
            exe.display(),
            crate::io_kind_description(kind)
        ),
    };
    ProtocolError::new(
        ErrorCode::Unavailable,
        Some(rule::DAEMON_SPAWN_FAILED),
        problem,
    )
    .with_fix(
        "Verify `yunta` is installed and on PATH (or set `YUNTA_BIN`), or run `yunta doctor`.",
    )
}

#[cfg(unix)]
fn connect_aborted_error() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Unavailable,
        Some(rule::DAEMON_CONNECT_ABORTED),
        "Local daemon connection was canceled.",
    )
}

#[cfg(unix)]
fn sanitize_log_tail(raw: &str) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    for line in raw.lines() {
        let cleaned: String = line
            .chars()
            .filter(|c| !c.is_control() || *c == ' ' || *c == '\t')
            .collect();
        let trimmed = cleaned.trim();
        if !trimmed.is_empty() {
            lines.push(trimmed.to_string());
        }
    }
    if lines.is_empty() {
        return None;
    }
    let start = lines.len().saturating_sub(MAX_STARTUP_LOG_TAIL_LINES);
    let joined = lines.get(start..).unwrap_or_default().join(" | ");
    if joined.chars().count() <= MAX_STARTUP_LOG_TAIL_CHARS {
        return Some(joined);
    }
    let mut end_byte = 0usize;
    for (idx, (byte_idx, ch)) in joined.char_indices().enumerate() {
        if idx >= MAX_STARTUP_LOG_TAIL_CHARS.saturating_sub(3) {
            break;
        }
        end_byte = byte_idx + ch.len_utf8();
    }
    let prefix = joined.get(..end_byte).unwrap_or("");
    Some(format!("{prefix}..."))
}

#[cfg(unix)]
fn read_bounded_log_tail(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    if file_len == 0 {
        return None;
    }
    let window = u64::try_from(MAX_STARTUP_LOG_TAIL_BYTES).unwrap_or(u64::MAX);
    let start_offset = file_len.saturating_sub(window);
    if start_offset > 0 && file.seek(SeekFrom::Start(start_offset)).is_err() {
        return None;
    }
    let mut bytes = Vec::with_capacity(
        usize::try_from(file_len.saturating_sub(start_offset))
            .unwrap_or(MAX_STARTUP_LOG_TAIL_BYTES),
    );
    if file.take(window).read_to_end(&mut bytes).is_err() {
        return None;
    }
    let slice = if start_offset > 0 {
        match bytes.iter().position(|&b| b == b'\n') {
            Some(nl) => bytes.get(nl + 1..).unwrap_or(&[]),
            None => &bytes,
        }
    } else {
        &bytes
    };
    let text = String::from_utf8_lossy(slice);
    sanitize_log_tail(&text)
}

#[cfg(unix)]
fn latest_rolling_daemon_log(log_dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(log_dir).ok()?;
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("daemon.log"))
        })
        .collect();
    files.sort();
    files.pop()
}

#[cfg(unix)]
fn matching_data_log_dir(socket_path: &Path) -> Option<PathBuf> {
    if let Ok(yunta_home) = std::env::var("YUNTA_HOME") {
        let trimmed = yunta_home.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("data").join("logs"));
        }
    }
    let default_sock = default_socket_path();
    if socket_path == default_sock {
        if let Some(dirs) = directories::BaseDirs::new() {
            return Some(dirs.home_dir().join(".yunta").join("data").join("logs"));
        }
    }
    None
}

#[cfg(unix)]
fn find_startup_log_tail(socket_path: &Path) -> Option<(PathBuf, String)> {
    let start_log = daemon_start_log_path_for(socket_path);
    if let Some(tail) = read_bounded_log_tail(&start_log) {
        return Some((start_log, tail));
    }
    if let Some(log_dir) = matching_data_log_dir(socket_path) {
        if let Some(latest) = latest_rolling_daemon_log(&log_dir) {
            if let Some(tail) = read_bounded_log_tail(&latest) {
                return Some((latest, tail));
            }
        }
    }
    None
}

#[cfg(unix)]
fn startup_diagnostic_fix(socket_path: &Path, suffix: &str) -> String {
    if let Some((log_path, tail)) = find_startup_log_tail(socket_path) {
        format!(
            "Recent daemon log (`{}`): {tail}. {suffix}",
            log_path.display()
        )
    } else if let Some(log_dir) = matching_data_log_dir(socket_path) {
        format!(
            "{suffix} Check daemon logs in `{}` or `{}`.",
            log_dir.display(),
            daemon_start_log_path_for(socket_path).display()
        )
    } else {
        format!(
            "{suffix} Check `{}` for startup output.",
            daemon_start_log_path_for(socket_path).display()
        )
    }
}

#[cfg(unix)]
fn early_exit_error(socket_path: &Path, status: std::process::ExitStatus) -> ProtocolError {
    let problem = match status.code() {
        Some(code) => format!("Local daemon exited with status {code} before opening its socket."),
        None => "Local daemon terminated before opening its socket.".to_string(),
    };
    ProtocolError::new(
        ErrorCode::Unavailable,
        Some(rule::DAEMON_SPAWN_FAILED),
        problem,
    )
    .with_fix(startup_diagnostic_fix(
        socket_path,
        "Run `yunta doctor` to diagnose startup failures.",
    ))
}

#[cfg(unix)]
fn start_timeout_error(socket_path: &Path) -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Unavailable,
        Some(rule::DAEMON_START_TIMEOUT),
        "Timed out waiting for the local daemon to start.",
    )
    .with_fix(startup_diagnostic_fix(
        socket_path,
        "Run `yunta doctor` if the daemon fails to start.",
    ))
}

#[cfg(unix)]
fn spawn_local_daemon_process(
    exe: &Path,
    socket_path: &Path,
    idle_exit: &str,
    working_dir: Option<&Path>,
) -> std::io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;

    let start_log = daemon_start_log_path_for(socket_path);
    let stderr_stdio = open_startup_log_stdio(&start_log);
    let mut cmd = std::process::Command::new(exe);
    // A group of its own: the terminal sends Ctrl+C, Ctrl+Z and its hangup to the group of the
    // command that spawned the daemon, and they end or stop that command, not the daemon and
    // the runs it drives for every client.
    cmd.process_group(0);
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
    .stderr(stderr_stdio);
    if let Some(dir) = safe_daemon_spawn_dir(working_dir) {
        cmd.current_dir(dir);
    }
    cmd.spawn()
}

/// Connects directly to `socket_path`, returning the connected [`UnixStream`] without opening
/// any extra probe connection. When unreachable and `auto_start` is enabled, serializes
/// concurrent cold auto-starts via `<socket>.spawn.lock` and guards against spawning duplicates
/// while `<socket>.lock` is already held (or `spawn_allowed == false`), polling across the
/// startup budget or spawning `yunta daemon start --idle-exit <idle_exit>`.
#[cfg(unix)]
pub async fn connect_or_spawn_local_stream(
    socket_path: &Path,
    yunta_bin: Option<&Path>,
    idle_exit: &str,
    auto_start: bool,
    spawn_allowed: bool,
    should_abort: impl Fn() -> bool,
) -> Result<UnixStream, ProtocolError> {
    connect_or_spawn_local_stream_in_dir(
        socket_path,
        yunta_bin,
        idle_exit,
        auto_start,
        spawn_allowed,
        None,
        should_abort,
    )
    .await
}

#[cfg(unix)]
async fn connect_or_spawn_local_stream_in_dir(
    socket_path: &Path,
    yunta_bin: Option<&Path>,
    idle_exit: &str,
    auto_start: bool,
    spawn_allowed: bool,
    working_dir: Option<&Path>,
    should_abort: impl Fn() -> bool,
) -> Result<UnixStream, ProtocolError> {
    use std::io::ErrorKind;

    match UnixStream::connect(socket_path).await {
        Ok(stream) => return Ok(stream),
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) && auto_start => {}
        Err(err) => {
            return Err(classify_socket_connect_error(socket_path, err));
        }
    }

    if should_abort() {
        return Err(connect_aborted_error());
    }

    let initial_spawn_attempt = if !spawn_allowed || is_local_daemon_lock_held(socket_path) {
        SpawnLockAttempt::Busy
    } else {
        try_acquire_spawn_lock(socket_path)
    };
    let _spawn_guard: Option<SpawnLockGuard> = match initial_spawn_attempt {
        SpawnLockAttempt::Acquired(guard) => Some(guard),
        SpawnLockAttempt::Unavailable => None,
        SpawnLockAttempt::Busy => {
            let mut acquired = None;
            let mut ready_to_spawn = false;
            // Whoever holds the lock starts or stops, and a stop takes longer.
            for _ in 0..DAEMON_STOP_POLL_ATTEMPTS {
                if should_abort() {
                    return Err(connect_aborted_error());
                }
                if let Ok(stream) = UnixStream::connect(socket_path).await {
                    return Ok(stream);
                }
                if spawn_allowed && !is_local_daemon_lock_held(socket_path) {
                    match try_acquire_spawn_lock(socket_path) {
                        SpawnLockAttempt::Acquired(guard) => {
                            acquired = Some(guard);
                            ready_to_spawn = true;
                            break;
                        }
                        SpawnLockAttempt::Unavailable => {
                            ready_to_spawn = true;
                            break;
                        }
                        SpawnLockAttempt::Busy => {}
                    }
                }
                tokio::time::sleep(Duration::from_millis(LOCAL_DAEMON_POLL_INTERVAL_MS)).await;
            }
            if !ready_to_spawn {
                return Err(start_timeout_error(socket_path));
            }
            acquired
        }
    };

    if should_abort() {
        return Err(connect_aborted_error());
    }

    // Re-check socket and daemon lock after acquiring `<socket>.spawn.lock` so a daemon that
    // finished starting right before the lock transferred is reused without spawning a duplicate.
    if let Ok(stream) = UnixStream::connect(socket_path).await {
        return Ok(stream);
    }

    let exe = resolve_yunta_binary(yunta_bin);
    let mut spawned_child = ReapOnDrop(if is_local_daemon_lock_held(socket_path) {
        None
    } else {
        Some(
            spawn_local_daemon_process(&exe, socket_path, idle_exit, working_dir)
                .map_err(|err| classify_spawn_error(&exe, err))?,
        )
    });

    let mut retried_spawn = false;
    let mut last_exit_status: Option<std::process::ExitStatus> = None;
    for _ in 0..LOCAL_DAEMON_POLL_ATTEMPTS {
        if should_abort() {
            return Err(connect_aborted_error());
        }
        if let Ok(stream) = UnixStream::connect(socket_path).await {
            return Ok(stream);
        }
        if !is_local_daemon_lock_held(socket_path) {
            // Retry at most once only when no child was spawned yet (a stopping daemon held
            // `<socket>.lock` initially) or `try_wait()` confirms the first child actually exited
            // (e.g., lost a race with a shutting-down daemon). Never spawn a second daemon while
            // the first child is still alive and starting up.
            match spawned_child.0.as_mut() {
                None if !retried_spawn => {
                    retried_spawn = true;
                    if let Ok(new_child) =
                        spawn_local_daemon_process(&exe, socket_path, idle_exit, working_dir)
                    {
                        spawned_child.0 = Some(new_child);
                    }
                }
                Some(child) => {
                    if let Ok(Some(status)) = child.try_wait() {
                        last_exit_status = Some(status);
                        spawned_child.0 = None;
                        if !retried_spawn {
                            retried_spawn = true;
                            match spawn_local_daemon_process(
                                &exe,
                                socket_path,
                                idle_exit,
                                working_dir,
                            ) {
                                Ok(new_child) => spawned_child.0 = Some(new_child),
                                Err(err) => return Err(classify_spawn_error(&exe, err)),
                            }
                        } else if !status.success() {
                            if let Ok(stream) = UnixStream::connect(socket_path).await {
                                return Ok(stream);
                            }
                            if !is_local_daemon_lock_held(socket_path) {
                                return Err(early_exit_error(socket_path, status));
                            }
                        }
                    }
                }
                None => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(LOCAL_DAEMON_POLL_INTERVAL_MS)).await;
    }

    if let Some(status) = last_exit_status.filter(|s| !s.success()) {
        return Err(early_exit_error(socket_path, status));
    }
    Err(start_timeout_error(socket_path))
}

/// Ensures a local Yunta daemon is listening on `socket_path`, probing with a real
/// `UnixStream::connect` and auto-spawning `yunta daemon start --idle-exit <idle_exit>`
/// when unreachable (`NotFound` / `ConnectionRefused`).
#[cfg(unix)]
pub async fn ensure_local_daemon_running(
    socket_path: &Path,
    yunta_bin: Option<&Path>,
    idle_exit: &str,
) -> Result<(), ProtocolError> {
    connect_or_spawn_local_stream(socket_path, yunta_bin, idle_exit, true, true, || false)
        .await
        .map(|_| ())
}

/// Options governing local Unix daemon connection and single-shot idle stale-daemon handoff.
#[cfg(unix)]
#[derive(Debug, Clone)]
pub struct LocalDaemonConnectOptions {
    pub socket_path: PathBuf,
    pub client_name: String,
    pub client_version: String,
    pub surface: yunta_protocol::views::RunViewSurface,
    pub auto_start: bool,
    pub auto_spawn_idle_exit: String,
    /// Daemon binary path to compare against and spawn.
    pub daemon_exe: Option<PathBuf>,
    /// Compile-time `build_id` when the caller is the `yunta` binary (`None` for `yunta-desktop`).
    pub expected_build_id: Option<String>,
    /// Explicit `exe_path` override (tests only; `None` derives from normalized `target_bin`).
    pub expected_exe_path: Option<String>,
    /// Explicit `exe_fingerprint` override (tests only; `None` derives from normalized `target_bin`).
    pub expected_exe_fingerprint: Option<String>,
    /// Skip stale-daemon detection (for example `yunta daemon stop` or post-restart status probe).
    pub skip_upgrade_check: bool,
    /// Allow replacing a stale idle daemon even when `server_exe != expected_exe`
    /// (also enabled when `YUNTA_HANDOFF_ANY_EXE=1`).
    pub allow_any_exe: bool,
    /// Optional local project root advertised over Unix socket `initialize` (never `/`).
    pub project_root: Option<PathBuf>,
}

/// Outcome of the stale-daemon handoff check performed on local connection.
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffOutcome {
    UpToDate,
    Restarted {
        previous_build: Option<String>,
        reason: String,
    },
    SkippedWarning {
        server_build: Option<String>,
        expected_build: Option<String>,
        reason: String,
    },
}

/// Connects to a local daemon over Unix socket, auto-starting if configured, and performs a
/// single-shot safe idle handoff when the running daemon is outdated and idle.
#[cfg(unix)]
pub async fn connect_local_daemon_with_handoff(
    opts: &LocalDaemonConnectOptions,
    should_abort: impl Fn() -> bool,
) -> Result<(UnixSocketClient, HandoffOutcome), ProtocolError> {
    #[derive(Deserialize)]
    struct PartialDaemonStatus {
        live_runs: usize,
        #[serde(default)]
        active_clients: usize,
        #[serde(default)]
        exe_path: Option<String>,
    }

    let effective_project_root = opts
        .project_root
        .as_deref()
        .and_then(local_project_root_from_cwd);

    // 1. Connect + single concurrent-handoff retry if another client stopped a stale daemon mid-handshake.
    let stream = connect_or_spawn_local_stream_in_dir(
        &opts.socket_path,
        opts.daemon_exe.as_deref(),
        &opts.auto_spawn_idle_exit,
        opts.auto_start,
        true,
        effective_project_root.as_deref(),
        &should_abort,
    )
    .await?;
    let fresh = match UnixSocketClient::connect_stream_with_project_root(
        stream,
        &opts.client_name,
        &opts.client_version,
        opts.surface,
        effective_project_root.as_deref(),
    )
    .await
    {
        Ok(client) => client,
        Err(err) if err.code == ErrorCode::Unavailable && opts.auto_start && !should_abort() => {
            let retry_stream = connect_or_spawn_local_stream_in_dir(
                &opts.socket_path,
                opts.daemon_exe.as_deref(),
                &opts.auto_spawn_idle_exit,
                opts.auto_start,
                true,
                effective_project_root.as_deref(),
                &should_abort,
            )
            .await?;
            UnixSocketClient::connect_stream_with_project_root(
                retry_stream,
                &opts.client_name,
                &opts.client_version,
                opts.surface,
                effective_project_root.as_deref(),
            )
            .await?
        }
        Err(err) => return Err(err),
    };

    // 2. Skip guard.
    if opts.skip_upgrade_check {
        return Ok((fresh, HandoffOutcome::UpToDate));
    }

    // 3. Resolve target daemon binary once for consistent identity comparison and respawn.
    let target_bin = resolve_yunta_binary(opts.daemon_exe.as_deref());
    let expected_exe_path = opts
        .expected_exe_path
        .clone()
        .or_else(|| Some(crate::canonical_exe_path(&target_bin)));
    let expected_fp = opts
        .expected_exe_fingerprint
        .clone()
        .or_else(|| compute_exe_fingerprint(&target_bin));

    let allow_any =
        opts.allow_any_exe || std::env::var("YUNTA_HANDOFF_ANY_EXE").as_deref() == Ok("1");

    // 4. Classify server identity.
    let info = fresh.server_info().clone();
    let is_pre_build_id = if info.build_id.is_none() && info.exe_path.is_none() {
        if is_local_daemon_lock_held(&opts.socket_path) {
            // Embedded in-process host without explicit `set_build_info`: never treat as stale.
            return Ok((fresh, HandoffOutcome::UpToDate));
        }
        true
    } else {
        let build_mismatch = opts
            .expected_build_id
            .as_deref()
            .is_some_and(|eb| info.build_id.as_deref() != Some(eb));
        let info_exe_stripped = info
            .exe_path
            .as_deref()
            .map(|p| crate::strip_deleted_exe_suffix(Path::new(p)));
        let info_exe_canon = info
            .exe_path
            .as_deref()
            .map(|p| crate::canonical_exe_path(Path::new(p)));
        let expected_exe_canon = expected_exe_path
            .as_deref()
            .map(|p| crate::canonical_exe_path(Path::new(p)));
        let unlinked_yunta = info_exe_stripped.as_deref().is_some_and(|p| {
            !sync_path_exists(p) && p.file_name().and_then(|n| n.to_str()) == Some("yunta")
        });
        let same_path_or_unlinked = allow_any
            || unlinked_yunta
            || matches!(
                (info_exe_canon.as_deref(), expected_exe_canon.as_deref()),
                (Some(a), Some(b)) if a == b
            );
        // Only treat an exe-fingerprint difference as stale when the canonical paths match
        // (same binary rebuilt in place), the daemon binary was unlinked on upgrade, or
        // `allow_any` is enabled. A same-build copy installed at another path (for example
        // `~/.cargo/bin/yunta` alongside a launchd `/usr/local/bin/yunta`) is already up to date.
        let fp_mismatch = same_path_or_unlinked
            && expected_fp
                .as_deref()
                .is_some_and(|efp| info.exe_fingerprint.as_deref() != Some(efp));
        if !build_mismatch && !fp_mismatch {
            return Ok((fresh, HandoffOutcome::UpToDate));
        }
        false
    };

    // 5. Query minimal `daemon.status` (fail-closed on errors) and attempt atomic idle handoff.
    if !opts.auto_start {
        return Ok((
            fresh,
            HandoffOutcome::SkippedWarning {
                server_build: info.build_id,
                expected_build: opts.expected_build_id.clone(),
                reason: "auto-start disabled".to_string(),
            },
        ));
    }

    let status_val = match fresh
        .call_raw(Method::DaemonStatus.name(), serde_json::json!({}))
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return Ok((
                fresh,
                HandoffOutcome::SkippedWarning {
                    server_build: info.build_id,
                    expected_build: opts.expected_build_id.clone(),
                    reason: "unable to query daemon status".to_string(),
                },
            ));
        }
    };
    let Ok(status) = serde_json::from_value::<PartialDaemonStatus>(status_val) else {
        return Ok((
            fresh,
            HandoffOutcome::SkippedWarning {
                server_build: info.build_id,
                expected_build: opts.expected_build_id.clone(),
                reason: "unable to query daemon status".to_string(),
            },
        ));
    };

    let raw_server_exe = status.exe_path.or(info.exe_path);
    let server_exe_stripped = raw_server_exe
        .as_deref()
        .map(|p| crate::strip_deleted_exe_suffix(Path::new(p)));
    let server_exe_canon = raw_server_exe
        .as_deref()
        .map(|p| crate::canonical_exe_path(Path::new(p)));
    let expected_exe_canon = expected_exe_path
        .as_deref()
        .map(|p| crate::canonical_exe_path(Path::new(p)));
    let unlinked_yunta_upgrade = server_exe_stripped.as_deref().is_some_and(|p| {
        !sync_path_exists(p) && p.file_name().and_then(|n| n.to_str()) == Some("yunta")
    });
    let same_exe = is_pre_build_id
        || allow_any
        || matches!(
            (server_exe_canon.as_deref(), expected_exe_canon.as_deref()),
            (Some(a), Some(b)) if a == b
        )
        || unlinked_yunta_upgrade;

    if same_exe && status.live_runs == 0 && status.active_clients <= 1 {
        let previous_build = info.build_id;
        let previous_pid = read_local_daemon_lock_pid(&opts.socket_path);
        let stop_res = fresh
            .call_raw(
                Method::DaemonStop.name(),
                serde_json::json!({ "only_if_idle": true }),
            )
            .await;
        match stop_res.as_ref().map_err(|err| err.code) {
            Ok(_) | Err(ErrorCode::Unavailable) => {
                drop(fresh);
                let spawn_allowed = match wait_for_local_daemon_stop(
                    &opts.socket_path,
                    previous_pid,
                    &should_abort,
                )
                .await
                {
                    DaemonStopWait::Stopped => true,
                    DaemonStopWait::RespawnedBySupervisor { .. } => false,
                    DaemonStopWait::TimedOut => {
                        return Err(ProtocolError::new(
                            ErrorCode::Unavailable,
                            Some("daemon_stop_timeout"),
                            "Timed out waiting for the previous local daemon to stop.",
                        )
                        .with_fix("Run `yunta daemon restart`."));
                    }
                };
                let next_stream = connect_or_spawn_local_stream_in_dir(
                    &opts.socket_path,
                    Some(target_bin.as_path()),
                    &opts.auto_spawn_idle_exit,
                    true,
                    spawn_allowed,
                    effective_project_root.as_deref(),
                    &should_abort,
                )
                .await?;
                let reconnected = UnixSocketClient::connect_stream_with_project_root(
                    next_stream,
                    &opts.client_name,
                    &opts.client_version,
                    opts.surface,
                    effective_project_root.as_deref(),
                )
                .await?;
                let reason = if is_pre_build_id {
                    "older daemon without build identity".to_string()
                } else {
                    "updated binary".to_string()
                };
                return Ok((
                    reconnected,
                    HandoffOutcome::Restarted {
                        previous_build,
                        reason,
                    },
                ));
            }
            Err(ErrorCode::Conflict) => {
                return Ok((
                    fresh,
                    HandoffOutcome::SkippedWarning {
                        server_build: previous_build,
                        expected_build: opts.expected_build_id.clone(),
                        reason: "daemon became busy (active runs, clients, or local web session)"
                            .to_string(),
                    },
                ));
            }
            Err(_) => {
                return Ok((
                    fresh,
                    HandoffOutcome::SkippedWarning {
                        server_build: previous_build,
                        expected_build: opts.expected_build_id.clone(),
                        reason: "daemon refused idle restart".to_string(),
                    },
                ));
            }
        }
    }

    let reason = if !same_exe {
        "running daemon uses a different binary path"
    } else if status.live_runs > 0 {
        "active runs in progress"
    } else {
        "other clients connected"
    };
    Ok((
        fresh,
        HandoffOutcome::SkippedWarning {
            server_build: info.build_id,
            expected_build: opts.expected_build_id.clone(),
            reason: reason.to_string(),
        },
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
        ProtocolError::invalid(
            "invalid_local_path",
            format!(
                "Cannot resolve local path `{}` ({}).",
                path.display(),
                crate::io_kind_description(err.kind())
            ),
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
            ProtocolError::invalid("editor_config", "Configured $EDITOR command is empty.")
                .with_fix("Set $VISUAL or $EDITOR to a valid editor command, or unset it.")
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
                "Could not launch `{program}` for `{}` ({}).",
                canonical.display(),
                crate::io_kind_description(err.kind())
            ),
        )
        .with_fix(
            "Check that the configured $VISUAL or $EDITOR binary is installed and executable.",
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

    /// A socket nothing listens on is a daemon no call reached, so a caller tries no second
    /// call there; a connection that drops once the request left is one a daemon may have read.
    #[tokio::test]
    async fn a_socket_nothing_listens_on_is_a_daemon_no_call_reached() {
        let missing =
            std::env::temp_dir().join(format!("yunta-no-daemon-{}.sock", std::process::id()));
        let err = UnixSocketClient::connect(
            &missing,
            "yunta",
            "test",
            yunta_protocol::views::RunViewSurface::Cli,
        )
        .await
        .err()
        .expect("nothing listens on the socket");
        assert!(crate::reached_no_daemon(&err), "{err:?}");
        let dropped = ProtocolError::new(
            ErrorCode::Unavailable,
            Some("daemon_disconnected"),
            "daemon closed connection before replying",
        );
        assert!(!crate::reached_no_daemon(&dropped));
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

    #[test]
    fn strip_deleted_suffix_and_compute_exe_fingerprint_follow_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "yunta-fp-test-{}-{}",
            std::process::id(),
            jiff::Timestamp::now().as_nanosecond()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let bin = dir.join("yunta");
        std::fs::write(&bin, "#!/bin/sh\necho ok\n").expect("write bin");
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let link = dir.join("yunta-link");
        std::os::unix::fs::symlink(&bin, &link).expect("symlink");

        let deleted_path = PathBuf::from(format!("{} (deleted)", bin.display()));
        assert_eq!(crate::strip_deleted_exe_suffix(&deleted_path), bin);
        assert_eq!(
            crate::canonical_exe_path(&deleted_path),
            crate::canonical_exe_path(&bin)
        );
        assert_eq!(
            crate::canonical_exe_path(&link),
            crate::canonical_exe_path(&bin)
        );

        let fp_bin = compute_exe_fingerprint(&bin).expect("fingerprint for real bin");
        let fp_link = compute_exe_fingerprint(&link).expect("fingerprint for symlink");
        let fp_deleted =
            compute_exe_fingerprint(&deleted_path).expect("fingerprint after stripping deleted");
        assert!(fp_bin.starts_with("fp:"));
        assert_eq!(fp_bin, fp_link);
        assert_eq!(fp_bin, fp_deleted);

        // Replacing content with a different length updates the fingerprint immediately.
        std::fs::write(&bin, "#!/bin/sh\necho updated-binary-payload\n").expect("rewrite bin");
        let fp_after = compute_exe_fingerprint(&bin).expect("updated fingerprint");
        assert_ne!(fp_bin, fp_after);

        // Explicit bare custom name is returned verbatim when absent from PATH (never substituted).
        let custom = resolve_yunta_binary(Some(Path::new("yunta-nonexistent-custom-bin")));
        assert_eq!(custom, PathBuf::from("yunta-nonexistent-custom-bin"));

        // Explicit path with trailing `" (deleted)"` strips the suffix cleanly.
        assert_eq!(resolve_yunta_binary(Some(&deleted_path)), bin);

        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn spawn_lock_serializes_concurrent_cold_starts() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "yunta-spawn-lock-test-{}-{nanos}",
            std::process::id(),
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let sock = dir.join("daemon.sock");

        let first = try_acquire_spawn_lock(&sock);
        let SpawnLockAttempt::Acquired(guard) = first else {
            panic!("first caller must acquire spawn lock");
        };
        assert!(
            matches!(try_acquire_spawn_lock(&sock), SpawnLockAttempt::Busy),
            "second caller must observe Busy while first holds spawn lock"
        );
        drop(guard);
        assert!(
            matches!(try_acquire_spawn_lock(&sock), SpawnLockAttempt::Acquired(_)),
            "caller must acquire spawn lock after first guard drops"
        );

        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn local_project_root_resolves_git_toplevel_and_guards_filesystem_root() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "yunta-project-root-test-{}-{nanos}",
            std::process::id(),
        ));
        let repo = dir.join("repo-a");
        let nested = repo.join("crates/sub/deep");
        std::fs::create_dir_all(repo.join(".git")).expect("create .git dir");
        std::fs::create_dir_all(&nested).expect("create nested subdir");

        let wt = dir.join("worktree-b");
        let wt_nested = wt.join("src");
        std::fs::create_dir_all(&wt_nested).expect("create worktree subdir");
        std::fs::write(wt.join(".git"), "gitdir: ../repo-a/.git/worktrees/b\n")
            .expect("create .git worktree file");

        let expected_repo = std::fs::canonicalize(&repo).expect("canon repo");
        assert_eq!(resolve_local_project_root(&nested), expected_repo);
        assert_eq!(
            local_project_root_from_cwd(&nested),
            Some(expected_repo.clone())
        );

        let expected_wt = std::fs::canonicalize(&wt).expect("canon worktree");
        assert_eq!(resolve_local_project_root(&wt_nested), expected_wt);

        // macOS Finder/Dock launch guard: `/` never becomes an implicit project root.
        assert_eq!(local_project_root_from_cwd(Path::new("/")), None);
        assert!(is_unsafe_implicit_project_root(Path::new("/")));
        assert!(!is_unsafe_implicit_project_root(&expected_repo));
        assert_eq!(
            safe_daemon_spawn_dir(Some(&expected_repo)),
            Some(expected_repo)
        );

        drop(std::fs::remove_dir_all(&dir));
    }

    #[tokio::test]
    async fn socket_connect_classifier_distinguishes_missing_stale_locked_and_permission_denied() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "yt-sc-{}-{:x}",
            std::process::id(),
            nanos & 0xffff_ffff
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        // 1. Missing socket -> DAEMON_UNREACHABLE without raw `os error`.
        let missing = dir.join("missing.sock");
        let missing_err = UnixSocketClient::connect(
            &missing,
            "yunta",
            "test",
            yunta_protocol::views::RunViewSurface::Cli,
        )
        .await
        .err()
        .expect("missing socket must fail");
        assert_eq!(missing_err.code, ErrorCode::Unavailable);
        assert_eq!(missing_err.rule.as_deref(), Some(rule::DAEMON_UNREACHABLE));
        assert!(!missing_err.problem.contains("os error"));
        assert!(missing_err.fix.is_some());
        assert!(crate::reached_no_daemon(&missing_err));

        // 2. Stale socket (listener dropped, no `<socket>.lock`) -> DAEMON_STALE_SOCKET.
        let stale = dir.join("stale.sock");
        {
            let listener = tokio::net::UnixListener::bind(&stale).expect("bind stale socket");
            drop(listener);
        }
        let stale_err = UnixSocketClient::connect(
            &stale,
            "yunta",
            "test",
            yunta_protocol::views::RunViewSurface::Cli,
        )
        .await
        .err()
        .expect("stale socket must fail");
        assert_eq!(stale_err.code, ErrorCode::Unavailable);
        assert_eq!(stale_err.rule.as_deref(), Some(rule::DAEMON_STALE_SOCKET));
        assert!(!stale_err.problem.contains("os error"));
        assert!(stale_err.fix.is_some());
        assert!(crate::reached_no_daemon(&stale_err));

        // 3. ConnectionRefused while `<socket>.lock` is held -> DAEMON_UNREACHABLE (busy/starting).
        let locked_sock = dir.join("locked.sock");
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(daemon_lock_path_for(&locked_sock))
            .expect("open lock file");
        lock_file.try_lock().expect("hold exclusive lock");
        let locked_err = classify_socket_connect_error(
            &locked_sock,
            std::io::Error::from(std::io::ErrorKind::ConnectionRefused),
        );
        assert_eq!(locked_err.code, ErrorCode::Unavailable);
        assert_eq!(locked_err.rule.as_deref(), Some(rule::DAEMON_UNREACHABLE));
        assert!(!locked_err.problem.contains("os error"));
        drop(lock_file);

        // 4. PermissionDenied -> Forbidden + DAEMON_PERMISSION_DENIED + reached_no_daemon.
        let perm_err = classify_socket_connect_error(
            &missing,
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        );
        assert_eq!(perm_err.code, ErrorCode::Forbidden);
        assert_eq!(
            perm_err.rule.as_deref(),
            Some(rule::DAEMON_PERMISSION_DENIED)
        );
        assert!(!perm_err.problem.contains("os error"));
        assert!(crate::reached_no_daemon(&perm_err));

        drop(std::fs::remove_dir_all(&dir));
    }

    #[tokio::test]
    async fn a_daemon_that_only_sends_a_fix_can_still_refuse_the_protocol_version() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let (client, server) = UnixStream::pair().unwrap();
        let (read, mut write) = server.into_split();
        let peer = async move {
            let request = BufReader::new(read)
                .lines()
                .next_line()
                .await
                .unwrap()
                .unwrap();
            let request: serde_json::Value = serde_json::from_str(&request).unwrap();
            let reply = serde_json::json!({
                "jsonrpc": "2.0", "id": request["id"],
                "error": {
                    "code": -32006, "message": "client protocol does not match server protocol",
                    "data": {
                        "code": "incompatible", "rule": "protocol_version",
                        "fix": "client protocol does not match server protocol", "data": null
                    }
                }
            });
            write
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        };
        let connect = UnixSocketClient::connect_stream(
            client,
            "test",
            "test",
            yunta_protocol::views::RunViewSurface::Cli,
        );
        let (result, ()) = tokio::join!(connect, peer);
        let error = result.err().expect("the daemon refuses the handshake");
        assert_eq!(error.code, ErrorCode::Incompatible);
        assert_eq!(error.rule.as_deref(), Some("protocol_version"));
        assert!(error.fix.is_some());
    }

    #[tokio::test]
    async fn poisoned_client_locks_never_surface_lock_poisoned_prose() {
        let (client_stream, server_stream) = UnixStream::pair().expect("unix stream pair");
        let server_task = tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let (read_half, mut write_half) = server_stream.into_split();
            let mut lines = BufReader::new(read_half).lines();
            if let Ok(Some(line)) = lines.next_line().await {
                let req: serde_json::Value = serde_json::from_str(&line).expect("parse init req");
                let resp = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {
                        "supports_criterion_scopes": false,
                        "protocol_version": yunta_protocol::methods::PROTOCOL_VERSION,
                        "server_version": "0.3.0",
                        "capabilities": [],
                        "actor_id": "tester",
                        "role": "admin"
                    }
                });
                let mut wire = serde_json::to_string(&resp).expect("serialize init resp");
                wire.push('\n');
                let _ = write_half.write_all(wire.as_bytes()).await;
            }
            let _ = lines.next_line().await;
        });

        let client = UnixSocketClient::connect_stream(
            client_stream,
            "yunta-test",
            "0.1.0",
            yunta_protocol::views::RunViewSurface::Cli,
        )
        .await
        .expect("handshake succeeds");

        // Poison `core` mutex inside `catch_unwind`.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = client.inner.core.lock().expect("lock core");
            panic!("simulated panic holding core mutex");
        }));
        let core_err = client
            .call_raw("daemon.status", serde_json::json!({}))
            .await
            .expect_err("poisoned core mutex must fail cleanly");
        assert_eq!(core_err.code, ErrorCode::Internal);
        assert_eq!(core_err.rule.as_deref(), Some(rule::INTERNAL));
        assert!(!core_err.problem.to_lowercase().contains("poisoned"));

        // Poison `pending` mutex inside `catch_unwind`.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = client.inner.pending.lock().expect("lock pending");
            panic!("simulated panic holding pending mutex");
        }));
        let dummy_req = yunta_protocol::rpc::RpcRequest::new(
            RpcId::Number(99),
            "daemon.status",
            serde_json::json!({}),
        );
        let pending_err = client
            .send_raw(dummy_req)
            .await
            .expect_err("poisoned pending mutex must fail cleanly");
        assert_eq!(pending_err.code, ErrorCode::Internal);
        assert_eq!(pending_err.rule.as_deref(), Some(rule::INTERNAL));
        assert!(!pending_err.problem.to_lowercase().contains("poisoned"));

        drop(client);
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn auto_start_early_exit_captures_bounded_startup_log_tail_without_pipes() {
        use std::os::unix::fs::PermissionsExt;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "yt-ad-{}-{:x}",
            std::process::id(),
            nanos & 0xffff_ffff
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let sock = dir.join("daemon.sock");
        let fake_bin = dir.join("fake-yunta.sh");
        let script = concat!(
            "#!/bin/sh\n",
            "i=0\n",
            "while [ $i -lt 200 ]; do\n",
            "  echo \"startup noise line $i padding padding padding padding\" >&2\n",
            "  i=$((i + 1))\n",
            "done\n",
            "echo \"yunta daemon start: sandbox probe failed cleanly\" >&2\n",
            "exit 2\n"
        );
        std::fs::write(&fake_bin, script).expect("write fake bin");
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake bin");

        let err =
            connect_or_spawn_local_stream(&sock, Some(&fake_bin), "15m", true, true, || false)
                .await
                .expect_err("exiting child must fail fast");

        assert_eq!(err.code, ErrorCode::Unavailable);
        assert_eq!(err.rule.as_deref(), Some(rule::DAEMON_SPAWN_FAILED));
        assert!(crate::reached_no_daemon(&err));
        assert!(err.problem.contains("status 2"), "{err:?}");
        let fix = err.fix.as_deref().expect("fix must be present");
        assert!(fix.contains("yunta doctor"), "{fix}");
        assert!(fix.contains(".start.log"), "{fix}");
        assert!(
            fix.contains("sandbox probe failed cleanly"),
            "fix should include bounded tail: {fix}"
        );
        assert!(
            !fix.contains("startup noise line 0 "),
            "fix must bound old lines out: {fix}"
        );

        let timeout_err = start_timeout_error(&sock);
        assert_eq!(
            timeout_err.rule.as_deref(),
            Some(rule::DAEMON_START_TIMEOUT)
        );
        assert!(
            timeout_err
                .fix
                .as_deref()
                .is_some_and(|f| f.contains("yunta doctor") && f.contains(".start.log")),
            "{timeout_err:?}"
        );

        drop(std::fs::remove_dir_all(&dir));
    }
}
