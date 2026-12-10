//! Pure confined execution primitives shared by `yunta-engine` and standalone workers.
//!
//! This crate never depends on `yunta-store`, `yunta-forge`, or `yunta-engine`.
//!
//! Its map:
//!
//! - `distill`: Deterministic output distillation (`limits.tool_output_inline`) and line-sliced reading.
//! - `command`: Sandboxed shell command runner (`run_confined_command`) with redaction and timeout.
//! - `judge`: Four-phase criterion/guard judge (`base`, `proof`, `work`, `delivery`) with compile fast-fail.
//! - `prompt`: Immutable-to-volatile KV-cache prompt compiler and deterministic [`prompt::HandoverDigest`].

pub mod command;
pub mod distill;
pub mod judge;
pub mod prompt;
