//! The run's own checks over a commit: a line while they go well, a card with what failed.

use gpui::SharedString;
use yunta_protocol::thread::{ChecksState, ThreadEntry, ThreadEntryBody};
use yunta_render::run_window::evidence::PRINTED_NOTHING;
use yunta_render::run_window::{checks_say, failure_says};

use super::talk::printed;
use super::{fact, put_title, title, ENTRY};
use crate::views::run_window::piece::{Mark, Piece, Telling};

pub(super) fn checks(tell: &mut Telling, entry: &ThreadEntry) {
    let ThreadEntryBody::Checks {
        label,
        state,
        passed,
        attempt,
        failures,
        ..
    } = &entry.body
    else {
        return;
    };
    let says = checks_say(label, *state, *passed);
    match state {
        ChecksState::Working => {
            let piece = Piece::Checking {
                name: label.clone().into(),
                text: says.into(),
                since: entry.at,
            };
            tell.put("", ENTRY, piece);
        }
        ChecksState::Passed => fact(tell, Mark::Done, label, &says),
        ChecksState::Failed => {
            let only = match failures.as_slice() {
                [only] => Some(only),
                _ => None,
            };
            let beside = only.map(|only| {
                let how = failure_says(only, *attempt);
                if only.name == *label {
                    how
                } else {
                    format!("{} {how}", only.name)
                }
            });
            tell.card(ENTRY, |tell| {
                put_title(tell, title(says, beside.unwrap_or_default()));
                for (at, failure) in failures.iter().enumerate() {
                    let name = format!("failure:{at}");
                    if only.is_none() {
                        let heading = Piece::Rule {
                            heading: failure.name.clone().into(),
                            beside: SharedString::from(failure_says(failure, *attempt)),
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
            });
        }
    }
}
