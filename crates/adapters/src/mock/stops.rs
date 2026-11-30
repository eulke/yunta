//! What ends a played session before its script runs out: an ordered stop,
//! which a script may be written to ignore, and a forced one, which ends any.
//! The player waits on them at every step's delay, at every word it awaits and
//! before every call it places.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;

use super::{MockOutcome, OnInterrupt};

/// What ends a played session before its script runs out.
pub(super) struct Stops {
    interrupt: Arc<Notify>,
    kill: Arc<Notify>,
    ends_on_interrupt: bool,
}

impl Stops {
    /// The stops a session scripted with `outcome` answers to. Every
    /// session honors an ordered stop except one scripted to ignore it;
    /// a forced stop ends any of them.
    pub(super) fn of(outcome: &MockOutcome, interrupt: Arc<Notify>, kill: Arc<Notify>) -> Self {
        let ends_on_interrupt = !matches!(
            outcome,
            MockOutcome::Hang {
                on_interrupt: OnInterrupt::Ignore
            }
        );
        Self {
            interrupt,
            kill,
            ends_on_interrupt,
        }
    }

    /// Waits out one step's delay. `false` once a stop arrives first —
    /// the session ends there, mid-script, as a real one does.
    pub(super) async fn waited(&self, after_ms: u64) -> bool {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(after_ms)) => true,
            _ = self.kill.notified() => false,
            _ = self.interrupt.notified(), if self.ends_on_interrupt => false,
        }
    }

    /// Waits for a stop and nothing else — what a hung session does, and
    /// what ends a session held by a word.
    pub(super) async fn awaited(&self) {
        tokio::select! {
            _ = self.kill.notified() => {}
            _ = self.interrupt.notified(), if self.ends_on_interrupt => {}
        }
    }
}
