//! Named places between what the engine read and what it writes next, where an answer, a day or
//! another daemon can slip in.
//!
//! A test stands in one and does there what somebody else could do at that moment, so the race it
//! is about happens every time. The rejected alternative is to run a test many times and wait for
//! the machine to fall in the gap: it passes on the day it proves nothing. Nobody stands in one
//! outside a test, and then a gap costs one look at an empty place.
//!
//! To add one, name it in [`Gap`] and pass through it right before the write it is about.

use std::sync::{Arc, Mutex};

/// Which place it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gap {
    /// Nothing of a plan can move, and its node is about to say that it rests.
    BeforeRest,
    /// An answer fits the question that is open, and is about to be written.
    BeforeAnswer,
    /// The commit of a step is on the tree of the run, and the log is about to say so.
    BeforeClosed,
    /// A step may take the files it asked for by what the log says, and is about to take them.
    BeforeTaken,
}

/// What a test does in a gap.
pub type InTheGap = Arc<dyn Fn(Gap) + Send + Sync>;

/// Who stands in the gaps of an engine, if anybody does.
#[derive(Default)]
pub(crate) struct Gaps(Mutex<Option<InTheGap>>);

impl Gaps {
    pub fn stands(&self, who: InTheGap) {
        if let Ok(mut there) = self.0.lock() {
            *there = Some(who);
        }
    }

    pub fn pass(&self, gap: Gap) {
        // It is let go of before it acts, because what it does passes through gaps as well.
        let there = self.0.lock().ok().and_then(|there| there.clone());
        if let Some(acts) = there {
            acts(gap);
        }
    }
}
