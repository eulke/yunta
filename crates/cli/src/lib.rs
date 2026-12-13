//! Library entry points for the `yunta` binary: cross-platform HTTP remote
//! transport, persistent local Unix daemon transport with push subscriptions,
//! control MCP adapter, and internal session helpers.
//!
//! Its map:
//! - `cli`: Complete `clap` command tree and `clap_complete` shell completions.
//! - `help`: Grouped root help template and Surco-styled argument parsing.
//! - `commands`: Protocol method routing and TTY-aware Surco terminal rendering.

pub mod cli;
pub mod commands;
pub mod help;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::sync::broadcast;
use yunta_domain::event::Surface;
#[cfg(unix)]
use yunta_protocol::error::ErrorCode;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Method;
use yunta_protocol::rpc::RpcNotification;

/// Compile-time fingerprint identifying the exact build of this `yunta` binary.
pub const CLIENT_BUILD_ID: &str = env!("YUNTA_BUILD_ID");

/// Default idle-exit duration passed when CLI/TUI/MCP auto-starts a local daemon.
pub const DEFAULT_AUTO_SPAWN_IDLE_EXIT: &str = yunta_client::DEFAULT_AUTO_SPAWN_IDLE_EXIT;

/// Maximum poll iterations waiting for a stopping local daemon to release `<socket>.lock` (80 * 50ms = 4s).
#[cfg(unix)]
const DAEMON_STOP_POLL_ATTEMPTS: usize = 80;

/// Milliseconds between polls when waiting for a stopping local daemon socket.
#[cfg(unix)]
const DAEMON_START_POLL_MS: u64 = 50;

/// Capacity of the transport notification relay broadcast channel.
const TRANSPORT_NOTIFICATION_CAPACITY: usize = 256;

/// Returns the canonicalized filesystem path string for `path`, falling back to `path` as-is.
#[must_use]
pub fn canonical_exe_path(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string()
}

/// Returns the configured `--idle-exit` duration string for auto-spawned local daemons
/// (`YUNTA_DAEMON_IDLE_EXIT`, defaulting to `15m`).
#[must_use]
pub fn default_auto_spawn_idle_exit() -> String {
    yunta_client::default_auto_spawn_idle_exit()
}

/// Parses an `--idle-exit` duration string (`0`, `off`, `500ms`, `2s`, `15m`, `1h`, or integer seconds).
/// Returns `Ok(None)` when idle exit is disabled (`0` / `off` / `none`).
pub fn parse_idle_exit_duration(raw: &str) -> Result<Option<Duration>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "0"
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("none")
    {
        return Ok(None);
    }
    let dur = if let Ok(secs) = trimmed.parse::<u64>() {
        Duration::from_secs(secs)
    } else {
        let span: jiff::Span = trimmed
            .parse()
            .map_err(|_| format!("invalid idle-exit duration `{raw}`"))?;
        if span.is_negative() {
            return Err(format!("invalid idle-exit duration `{raw}`"));
        }
        let signed = span
            .to_duration(jiff::SpanRelativeTo::days_are_24_hours())
            .map_err(|_| format!("invalid idle-exit duration `{raw}`"))?;
        Duration::try_from(signed).map_err(|_| format!("invalid idle-exit duration `{raw}`"))?
    };
    if dur.is_zero() {
        Ok(None)
    } else {
        Ok(Some(dur))
    }
}

/// Default local daemon socket path inside the user's home directory (`~/.yunta/daemon.sock`).
#[must_use]
pub fn default_socket_path() -> PathBuf {
    #[cfg(unix)]
    {
        yunta_client::socket::default_socket_path()
    }
    #[cfg(not(unix))]
    {
        if let Ok(explicit) = std::env::var("YUNTA_SOCKET") {
            if !explicit.is_empty() {
                return PathBuf::from(explicit);
            }
        }
        std::env::temp_dir().join("yunta-daemon.sock")
    }
}

/// Default person configuration/workflow layer directory (`~/.yunta`).
#[must_use]
pub fn default_person_dir() -> PathBuf {
    if let Some(dirs) = directories::BaseDirs::new() {
        return dirs.home_dir().join(".yunta");
    }
    std::env::temp_dir().join("yunta-person")
}

/// Default local daemon data directory (`~/.yunta/data`).
#[must_use]
pub fn default_data_dir() -> PathBuf {
    default_person_dir().join("data")
}

/// Cross-platform HTTP + authenticated WSS JSON-RPC 2.0 transport connecting CLI,
/// MCP, or TUI to a remote Yunta server on macOS, Linux, and Windows.
pub struct HttpRpcTransport {
    endpoint: String,
    token: String,
    surface: Surface,
    wss: tokio::sync::Mutex<Option<yunta_client::ws::WssClient>>,
    subscribed_topics: Mutex<BTreeSet<String>>,
    notifications_tx: broadcast::Sender<RpcNotification>,
    transport_events_tx: broadcast::Sender<yunta_tui::TransportEvent>,
    connection_gen: Arc<AtomicU64>,
}

impl HttpRpcTransport {
    /// Creates a new remote HTTP/WSS transport targeting `endpoint` with bearer `token`.
    #[must_use]
    pub fn new(endpoint: String, token: String, surface: Surface) -> Self {
        let (notifications_tx, _) = broadcast::channel(TRANSPORT_NOTIFICATION_CAPACITY);
        let (transport_events_tx, _) = broadcast::channel(TRANSPORT_NOTIFICATION_CAPACITY);
        Self {
            endpoint,
            token,
            surface,
            wss: tokio::sync::Mutex::new(None),
            subscribed_topics: Mutex::new(BTreeSet::new()),
            notifications_tx,
            transport_events_tx,
            connection_gen: Arc::new(AtomicU64::new(0)),
        }
    }

    async fn get_or_connect_wss(&self) -> Result<yunta_client::ws::WssClient, ProtocolError> {
        let mut guard = self.wss.lock().await;
        let was_connected = guard.is_some();
        if let Some(existing) = guard.as_ref() {
            if !existing.is_closed() {
                return Ok(existing.clone());
            }
        }
        let fresh = yunta_client::ws::WssClient::connect(
            &self.endpoint,
            &self.token,
            "yunta",
            env!("CARGO_PKG_VERSION"),
            self.surface,
        )
        .await?;

        let my_gen = self.connection_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let gen_ref = Arc::clone(&self.connection_gen);
        let mut rx = fresh.subscribe_notifications();
        let mut connected_rx = fresh.subscribe_connected();
        let relay = self.notifications_tx.clone();
        let ev_relay = self.transport_events_tx.clone();
        tokio::spawn(async move {
            // Start from true so an immediate drop between connect() and task start still fires Disconnected.
            let mut last_connected = true;
            if !*connected_rx.borrow() {
                last_connected = false;
                if gen_ref.load(Ordering::Acquire) == my_gen {
                    // best-effort: notify TUI immediately on early remote WSS drop.
                    let _ = ev_relay.send(yunta_tui::TransportEvent::Disconnected(
                        "Remote server connection interrupted.".to_string(),
                    ));
                }
            }
            loop {
                tokio::select! {
                    biased;
                    changed = connected_rx.changed() => {
                        if changed.is_err() {
                            if gen_ref.load(Ordering::Acquire) == my_gen {
                                // best-effort: supervisor stopped; signal offline to TUI.
                                let _ = ev_relay.send(yunta_tui::TransportEvent::Disconnected(
                                    "Remote server stream closed.".to_string(),
                                ));
                            }
                            break;
                        }
                        let now_connected = *connected_rx.borrow();
                        if now_connected != last_connected {
                            last_connected = now_connected;
                            if gen_ref.load(Ordering::Acquire) == my_gen {
                                if now_connected {
                                    // best-effort: notify TUI of automatic WSS reconnect.
                                    let _ = ev_relay.send(yunta_tui::TransportEvent::Reconnected);
                                } else {
                                    // best-effort: notify TUI immediately on remote WSS drop.
                                    let _ = ev_relay.send(yunta_tui::TransportEvent::Disconnected(
                                        "Remote server connection interrupted.".to_string(),
                                    ));
                                }
                            }
                        }
                    }
                    msg = rx.recv() => match msg {
                        Ok(notif) => {
                            // best-effort: forward remote push notification to active TUI/CLI listeners.
                            let _ = relay.send(notif.clone());
                            // best-effort: forward lifecycle-aware push event to TUI performer.
                            let _ = ev_relay.send(yunta_tui::TransportEvent::Notification(notif));
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            // best-effort: propagate lag so TUI triggers full snapshot resync.
                            let _ = ev_relay.send(yunta_tui::TransportEvent::Lagged(skipped));
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            if gen_ref.load(Ordering::Acquire) == my_gen {
                                // best-effort: notify TUI immediately so Offline banner shows and confirms disarm.
                                let _ = ev_relay.send(yunta_tui::TransportEvent::Disconnected(
                                    "Remote server stream closed.".to_string(),
                                ));
                            }
                            break;
                        }
                    }
                }
            }
        });

        let active_topics: Vec<String> = self
            .subscribed_topics
            .lock()
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default();
        for topic in active_topics {
            // best-effort: restore active topics on remote WSS reconnect.
            let _ = fresh.subscribe(&topic, None).await;
        }

        // Install replacement client BEFORE emitting Reconnected so old drops are generation-suppressed.
        *guard = Some(fresh.clone());
        if was_connected && fresh.is_connected() {
            // best-effort: notify TUI that remote WSS stream re-established.
            let _ = self
                .transport_events_tx
                .send(yunta_tui::TransportEvent::Reconnected);
        }
        Ok(fresh)
    }

    async fn call_inner(&self, method: Method, params: Value) -> Result<Value, ProtocolError> {
        let mut client = yunta_client::http::HttpClient::connect(
            &self.endpoint,
            &self.token,
            "yunta",
            env!("CARGO_PKG_VERSION"),
            self.surface,
        )
        .await?;
        client.call_raw(method.name(), params).await
    }

    async fn subscribe_inner(
        &self,
        topic: &str,
        since_revision: Option<u64>,
    ) -> Result<(), ProtocolError> {
        let client = self.get_or_connect_wss().await?;
        client.subscribe(topic, since_revision).await?;
        if let Ok(mut set) = self.subscribed_topics.lock() {
            set.insert(topic.to_string());
        }
        Ok(())
    }

    async fn unsubscribe_inner(&self, topic: &str) -> Result<(), ProtocolError> {
        if let Ok(mut set) = self.subscribed_topics.lock() {
            set.remove(topic);
        }
        let existing = self.wss.lock().await.clone();
        if let Some(client) = existing.filter(|c| !c.is_closed()) {
            client.unsubscribe(topic).await?;
        }
        Ok(())
    }
}

impl commands::CliTransport for HttpRpcTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> BoxFuture<'a, Result<Value, ProtocolError>> {
        Box::pin(async move { self.call_inner(method, params).await })
    }

    fn subscribe_topic<'a>(
        &'a self,
        topic: &'a str,
        since_revision: Option<u64>,
    ) -> BoxFuture<'a, Result<Option<broadcast::Receiver<RpcNotification>>, ProtocolError>> {
        Box::pin(async move {
            let rx = self.notifications_tx.subscribe();
            self.subscribe_inner(topic, since_revision).await?;
            Ok(Some(rx))
        })
    }

    fn unsubscribe_topic<'a>(&'a self, topic: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // best-effort: release remote WSS topic once follow settles.
            let _ = self.unsubscribe_inner(topic).await;
        })
    }
}

impl yunta_mcp::McpTransport for HttpRpcTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> BoxFuture<'a, Result<Value, ProtocolError>> {
        Box::pin(async move { self.call_inner(method, params).await })
    }
}

impl yunta_tui::TuiTransport for HttpRpcTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> BoxFuture<'a, Result<Value, ProtocolError>> {
        Box::pin(async move { self.call_inner(method, params).await })
    }

    fn subscribe<'a>(
        &'a self,
        topic: &'a str,
        since_revision: Option<u64>,
    ) -> BoxFuture<'a, Result<(), ProtocolError>> {
        Box::pin(async move { self.subscribe_inner(topic, since_revision).await })
    }

    fn unsubscribe<'a>(&'a self, topic: &'a str) -> BoxFuture<'a, Result<(), ProtocolError>> {
        Box::pin(async move { self.unsubscribe_inner(topic).await })
    }

    fn notifications(&self) -> Option<broadcast::Receiver<RpcNotification>> {
        Some(self.notifications_tx.subscribe())
    }

    fn transport_events(&self) -> Option<broadcast::Receiver<yunta_tui::TransportEvent>> {
        Some(self.transport_events_tx.subscribe())
    }
}

/// Persistent Unix-socket transport connecting CLI, MCP, or TUI commands to a
/// running `LocalDaemon`, reusing one initialized full-duplex connection across
/// calls and forwarding server push subscriptions automatically.
#[cfg(unix)]
pub struct SocketRpcTransport {
    socket_path: PathBuf,
    surface: Surface,
    auto_start: bool,
    quiet_notices: bool,
    skip_upgrade_check: bool,
    upgrade_checked: AtomicBool,
    client_build_id: String,
    client_exe_path: Option<String>,
    daemon_exe: Option<PathBuf>,
    auto_spawn_idle_exit: String,
    client: tokio::sync::Mutex<Option<yunta_client::socket::UnixSocketClient>>,
    subscribed_topics: Mutex<BTreeSet<String>>,
    notifications_tx: broadcast::Sender<RpcNotification>,
    transport_events_tx: broadcast::Sender<yunta_tui::TransportEvent>,
    connection_gen: Arc<AtomicU64>,
}

#[cfg(unix)]
impl SocketRpcTransport {
    /// Creates a new persistent transport targeting `socket_path` under `surface`.
    #[must_use]
    pub fn new(socket_path: PathBuf, surface: Surface, auto_start: bool) -> Self {
        let (notifications_tx, _) = broadcast::channel(TRANSPORT_NOTIFICATION_CAPACITY);
        let (transport_events_tx, _) = broadcast::channel(TRANSPORT_NOTIFICATION_CAPACITY);
        let client_exe_path = std::env::current_exe().ok().map(|p| canonical_exe_path(&p));
        Self {
            socket_path,
            surface,
            auto_start,
            quiet_notices: false,
            skip_upgrade_check: false,
            upgrade_checked: AtomicBool::new(false),
            client_build_id: CLIENT_BUILD_ID.to_string(),
            client_exe_path,
            daemon_exe: None,
            auto_spawn_idle_exit: default_auto_spawn_idle_exit(),
            client: tokio::sync::Mutex::new(None),
            subscribed_topics: Mutex::new(BTreeSet::new()),
            notifications_tx,
            transport_events_tx,
            connection_gen: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Suppresses stderr lifecycle notices (for example when `--json` or raw TUI mode is active).
    #[must_use]
    pub fn with_quiet_notices(mut self, quiet: bool) -> Self {
        self.quiet_notices = quiet;
        self
    }

    /// Disables the local build-freshness check (used by explicit `daemon stop` / `daemon restart`).
    #[must_use]
    pub fn with_skip_upgrade_check(mut self, skip: bool) -> Self {
        self.skip_upgrade_check = skip;
        self
    }

    /// Overrides the client build fingerprint and executable path used for stale-daemon checks.
    #[must_use]
    pub fn with_build_identity(mut self, build_id: String, exe_path: Option<String>) -> Self {
        self.client_build_id = build_id;
        self.client_exe_path = exe_path;
        self
    }

    /// Overrides the executable spawned when auto-starting a local daemon (defaults to `current_exe()`).
    #[must_use]
    pub fn with_daemon_exe(mut self, exe: PathBuf) -> Self {
        self.daemon_exe = Some(exe);
        self
    }

    /// Overrides the `--idle-exit` argument passed when auto-spawning a local daemon.
    #[must_use]
    pub fn with_auto_spawn_idle_exit(mut self, idle_exit: String) -> Self {
        self.auto_spawn_idle_exit = idle_exit;
        self
    }

    /// Probes the socket with a real `UnixStream::connect` (never `try_exists`), spawning an
    /// on-demand local daemon with `--idle-exit` only when unreachable (`NotFound` / `ConnectionRefused`)
    /// and `auto_start` is enabled.
    async fn ensure_daemon_running(&self) -> Result<(), ProtocolError> {
        if !self.auto_start {
            return Ok(());
        }
        let exe_opt = self
            .daemon_exe
            .clone()
            .or_else(|| std::env::current_exe().ok());
        // best-effort: fall through to connect so callers get uniform errors if auto-spawn fails.
        let _ = yunta_client::socket::ensure_local_daemon_running(
            &self.socket_path,
            exe_opt.as_deref(),
            &self.auto_spawn_idle_exit,
        )
        .await;
        Ok(())
    }

    /// Waits for a stopping local daemon to release `<socket>.lock` and close its socket.
    pub async fn wait_for_daemon_stop(socket_path: &Path) -> bool {
        for _ in 0..DAEMON_STOP_POLL_ATTEMPTS {
            let locked = yunta_server::socket::DaemonLock::is_locked(socket_path);
            let reachable = tokio::net::UnixStream::connect(socket_path).await.is_ok();
            if !locked && !reachable {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(DAEMON_START_POLL_MS)).await;
        }
        false
    }

    async fn maybe_handoff_stale_daemon(
        &self,
        fresh: yunta_client::socket::UnixSocketClient,
    ) -> Result<yunta_client::socket::UnixSocketClient, ProtocolError> {
        if self.skip_upgrade_check || self.upgrade_checked.swap(true, Ordering::SeqCst) {
            return Ok(fresh);
        }
        let Some(server_build) = fresh.server_info().build_id.clone() else {
            return Ok(fresh);
        };
        if server_build == self.client_build_id {
            return Ok(fresh);
        }

        let status: Option<yunta_protocol::views::DaemonStatusView> = fresh
            .call_raw(Method::DaemonStatus.name(), serde_json::json!({}))
            .await
            .ok()
            .and_then(|v| serde_json::from_value(v).ok());

        let server_exe = status
            .as_ref()
            .and_then(|s| s.exe_path.clone())
            .or_else(|| fresh.server_info().exe_path.clone())
            .map(|p| canonical_exe_path(Path::new(&p)));
        let client_exe = self
            .client_exe_path
            .as_deref()
            .map(|p| canonical_exe_path(Path::new(p)));

        let same_exe =
            matches!((server_exe.as_deref(), client_exe.as_deref()), (Some(a), Some(b)) if a == b);
        let live_runs = status.as_ref().map_or(usize::MAX, |s| s.live_runs);
        let active_clients = status.as_ref().map_or(usize::MAX, |s| s.active_clients);

        if self.auto_start && same_exe && live_runs == 0 && active_clients <= 1 {
            // Safe idle upgrade handoff: stop stale daemon, wait for lock release, respawn, reconnect.
            // best-effort: ask stale idle daemon to stop cleanly.
            let _ = fresh
                .call_raw(Method::DaemonStop.name(), serde_json::json!({}))
                .await;
            drop(fresh);
            if !Self::wait_for_daemon_stop(&self.socket_path).await {
                return Err(ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("daemon_stop_timeout"),
                    "timed out waiting for stale local daemon to stop; run `yunta daemon restart`",
                ));
            }
            self.ensure_daemon_running().await?;
            let reconnected = yunta_client::socket::UnixSocketClient::connect(
                &self.socket_path,
                "yunta",
                env!("CARGO_PKG_VERSION"),
                self.surface,
            )
            .await?;
            if !self.quiet_notices {
                eprintln!("yunta: restarted idle local daemon for updated binary");
            }
            return Ok(reconnected);
        }

        if !self.quiet_notices {
            let reason = if !same_exe {
                "running daemon uses a different binary path"
            } else if live_runs > 0 {
                "active runs in progress"
            } else if active_clients > 1 {
                "other clients connected"
            } else {
                "auto-start disabled"
            };
            eprintln!(
                "yunta: warning: local daemon build `{server_build}` differs from CLI build `{}` ({reason}); run `yunta daemon restart` when ready",
                self.client_build_id
            );
        }
        Ok(fresh)
    }

    async fn get_or_connect(
        &self,
        force_reconnect: bool,
    ) -> Result<yunta_client::socket::UnixSocketClient, ProtocolError> {
        let mut guard = self.client.lock().await;
        let was_connected = guard.is_some();
        if !force_reconnect {
            if let Some(existing) = guard.as_ref() {
                if !existing.is_closed() {
                    return Ok(existing.clone());
                }
            }
        }
        self.ensure_daemon_running().await?;
        let connected = yunta_client::socket::UnixSocketClient::connect(
            &self.socket_path,
            "yunta",
            env!("CARGO_PKG_VERSION"),
            self.surface,
        )
        .await?;
        let fresh = self.maybe_handoff_stale_daemon(connected).await?;

        // Advance generation and install replacement client BEFORE spawning/notifying so a
        // superseded connection's teardown can never emit Disconnected after Reconnected.
        let my_gen = self.connection_gen.fetch_add(1, Ordering::AcqRel) + 1;
        *guard = Some(fresh.clone());

        // Bridge notifications and lifecycle events from this connection into stable channels.
        let gen_ref = Arc::clone(&self.connection_gen);
        let mut rx = fresh.subscribe_notifications();
        let mut closed_rx = fresh.subscribe_closed();
        let relay = self.notifications_tx.clone();
        let ev_relay = self.transport_events_tx.clone();
        tokio::spawn(async move {
            loop {
                if *closed_rx.borrow() {
                    if gen_ref.load(Ordering::Acquire) == my_gen {
                        // best-effort: notify TUI immediately when socket EOF closes connection.
                        let _ = ev_relay.send(yunta_tui::TransportEvent::Disconnected(
                            "Local daemon socket closed.".to_string(),
                        ));
                    }
                    break;
                }
                tokio::select! {
                    biased;
                    changed = closed_rx.changed() => {
                        if changed.is_err() || *closed_rx.borrow() {
                            if gen_ref.load(Ordering::Acquire) == my_gen {
                                // best-effort: notify TUI immediately when socket EOF closes connection.
                                let _ = ev_relay.send(yunta_tui::TransportEvent::Disconnected(
                                    "Local daemon socket closed.".to_string(),
                                ));
                            }
                            break;
                        }
                    }
                    msg = rx.recv() => match msg {
                        Ok(notif) => {
                            // best-effort: forward notification to active TUI/host listeners.
                            let _ = relay.send(notif.clone());
                            // best-effort: forward lifecycle-aware push event to TUI performer.
                            let _ = ev_relay.send(yunta_tui::TransportEvent::Notification(notif));
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            // best-effort: propagate lag so TUI triggers full snapshot resync.
                            let _ = ev_relay.send(yunta_tui::TransportEvent::Lagged(skipped));
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            if gen_ref.load(Ordering::Acquire) == my_gen {
                                // best-effort: notify TUI immediately so Offline banner shows and confirms disarm.
                                let _ = ev_relay.send(yunta_tui::TransportEvent::Disconnected(
                                    "Local daemon socket closed.".to_string(),
                                ));
                            }
                            break;
                        }
                    }
                }
            }
        });

        // Re-subscribe any active topics transparently across reconnects.
        let active_topics: Vec<String> = self
            .subscribed_topics
            .lock()
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default();
        for topic in active_topics {
            // best-effort: restore active subscriptions after reconnect.
            let _ = fresh.subscribe(&topic, None).await;
        }

        if was_connected {
            // best-effort: notify TUI that local daemon socket re-established.
            let _ = self
                .transport_events_tx
                .send(yunta_tui::TransportEvent::Reconnected);
        }
        Ok(fresh)
    }

    async fn call_inner(&self, method: Method, params: Value) -> Result<Value, ProtocolError> {
        let client = self.get_or_connect(false).await?;
        match client.call_raw(method.name(), params.clone()).await {
            Ok(val) => Ok(val),
            Err(err) if yunta_client::socket::should_retry_on_reconnect(method, &err) => {
                let fresh = self.get_or_connect(true).await?;
                fresh.call_raw(method.name(), params).await
            }
            Err(err) => Err(err),
        }
    }

    async fn subscribe_inner(
        &self,
        topic: &str,
        since_revision: Option<u64>,
    ) -> Result<(), ProtocolError> {
        let client = self.get_or_connect(false).await?;
        let res = match client.subscribe(topic, since_revision).await {
            Ok(_) => Ok(()),
            Err(err) if err.code == ErrorCode::Unavailable => {
                let already_tracked = self
                    .subscribed_topics
                    .lock()
                    .map(|set| set.contains(topic))
                    .unwrap_or(false);
                let fresh = self.get_or_connect(true).await?;
                if already_tracked && since_revision.is_none() {
                    Ok(())
                } else {
                    fresh.subscribe(topic, since_revision).await.map(|_| ())
                }
            }
            Err(err) => Err(err),
        };
        if res.is_ok() {
            if let Ok(mut set) = self.subscribed_topics.lock() {
                set.insert(topic.to_string());
            }
        }
        res
    }

    async fn unsubscribe_inner(&self, topic: &str) -> Result<(), ProtocolError> {
        if let Ok(mut set) = self.subscribed_topics.lock() {
            set.remove(topic);
        }
        let existing = self.client.lock().await.clone();
        if let Some(client) = existing.filter(|c| !c.is_closed()) {
            client.unsubscribe(topic).await.map(|_| ())?;
        }
        Ok(())
    }
}

#[cfg(unix)]
impl commands::CliTransport for SocketRpcTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> BoxFuture<'a, Result<Value, ProtocolError>> {
        Box::pin(async move { self.call_inner(method, params).await })
    }

    fn subscribe_topic<'a>(
        &'a self,
        topic: &'a str,
        since_revision: Option<u64>,
    ) -> BoxFuture<'a, Result<Option<broadcast::Receiver<RpcNotification>>, ProtocolError>> {
        Box::pin(async move {
            let rx = self.notifications_tx.subscribe();
            self.subscribe_inner(topic, since_revision).await?;
            Ok(Some(rx))
        })
    }

    fn unsubscribe_topic<'a>(&'a self, topic: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // best-effort: release run follow subscription once the command finishes.
            let _ = self.unsubscribe_inner(topic).await;
        })
    }
}

#[cfg(unix)]
impl yunta_mcp::McpTransport for SocketRpcTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> BoxFuture<'a, Result<Value, ProtocolError>> {
        Box::pin(async move { self.call_inner(method, params).await })
    }
}

#[cfg(unix)]
impl yunta_tui::TuiTransport for SocketRpcTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> BoxFuture<'a, Result<Value, ProtocolError>> {
        Box::pin(async move { self.call_inner(method, params).await })
    }

    fn subscribe<'a>(
        &'a self,
        topic: &'a str,
        since_revision: Option<u64>,
    ) -> BoxFuture<'a, Result<(), ProtocolError>> {
        Box::pin(async move { self.subscribe_inner(topic, since_revision).await })
    }

    fn unsubscribe<'a>(&'a self, topic: &'a str) -> BoxFuture<'a, Result<(), ProtocolError>> {
        Box::pin(async move { self.unsubscribe_inner(topic).await })
    }

    fn notifications(&self) -> Option<broadcast::Receiver<RpcNotification>> {
        Some(self.notifications_tx.subscribe())
    }

    fn transport_events(&self) -> Option<broadcast::Receiver<yunta_tui::TransportEvent>> {
        Some(self.transport_events_tx.subscribe())
    }
}
