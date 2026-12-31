//! The rows that a later visit holds inside its own: a line each, under the words of the visits,
//! and each opens what it had inside when it was the last one.

use gpui::SharedString;
use yunta_domain::id::Timestamp;
use yunta_protocol::thread::{ThreadEntry, ThreadEntryBody};
use yunta_render::run_window::{visits_say, EarlierRow};

use super::talk::Talks;
use super::{checks, step};
use crate::run_window::VISITS;
use crate::views::components::AgentProfileMark;
use crate::views::run_window::paint::ORDINAL;
use crate::views::run_window::piece::{EarlierLine, Piece, Telling};

/// Over the words of the visits, which close what the row has inside.
const BEFORE: f32 = 8.;

/// Writes them at the end of what `holder` has inside. A row that holds none says nothing here:
/// its count and its name say how many times it was visited.
pub(super) fn earlier(tell: &mut Telling, talks: &mut Talks, holder: &ThreadEntry) {
    let held = holder.inside();
    let Some(says) = visits_say(&holder.body).filter(|_| !held.is_empty()) else {
        return;
    };
    let open = tell.screen.lists_held_rows(holder);
    let says = says.into();
    tell.press(VISITS, BEFORE, Piece::Visits { says, open });
    if !open {
        return;
    }
    let inset = tell.inset();
    for row in held {
        tell.held(&row.id, inset, |tell| one(tell, talks, row, holder));
    }
}

fn one(tell: &mut Telling, talks: &mut Talks, row: &ThreadEntry, holder: &ThreadEntry) {
    let opens = match &row.body {
        ThreadEntryBody::Step { .. } => true,
        ThreadEntryBody::Checks { failures, .. } => !failures.is_empty(),
        _ => false,
    };
    let open = opens.then(|| tell.screen.is_held_row_open(row));
    let EarlierRow { nth, says, came } = EarlierRow::of(&row.body, &holder.body);
    let agent_profile = match &row.body {
        ThreadEntryBody::Step { sessions, .. } => sessions
            .last()
            .and_then(|id| AgentProfileMark::of_session(tell.screen.window.run(), id)),
        _ => None,
    };
    let line = Piece::Earlier(EarlierLine {
        agent_profile,
        nth: nth.into(),
        says: says.into(),
        came: came_of(&row.body, came, open == Some(true)).into(),
        began: row.at,
        ended: ended(&row.body),
        cost: cost(&row.body),
        open,
    });
    match open {
        Some(_) => tell.press("", 0., line),
        None => tell.put("", 0., line),
    }
    if open == Some(true) {
        let inset = tell.inset() + ORDINAL;
        tell.inside(inset, |tell| match &row.body {
            ThreadEntryBody::Step { .. } => step::inside(tell, talks, row),
            _ => checks::printed_by_each(tell, row),
        });
    }
}

/// What the line of `row` says beside how it went. An open one has its own words under it, so it
/// says who worked there, as the row of a step does.
fn came_of(row: &ThreadEntryBody, came: String, open: bool) -> String {
    match row {
        ThreadEntryBody::Step { by: Some(by), .. } if open => by.clone(),
        _ => came,
    }
}

fn cost(row: &ThreadEntryBody) -> Option<SharedString> {
    match row {
        ThreadEntryBody::Step { cost, .. } => cost.clone().map(Into::into),
        _ => None,
    }
}

fn ended(row: &ThreadEntryBody) -> Option<Timestamp> {
    match row {
        ThreadEntryBody::Step { ended_at, .. } => *ended_at,
        _ => None,
    }
}
