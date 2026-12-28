//! The work of one agent or command: a line, with everything it said and did inside.

use gpui::SharedString;
use yunta_protocol::thread::{StepState, ThreadEntry, ThreadEntryBody};
use yunta_render::run_window::evidence::{earlier_attempts, empty_says};
use yunta_render::run_window::StepAmount;

use super::talk::{printed, Talks, INSIDE};
use super::ENTRY;
use crate::views::run_window::paint::relay::spoken;
use crate::views::run_window::piece::{Mark, Piece, StepLine, StepUsed, Telling, Voice};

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
        model_changed,
        why,
        ..
    } = &entry.body
    else {
        return;
    };
    let open = tell.screen.is_entry_open(entry);
    let who = by.as_deref().unwrap_or_default();
    let says_who = summary.is_empty() || (open && by.is_some());
    let says = if says_who { who } else { summary };
    let amount = tell.screen.window.step_amount(&entry.body);
    let used = amount.map(|amount| match amount {
        StepAmount::Cost(cost) => StepUsed::Cost(cost.to_string().into()),
        StepAmount::OfItsLimit(meter) => StepUsed::OfItsLimit(Box::new(meter.clone())),
    });
    let line = StepLine {
        label: label.clone().into(),
        says: says.to_string().into(),
        says_who,
        changed: (*model_changed && !says_who).then(|| spoken(who)),
        state: *state,
        began: entry.at,
        ended: *ended_at,
        used,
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
        let marked = |state: StepState, says: String| Piece::Fact {
            mark: Mark::from(state),
            name: SharedString::default(),
            text: says.into(),
        };
        for (at, says) in attempts.into_iter().enumerate() {
            let piece = marked(StepState::Failed, says);
            tell.put(&format!("attempt:{at}"), NEXT, piece);
        }
        talks.tell(tell, sessions, *state == StepState::Working, NEXT);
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
        if let Some(why) = why {
            tell.put("why", NEXT, marked(*state, why.clone()));
        }
    });
}
