//! The relays that come in while a person looks at the window of a run: when each one did, so it
//! draws itself in its place, and what the window says of the last one to whoever does not see it.
//!
//! A row that was not there before is not enough to tell one. A person opens a step, and reads
//! further back in a talk, and finds relays that happened long before. So the window also keeps
//! how many each session had the last time it was written, whether a row showed them or not.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::time::Instant;

use gpui::{
    App, Element, ElementId, GlobalElementId, InspectorElementId, LayoutId, Pixels, SharedString,
    Style, Window,
};
use yunta_domain::id::SessionId;
use yunta_protocol::thread::ThreadEntryBody;
use yunta_render::relay::Relay;

use super::paint::relay::{heard, COMES_IN};
use super::piece::Piece;
use super::roll::{Goes, Row};
use crate::run_window::RunScreen;

/// What a column showed of its relays before it was written again.
pub(super) struct Showed {
    relays: BTreeSet<SharedString>,
    /// The rows at rest, which hold more than they show.
    closed: BTreeSet<SharedString>,
}

impl Showed {
    pub(super) fn of(rows: &[Row<Piece>]) -> Self {
        let relays = rows.iter().filter(|row| relay_of(row).is_some());
        let closed = (rows.iter())
            .filter(|row| matches!(&*row.piece, Piece::Work(line) if line.open == Some(false)))
            .map(|row| row.of.clone());
        Self {
            relays: relays.map(|row| row.key.clone()).collect(),
            closed: closed.collect(),
        }
    }
}

fn relay_of(row: &Row<Piece>) -> Option<&Rc<Relay>> {
    match &*row.piece {
        Piece::Relay { relay, .. } => Some(relay),
        _ => None,
    }
}

#[derive(Default)]
pub(super) struct Relays {
    /// How many each session of the run had when the window was written last.
    known: BTreeMap<SessionId, usize>,
    /// When a row began to draw itself: that of a relay and those its line goes beside.
    came: BTreeMap<SharedString, Instant>,
    /// What to say of the last one, with its place among the ones said.
    told: Option<(usize, SharedString)>,
}

impl Relays {
    /// Notes what came into the columns, each with its rows and what it showed before.
    pub(super) fn come(
        &mut self,
        columns: &[(Showed, &[Row<Piece>])],
        screen: &RunScreen,
        now: Instant,
    ) {
        let mut last = None;
        for (showed, rows) in columns {
            let mut of_column = None;
            for (at, row) in rows.iter().enumerate() {
                let is_news = |relay: &&Rc<Relay>| {
                    let known = self.known.get(&relay.session).copied().unwrap_or_default();
                    relay.nth >= known
                        && !showed.relays.contains(&row.key)
                        && !showed.closed.contains(&row.of)
                };
                let Some(relay) = relay_of(row).filter(is_news) else {
                    continue;
                };
                self.came.insert(row.key.clone(), now);
                let under = rows.iter().skip(at + 1);
                let beside = under.take_while(|row| {
                    row.line.comes && row.line.goes != Goes::Nowhere && relay_of(row).is_none()
                });
                self.came.extend(beside.map(|row| (row.key.clone(), now)));
                of_column = Some(Rc::clone(relay));
            }
            // The same one can come into two columns. It is told once.
            last = last.or(of_column);
        }
        if let Some(relay) = last {
            let told = self.told.as_ref().map_or(0, |(at, _)| at + 1);
            self.told = Some((told, says(&relay, screen).into()));
        }
    }

    /// Every relay of a session that the thread of `screen` holds is an old one from here on. The
    /// run can come with a session before its thread does.
    pub(super) fn know(&mut self, screen: &RunScreen) {
        let rows = screen.window.thread().map(|thread| thread.every_row());
        let held = rows.into_iter().flatten().filter_map(|entry| {
            let ThreadEntryBody::Step { sessions, .. } = &entry.body else {
                return None;
            };
            Some(sessions)
        });
        let held: BTreeSet<&SessionId> = held.flatten().collect();
        let sessions = screen
            .window
            .run()
            .into_iter()
            .flat_map(|run| &run.sessions);
        self.known = sessions
            .filter(|session| held.contains(&session.id))
            .map(|session| {
                let takes_over = usize::from(session.took_over.is_some());
                let now = usize::from(session.stand_in.is_some());
                let had = takes_over + session.earlier_stand_ins.len() + now;
                (session.id.clone(), had)
            })
            .collect();
    }

    pub(super) fn came(&self, key: &SharedString) -> Option<Instant> {
        self.came.get(key).copied()
    }

    /// Says whether any is still on its way.
    pub(super) fn go_on(&mut self, now: Instant) -> bool {
        self.came
            .retain(|_, since| now.duration_since(*since) < COMES_IN);
        !self.came.is_empty()
    }

    pub(super) fn tells(&self) -> Option<Told> {
        let (at, words) = self.told.as_ref()?;
        Some(Told {
            id: SharedString::from(format!("run-relay-{at}")).into(),
            words: words.clone(),
        })
    }
}

/// `cap: Opus 5.6 then Opus 4.8, flagged request`: a person can be anywhere in the window.
fn says(relay: &Relay, screen: &RunScreen) -> String {
    let rows = screen.window.thread().map(|thread| thread.every_row());
    let label = rows.into_iter().flatten().find_map(|entry| {
        let ThreadEntryBody::Step {
            label, sessions, ..
        } = &entry.body
        else {
            return None;
        };
        sessions.contains(&relay.session).then_some(label)
    });
    let heard = heard(&relay.figure);
    match label {
        Some(label) => format!("{label}: {heard}"),
        None => heard,
    }
}

/// Words that a screen reader says at once and nobody sees. It says them when they come, so the
/// same words for something new need a new id.
pub(super) struct Told {
    id: ElementId,
    words: SharedString,
}

impl Element for Told {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn a11y_role(&self) -> Option<gpui::accesskit::Role> {
        Some(gpui::accesskit::Role::Status)
    }

    fn write_a11y_info(&self, node: &mut gpui::accesskit::Node) {
        node.set_value(self.words.as_str());
        node.set_live(gpui::accesskit::Live::Polite);
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let nowhere = Style {
            position: gpui::Position::Absolute,
            ..Style::default()
        };
        (window.request_layout(nowhere, None, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: gpui::Bounds<Pixels>,
        (): &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: gpui::Bounds<Pixels>,
        (): &mut (),
        (): &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }
}
