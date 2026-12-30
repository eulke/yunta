//! Yunta protocol client: transport-free [`core::ClientCore`] plus optional
//! feature-gated transports.
//!
//! Its map:
//!
//! - `core`: Transport-free handshake, request builder, and revision-gap tracker (`wasm32`-ready).
//! - `home`: The folder of the person and the data folder of this computer (enabled by `https`).
//! - `credentials`: Optional per-server short-lived OIDC credential store (`~/.yunta/credentials.json`, enabled by `https`).
//! - `socket`: Optional Unix domain socket JSON-RPC 2.0 client (enabled by the `socket` feature).
//! - `http`: Optional cross-platform HTTP/HTTPS (TLS 1.3) JSON-RPC 2.0 client with bearer auth (enabled by the `https` feature).
//! - `oidc`: Optional cross-platform OIDC PKCE and Device Authorization Grant client flow (enabled by `https`).
//! - `ws`: Optional authenticated remote WebSocket (`wss://` / `ws://`) push subscription client with TLS 1.3, mTLS, jittered reconnect, and revision-gap resync (enabled by `https`).

pub mod core;
#[cfg(feature = "https")]
pub mod credentials;
#[cfg(feature = "https")]
pub mod home;
#[cfg(feature = "https")]
pub mod http;
#[cfg(feature = "https")]
pub mod oidc;
#[cfg(feature = "socket")]
pub mod socket;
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

/// Plain-English description of an [`std::io::ErrorKind`] without exposing raw OS error numbers.
#[cfg(any(feature = "socket", feature = "https"))]
#[must_use]
pub(crate) fn io_kind_description(kind: std::io::ErrorKind) -> &'static str {
    use std::io::ErrorKind;
    match kind {
        ErrorKind::NotFound => "not found",
        ErrorKind::PermissionDenied => "permission denied",
        ErrorKind::ConnectionRefused => "connection refused",
        ErrorKind::ConnectionReset => "connection reset",
        ErrorKind::ConnectionAborted => "connection aborted",
        ErrorKind::NotConnected => "not connected",
        ErrorKind::AddrInUse => "address already in use",
        ErrorKind::AddrNotAvailable => "address not available",
        ErrorKind::BrokenPipe => "broken pipe",
        ErrorKind::TimedOut => "timed out",
        ErrorKind::UnexpectedEof => "unexpected end of stream",
        ErrorKind::NetworkUnreachable => "network unreachable",
        ErrorKind::HostUnreachable => "host unreachable",
        ErrorKind::WouldBlock => "operation would block",
        ErrorKind::InvalidInput | ErrorKind::InvalidData => "invalid input or data",
        _ => "I/O error",
    }
}

/// Whether `err` says this client reached no daemon, so the call never arrived: no socket or
/// server took the connection, a daemon the client started did not come up, or the connection
/// was closed before the request left. Not an error a daemon answered with, nor a connection
/// that dropped once the request left, which a daemon may have read.
#[must_use]
pub fn reached_no_daemon(err: &yunta_protocol::error::ProtocolError) -> bool {
    use yunta_protocol::error::{rule, ErrorCode};

    match err.code {
        ErrorCode::Unavailable => matches!(
            err.rule.as_deref(),
            Some(
                rule::DAEMON_UNREACHABLE
                    | rule::DAEMON_START_TIMEOUT
                    | rule::DAEMON_SPAWN_FAILED
                    | rule::DAEMON_CONNECT_ABORTED
                    | rule::DAEMON_CLOSED
                    | rule::DAEMON_STALE_SOCKET
                    | rule::DAEMON_PERMISSION_DENIED
                    | rule::SERVER_UNREACHABLE
                    | rule::TLS_UNTRUSTED
                    | rule::NETWORK_UNREACHABLE
                    | rule::WS_CONNECT
            )
        ),
        ErrorCode::Forbidden => err.rule.as_deref() == Some(rule::DAEMON_PERMISSION_DENIED),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use yunta_protocol::error::{rule, ErrorCode, ProtocolError};

    use super::*;

    #[test]
    fn reached_no_daemon_separates_pre_send_from_lost_after_send() {
        let pre_send = [
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::DAEMON_UNREACHABLE),
                "not running",
            ),
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::DAEMON_START_TIMEOUT),
                "start timeout",
            ),
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::DAEMON_SPAWN_FAILED),
                "spawn failed",
            ),
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::DAEMON_CONNECT_ABORTED),
                "aborted",
            ),
            ProtocolError::new(ErrorCode::Unavailable, Some(rule::DAEMON_CLOSED), "closed"),
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::DAEMON_STALE_SOCKET),
                "stale socket",
            ),
            ProtocolError::new(
                ErrorCode::Forbidden,
                Some(rule::DAEMON_PERMISSION_DENIED),
                "permission denied",
            ),
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::SERVER_UNREACHABLE),
                "server unreachable",
            ),
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::TLS_UNTRUSTED),
                "untrusted certificate",
            ),
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::NETWORK_UNREACHABLE),
                "network unreachable",
            ),
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::WS_CONNECT),
                "ws connect failed",
            ),
        ];
        for err in &pre_send {
            assert!(reached_no_daemon(err), "expected pre-send true: {err:?}");
        }

        let after_send_or_server = [
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::DAEMON_DISCONNECTED),
                "lost reply",
            ),
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::REQUEST_TIMEOUT),
                "timed out awaiting reply",
            ),
            ProtocolError::new(ErrorCode::Unavailable, Some(rule::HTTP_STATUS), "HTTP 500"),
            ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some(rule::HTTP_STATUS),
                "HTTP 401",
            ),
            ProtocolError::internal("daemon internal failure"),
        ];
        for err in &after_send_or_server {
            assert!(
                !reached_no_daemon(err),
                "expected pre-send false for lost-after-send or server reply: {err:?}"
            );
        }
    }
}
