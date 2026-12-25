//! Every event of the run, in the order they happened, each with its data inside.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use gpui::SharedString;
use serde_json::Value;
use yunta_domain::event::Event;
use yunta_protocol::views::RunView;

use super::on_the_clock;
use crate::run_window::RunScreen;
use crate::views::run_window::evidence::Desk;
use crate::views::run_window::piece::{Does, EventLine, Piece, Telling, Voice};
use crate::views::run_window::thread::talk::printed;

/// What a person narrowed the events to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::views::run_window) struct Narrowed {
    pub(in crate::views::run_window) step: Option<SharedString>,
    pub(in crate::views::run_window) kind: Option<SharedString>,
}

/// The lines of the events, each written once: an event never changes.
#[derive(Default)]
pub(in crate::views::run_window) struct Lines {
    held: BTreeMap<u64, Rc<EventLine>>,
}

impl Lines {
    fn of(&mut self, event: &Event, run: &RunView) -> Rc<EventLine> {
        let line = (self.held.entry(event.seq.get())).or_insert_with(|| Rc::new(line(event, run)));
        Rc::clone(line)
    }
}

/// The steps and the kinds a person can narrow the events of `screen` to.
pub(in crate::views::run_window) fn filters(
    screen: &RunScreen,
) -> (Vec<SharedString>, Vec<SharedString>) {
    let steps = screen.window.run().map(|run| {
        let nodes = run.route.nodes.iter();
        nodes.map(|node| node.path.to_string().into()).collect()
    });
    let held = screen.shelf.events.held.iter();
    let kinds: BTreeSet<&str> = held.map(|event| event.body.kind_name()).collect();
    let kinds = kinds.into_iter().map(|kind| kind.to_string().into());
    (steps.unwrap_or_default(), kinds.collect())
}

pub(super) fn events(tell: &mut Telling, desk: &mut Desk, run: &RunView) {
    let held = &tell.screen.shelf.events;
    if let Some(error) = &held.unread {
        let says = format!("Could not read the events. {}", error.fix);
        tell.say("unread", 8., Voice::Bad, says);
        tell.buttons("again", 8., vec![("Try again".into(), Does::ReadAgain)]);
    } else if held.held.is_empty() {
        tell.say("reading", 8., Voice::Soft, "Reading the events…");
    }
    if held.goes_further_back() {
        let label = "Show earlier events".into();
        let does = Does::EarlierEvents;
        tell.press("earlier", 10., Piece::Link { label, does });
    }
    let mut any = false;
    for event in held.held.iter() {
        let line = desk.lines.of(event, run);
        let narrow = desk.narrow;
        let of_the_step =
            (narrow.step.as_ref()).is_none_or(|step| line.step.as_ref() == Some(step));
        let of_the_kind = (narrow.kind.as_ref()).is_none_or(|kind| line.kind == *kind);
        if !(of_the_step && of_the_kind) {
            continue;
        }
        let name = line.seq.to_string();
        let open = tell.is_open(&tell.key(&name), false);
        let above = if any { 0. } else { 8. };
        any = true;
        tell.press(&name, above, Piece::Event { line, open });
        if open {
            let raw = serde_json::to_string_pretty(event).unwrap_or_default();
            printed(tell, &format!("{name}/raw"), &raw, 4.);
        }
    }
    if !any && !held.held.is_empty() {
        let says = "No events match these filters.";
        tell.say("none", 8., Voice::Soft, says);
    }
}

fn line(event: &Event, run: &RunView) -> EventLine {
    let body = serde_json::to_value(&event.body).unwrap_or_default();
    let word = |name: &str| body.get(name).and_then(Value::as_str);
    let kind = event.body.kind_name();
    let step = word("node").map(str::to_string).or_else(|| {
        let decision = word("decision").and_then(|id| {
            let mut decisions = run.decisions.iter();
            decisions.find(|held| held.id.as_str() == id)
        });
        let session = word("session").and_then(|id| {
            let mut sessions = run.sessions.iter();
            sessions.find(|held| held.id.as_str() == id)
        });
        (decision.map(|held| held.node.to_string()))
            .or_else(|| session.map(|held| held.node.to_string()))
    });
    // What tells it from another one of its kind.
    let apart = match kind {
        "decision_resolved" => word("option").map(str::to_string),
        "node_routed" => word("from")
            .zip(word("to"))
            .map(|(from, to)| format!("{from} → {to}")),
        "run_finished" => word("outcome").map(str::to_string),
        _ => (body.get("visit").and_then(Value::as_u64))
            .filter(|visit| *visit > 1)
            .map(|visit| format!("visit {visit}")),
    };
    EventLine {
        seq: event.seq.get(),
        kind: kind.to_string().into(),
        title: match apart {
            Some(apart) => format!("{kind} {apart}").into(),
            None => kind.to_string().into(),
        },
        step: step.map(Into::into),
        by: format!("{} · {}", event.actor.id, on_the_clock(event.at)).into(),
    }
}
