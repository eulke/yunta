//! The run's own checks over a commit: a line, or a card with what failed while that is what the run
//! is at.

use std::iter::repeat_n;

use gpui::SharedString;
use yunta_domain::breakdown::Breakdown;
use yunta_domain::mark::Marked;
use yunta_protocol::thread::{ChecksState, ThreadEntry, ThreadEntryBody};
use yunta_render::run_window::evidence::PRINTED_NOTHING;
use yunta_render::run_window::{checks_say, failure_says};

use super::earlier::earlier;
use super::talk::{printed, Talks, INSIDE};
use super::{put_title, title, ENTRY};
use crate::views::run_window::paint::VISITED;
use crate::views::run_window::piece::{Piece, Stands, Telling, Title, WorkLine};
use crate::views::signs::Things;

/// How they went, after their label: `· 2 of 215 failed`.
fn went(label: &str, state: ChecksState, passed: usize, failed: usize) -> String {
    let says = checks_say(label, state, passed, failed);
    says.strip_prefix(label).unwrap_or(&says).trim().to_string()
}

pub(super) fn checks(tell: &mut Telling, talks: &mut Talks, entry: &ThreadEntry) {
    let ThreadEntryBody::Checks { failed, over, .. } = &entry.body else {
        return;
    };
    if *failed > 0 && !over {
        tell.card(ENTRY, |tell| {
            put_title(tell, title_of(entry));
            printed_by_each(tell, entry);
            earlier(tell, talks, entry);
        });
        return;
    }
    line(tell, talks, entry);
}

fn line(tell: &mut Telling, talks: &mut Talks, entry: &ThreadEntry) {
    let ThreadEntryBody::Checks {
        label,
        state,
        passed,
        failed,
        failures,
        sign,
        inside,
        over,
        ..
    } = &entry.body
    else {
        return;
    };
    let opens = !failures.is_empty() || !inside.is_empty();
    let open = opens.then(|| tell.screen.is_entry_open(entry));
    let line = Piece::Work(WorkLine {
        label: label.clone().into(),
        agent_profile: None,
        mark: state.mark(),
        word: SharedString::default(),
        visits: sign.clone(),
        says: went(label, *state, *passed, *failed).into(),
        says_who: false,
        changed: None,
        began: entry.at,
        ended: None,
        used: None,
        over: *over,
        open,
    });
    match open {
        Some(_) => tell.press("", ENTRY, line),
        // Nothing opens, so the count is a control by itself.
        None if sign.is_some() => {
            let counts = tell.key(VISITED);
            tell.add(tell.row("", ENTRY, line).control(counts));
        }
        None => tell.put("", ENTRY, line),
    }
    if open == Some(true) {
        tell.inside(INSIDE, |tell| {
            printed_by_each(tell, entry);
            earlier(tell, talks, entry);
        });
    }
}

/// `Checks  ↻ 2  ✓ 2/3  ✕ 1`, or how the only one failed.
fn title_of(entry: &ThreadEntry) -> Title {
    let ThreadEntryBody::Checks {
        label,
        state,
        passed,
        failed,
        failures,
        sign,
        ..
    } = &entry.body
    else {
        return title("", "");
    };
    let mark = state.mark();
    let (stands, beside, heard) = match failures.as_slice() {
        [only] if *passed == 0 => {
            let word = state.word().into();
            let beside = format!("· {}", failure_says(only));
            (Stands::Alone { mark, word }, beside, String::new())
        }
        _ => {
            let each = repeat_n(*state, *failed).chain(repeat_n(ChecksState::Passed, *passed));
            let of = Breakdown::of(each);
            let things = Things {
                one: "check",
                many: "checks",
                done: ChecksState::Passed.word(),
            };
            let heard = went(label, *state, *passed, *failed);
            (Stands::Filled { of, things }, String::new(), heard)
        }
    };
    Title {
        visits: sign.clone(),
        stands: Some(stands),
        heard: heard.into(),
        ..title(label.clone(), beside)
    }
}

/// What each one that failed printed, under its name unless the title of its card says it.
pub(super) fn printed_by_each(tell: &mut Telling, row: &ThreadEntry) {
    let ThreadEntryBody::Checks {
        passed,
        failures,
        over,
        ..
    } = &row.body
    else {
        return;
    };
    let is_alone = failures.len() == 1 && *passed == 0;
    for (at, failure) in failures.iter().enumerate() {
        let name = format!("failure:{at}");
        if !is_alone || *over {
            let heading = Piece::Rule {
                heading: failure.name.clone().into(),
                beside: SharedString::from(failure_says(failure)),
            };
            tell.put(&name, 0., heading);
        }
        let output = if failure.output.is_empty() {
            PRINTED_NOTHING
        } else {
            &failure.output
        };
        printed(tell, &format!("{name}/output"), output, 0.);
    }
}
