//! The rows of the thread: every entry the daemon sends, in its order and in its words, then what
//! the person said and the daemon does not have yet.
//!
//! Each file below writes the entries of one kind. An entry that opens writes what it holds as rows
//! of its own, see `roll`, so a step with ten thousand lines costs what is on show of it.

mod checks;
mod decision;
mod earlier;
mod outcome;
mod person;
mod plan;
mod step;
pub(super) mod talk;

pub(super) use plan::Cases;

use gpui::SharedString;
use yunta_domain::mark::Mark;
use yunta_protocol::thread::ThreadEntryBody;
use yunta_render::run_window::Quoting;

use super::paint::{FILLED, VISITED};
use super::piece::{Does, Piece, Stands, Telling, Title};
use super::roll::Row;
use crate::run_window::{Evidence, RunScreen};
use talk::Talks;

/// Between two entries.
const ENTRY: f32 = 12.;

/// Over the first one, so the header does not touch it.
const FIRST: f32 = 18.;

/// Under the last one, so the box does not touch it.
const LAST: f32 = 20.;

pub(super) fn rows(
    screen: &RunScreen,
    quoting: Option<&Quoting>,
    talks: &mut Talks,
    cases: &Cases,
) -> Vec<Row<Piece>> {
    let mut tell = Telling::new(screen, quoting);
    let entries = screen.window.thread().map(|thread| &thread.entries);
    for entry in entries.into_iter().flatten() {
        tell.part(entry.id.clone());
        match &entry.body {
            ThreadEntryBody::Request { text, follows, .. } => {
                person::request(&mut tell, text, follows.as_ref());
            }
            ThreadEntryBody::Step { .. } => step::step(&mut tell, talks, entry),
            ThreadEntryBody::Message {
                to,
                by,
                text,
                interrupts,
                ..
            } => person::message(&mut tell, to, by, text, *interrupts),
            ThreadEntryBody::Plan { .. } => plan::plan(&mut tell, entry, cases),
            ThreadEntryBody::Checks { .. } => checks::checks(&mut tell, talks, entry),
            ThreadEntryBody::Decision { .. } => decision::decision(&mut tell, &entry.body),
            ThreadEntryBody::Changes { files, .. } => outcome::changes(&mut tell, files),
            ThreadEntryBody::Fact { text, mark } => fact(&mut tell, *mark, "", text),
            ThreadEntryBody::Outcome { .. } => outcome::outcome(&mut tell, &entry.body),
            ThreadEntryBody::FollowedBy { run } => outcome::followed_by(&mut tell, run),
        }
        tell.begins();
    }
    for message in screen.window.outgoing() {
        tell.part(format!("on-its-way/{}", message.ticket));
        person::outgoing(&mut tell, &message);
    }
    let mut rows = tell.end(LAST);
    if let Some(first) = rows.first_mut() {
        first.above = FIRST;
    }
    rows
}

fn fact(tell: &mut Telling, mark: Option<Mark>, name: &str, text: &str) {
    let piece = Piece::Fact {
        mark,
        name: SharedString::from(name.to_string()),
        text: SharedString::from(text.to_string()),
    };
    tell.put("", ENTRY, piece);
}

fn title(title: impl Into<SharedString>, beside: impl Into<SharedString>) -> Title {
    Title {
        title: title.into(),
        visits: None,
        stands: None,
        beside: beside.into(),
        heard: SharedString::default(),
        opens: None,
        link: None,
    }
}

fn put_title(tell: &mut Telling, title: Title) {
    let is_counted = matches!(title.stands, Some(Stands::Filled { .. }));
    let controls = [
        (VISITED, title.visits.is_some()),
        ("0", title.opens.is_some()),
        (FILLED, is_counted),
        ("1", title.link.is_some()),
    ];
    let mut row = tell.row("title", 0., Piece::Title(Box::new(title)));
    for (name, _) in controls.into_iter().filter(|(_, is_there)| *is_there) {
        row = row.control(tell.key(&format!("title/{name}")));
    }
    tell.add(row);
}

fn show(evidence: Evidence) -> Does {
    Does::Show(evidence, None)
}
