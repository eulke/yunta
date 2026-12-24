//! A run read from top to bottom, over runs the engine really made: a project with its agents,
//! its commands and its forge, all in this process.
//!
//! `cast` is the agents, `project` where they work, `stories` the workflows and what each agent
//! does in them. `rows` is what each kind of row says; `recording` is the runs the screens are
//! built with.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod cast;
mod project;
mod recording;
mod rows;
mod stories;
