//! What the desktop reads the time of day from: "Checked 2 min ago" says how long ago something
//! was.
//!
//! Not for delays and animations: those read [`std::time::Instant`] or the executor of the window.

use std::time::{SystemTime, UNIX_EPOCH};

use yunta_domain::id::Timestamp;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Clock {
    /// The one of this machine.
    #[default]
    Machine,
    /// One that stands at a moment, for a test or a picture.
    Still(Timestamp),
}

impl Clock {
    #[must_use]
    pub fn now(self) -> Timestamp {
        match self {
            Self::Still(at) => at,
            Self::Machine => {
                let since = SystemTime::now().duration_since(UNIX_EPOCH);
                let millis = since.unwrap_or_default().as_millis();
                Timestamp(i64::try_from(millis).unwrap_or(i64::MAX))
            }
        }
    }
}
