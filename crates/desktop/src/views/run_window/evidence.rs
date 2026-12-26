//! The rows of what lies beside the thread, one thing at a time.
//!
//! A page is rows like the thread's, so it paints what is on show of a file of five thousand
//! lines, and its links, notes and actions are the same pieces.

pub(super) mod code;
mod finding;
mod plan;
mod round;
mod task;

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui::SharedString;
use yunta_domain::document::Part;
use yunta_domain::id::Digest;
use yunta_protocol::thread::{RunChanges, ThreadEntry, ThreadEntryBody};
use yunta_render::run_window::evidence::{cut_says, CHOOSE_A_LINE, NO_CHANGE, NO_LINES, NO_PLAN};
use yunta_render::run_window::{moved_says, reading_says, unread_says, Quoting};

use super::piece::{Does, Piece, Telling, Voice};
use super::record;
use super::roll::Row;
use super::thread::talk::Talks;
use crate::run_window::{Evidence, Paper, RunScreen};
use crate::workspace::DesktopStore;
use code::{Block, CodeLine, Folds};

/// Under the header of the page.
const FIRST: f32 = 12.;

/// Under the last row, so it does not end against the window.
const LAST: f32 = 20.;

/// The code of the page on show, read and colored once.
#[derive(Default)]
pub(super) struct Codes {
    held: BTreeMap<String, (Source, Rc<Vec<CodeLine>>)>,
}

enum Source {
    Change(Arc<RunChanges>),
    Text(String),
}

impl Codes {
    /// The lines of `path` in `changes`, for as long as they are the same ones.
    fn of_change(&mut self, path: &str, changes: &Arc<RunChanges>) -> Rc<Vec<CodeLine>> {
        if let Some((Source::Change(held), lines)) = self.held.get(path) {
            if Arc::ptr_eq(held, changes) {
                return Rc::clone(lines);
            }
        }
        let file = changes.files.iter().find(|file| file.path == path);
        let lines = file.map(|file| code::lines_of_change(path, &file.lines));
        let lines = lines.unwrap_or_default();
        let source = Source::Change(Arc::clone(changes));
        self.held
            .insert(path.to_string(), (source, Rc::clone(&lines)));
        lines
    }

    /// The lines `read` makes of `text`, for as long as it is the same text.
    fn of_text(
        &mut self,
        name: &str,
        text: &str,
        read: impl FnOnce(&str) -> Rc<Vec<CodeLine>>,
    ) -> Rc<Vec<CodeLine>> {
        if let Some((Source::Text(held), lines)) = self.held.get(name) {
            if held == text {
                return Rc::clone(lines);
            }
        }
        let lines = read(text);
        let source = Source::Text(text.to_string());
        self.held
            .insert(name.to_string(), (source, Rc::clone(&lines)));
        lines
    }

    pub(super) fn clear(&mut self) {
        self.held.clear();
    }
}

/// What the page is painted from, besides the window it is of.
pub(super) struct Desk<'a> {
    pub(super) store: &'a DesktopStore,
    pub(super) codes: &'a mut Codes,
    pub(super) talks: &'a mut Talks,
    /// A change reads side by side: the page is wide enough and the person chose it.
    pub(super) split: bool,
    pub(super) lines: &'a mut record::Lines,
    pub(super) narrow: &'a record::Narrowed,
}

/// The name of what is open.
pub(super) fn title(screen: &RunScreen, evidence: &Evidence) -> SharedString {
    let entries = entries(screen);
    let title = match evidence {
        Evidence::Task { task, .. } => evidence
            .task_in(entries)
            .map_or_else(|| task.to_string(), |held| held.title.clone()),
        Evidence::Choice { choice, .. } => choice_in(entries, evidence)
            .map_or_else(|| choice.to_string(), |(_, held)| held.question.clone()),
        Evidence::Plan { .. } => "The rest of the plan".to_string(),
        Evidence::File { path } => path.clone(),
        Evidence::Finding { .. } => "Finding".to_string(),
        Evidence::RoundBefore { .. } => "The round before".to_string(),
        Evidence::Record(_) => "Record".to_string(),
    };
    title.into()
}

pub(super) fn rows(
    screen: &RunScreen,
    evidence: &Evidence,
    quoting: Option<&Quoting>,
    desk: &mut Desk,
) -> Vec<Row<Piece>> {
    let mut tell = Telling::new(screen, quoting);
    tell.part("page");
    let entries = entries(screen);
    match evidence {
        Evidence::Task { document, .. } => match evidence.task_in(entries) {
            Some(task) => task::task(&mut tell, desk, document, task),
            None => nowhere(&mut tell),
        },
        Evidence::Choice { .. } => match choice_in(entries, evidence) {
            Some((document, choice)) => {
                tell.say("chose", 0., Voice::Strong, choice.choice.clone());
                super::thread::why(&mut tell, "choice", document, choice);
            }
            None => nowhere(&mut tell),
        },
        Evidence::Plan { document } => plan::rest(&mut tell, desk, document),
        Evidence::File { path } => file(&mut tell, desk, path),
        Evidence::Finding { .. } => match evidence.finding_in(entries, screen.window.run()) {
            Some(finding) => finding::finding(&mut tell, finding),
            None => tell.say("nothing", 0., Voice::Soft, "No reviewer found it."),
        },
        Evidence::RoundBefore { decision } => round::before(&mut tell, decision),
        Evidence::Record(section) => record::record(&mut tell, desk, *section),
    }
    let mut rows = tell.end(LAST);
    if let Some(first) = rows.first_mut() {
        first.above = FIRST;
    }
    rows
}

pub(super) fn entries(screen: &RunScreen) -> &[ThreadEntry] {
    (screen.window.thread()).map_or(&[], |thread| thread.entries.as_slice())
}

fn choice_in<'a>(
    entries: &'a [ThreadEntry],
    evidence: &Evidence,
) -> Option<(&'a Digest, &'a yunta_domain::document::PlanChoice)> {
    let Evidence::Choice { document, choice } = evidence else {
        return None;
    };
    entries.iter().rev().find_map(|entry| match &entry.body {
        ThreadEntryBody::Plan {
            document: at,
            choices,
            ..
        } if at == document => {
            let held = choices.iter().find(|held| held.id == *choice)?;
            Some((at, held))
        }
        _ => None,
    })
}

fn nowhere(tell: &mut Telling) {
    tell.say("nowhere", 0., Voice::Soft, NO_PLAN);
}

/// The document of `paper`, or how its reading goes. `what` names it: `the plan`.
pub(super) fn read<T>(tell: &mut Telling, paper: Option<&Paper<T>>, what: &str) -> Option<Arc<T>> {
    let unread = paper.and_then(|paper| paper.unread.as_ref());
    if let Some(error) = unread {
        tell.say("unread", 8., Voice::Bad, unread_says(what, error));
        tell.buttons("again", 8., vec![("Try again".into(), Does::ReadAgain)]);
    }
    let here = paper.and_then(|paper| paper.here.clone());
    if here.is_none() && unread.is_none() {
        tell.say("reading", 8., Voice::Soft, reading_says(what));
    }
    here
}

/// What the run changed in one file.
fn file(tell: &mut Telling, desk: &mut Desk, path: &str) {
    let Some(changes) = read(tell, tell.screen.shelf.files.get(path), "the change") else {
        return;
    };
    if let Some(why) = &changes.unavailable {
        tell.say("unavailable", 8., Voice::Soft, why.clone());
        return;
    }
    let Some(file) = changes.files.iter().find(|file| file.path == path) else {
        tell.say("unchanged", 8., Voice::Soft, NO_CHANGE);
        return;
    };
    let moved = file.previous_path.as_ref();
    tell.put(
        "counts",
        0.,
        Piece::Counts {
            added: file.added,
            removed: file.removed,
            beside: moved
                .map(|before| format!(" · {}", moved_says(before)))
                .unwrap_or_default()
                .into(),
        },
    );
    let lines = desk.codes.of_change(path, &changes);
    if lines.is_empty() {
        tell.say("empty", 6., Voice::Soft, NO_LINES);
        return;
    }
    let run = tell.screen.window.run().map(|run| &run.id);
    if run
        .and_then(|run| desk.store.local_worktree_for_run(run))
        .is_some()
    {
        let opens = Does::OpenInEditor(path.to_string());
        tell.buttons("editor", 6., vec![("Open in editor".into(), opens)]);
    }
    tell.say("choose", 6., Voice::Soft, CHOOSE_A_LINE);
    let block = Block {
        name: "code",
        lines: &lines,
        folds: Folds::Unchanged,
        split: desk.split,
        document: None,
    };
    tell.spaced(8., |tell| code::code(tell, &block));
    if file.cut > 0 {
        tell.say("cut", 8., Voice::Soft, cut_says(file.cut));
    }
}

/// A piece of code of the plan `document`, with its path over it.
fn planned_code(
    tell: &mut Telling,
    desk: &mut Desk,
    name: &str,
    document: &Digest,
    text: &str,
    part: Part,
    path: &str,
) {
    let proof = matches!(part, Part::ProofFile { .. });
    let lines = desk.codes.of_text(name, text, |text| {
        if proof {
            code::lines_of_text(path, text, part)
        } else {
            code::lines_of_planned_code(path, text, part)
        }
    });
    let block = Block {
        name,
        lines: &lines,
        folds: if proof {
            Folds::Helpers { path, source: text }
        } else {
            Folds::Unchanged
        },
        split: false,
        document: Some(document),
    };
    tell.spaced(4., |tell| code::code(tell, &block));
}
