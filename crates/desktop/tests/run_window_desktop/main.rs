//! The window of a run, driven as a person drives it: clicks, keys and what a screen reader gets,
//! over a daemon that answers from the script every screen runs.

// The script's crate builds on Unix alone.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

mod cards;
mod daemon;
mod desk;
mod leeway;
mod plan;
mod relay;
mod script;
mod usage;
mod visits;
mod window;
