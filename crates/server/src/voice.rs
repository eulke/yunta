//! The last frames of `run:<id>/voice`, in memory and bounded, for a client that starts to follow
//! a run in the middle of a turn.
//!
//! This is not the record of what an agent said: the engine keeps that in the store, and
//! `run.voice` reads it. A frame older than the ring, or older than the daemon, is only there.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use yunta_domain::id::RunId;
use yunta_protocol::views::VoiceMessage;

/// Maximum voice messages retained per run in memory before evicting oldest entries.
pub const VOICE_RING_CAPACITY: usize = 512;

/// Maximum distinct runs tracked concurrently in the in-memory voice ring before evicting oldest runs.
pub const MAX_VOICE_RING_RUNS: usize = 256;

#[derive(Debug, Default)]
struct VoiceRingState {
    rings: BTreeMap<RunId, VecDeque<VoiceMessage>>,
    order: VecDeque<RunId>,
}

/// Thread-safe bounded ring buffer of [`VoiceMessage`] entries per run.
#[derive(Debug, Default, Clone)]
pub struct VoiceRing {
    inner: Arc<Mutex<VoiceRingState>>,
}

impl VoiceRing {
    /// Creates an empty [`VoiceRing`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends one voice frame for `msg.run_id`, evicting the oldest frame past capacity.
    pub fn push(&self, msg: VoiceMessage) {
        if let Ok(mut state) = self.inner.lock() {
            let run_id = msg.run_id.clone();
            let is_new = !state.rings.contains_key(&run_id);
            if is_new {
                while state.rings.len() >= MAX_VOICE_RING_RUNS {
                    if let Some(evicted) = state.order.pop_front() {
                        state.rings.remove(&evicted);
                    } else {
                        break;
                    }
                }
                state.order.push_back(run_id.clone());
            }
            let ring = state.rings.entry(run_id).or_default();
            if ring.len() >= VOICE_RING_CAPACITY {
                ring.pop_front();
            }
            ring.push_back(msg);
        }
    }

    /// Returns a snapshot of buffered frames for `run_id`.
    pub fn snapshot(&self, run_id: &RunId) -> Vec<VoiceMessage> {
        self.inner
            .lock()
            .ok()
            .and_then(|state| state.rings.get(run_id).map(|q| q.iter().cloned().collect()))
            .unwrap_or_default()
    }

    /// Discards all buffered voice frames for `run_id`.
    pub fn clear(&self, run_id: &RunId) {
        if let Ok(mut state) = self.inner.lock() {
            if state.rings.remove(run_id).is_some() {
                state.order.retain(|id| id != run_id);
            }
        }
    }
}
