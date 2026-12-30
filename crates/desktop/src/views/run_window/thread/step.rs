//! The work of one agent or command: a line, with everything it said and did inside, and last the
//! visits before it.

use gpui::SharedString;
use yunta_domain::mark::Marked;
use yunta_protocol::thread::{ThreadEntry, ThreadEntryBody, VisitState};
use yunta_render::mark::visit_word;
use yunta_render::run_window::evidence::empty_says;
use yunta_render::run_window::StepAmount;

use super::earlier::earlier;
use super::talk::{printed, Talks, INSIDE};
use super::ENTRY;
use crate::views::components::AgentProfileMark;
use crate::views::run_window::paint::relay::spoken;
use crate::views::run_window::piece::{Piece, StepUsed, Telling, Voice, WorkLine};

/// Between two things a step holds.
const NEXT: f32 = 8.;

pub(super) fn step(tell: &mut Telling, talks: &mut Talks, entry: &ThreadEntry) {
    let ThreadEntryBody::Step {
        node,
        label,
        by,
        sessions,
        task,
        state,
        summary,
        ended_at,
        model_changed,
        sign,
        over,
        ..
    } = &entry.body
    else {
        return;
    };
    let open = tell.screen.is_entry_open(entry);
    let run = tell.screen.window.run();
    let word = visit_word(run, node, task.as_ref(), *state);
    let who = by.as_deref().unwrap_or_default();
    let says_who = summary.is_empty() || (open && by.is_some());
    let says = if says_who { who } else { summary };
    let amount = tell.screen.window.step_amount(&entry.body);
    let used = amount.map(|amount| match amount {
        StepAmount::Cost(cost) => StepUsed::Cost(cost.to_string().into()),
        StepAmount::OfItsLimit(meter) => StepUsed::OfItsLimit(Box::new(meter.clone())),
    });
    let line = WorkLine {
        label: label.clone().into(),
        agent_profile: sessions
            .last()
            .and_then(|id| AgentProfileMark::of_session(run, id)),
        mark: state.mark(),
        word: word.into(),
        visits: sign.clone(),
        says: says.to_string().into(),
        says_who,
        changed: (*model_changed && !says_who).then(|| spoken(who)),
        began: entry.at,
        ended: *ended_at,
        used,
        over: *over,
        open: Some(open),
    };
    tell.press("", ENTRY, Piece::Work(line));
    if !open {
        return;
    }
    tell.inside(INSIDE, |tell| {
        inside(tell, talks, entry);
        earlier(tell, talks, entry);
    });
}

/// What the step said and did in this visit.
pub(super) fn inside(tell: &mut Telling, talks: &mut Talks, row: &ThreadEntry) {
    let ThreadEntryBody::Step {
        does,
        state,
        sessions,
        output,
        findings,
        why,
        ..
    } = &row.body
    else {
        return;
    };
    talks.tell(tell, sessions, *state == VisitState::Running, NEXT);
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
        let why = Piece::Fact {
            mark: Some(state.mark()),
            name: SharedString::default(),
            text: why.clone().into(),
        };
        tell.put("why", NEXT, why);
    }
}
