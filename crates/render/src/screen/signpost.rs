//! See [`super`]. The signpost's keys, outside a repository: the runs on this machine, the
//! user's packs, which belong to no repository, and leaving.

use surco::components::Legend;
use yunta_core::step::{NextStep, Reach};

use crate::prompt::{PromptAct, ESC};

/// The keys the signpost takes beyond its legend, which help says: Escape leaves too.
pub fn signpost_keys_beyond() -> Legend {
    Legend::new().key(ESC, PromptAct::Quit.said())
}

/// The keys of the signpost, outside a repository: the runs on this machine, which the field
/// lists at that reach, the user's packs, which belong to no repository, and leaving.
pub fn signpost_legend() -> Legend {
    let machine = NextStep::ListRuns {
        reach: Reach::Machine,
    };
    Legend::new()
        .key("e", crate::command::does(&machine))
        .key("p", super::catalog::USERS_PACKS)
        .key("q", PromptAct::Quit.said())
}
