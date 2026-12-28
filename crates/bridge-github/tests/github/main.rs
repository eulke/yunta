//! The bridge between a GitHub that signs its events and a daemon that starts and drives the runs.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

mod commands;
mod issue_runs;
mod support;
mod webhooks;
mod whole_run;
mod workspaces;
