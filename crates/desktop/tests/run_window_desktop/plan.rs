//! The card of a plan in the window of a run: what it says, what each thing a person presses in it
//! does, what stays put when it changes, and how it lies in each width.
//!
//! The cards are the ones the daemon's own suite records, each in the place of the plan of the
//! script.

mod moves;
mod presses;
mod step;
mod widths;
mod words;

use yunta_desktop::run_window::Evidence;
use yunta_desktop::DesktopStore;
use yunta_domain::document::{Part, Passage};
use yunta_domain::id::Digest;
use yunta_domain::plan::card::{PlanBlockBody, PlanCard, StepLine, StepRow};
use yunta_protocol::thread::ThreadEntryBody;
use yunta_protocol::views::{NoteState, NoteView};

use crate::cards::card;
use crate::daemon::ScriptDaemon;
use crate::desk::{Desk, Outcome, Painted};
use crate::window::Seen;

/// The entry of the plan at the moment a person decides on it.
const PLAN: &str = "plan:plan:1";

/// Tall enough for every row of the longest card to be painted.
const WHOLE: f32 = 9_000.;

/// The card recorded as `name` in front of the person, where they decide on it.
fn shows(name: &str, height: f32) -> Outcome<Seen> {
    shows_with(name, height, |_| {})
}

/// The same, once `prepares` changed what the daemon has.
fn shows_with(name: &str, height: f32, prepares: impl FnOnce(&ScriptDaemon)) -> Outcome<Seen> {
    Seen::after("plan_gate", height, |daemon| {
        has(daemon, name);
        prepares(daemon);
    })
}

/// Somebody else wrote `text` on `part` of the plan a person decides on.
fn noted(daemon: &ScriptDaemon, part: Part, passage: Option<Passage>, text: &str) {
    let mut served = daemon.served();
    let mut asked = served.at.decisions.iter_mut();
    let asked = asked.find(|decision| decision.plan.is_some());
    let notes = &mut asked.expect("a person decides on the plan").notes;
    notes.push(NoteView {
        index: notes.len(),
        author: "Ada".to_string(),
        mine: false,
        part,
        passage,
        quoted_lines: Vec::new(),
        text: text.to_string(),
        state: NoteState::Pending,
        answers: Vec::new(),
        passage_status: None,
    });
}

/// What the picture of `card` is painted from, for a test to change it.
fn picture_of(card: &mut PlanCard) -> &mut yunta_domain::plan::card::Painted {
    let mut blocks = card.blocks.iter_mut();
    let picture = blocks.find_map(|block| match &mut block.body {
        PlanBlockBody::Picture { painted, .. } => Some(painted),
        _ => None,
    });
    picture.expect("the card has a picture")
}

/// The steps of `card` in the order it shows them, for a test to change them.
fn steps_in(card: &mut PlanCard) -> &mut [StepRow] {
    let mut blocks = card.blocks.iter_mut();
    let steps = blocks.find_map(|block| match &mut block.body {
        PlanBlockBody::Steps(steps) => Some(steps),
        _ => None,
    });
    &mut steps.expect("the card has steps").rows
}

/// The step `id` of `card`, for a test to change it.
fn step_of<'a>(card: &'a mut PlanCard, id: &str) -> &'a mut StepLine {
    let mut steps = steps_in(card).iter_mut().filter_map(|row| match row {
        StepRow::Step(step) => Some(step),
        _ => None,
    });
    let step = steps.find(|step| step.step.id.as_str() == id);
    step.unwrap_or_else(|| panic!("the card has no step `{id}`"))
}

/// The same while agents build the plan and nobody is asked. The script leaves the plan out there.
fn shows_at_work(name: &str, height: f32) -> Outcome<Seen> {
    Seen::after("building", height, |daemon| {
        let told = daemon.script().moment("told_in_full");
        let told = told.expect("the script has a thread with every entry");
        let mut entries = told.thread.entries.into_iter();
        let plan = entries.find(|entry| matches!(entry.body, ThreadEntryBody::Plan { .. }));
        let mut plan = plan.expect("one of them is a plan");
        plan.id = PLAN.to_string();
        daemon.served().at.thread.entries.insert(1, plan);
        has(daemon, name);
    })
}

/// The plan of `daemon` is the one recorded as `name`, in the thread and in what it asks.
fn has(daemon: &ScriptDaemon, name: &str) {
    let beside = card(name).beside();
    {
        let mut served = daemon.served();
        let asked = served.at.decisions.iter_mut();
        for plan in asked.filter_map(|decision| decision.plan.as_mut()) {
            *plan = serde_json::from_value(beside["plan"].clone()).expect("a plan reads");
        }
        served.plan = beside;
    }
    says(daemon, card(name).card.clone());
}

/// The daemon words the same plan as `card`.
fn says(daemon: &ScriptDaemon, says: PlanCard) {
    let mut served = daemon.served();
    let mut entries = served.at.thread.entries.iter_mut();
    let plan = entries.find(|entry| entry.id == PLAN);
    let plan = plan.expect("the thread has the plan");
    let ThreadEntryBody::Plan { card, .. } = &mut plan.body else {
        panic!("`{PLAN}` is a plan");
    };
    *card = says;
}

/// The version of the plan on show.
fn document_of(seen: &Seen) -> Digest {
    let served = seen.desk.daemon.served();
    let mut documents = served.at.thread.entries.iter().filter_map(|entry| {
        let ThreadEntryBody::Plan { document, .. } = &entry.body else {
            return None;
        };
        (entry.id == PLAN).then(|| document.clone())
    });
    documents.next().expect("the thread has the plan")
}

/// What stands beside the thread.
fn beside(seen: &Seen) -> Option<Evidence> {
    let screen = |s: &DesktopStore| {
        s.run_screen(&seen.run)
            .and_then(|it| it.evidence().cloned())
    };
    seen.desk.store.read_with(&seen.desk.cx, |s, _| screen(s))
}

/// The blocks the header of the card recorded as `name` has a name for.
fn names_of(name: &str) -> Vec<&'static str> {
    let blocks = card(name).card.blocks.iter();
    let named = blocks.filter(|block| block.index.is_some());
    named.map(|block| &*block.id).collect()
}

/// The block an id of the card is in. `None` for its header.
fn block_of(id: &str) -> Option<&str> {
    let within = id.strip_prefix(PLAN)?.strip_prefix("/block:")?;
    within.split(['/', '#']).next()
}

/// The row of the card an id is in.
fn row_of(id: &str) -> &str {
    id.split_once('#').map_or(id, |(row, _)| row)
}

/// What the window paints of `block`, in the order it is read.
fn painted_in(desk: &mut Desk, block: &str) -> Vec<Painted> {
    let painted = desk.painted().into_iter();
    painted
        .filter(|at| block_of(&at.id) == Some(block))
        .collect()
}

/// Whether a person presses it.
fn is_pressed(at: &Painted) -> bool {
    matches!(at.role.as_str(), "Button" | "Link")
}

/// A text as it is read, without the marks of its code.
fn plain(text: &str) -> String {
    let mut plain = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('`') {
        plain.push_str(before);
        let Some((code, next)) = after.split_once('`') else {
            plain.push('`');
            rest = after;
            break;
        };
        plain.push_str(code);
        rest = next;
    }
    plain.push_str(rest);
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}
