//! Bounded in-memory voice ring buffer (`run:<id>/voice`).
//!
//! Agent voice and live tool-activity frames never enter the persistent SQLite
//! event log; they stream through this ring and are discarded when a session ends.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use yunta_domain::id::RunId;
use yunta_protocol::views::VoiceMessage;

/// Maximum ephemeral voice messages retained per run in memory before evicting oldest entries.
pub const VOICE_RING_CAPACITY: usize = 512;

/// Thread-safe bounded ring buffer of ephemeral [`VoiceMessage`] entries per run.
#[derive(Debug, Default, Clone)]
pub struct VoiceRing {
    inner: Arc<Mutex<BTreeMap<RunId, VecDeque<VoiceMessage>>>>,
}

impl VoiceRing {
    /// Creates an empty [`VoiceRing`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends one ephemeral voice frame for `msg.run_id`, evicting the oldest frame past capacity.
    pub fn push(&self, msg: VoiceMessage) {
        if let Ok(mut map) = self.inner.lock() {
            let ring = map.entry(msg.run_id.clone()).or_default();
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
            .and_then(|map| map.get(run_id).map(|q| q.iter().cloned().collect()))
            .unwrap_or_default()
    }

    /// Discards all buffered voice frames for `run_id`.
    pub fn clear(&self, run_id: &RunId) {
        if let Ok(mut map) = self.inner.lock() {
            map.remove(run_id);
        }
    }
}
