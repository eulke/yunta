//! The rows of the thread as somebody reads them.
//!
//! The daemon words the whole run again each time something happens, for whoever comes to it next: a
//! later visit holds the ones before it, or leaves them in the past. Who has one of those rows in
//! front of them keeps it as it was, open too, until something comes while they follow the end of
//! the thread. So each visit that comes while somebody reads above the end has a row of its own
//! there, under the others. A connection that comes back brings the same run again, and changes
//! none of them.
//!
//! The rejected alternative lets the later visit take the rows at once, and has each screen measure
//! where they stood and put them back. No screen can put back two of them, and what takes its size
//! later, such as a voice that arrives late, moves them again.
//!
//! `web/src/features/runs/rowsKept.ts` is the same function for the web, and
//! `crates/testkit/data/rows_kept.json` has the cases that both answer to.

use std::collections::{BTreeSet, HashMap, HashSet};

use yunta_domain::mark::Mark;
use yunta_domain::plan::card::PlanStanding;
use yunta_protocol::thread::ThreadEntryBody::{self, Checks, Plan, Step};
use yunta_protocol::thread::{RunThread, ThreadEntry};

use super::earlier::mark_of;

/// `now` for somebody who has `before` on their screen and `keeps` some of its rows. A later visit
/// does nothing to those: each stands under the row it was under, with what it had inside. Of a run
/// that did nothing since, they keep every row.
#[must_use]
pub fn rows_kept(
    before: Option<&RunThread>,
    mut now: RunThread,
    keeps: impl Fn(&ThreadEntry) -> bool,
) -> RunThread {
    if let Some(before) = before {
        let went_on = went_on(before, &now);
        let keeps = |row: &ThreadEntry| !went_on || keeps(row);
        now.entries = apart(&before.entries, now.entries, keeps);
    }
    now
}

/// The rows of `now` that are over and stay open for that person, who keeps them. Before, they were
/// open by themselves or in `held`.
#[must_use]
pub fn held_open(
    before: Option<&RunThread>,
    held: &BTreeSet<String>,
    now: &RunThread,
    keeps: impl Fn(&ThreadEntry) -> bool,
) -> BTreeSet<String> {
    let Some(before) = before.filter(|before| went_on(before, now)) else {
        return held.clone();
    };
    let was_open = |row: &&ThreadEntry| opens_by_itself(row) || held.contains(&row.id);
    let were_open: HashSet<&str> = (before.entries.iter().filter(was_open))
        .map(|row| row.id.as_str())
        .collect();
    let is_held = |row: &&ThreadEntry| were_open.contains(row.id.as_str()) && keeps(row);
    (now.entries.iter())
        .filter(|row| !opens_by_itself(row) && is_held(row))
        .map(|row| row.id.clone())
        .collect()
}

/// Whether `row` shows what it has inside when nobody touched it: somebody works in it now, or it
/// failed and what it did says why. Not one that is over, which a later visit made part of the past.
/// A plan shows its card until another round replaces it.
#[must_use]
pub fn opens_by_itself(row: &ThreadEntry) -> bool {
    if let Plan { card, .. } = &row.body {
        return card.standing != PlanStanding::Replaced;
    }
    let shows = matches!(
        mark_of(&row.body),
        Some(Mark::Running | Mark::FailedNeedsYou | Mark::Failed)
    );
    shows && !is_over(row)
}

fn went_on(before: &RunThread, now: &RunThread) -> bool {
    now.revision > before.revision
}

/// The rows of `now` with the ones that somebody `keeps` out of the later visits that hold them.
fn apart(
    before: &[ThreadEntry],
    mut now: Vec<ThreadEntry>,
    keeps: impl Fn(&ThreadEntry) -> bool,
) -> Vec<ThreadEntry> {
    let places: HashMap<String, usize> = (now.iter().enumerate())
        .map(|(place, row)| (row.id.clone(), place))
        .collect();
    let kept: HashMap<&str, &ThreadEntry> = (before.iter().filter(|row| keeps(row)))
        .map(|row| (row.id.as_str(), row))
        .collect();

    // What later visits took in comes out of them, each row with the ones it had inside.
    let comes_out: HashSet<&str> = (kept.values())
        .filter(|row| !places.contains_key(&row.id))
        .flat_map(|row| row.with_inside())
        .map(|row| row.id.as_str())
        .collect();
    let mut out: HashMap<String, ThreadEntry> = HashMap::new();
    for row in &mut now {
        if let Some(was) = kept.get(row.id.as_str()).filter(|_| is_over(row)) {
            as_it_stood(&mut row.body, &was.body);
        }
        if let Some(inside) = inside_of(&mut row.body) {
            let rows = inside.extract_if(.., |row| comes_out.contains(row.id.as_str()));
            out.extend(rows.map(|row| (row.id.clone(), row)));
        }
    }

    // Under each place of `now`, the ones that go there. `None` is over all of them.
    let mut under: HashMap<Option<usize>, Vec<ThreadEntry>> = HashMap::new();
    let mut place = None;
    for was in before {
        if let Some(at) = places.get(&was.id) {
            place = Some(*at);
        } else if let Some(mut row) = out.remove(&was.id) {
            as_it_stood(&mut row.body, &was.body);
            if let Some(inside) = inside_of(&mut row.body) {
                let had = was.inside().iter();
                *inside = had.filter_map(|row| out.remove(&row.id)).collect();
            }
            under.entry(place).or_default().push(row);
        }
    }
    let mut rows = under.remove(&None).unwrap_or_default();
    for (at, row) in now.into_iter().enumerate() {
        rows.push(row);
        rows.extend(under.remove(&Some(at)).into_iter().flatten());
    }
    rows
}

/// Takes `row` out of the past, where a later visit put it since it said `was`. Its sign says how
/// the visits up to it ended, so one from before it ended, or was sent back, is not true any more.
fn as_it_stood(row: &mut ThreadEntryBody, was: &ThreadEntryBody) {
    let mark = mark_of(was);
    let ended_so = mark == Some(Mark::FailedNeedsYou) || mark == mark_of(row);
    if let (
        Step { sign, over, .. } | Checks { sign, over, .. },
        Step {
            sign: had,
            over: stood,
            ..
        }
        | Checks {
            sign: had,
            over: stood,
            ..
        },
    ) = (row, was)
    {
        *over = *stood;
        if ended_so {
            sign.clone_from(had);
        }
    }
}

fn is_over(row: &ThreadEntry) -> bool {
    matches!(
        row.body,
        Step { over: true, .. } | Checks { over: true, .. }
    )
}

fn inside_of(row: &mut ThreadEntryBody) -> Option<&mut Vec<ThreadEntry>> {
    match row {
        Step { inside, .. } | Checks { inside, .. } => Some(inside),
        _ => None,
    }
}
