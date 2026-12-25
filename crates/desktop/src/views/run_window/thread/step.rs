//! The work of one agent or command: a line, with everything it said and did inside.

use gpui::SharedString;
use yunta_domain::event::FailureKind;
use yunta_protocol::thread::{StepDoes, StepState, ThreadEntry, ThreadEntryBody};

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
        let failed = *state == StepState::Failed;
        earlier_attempts(tell, node, *visit, failed);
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

const fn empty_says(does: StepDoes, state: StepState) -> &'static str {
    match (does, state) {
        (StepDoes::Agent, StepState::Working) => "Its agent is starting.",
        (_, StepState::Working) => "Nothing printed yet.",
        (StepDoes::Agent, _) => "Its agent said nothing.",
        _ => "It printed nothing.",
    }
}

/// The attempts of this visit that failed before the one the row tells.
fn earlier_attempts(
    tell: &mut Telling,
    node: &yunta_domain::id::NodePath,
    visit: u32,
    failed: bool,
) {
    let run = tell.screen.window.run();
    let of_visit = run.iter().flat_map(|run| &run.failures);
    let of_visit: Vec<Option<i32>> = of_visit
        .filter(|failure| failure.node == *node && failure.visit == visit)
        // A step out of visits also failed, and tried nothing.
        .filter(|failure| failure.kind != FailureKind::Cap)
        .map(|failure| failure.exit_code)
        .collect();
    let earlier = of_visit.len().saturating_sub(usize::from(failed));
    for (at, exit) in of_visit.into_iter().take(earlier).enumerate() {
        let exit = exit
            .map(|exit| format!(" · exit {exit}"))
            .unwrap_or_default();
        let piece = Piece::Fact {
            mark: Mark::Failed,
            name: SharedString::default(),
            text: format!("Attempt {} failed{exit}", at + 1).into(),
        };
        tell.put(&format!("attempt:{at}"), NEXT, piece);
    }
}
