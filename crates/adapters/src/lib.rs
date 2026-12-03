//! The adapters that implement `yunta_core::port`: `claude-code`, `codex`,
//! `acp`, and `mock`.
//!
//! `claude-code`, `codex`, and `acp` each drive a persistent CLI protocol;
//! `mock` is what CI exercises the engine against — the real drivers are each
//! tested against their own scripted fake binary, never a real LLM in CI. Its
//! map: `driver` holds the protocol driver contract, runtime registry, `acp`,
//! `claude`, `codex`, and shared write-policy verification; `mock` holds the
//! YAML-scripted driver; `session` holds shared provider settings parsing;
//! `action` reads what a tool call does; `failure` reads what a CLI's failure
//! says about a refusal; `reach` tells whether the service a session talks to
//! answers; `forge` builds the two forges behind `yunta_core::port::Forge`.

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
pub mod driver;
pub mod failure;
mod forge;
mod mock;
mod reach;
mod session;

pub use driver::{
    build_runtime, AcpDriver, ClaudeControlDriver, CodexAppServerDriver, DriverRuntime,
    ProtocolDriver, CLAUDE_CODE_ID, CODEX_ID,
};
pub use forge::{GitHubForge, MockForge, MockForgeState, MockPullRequest};
pub use mock::{
    registry, FixtureError, MockDriver, MockEffect, MockFixture, MockOutcome, MockStep,
    OnInterrupt, RunPaths, SessionScript, TurnScript, CLAIMS_FILE as MOCK_CLAIMS_FILE,
    ID as MOCK_ID, MOCK_SESSION_PREFIX,
};
