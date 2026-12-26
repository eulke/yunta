//! The work of one agent or command: a line, with everything it said and did inside.

use gpui::SharedString;
use yunta_protocol::thread::{StepState, ThreadEntry, ThreadEntryBody};
use yunta_render::run_window::evidence::{earlier_attempts, empty_says};

use super::talk::{printed, Talks};
use super::ENTRY;
use crate::views::run_window::piece::{Mark, Piece, StepLine, Telling, Voice};

/// What a step holds stands under its name, past its mark.
const INSIDE: f32 = 24.;

/// Between two things a step holds.
const NEXT: f32 = 8.;

pub(super) fn step(tell: &mut Telling, talks: &mut Talks, entry: &ThreadEntry) {
    let ThreadEntryBody::Step {
        node,
        visit,
        does,
        label,
        by,
        state,
        summary,
        sessions,
        ended_at,
        output,
        findings,
        ..
    } = &entry.body
    else {
        return;
    };
    let open = tell.screen.is_entry_open(entry);
    let who = by.as_deref().unwrap_or_default();
    let says_who = summary.is_empty() || (open && by.is_some());
    let says = if says_who { who } else { summary };
    let line = StepLine {
        label: label.clone().into(),
        says: says.to_string().into(),
        says_who,
        state: *state,
        began: entry.at,
        ended: *ended_at,
        open,
    };
    tell.press("", ENTRY, Piece::Step(line));
    if !open {
        return;
    }
    tell.inside(INSIDE, |tell| {
        let attempts = (tell.screen.window.run())
            .map(|run| earlier_attempts(run, node, *visit, *state))
            .unwrap_or_default();
        for (at, says) in attempts.into_iter().enumerate() {
            let piece = Piece::Fact {
                mark: Mark::Failed,
                name: SharedString::default(),
                text: says.into(),
            };
            tell.put(&format!("attempt:{at}"), NEXT, piece);
        }
        let last = sessions.last();
        for session in sessions {
            let works = *state == StepState::Working && Some(session) == last;
            talks.tell(tell, session, works, NEXT);
        }
        if let Some(output) = output {
            printed(tell, "output", output, NEXT);
        }
        for finding in findings {
            let name = format!("finding:{}", finding.id);
            tell.press(&name, 2., Piece::Finding(finding.clone()));
        }
        if sessions.is_empty() && output.is_none() && findings.is_empty() {
            tell.say("empty", NEXT, Voice::Soft, empty_says(*does, *state));
        }
    });
}
