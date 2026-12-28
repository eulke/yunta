//! A run read from top to bottom, over runs the engine really made: a project with its agents,
//! its commands and its forge, all in this process.
//!
//! `cast` is the agents, `project` where they work, `stories` the workflows and what each agent
//! does in them. `rows` is what each kind of row says; `repeats` is where the rows of a step go when
//! the run comes back to it; `models` is what they say when a model cannot go on; `choices` is what
//! each answer to a decision is called and leads to; `costs` is what they say that a run costs, and
//! everything else that tells it; `recording` is the runs the screens are built with.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod cast;
mod choices;
mod costs;
mod models;
mod project;
mod recording;
mod repeats;
mod rows;
mod stories;
