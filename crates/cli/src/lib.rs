//! Library entry points for the `yunta` binary: cross-platform HTTP remote
//! transport, local Unix daemon transport, control MCP adapter, and internal
//! session helpers.
//!
//! Its map:
//! - `cli`: Complete `clap` command tree and `clap_complete` shell completions.
//! - `help`: Grouped root help template and Surco-styled argument parsing.
//! - `commands`: Protocol method routing and TTY-aware Surco terminal rendering.

pub mod cli;
pub mod commands;
pub mod help;

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use serde_json::Value;
use yunta_domain::event::Surface;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Method;

/// Maximum poll iterations waiting for a freshly auto-started local daemon socket.
#[cfg(unix)]
const DAEMON_START_POLL_ATTEMPTS: usize = 50;

/// Milliseconds between polls when waiting for an auto-started local daemon socket.
#[cfg(unix)]
const DAEMON_START_POLL_MS: u64 = 50;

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

/// Unix-socket transport connecting CLI, MCP, or TUI commands to a running `LocalDaemon`,
/// optionally auto-starting the daemon on demand when the socket is absent.
#[cfg(unix)]
pub struct SocketRpcTransport {
    socket_path: PathBuf,
    surface: Surface,
    auto_start: bool,
}

#[cfg(unix)]
impl SocketRpcTransport {
    /// Creates a new transport targeting `socket_path` under `surface`.
    #[must_use]
    pub const fn new(socket_path: PathBuf, surface: Surface, auto_start: bool) -> Self {
        Self {
            socket_path,
            surface,
            auto_start,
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

    async fn call_inner(&self, method: Method, params: Value) -> Result<Value, ProtocolError> {
        self.ensure_daemon_running().await?;
        let mut client = yunta_client::socket::UnixSocketClient::connect(
            &self.socket_path,
            "yunta",
            env!("CARGO_PKG_VERSION"),
            self.surface,
        )
        .await?;
        client.call_raw(method.name(), params).await
    }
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
}
