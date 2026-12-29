//! A run read from top to bottom, over runs the engine really made: a project with its agents,
//! its commands and its forge, all in this process.
//!
//! `cast` is the agents, `project` where they work, `stories` the workflows and what each agent
//! does in them. `rows` is what each kind of row says; `repeats` is where the rows of a step go when
//! the run comes back to it; `building` is how the steps of a plan follow one another, and `stops`
//! what of them is left to a person; `plans` is what the card of a plan says as its run goes on, and
//! `beside_the_plan` what it says that the run did besides; `models` is what they say when a model
//! cannot go on; `choices` is what each answer to a decision is called and leads to; `outside_plan`
//! is who may say what a step does with a file its plan does not name, and `going_outside` what
//! comes of it while the step works; `costs` is what they say that a run costs, and everything else
//! that tells it; `recording` is the runs the screens are built with.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod beside_the_plan;
mod building;
mod cast;
mod choices;
mod costs;
mod going_outside;
mod models;
mod outside_plan;
mod plans;
mod project;
mod recording;
mod repeats;
mod rows;
mod stops;
mod stories;
