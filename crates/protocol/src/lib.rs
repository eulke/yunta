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
//! - `thread`: The run told from top to bottom, [`thread::RunThread`], with the plan and the changes it opens.
//! - `usage`: What a run used, by model and by step, [`usage::UsageView`], and what is known of prices and plans.
//! - `side_chat`: A person's own questions about a run, [`side_chat::SideChat`], and what they cite.
//! - `mark`: Which sign each state of this crate has on every screen.
//! - `bridges`: What a bridge can call and for whom, [`bridges::OnBehalfOf`] and [`bridges::BridgeUse`].
//! - `connectors`: Settings for programs managed by the host and the projects each source can reach.
//! - `settings`: Shared defaults grouped by project owner.
//! - `methods`: Closed [`methods::Method`] enum, [`methods::Role`], [`methods::Capability`], and [`methods::methods_document`].

pub mod bridges;
pub mod connectors;
pub mod error;
mod mark;
pub mod methods;
pub mod rpc;
pub mod settings;
pub mod side_chat;
pub mod thread;
pub mod usage;
pub mod views;

/// Re-exported JSON value type so transport-free clients need no extra direct crate dependency.
pub type JsonValue = serde_json::Value;

/// Serializes a protocol parameter struct into a [`JsonValue`].
pub fn to_value_checked<T: serde::Serialize>(value: &T) -> Result<JsonValue, error::ProtocolError> {
    serde_json::to_value(value).map_err(|e| {
        error::ProtocolError::invalid(
            "serialize_params",
            format!("cannot serialize request parameters: {e}"),
        )
    })
}
