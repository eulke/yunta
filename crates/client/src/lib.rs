//! Yunta protocol client: transport-free [`core::ClientCore`] plus optional
//! feature-gated transports.
//!
//! Its map:
//!
//! - `core`: Transport-free handshake, request builder, and revision-gap tracker (`wasm32`-ready).
//! - `socket`: Optional Unix domain socket JSON-RPC 2.0 client (enabled by the `socket` feature).

pub mod core;
#[cfg(feature = "socket")]
pub mod socket;
