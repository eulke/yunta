//! Runs in every state a person can find one in, each with what a client reads there. The suites
//! of the screens draw them, so every screen is built and tested against the same runs.
//!
//! `data/run_thread.json` is a recording and nobody writes it by hand: the `run_thread` suite of
//! `yunta-engine` drives the real engine through each state, compares what it reads with the
//! file, and writes the file when it is asked to. What differs between two recordings of the
//! same thing, such as an id or a commit, is replaced by a value that does not.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use yunta_domain::id::SessionId;
use yunta_protocol::thread::{RunChanges, RunPlan, RunThread};
use yunta_protocol::views::{DecisionView, RunView, VoiceMessage};

/// A run at one moment, as somebody who may do everything in it reads it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordedRun {
    /// `plan_gate`, `building`, `cap`: what a suite asks for it by.
    pub state: String,
    pub run: RunView,
    pub thread: RunThread,
    /// The first open decision, as `decision.get` answers it.
    pub decision: Option<DecisionView>,
    /// The last plan of the thread, as `run.plan` answers it.
    pub plan: Option<RunPlan>,
    /// Every file the thread shows, each with its lines. `run.changes` answers one at a time.
    pub changes: Option<RunChanges>,
    /// What each agent said and did, as `run.voice` answers it.
    pub voice: BTreeMap<SessionId, Vec<VoiceMessage>>,
}

impl RecordedRun {
    /// Every run of the recording, in the order it was made.
    ///
    /// # Errors
    /// When the file does not say what the protocol's types say.
    pub fn all() -> Result<Vec<Self>, serde_json::Error> {
        serde_json::from_str(include_str!("../data/run_thread.json"))
    }

    /// The run in the state called `state`.
    ///
    /// # Errors
    /// When the file does not say what the protocol's types say, or has no such state.
    pub fn in_state(state: &str) -> Result<Self, String> {
        let all = Self::all().map_err(|err| format!("data/run_thread.json: {err}"))?;
        let named = all.into_iter().find(|run| run.state == state);
        named.ok_or_else(|| format!("no run is recorded in the state `{state}`"))
    }
}
