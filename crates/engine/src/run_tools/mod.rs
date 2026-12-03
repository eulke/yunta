//! The per-run MCP server that serves a session its run tools — one
//! loopback HTTP listener **per node session**, never per run: it is born just before
//! the session spawns, dies with it, and a resume always mints a fresh
//! listener and credential (a credential that survives its session is
//! reuse surface). The engine is the server, the
//! adapter translates the endpoint to its CLI's native external-MCP
//! mechanism, the agent is the client. HTTP, because it is what an agent
//! CLI already speaks as the client of an external MCP server: no adapter
//! has a transport of its own to invent.
//!
//! **The data never lives in the listener.** Every tool reads or writes
//! the run's own storage — which is why a blackboard stays readable
//! after the join even though the listeners that posted to it are gone,
//! and why nothing here needs recovering after a crash: the listener
//! dies with the `yunta run` process it lives inside.
//!
//! **Scoping by construction.** The bearer token authenticates
//! exactly one session; the listener itself holds that session's
//! `(run_id, node_id, task)` and no tool takes a run id as a caller
//! argument — a "read me some other run" call has no surface to exist
//! on. The read restriction on the blackboard is structural too:
//! `yunta_get_blackboard` only ever serves the calling node's own posts
//! — a sibling's posts become readable only through the group's
//! post-join consolidation, never through this listener.
//!
//! **Shell edge, deliberately.** This module is the imperative shell's
//! outermost boundary — a network listener serving a live agent. The
//! high entropy the token is generated with (uuid v4) lives here and
//! only here; it participates in no pure derivation. The events a tool
//! writes, though, are the run's events like any other: they carry the
//! run's own injected [`Clock`](yunta_core::Clock), shared with every
//! other emitter, so a run driven by a fixed clock produces reproducible
//! timestamps throughout — the host holds an `Arc<dyn Clock>` for
//! exactly that.
//!
//! **Where each part lives.** The chain runs outside in: [`host`] holds
//! what every listener of one run shares, [`listener`] is the socket and
//! the credential that gate it, [`session`] is the tool surface bound to
//! one session and the dispatch that routes a call, and [`catalog`] is
//! what that surface advertises. Each tool family then answers for
//! itself — [`submission`] for documents, [`findings`] for findings,
//! [`blackboard`] for the group's shared view, [`tasks`] for the tasks document —
//! and the text modules hold the sentences a session reads: [`words`] holds
//! every one of them, one file per surface, and [`verdicts`] holds the shape
//! an answer takes, with [`notice`] choosing what a session is told ahead of
//! any call it makes.

mod access;
mod answer;
mod blackboard;
pub mod catalog;
mod deviation;
mod error;
mod findable;
mod findings;
mod format;
mod handover;
mod host;
mod listener;
mod notice;
mod policy;
mod scope;
mod session;
mod submission;
mod task_sheet;
mod tasks;
mod verdicts;
mod watch;
pub(crate) mod words;

pub use blackboard::consolidate_blackboard;
pub(crate) use error::RunToolError;
pub(crate) use format::{format_between_turns, BetweenTurnsFormat};
pub use host::{
    Formatter, HostOf, NodeScopeAccess, RunToolsAccess, RunToolsHost, TaskAccess, TaskExpansion,
};
pub(crate) use listener::run_tools_unreachable;
pub use listener::{open_session_listener, RunToolsSession};
pub(crate) use notice::{
    continuation_notice, fresh_respecify_notice, fresh_review_notice, naming_notice,
    submission_notice, task_notice, Asker,
};
pub use policy::EnginePolicyBroker;
pub(crate) use policy::{refused_writes, unrecorded_storage_cause};
pub(crate) use session::Arrivals;
pub(crate) use submission::verify_declared;
pub use yunta_core::RunTool;
