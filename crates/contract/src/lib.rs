//! Session rule table, per-node run tool catalog, immutable-to-volatile contract
//! compilation, and document shape publishing.
//!
//! Its map:
//!
//! - `rules`: Closed submission, scope, evidence, and note rules table with structured [`rules::ToolRefusal`] payloads.
//! - `tools`: Closed [`tools::RunTool`] catalog filtered strictly by node kind and session state.
//! - `builder`: KV-cache-ordered [`builder::Contract`] compiler and document schema publisher.
//! - `planning`: How to write a plan somebody else can answer, for an agent that has to hand one in.

pub mod builder;
pub mod planning;
pub mod rules;
pub mod tools;
