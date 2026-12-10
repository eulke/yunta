//! Daemon-to-client JSON-RPC 2.0 protocol, snapshot views, structured errors,
//! authorization roles, and schema registry.
//!
//! Compiles cleanly for `wasm32-unknown-unknown` with zero async or I/O crates.
//!
//! Its map:
//!
//! - `error`: Closed [`error::ErrorCode`] enum and structured [`error::ProtocolError`].
//! - `rpc`: Line-framed JSON-RPC 2.0 types and defensive [`rpc::parse_frame`] parser.
//! - `views`: Folded [`views::RunView`], [`views::DecisionView`], notes, round diffs, and graph views.
//! - `methods`: Closed [`methods::Method`] enum, [`methods::Role`], [`methods::Capability`], and [`methods::methods_document`].

pub mod error;
pub mod methods;
pub mod rpc;
pub mod views;

/// Re-exported JSON value type so transport-free clients need no extra direct crate dependency.
pub type JsonValue = serde_json::Value;

/// Serializes a protocol parameter struct into a [`JsonValue`].
pub fn to_value_checked<T: serde::Serialize>(value: &T) -> Result<JsonValue, error::ProtocolError> {
    serde_json::to_value(value)
        .map_err(|e| error::ProtocolError::invalid("serialize_params", e.to_string()))
}
