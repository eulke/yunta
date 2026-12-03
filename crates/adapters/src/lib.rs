//! The adapters that implement `yunta_core::port`: `claude-code`, `codex`,
//! `acp`, and `mock`.
//!
//! `claude-code` and `codex` each drive their own CLI; `mock` is what CI
//! exercises the engine against — the real drivers are each tested
//! against their own scripted fake binary, never a real LLM in CI. Its map:
//! `claude_code` and `mock` are the remaining legacy adapters; `driver` holds the
//! protocol driver contract, runtime registry, `acp`, and `codex`; `session`
//! holds what every adapter shares; `action` reads what a tool call does;
//! `mount` puts a session's skills where its CLI finds them; `failure` reads
//! what a CLI's failure says about a refusal; `reach` tells whether the service
//! a session talks to answers; `forge` builds the two forges behind
//! `yunta_core::port::Forge`.

// A panic is a bug, never a fallible path: production returns a typed
// error instead of unwrapping, expecting, indexing, or panicking.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::indexing_slicing
)]
// Tests are the one place a failed assertion is meant to abort. The panic
// family is lifted there by `clippy.toml`; `indexing_slicing` has no such
// switch, so it is lifted in test builds here. Integration tests are
// separate crates neither reaches.
#![cfg_attr(test, allow(clippy::indexing_slicing))]

mod action;
mod claude_code;
pub mod driver;
pub mod failure;
mod forge;
mod mock;
mod mount;
mod reach;
mod session;

pub use claude_code::{ClaudeCodeAdapter, ID as CLAUDE_CODE_ID};
pub use driver::{
    build_runtime, AcpDriver, CodexAppServerDriver, DriverRuntime, ProtocolDriver, CODEX_ID,
};
pub use forge::{GitHubForge, MockForge, MockForgeState, MockPullRequest};
pub use mock::{
    registry, FixtureError, MockDriver, MockEffect, MockFixture, MockOutcome, MockStep,
    OnInterrupt, RunPaths, SessionScript, TurnScript, CLAIMS_FILE as MOCK_CLAIMS_FILE,
    ID as MOCK_ID, MOCK_SESSION_PREFIX,
};
