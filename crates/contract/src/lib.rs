//! The contract of a session: the tools it is offered, the rules it is refused by and the shape of
//! what it hands in.
//!
//! Its map:
//!
//! - `rules`: Closed submission, scope, evidence, and note rules table with structured [`rules::ToolRefusal`] payloads.
//! - `tools`: Closed [`tools::RunTool`] catalog filtered strictly by node kind and session state.
//! - `session`: What a session is told before it works ([`session::contract`]).
//! - `planning`: How to write a plan somebody else can answer, for an agent that has to hand one in.

pub mod planning;
pub mod rules;
pub mod session;
pub mod tools;
