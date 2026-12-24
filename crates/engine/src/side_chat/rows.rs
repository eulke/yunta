//! The rows of the run's thread, found by what each is about.
//!
//! The thread decides which rows there are and names them, so an answer takes its reader to one
//! that is on their screen. Not everything has a row: a task that ended shows only in its plan,
//! and a gate only as its decision.

use yunta_domain::id::{DecisionId, Digest, NodePath, SessionId, Timestamp};
use yunta_protocol::thread::{ChecksState, RunThread, ThreadEntry, ThreadEntryBody as Body};

#[derive(Clone, Copy)]
pub(super) struct Rows<'a>(&'a [ThreadEntry]);

impl<'a> Rows<'a> {
    pub(super) fn of(thread: &'a RunThread) -> Self {
        Self(&thread.entries)
    }

    fn last(self, is: impl Fn(&Body) -> bool) -> Option<&'a ThreadEntry> {
        self.0.iter().rfind(|entry| is(&entry.body))
    }

    pub(super) fn request(self) -> Option<&'a ThreadEntry> {
        self.last(|body| matches!(body, Body::Request { .. }))
    }

    pub(super) fn changes(self) -> Option<&'a ThreadEntry> {
        self.last(|body| matches!(body, Body::Changes { .. }))
    }

    pub(super) fn outcome(self) -> Option<&'a ThreadEntry> {
        self.last(|body| matches!(body, Body::Outcome { .. }))
    }

    pub(super) fn plan(self, plan: &Digest) -> Option<&'a ThreadEntry> {
        self.last(|body| matches!(body, Body::Plan { document, .. } if document == plan))
    }

    pub(super) fn decision(self, asked: &DecisionId) -> Option<&'a ThreadEntry> {
        self.last(|body| matches!(body, Body::Decision { decision, .. } if decision == asked))
    }

    /// The run's own checks, by when they were judged and on what.
    pub(super) fn checks(self, at: Timestamp, judged: &str) -> Option<&'a ThreadEntry> {
        self.0.iter().find(|entry| {
            entry.at == at
                && matches!(&entry.body, Body::Checks { commit, state, .. }
                    if commit == judged && *state != ChecksState::Working)
        })
    }

    /// Where the work of a session shows.
    pub(super) fn session(self, session: &SessionId) -> Option<&'a ThreadEntry> {
        self.last(|body| matches!(body, Body::Step { sessions, .. } if sessions.contains(session)))
    }

    /// Where one visit of a step shows: its own row, else the plan it builds or the decision it
    /// asks.
    pub(super) fn visit(self, step: &NodePath, nth: u32) -> Option<&'a ThreadEntry> {
        self.last(|body| {
            matches!(body, Body::Step { node, visit, task: None, .. }
                if node == step && *visit == nth)
        })
        .or_else(|| self.last(|body| matches!(body, Body::Plan { node, .. } if node == step)))
        .or_else(|| self.last(|body| matches!(body, Body::Decision { node, .. } if node == step)))
    }
}
