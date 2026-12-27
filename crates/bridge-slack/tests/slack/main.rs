//! The bridge between a Slack that signs its requests and a server that starts and drives the runs.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

mod channel_runs;
mod decisions;
mod support;
mod thread_commands;
mod workspaces;
