//! Yunta protocol client: transport-free [`core::ClientCore`] plus optional
//! feature-gated transports.
//!
//! Its map:
//!
//! - `core`: Transport-free handshake, request builder, and revision-gap tracker (`wasm32`-ready).
//! - `browser`: Optional browser HTTP/RPC framing transport (`wasm32`-ready, enabled by the `browser` feature).
//! - `socket`: Optional Unix domain socket JSON-RPC 2.0 client (enabled by the `socket` feature).
//! - `http`: Optional cross-platform HTTP/1.1 JSON-RPC 2.0 client with bearer auth (enabled by the `https` feature).

#[cfg(feature = "browser")]
pub mod browser;
pub mod core;
#[cfg(feature = "https")]
pub mod http;
#[cfg(feature = "socket")]
pub mod socket;
