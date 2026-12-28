//! The rows of what lies beside the thread, one thing at a time.
//!
//! A page is rows like the thread's, so it paints what is on show of a file of five thousand
//! lines, and its links, notes and actions are the same pieces.

pub(super) mod code;
mod finding;
mod plan;
mod round;
mod step;

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui::SharedString;
use yunta_domain::document::Part;
use yunta_domain::id::{Digest, TaskId};
use yunta_domain::plan::card::PlanPanes;
use yunta_domain::plan::{PlannedFile, PlannedPiece};
use yunta_protocol::thread::RunChanges;
use yunta_render::run_window::evidence::{
    cut_says, heading, name_of_the_cost, steps_of, CHOOSE_A_LINE, NO_CHANGE, NO_LINES, NO_PLAN,
};
use yunta_render::run_window::{moved_says, reading_says, unread_says, Quoting};

use super::piece::{Does, Piece, Telling, Voice};
use super::record;
use super::roll::Row;
use super::thread::talk::Talks;
use crate::run_window::plan::PlanInThread;
use crate::run_window::{Evidence, Paper, PlanPage, RunScreen};
use crate::workspace::DesktopStore;
use code::{Block, CodeLine, Folds};

/// Under the header of the page.
const FIRST: f32 = 12.;

/// Under the last row, so it does not end against the window.
const LAST: f32 = 20.;

/// Between two pieces of a file: more than between a piece and what is said of it.
const NEXT_PIECE: f32 = 12.;

/// The code of the page on show, read and colored once.
#[derive(Default)]
pub(super) struct Codes {
    held: BTreeMap<String, (Source, Rc<Vec<CodeLine>>)>,
}

enum Source {
    Change(Arc<RunChanges>),
    Text(String),
    Planned(PlannedFile),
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

    /// The lines of all that a step does to `file`, for as long as it does the same.
    fn of_a_planned_file(
        &mut self,
        name: &str,
        file: &PlannedFile,
        part: &Part,
    ) -> Rc<Vec<CodeLine>> {
        if let Some((Source::Planned(held), lines)) = self.held.get(name) {
            if held == file {
                return Rc::clone(lines);
            }
        }
        let lines = code::lines_of_a_planned_file(file, part);
        let source = Source::Planned(file.clone());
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

pub(super) fn title(screen: &RunScreen, evidence: &Evidence) -> SharedString {
    let plan = evidence.plan_in(screen.entries());
    let title = match evidence {
        Evidence::Step { step, .. } => plan
            .and_then(|plan| name_of_the_step(screen, plan, step))
            .unwrap_or_else(|| step.to_string()),
        Evidence::Plan { page, .. } => match page {
            PlanPage::Proofs => heading::PROOFS.to_string(),
            PlanPage::Touches => heading::TOUCHES.to_string(),
            PlanPage::Cost => {
                (plan.and_then(|plan| title_of_the_cost(screen, plan))).unwrap_or_default()
            }
            PlanPage::Sources => heading::SOURCES.to_string(),
        },
        Evidence::File { path } => path.clone(),
        Evidence::Finding { .. } => "Finding".to_string(),
        Evidence::RoundBefore { .. } => heading::ROUND.to_string(),
        Evidence::Record(_) => "Record".to_string(),
    };
    title.into()
}

/// The panes of `plan`, once they are read.
fn panes_of<'a>(screen: &'a RunScreen, plan: PlanInThread) -> Option<&'a PlanPanes> {
    let paper = screen.shelf.plans.get(plan.document)?;
    Some(&paper.here.as_ref()?.panes)
}

/// What its page calls a step of a plan, or what its card does until the page is read.
fn name_of_the_step(screen: &RunScreen, plan: PlanInThread, step: &TaskId) -> Option<String> {
    let panes = panes_of(screen, plan).into_iter();
    let mut panes = panes.flat_map(|panes| &panes.steps);
    let of_pane = panes.find(|pane| pane.step.id == *step);
    of_pane.map(|pane| pane.title.clone()).or_else(|| {
        let line = steps_of(plan.card).find(|line| line.step.id == *step)?;
        Some(format!("{}. {}", line.step.number, line.title.text))
    })
}

/// What its page calls the cost of a plan, or what its card does until the page is read.
fn title_of_the_cost(screen: &RunScreen, plan: PlanInThread) -> Option<String> {
    let of_pane = panes_of(screen, plan).map(|panes| panes.cost.title.clone());
    of_pane.or_else(|| name_of_the_cost(plan.card))
}

pub(super) fn rows(
    screen: &RunScreen,
    evidence: &Evidence,
    quoting: Option<&Quoting>,
    desk: &mut Desk,
) -> Vec<Row<Piece>> {
    let notes = screen.window.notes(evidence.document());
    let mut tell = Telling::new(screen, quoting).with(notes);
    tell.part("page");
    let entries = screen.entries();
    match evidence {
        Evidence::Step { .. } | Evidence::Plan { .. } => match evidence.plan_in(entries) {
            Some(of) => plan::beside(&mut tell, desk, of, evidence),
            None => tell.say("nowhere", 0., Voice::Soft, NO_PLAN),
        },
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

/// The document of `paper`, or how its reading goes. `what` names it: `the plan`.
pub(super) fn read<T, V>(
    tell: &mut Telling,
    paper: Option<&Paper<T, V>>,
    what: &str,
) -> Option<Arc<T>> {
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
        whole: &lines,
        folds: Folds::Unchanged,
        split: desk.split,
        document: None,
    };
    tell.spaced(8., |tell| code::code(tell, &block));
    let part = Part::ChangedFile {
        path: path.to_string(),
    };
    tell.notes_on("code", 6., &part, None);
    if file.cut > 0 {
        tell.say("cut", 8., Voice::Soft, cut_says(file.cut));
    }
}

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
    let of = part.clone();
    let lines = desk.codes.of_text(name, text, |text| {
        if proof {
            code::lines_of_text(path, text, of)
        } else {
            code::lines_of_planned_code(path, text, of)
        }
    });
    let block = Block {
        name,
        lines: &lines,
        whole: &lines,
        folds: if proof {
            Folds::Helpers { path, source: text }
        } else {
            Folds::Unchanged
        },
        split: false,
        document: Some(document),
    };
    tell.spaced(4., |tell| code::code(tell, &block));
    tell.notes_on(name, 6., &part, None);
}

/// What a step does to a file: each piece with what it changes, where nothing over it says so. The
/// pieces read as one text, whose lines go on counting from one to the next.
fn planned_file(
    tell: &mut Telling,
    desk: &mut Desk,
    name: &str,
    document: &Digest,
    file: &PlannedFile,
    part: &Part,
) {
    let whole = desk.codes.of_a_planned_file(name, file, part);
    let mut rest = whole.as_slice();
    for (at, piece) in file.pieces.iter().enumerate() {
        let (lines, after) = rest
            .split_at_checked(piece.lines().count())
            .unwrap_or((rest, &[]));
        rest = after;
        // The first one is under the name of the file, and the others stand apart.
        let above = if at == 0 { 4. } else { NEXT_PIECE };
        let block = Block {
            name,
            lines,
            whole: &whole,
            folds: Folds::Unchanged,
            split: false,
            document: Some(document),
        };
        match piece {
            PlannedPiece::Code { from, what, .. } => {
                if let Some(what) = what {
                    tell.say(
                        &format!("{name}/what:{from}"),
                        above,
                        Voice::Body,
                        what.clone(),
                    );
                }
                let above = if what.is_some() { 4. } else { above };
                tell.spaced(above, |tell| code::code(tell, &block));
            }
            PlannedPiece::Words { .. } => {
                tell.spaced(above, |tell| code::words(tell, &block));
            }
        }
    }
    tell.notes_on(name, 6., part, None);
}
