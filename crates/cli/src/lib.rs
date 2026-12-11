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

#[cfg(unix)]
use std::collections::BTreeSet;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
#[cfg(unix)]
use std::sync::Mutex;

use serde_json::Value;
#[cfg(unix)]
use tokio::sync::broadcast;
use yunta_domain::event::Surface;
#[cfg(unix)]
use yunta_protocol::error::ErrorCode;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Method;
#[cfg(unix)]
use yunta_protocol::rpc::RpcNotification;

/// Maximum poll iterations waiting for a freshly auto-started local daemon socket.
#[cfg(unix)]
const DAEMON_START_POLL_ATTEMPTS: usize = 50;

/// Milliseconds between polls when waiting for an auto-started local daemon socket.
#[cfg(unix)]
const DAEMON_START_POLL_MS: u64 = 50;

/// Capacity of the transport notification relay broadcast channel.
#[cfg(unix)]
const TRANSPORT_NOTIFICATION_CAPACITY: usize = 256;

/// Default local daemon socket path inside the user's home directory (`~/.yunta/daemon.sock`).
#[must_use]
pub fn default_socket_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("YUNTA_SOCKET") {
        if !explicit.is_empty() {
            return PathBuf::from(explicit);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".yunta").join("daemon.sock");
    }
    std::env::temp_dir().join("yunta-daemon.sock")
}

/// Default person configuration/workflow layer directory (`~/.yunta`).
#[must_use]
pub fn default_person_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".yunta");
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        return PathBuf::from(profile).join(".yunta");
    }
    std::env::temp_dir().join("yunta-person")
}

/// Default local daemon data directory (`~/.yunta/data`).
#[must_use]
pub fn default_data_dir() -> PathBuf {
    default_person_dir().join("data")
}

/// Cross-platform HTTP JSON-RPC 2.0 transport connecting CLI, MCP, or TUI
/// to a remote Yunta server on macOS, Linux, and Windows.
pub struct HttpRpcTransport {
    endpoint: String,
    token: String,
    surface: Surface,
}

impl HttpRpcTransport {
    /// Creates a new remote HTTP transport targeting `endpoint` with bearer `token`.
    #[must_use]
    pub fn new(endpoint: String, token: String, surface: Surface) -> Self {
        Self {
            endpoint,
            token,
            surface,
        }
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
}

impl commands::CliTransport for HttpRpcTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProtocolError>> + Send + 'a>> {
        Box::pin(async move { self.call_inner(method, params).await })
    }
}

impl yunta_mcp::McpTransport for HttpRpcTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProtocolError>> + Send + 'a>> {
        Box::pin(async move { self.call_inner(method, params).await })
    }
}

impl yunta_tui::TuiTransport for HttpRpcTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProtocolError>> + Send + 'a>> {
        Box::pin(async move { self.call_inner(method, params).await })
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
    client: tokio::sync::Mutex<Option<yunta_client::socket::UnixSocketClient>>,
    subscribed_topics: Mutex<BTreeSet<String>>,
    notifications_tx: broadcast::Sender<RpcNotification>,
}

#[cfg(unix)]
impl SocketRpcTransport {
    /// Creates a new persistent transport targeting `socket_path` under `surface`.
    #[must_use]
    pub fn new(socket_path: PathBuf, surface: Surface, auto_start: bool) -> Self {
        let (notifications_tx, _) = broadcast::channel(TRANSPORT_NOTIFICATION_CAPACITY);
        Self {
            socket_path,
            surface,
            auto_start,
            client: tokio::sync::Mutex::new(None),
            subscribed_topics: Mutex::new(BTreeSet::new()),
            notifications_tx,
        }
    }

    async fn ensure_daemon_running(&self) -> Result<(), ProtocolError> {
        if tokio::fs::try_exists(&self.socket_path)
            .await
            .unwrap_or(false)
        {
            return Ok(());
        }
        if !self.auto_start {
            return Ok(());
        }
        if let Ok(exe) = std::env::current_exe() {
            // best-effort: spawn local daemon on demand for the first client call.
            let _ = std::process::Command::new(exe)
                .args([
                    "daemon",
                    "start",
                    "--socket",
                    &self.socket_path.to_string_lossy(),
                ])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            for _ in 0..DAEMON_START_POLL_ATTEMPTS {
                if tokio::fs::try_exists(&self.socket_path)
                    .await
                    .unwrap_or(false)
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(DAEMON_START_POLL_MS)).await;
            }
        }
        Ok(())
    }

    async fn get_or_connect(
        &self,
        force_reconnect: bool,
    ) -> Result<yunta_client::socket::UnixSocketClient, ProtocolError> {
        let mut guard = self.client.lock().await;
        if !force_reconnect {
            if let Some(existing) = guard.as_ref() {
                if !existing.is_closed() {
                    return Ok(existing.clone());
                }
            }
        }
        self.ensure_daemon_running().await?;
        let fresh = yunta_client::socket::UnixSocketClient::connect(
            &self.socket_path,
            "yunta",
            env!("CARGO_PKG_VERSION"),
            self.surface,
        )
        .await?;

        // Bridge notifications from this connection into the transport's stable channel.
        let mut rx = fresh.subscribe_notifications();
        let relay = self.notifications_tx.clone();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(notif) => {
                        // best-effort: forward notification to active TUI/host listeners.
                        let _ = relay.send(notif);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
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

        *guard = Some(fresh.clone());
        Ok(fresh)
    }

    async fn call_inner(&self, method: Method, params: Value) -> Result<Value, ProtocolError> {
        let client = self.get_or_connect(false).await?;
        match client.call_raw(method.name(), params.clone()).await {
            Ok(val) => Ok(val),
            Err(err) if should_retry_on_reconnect(method, &err) => {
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
        let client = self.get_or_connect(false).await?;
        client.unsubscribe(topic).await.map(|_| ())
    }
}

#[cfg(unix)]
fn should_retry_on_reconnect(method: Method, err: &ProtocolError) -> bool {
    if err.code != ErrorCode::Unavailable {
        return false;
    }
    match err.rule.as_deref() {
        // Request failed before leaving the client process — safe to reconnect and send once.
        Some("daemon_closed") => true,
        // Connection dropped after sending — only retry read-only methods, never non-idempotent writes.
        Some("daemon_disconnected") => is_read_only_method(method),
        _ => false,
    }
}

#[cfg(unix)]
const fn is_read_only_method(method: Method) -> bool {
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
            | Method::DeploymentStatus
    )
}

#[cfg(unix)]
impl commands::CliTransport for SocketRpcTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProtocolError>> + Send + 'a>> {
        Box::pin(async move { self.call_inner(method, params).await })
    }
}

#[cfg(unix)]
impl yunta_mcp::McpTransport for SocketRpcTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProtocolError>> + Send + 'a>> {
        Box::pin(async move { self.call_inner(method, params).await })
    }
}

#[cfg(unix)]
impl yunta_tui::TuiTransport for SocketRpcTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProtocolError>> + Send + 'a>> {
        Box::pin(async move { self.call_inner(method, params).await })
    }

    fn subscribe<'a>(
        &'a self,
        topic: &'a str,
        since_revision: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = Result<(), ProtocolError>> + Send + 'a>> {
        Box::pin(async move { self.subscribe_inner(topic, since_revision).await })
    }

    fn unsubscribe<'a>(
        &'a self,
        topic: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), ProtocolError>> + Send + 'a>> {
        Box::pin(async move { self.unsubscribe_inner(topic).await })
    }

    fn notifications(&self) -> Option<broadcast::Receiver<RpcNotification>> {
        Some(self.notifications_tx.subscribe())
    }
}
