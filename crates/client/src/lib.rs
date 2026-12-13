//! Yunta protocol client: transport-free [`core::ClientCore`] plus optional
//! feature-gated transports.
//!
//! Its map:
//!
//! - `core`: Transport-free handshake, request builder, and revision-gap tracker (`wasm32`-ready).
//! - `bridge`: Optional shared bridge command parser, fail-closed HMAC verifier, gate link minter, and `events.since`/`events.ack` polling loop (enabled by `https`).
//! - `browser`: Optional browser HTTP/RPC framing transport (`wasm32`-ready, enabled by the `browser` feature).
//! - `credentials`: Optional per-server short-lived OIDC credential store (`~/.yunta/credentials.json`, enabled by `https`).
//! - `socket`: Optional Unix domain socket JSON-RPC 2.0 client (enabled by the `socket` feature).
//! - `http`: Optional cross-platform HTTP/HTTPS (TLS 1.3) JSON-RPC 2.0 client with bearer auth (enabled by the `https` feature).
//! - `oidc`: Optional cross-platform OIDC PKCE and Device Authorization Grant client flow (enabled by `https`).
//! - `ws`: Optional authenticated remote WebSocket (`wss://` / `ws://`) push subscription client with TLS 1.3, mTLS, jittered reconnect, and revision-gap resync (enabled by `https`).

#[cfg(feature = "https")]
pub mod bridge;
#[cfg(feature = "browser")]
pub mod browser;
pub mod core;
#[cfg(feature = "https")]
pub mod credentials;
#[cfg(feature = "https")]
pub mod http;
#[cfg(feature = "https")]
pub mod oidc;
#[cfg(feature = "socket")]
pub mod socket;
#[cfg(feature = "https")]
pub mod ws;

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
