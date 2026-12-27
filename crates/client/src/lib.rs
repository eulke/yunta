//! Yunta protocol client: transport-free [`core::ClientCore`] plus optional
//! feature-gated transports.
//!
//! Its map:
//!
//! - `core`: Transport-free handshake, request builder, and revision-gap tracker (`wasm32`-ready).
//! - `bridge`: Optional shared bridge command parser, fail-closed HMAC verifier, gate link minter, and `events.since`/`events.ack` polling loop (enabled by `https`).
//! - `command_words`: Optional reader of the words of a `/yunta` command, shared by every connector (enabled by `https`).
//! - `not_started`: Optional submission of the work of a ticket, with what its person is told of the part that has no new run (enabled by `https`).
//! - `credentials`: Optional per-server short-lived OIDC credential store (`~/.yunta/credentials.json`, enabled by `https`).
//! - `socket`: Optional Unix domain socket JSON-RPC 2.0 client (enabled by the `socket` feature).
//! - `http`: Optional cross-platform HTTP/HTTPS (TLS 1.3) JSON-RPC 2.0 client with bearer auth (enabled by the `https` feature).
//! - `oidc`: Optional cross-platform OIDC PKCE and Device Authorization Grant client flow (enabled by `https`).
//! - `written_command`: Optional choice of the run a `/yunta` command goes to on a ticket or in a channel, and the question when several fit (enabled by `https`).
//! - `ws`: Optional authenticated remote WebSocket (`wss://` / `ws://`) push subscription client with TLS 1.3, mTLS, jittered reconnect, and revision-gap resync (enabled by `https`).

#[cfg(feature = "https")]
pub mod bridge;
#[cfg(feature = "https")]
pub mod command_words;
pub mod core;
#[cfg(feature = "https")]
pub mod credentials;
#[cfg(feature = "https")]
pub mod http;
#[cfg(feature = "https")]
pub mod not_started;
#[cfg(feature = "https")]
pub mod oidc;
#[cfg(feature = "socket")]
pub mod socket;
#[cfg(feature = "https")]
pub mod written_command;
#[cfg(feature = "https")]
pub mod ws;

use std::path::{Path, PathBuf};

/// Default auto-idle timeout passed when CLI, TUI, MCP, or Desktop auto-starts a local daemon (`15m`).
pub const DEFAULT_AUTO_SPAWN_IDLE_EXIT: &str = "15m";

/// Returns the configured `--idle-exit` duration string for auto-spawned local daemons
/// (`YUNTA_DAEMON_IDLE_EXIT`, defaulting to `15m`).
#[must_use]
pub fn default_auto_spawn_idle_exit() -> String {
    std::env::var("YUNTA_DAEMON_IDLE_EXIT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_AUTO_SPAWN_IDLE_EXIT.to_string())
}

/// Strips a trailing Linux `/proc/self/exe` `" (deleted)"` suffix when a running binary has
/// been replaced atomically on disk.
#[must_use]
pub fn strip_deleted_exe_suffix(path: &Path) -> PathBuf {
    let lossy = path.to_string_lossy();
    let stripped = lossy.strip_suffix(" (deleted)").unwrap_or(lossy.as_ref());
    PathBuf::from(stripped)
}

/// Normalizes an executable path by stripping any trailing `" (deleted)"` suffix and
/// canonicalizing symlinks when the path exists on disk.
#[must_use]
pub fn canonical_exe_path(path: &Path) -> String {
    let stripped = strip_deleted_exe_suffix(path);
    match std::fs::canonicalize(&stripped) {
        Ok(canon) => canon.to_string_lossy().into_owned(),
        Err(_) => stripped.to_string_lossy().into_owned(),
    }
}

/// Whether `err` says this client reached no daemon, so the call never arrived: no socket or
/// server took the connection, a daemon the client started did not come up, or the connection
/// was closed before the request left. Not an error a daemon answered with, nor a connection
/// that dropped once the request left, which a daemon may have read.
#[must_use]
pub fn reached_no_daemon(err: &yunta_protocol::error::ProtocolError) -> bool {
    err.code == yunta_protocol::error::ErrorCode::Unavailable
        && matches!(
            err.rule.as_deref(),
            Some(
                "daemon_unreachable"
                    | "daemon_start_timeout"
                    | "daemon_spawn_failed"
                    | "daemon_connect_aborted"
                    | "daemon_closed"
                    | "server_unreachable"
            )
        )
}
