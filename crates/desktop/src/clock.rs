//! The time of day of the reader, in the time the daemon writes on what it records: "Checked 2 min
//! ago" and "3m 12s in this step" say how long ago something was.
//!
//! Not for delays and animations: those read [`std::time::Instant`] or the executor of the window.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use yunta_domain::id::Timestamp;

/// The clock of this machine, unless somebody drives it: a test stands it still or moves it.
#[derive(Clone)]
pub struct Clock(Arc<dyn Fn() -> Timestamp + Send + Sync>);

impl Clock {
    /// A clock somebody else moves.
    pub fn driven_by(now: impl Fn() -> Timestamp + Send + Sync + 'static) -> Self {
        Self(Arc::new(now))
    }

    #[must_use]
    pub fn now(&self) -> Timestamp {
        (self.0)()
    }
}

impl Default for Clock {
    fn default() -> Self {
        Self::driven_by(|| {
            let since = SystemTime::now().duration_since(UNIX_EPOCH);
            let millis = since.unwrap_or_default().as_millis();
            Timestamp::from_millis(i64::try_from(millis).unwrap_or(i64::MAX))
        })
    }
}
