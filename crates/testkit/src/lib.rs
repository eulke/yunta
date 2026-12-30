//! Shared test fixtures, Unix-socket MCP test server, and scripted scenarios
//! for compiled Rust provider protocol doubles (`fake-claude`, `fake-codex`, `fake-acp`).
//!
//! Its map:
//!
//! - `agent_double`: In-process protocol-speaking [`agent_double::ProtocolTestProvider`] over `RunToolServer`.
//! - `counting`: Agents that only say what each turn used, and prices that go with them.
//! - `host`: The daemon account a test hands in ([`host::host_paths`]): a temporary home and the test's `PATH`.
//! - `manual`: What the pages of the manual show: their blocks, and the `yunta` commands in them.
//! - `model_picker`: The [`model_picker::ModelPickerScript`] every other model picker runs, and what a picker shows as the scripts state it.
//! - `models`: What each CLI answers when it is asked for its models, derived from one list of [`models::DoubleModel`].
//! - `new_run`: The [`new_run::NewRunScript`] every New run screen runs, step by step.
//! - `parity`: Canonical event-log normalizer and byte-equality assertions for cross-surface parity tests.
//! - `personal`: What a compiled double loads of the person's own content, from where the real CLI loads it.
//! - `plans`: Seven plans about seven kinds of work, and the least a plan can say for a test about something else.
//! - `quota`: What each CLI answers when it is asked what is left of a plan, derived from one list of [`quota::DoubleWindow`].
//! - `run_thread`: A run in every state a person can find it in, as [`run_thread::RecordedRun`]s every screen draws.
//! - `run_window`: The [`run_window::RunWindowScript`] every screen of a run runs, step by step.
//! - `script`: Scripted [`script::DoubleScript`] and [`script::TurnAction`] scenarios plus `session-bridge` invocation helper.
//! - `spent`: The tokens a compiled double counts.
//! - `tool_server`: Minimal Unix-domain-socket MCP JSON-RPC [`tool_server::TestToolServer`].
//! - `usage`: What an agent scripted in a test says it used.

pub mod agent_double;
pub mod counting;
pub mod host;
pub mod manual;
pub mod model_picker;
pub mod models;
pub mod new_run;
pub mod parity;
pub mod personal;
pub mod plans;
pub mod quota;
pub mod run_thread;
pub mod run_window;
pub mod script;
pub mod spent;
pub mod tool_server;
pub mod usage;
