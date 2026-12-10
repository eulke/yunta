//! Shared test fixtures, Unix-socket MCP test server, and scripted scenarios
//! for compiled Rust provider protocol doubles (`fake-claude`, `fake-codex`, `fake-acp`).
//!
//! Its map:
//!
//! - `script`: Scripted [`script::DoubleScript`] and [`script::TurnAction`] scenarios plus `session-bridge` invocation helper.
//! - `tool_server`: Minimal Unix-domain-socket MCP JSON-RPC [`tool_server::TestToolServer`].

pub mod script;
pub mod tool_server;
