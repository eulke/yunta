//! What is open beside the thread, or over it: what stands beside the card of a plan ([`plan`]), a
//! file the run changed, what its reviewers found, or the run's own record.
//!
//! Its rows are [`Item`]s, one for each thing the keys can be on. A text has one for each of its
//! rows, so a person goes down it a row at a time, and each carries the place a quote of it takes.
//! Code has one for each of its lines, whatever rows that line needs. What rests folded, as a
//! long stretch a change left alone, is one item that opens.
//!
//! Everything here is painted from what the daemon said, so a sheet is painted again when that
//! moves, when the pane has another width, or when something in it is folded another way.

mod plan;

use std::sync::Arc;

use ratatui::text::{Line, Span};
use surco_tokens::Tone;
use yunta_domain::code_folds::{self, Fold, LineKind};
use yunta_domain::document::{split_lines, Part};
use yunta_domain::id::{Digest, FindingId};
use yunta_protocol::thread::{ChangedLine, ChangedLineKind};
use yunta_protocol::views::{FindingView, WorkflowGraphView};
use yunta_render::plan::finding_severity_label;
use yunta_render::run_window::evidence::{
    beside_a_finding, cut_says, finding_adds, findings_of, folds_of_a_change, heading,
    place_in_a_change, NO_CHANGE, NO_FINDINGS, NO_LINES,
};
use yunta_render::run_window::{moved_says, reading_says, unread_says};

use super::pen::Pen;
use super::record;
use super::thread::{counts, notes_on, severity_tone};
use crate::state::run::evidence::{About, Aim, Evidence, Held, Item, ItemAct, Mark, Sheet, Shown};
use crate::state::run::laid::{Memo, Row};
use crate::state::run::RunScreen;

/// The cells what is under a thing with a name starts at.
const INSIDE: usize = 2;

/// What the app knows of the run besides what its window read.
#[derive(Clone, Copy)]
pub(super) struct Around<'a> {
    pub(super) graph: Option<&'a WorkflowGraphView>,
    /// Whether this machine shows what tokens cost. Unknown until its metrics are read.
    pub(super) prices: Option<bool>,
}

pub(super) fn title(screen: &RunScreen) -> String {
    let Some(open) = &screen.evidence else {
        return String::new();
    };
    match &open.about {
        About::File { path } => path.clone(),
        About::Findings => heading::FINDINGS.to_string(),
        About::Record(_) => "Record".to_string(),
        about => plan::title(screen, about),
    }
}

/// The items of the open evidence, the ones of the last frame while nothing they show moved.
pub(super) fn sheet(
    screen: &RunScreen,
    memo: &mut Memo,
    around: Around<'_>,
    pen: Pen<'_>,
) -> Sheet {
    let Some(open) = &screen.evidence else {
        return Sheet::default();
    };
    // What an agent says at this time has a clock of its own.
    let live = match &open.about {
        About::Step { document, step } => {
            let is_working = screen.work_on(document, step).is_working;
            is_working.then_some((screen.now, screen.talk))
        }
        _ => None,
    };
    let shown = Shown {
        about: open.about.clone(),
        aim: open.aim.clone(),
        folds: open.folds.clone(),
        step: open.step.clone(),
        kind: open.kind.clone(),
        look: pen.look(),
        news: screen.news,
        live,
        notes: screen.window.notes(open.about.plan()),
        has_graph: around.graph.is_some(),
        prices: around.prices,
    };
    if screen.sheet.of.as_ref() == Some(&shown) {
        return screen.sheet.clone();
    }
    memo.begin(shown.look);
    let mut tells = Tells {
        screen,
        pen,
        open,
        items: Vec::new(),
    };
    match &open.about {
        About::File { path } => tells.file(path),
        About::Findings => tells.findings(),
        About::Record(section) => record::tell(&mut tells, *section, around),
        about => tells.plan(memo, about),
    }
    memo.end();
    Sheet {
        of: Some(shown),
        items: Arc::new(tells.items),
        height: screen.sheet.height,
    }
}

/// A sheet in the making.
pub(super) struct Tells<'a> {
    pub(super) screen: &'a RunScreen,
    pub(super) pen: Pen<'a>,
    pub(super) open: &'a Evidence,
    items: Vec<Item>,
}

/// One line of code, with the number a note names it by.
struct Code<'a> {
    kind: LineKind,
    number: usize,
    text: &'a str,
}

/// A line that no fold hides, by the number a note names it by.
struct InSight {
    line: u32,
    /// It is a line the run took out, whose numbers are those of the file before.
    removed: bool,
}

impl<'a> Tells<'a> {
    // What every sheet is made of.

    fn item(&mut self, item: Item) {
        self.items.push(item);
    }

    /// An empty row, unless there is one already or nothing before it.
    pub(super) fn space(&mut self) {
        let is_space = |item: &Item| item.still && item.rows.iter().all(|row| row.width() == 0);
        if self.items.last().is_some_and(|last| !is_space(last)) {
            self.item(Item {
                rows: vec![Line::default()],
                still: true,
                ..Item::default()
            });
        }
    }

    pub(super) fn heading(&mut self, words: &str) {
        self.space();
        self.item(Item {
            rows: self.pen.bold(words),
            still: true,
            ..Item::default()
        });
    }

    /// An item for each row, all of them the same place.
    pub(super) fn lines(&mut self, lines: Vec<Line<'static>>, mark: Option<&Mark>) {
        for line in lines {
            let still = line.width() == 0;
            self.item(Item {
                rows: vec![line],
                mark: mark.filter(|_| !still).cloned(),
                does: None,
                still,
            });
        }
    }

    pub(super) fn say(&mut self, words: &str) {
        self.lines(self.pen.body(words), None);
    }

    pub(super) fn quiet(&mut self, words: &str) {
        self.lines(self.pen.muted(words), None);
    }

    pub(super) fn toned(&mut self, words: &str, tone: Tone) {
        self.lines(self.pen.prose(words, self.pen.theme.tone(tone)), None);
    }

    /// Something to press, in a row of its own.
    pub(super) fn act(&mut self, words: &str, does: ItemAct) {
        let link = self.pen.theme.tone(Tone::Accent);
        self.item(Item {
            rows: self.pen.prose(words, link),
            does: Some(does),
            ..Item::default()
        });
    }

    pub(super) fn press(&mut self, rows: Vec<Line<'static>>, does: ItemAct) {
        self.item(Item {
            rows,
            does: Some(does),
            ..Item::default()
        });
    }

    pub(super) fn still(&mut self, row: Line<'static>) {
        self.item(Item {
            rows: vec![row],
            still: true,
            ..Item::default()
        });
    }

    /// Rows of the thread, each doing here what it does there.
    fn rows(&mut self, rows: impl IntoIterator<Item = Row>) {
        for row in rows {
            let still = row.is_blank();
            let stop = row.spots.into_iter().next().map(|spot| spot.stop);
            self.item(Item {
                rows: vec![row.line],
                mark: None,
                does: stop.map(ItemAct::Press),
                still,
            });
        }
    }

    fn notes(&mut self, part: &Part, line: Option<u32>) {
        let notes = self.screen.window.notes(self.open.about.plan());
        self.rows(notes_on(notes, self.pen, part, line));
    }

    /// Things in a list, one after another.
    pub(super) fn list(&mut self, title: &str, items: &[String]) {
        if items.is_empty() {
            return;
        }
        self.heading(title);
        for words in items {
            let pen = self.pen.narrower(INSIDE);
            let sign = Span::styled(format!("{} ", self.pen.theme.sep()), self.pen.theme.muted());
            let rows = super::pen::after(sign, pen.body(words));
            self.item(Item {
                rows: rows.into_iter().map(|row| row.line).collect(),
                ..Item::default()
            });
        }
    }

    /// What was read, or how the reading goes in its place.
    pub(super) fn read<T, At>(
        &mut self,
        held: Option<&'a Held<T, At>>,
        what: &str,
    ) -> Option<&'a T> {
        if let Some(error) = held.and_then(|held| held.problem.as_ref()) {
            self.toned(&unread_says(what, error), Tone::Danger);
            self.act("Try again", ItemAct::TryAgain);
        }
        let here = held.and_then(|held| held.here.as_ref());
        if here.is_none() && held.is_none_or(|held| held.problem.is_none()) {
            self.quiet(&reading_says(what));
        }
        here
    }

    // Code.

    /// The first cells of a line of code: its number and its sign.
    fn code_line(
        &mut self,
        line: &Code<'_>,
        digits: usize,
        part: &Part,
        document: Option<&Digest>,
    ) {
        let theme = self.pen.theme;
        let (sign, style) = match line.kind {
            LineKind::Added => ('+', theme.diff_added(false)),
            LineKind::Removed => ('-', theme.diff_removed(false)),
            LineKind::Hunk => (' ', theme.muted()),
            LineKind::Context => (' ', theme.body()),
        };
        let head = format!("{:>digits$} ", line.number);
        let before = head.len() + INSIDE;
        let pen = self.pen.narrower(before);
        let mut text = pen.verbatim(line.text, style);
        if text.is_empty() {
            text.push(Line::styled(String::new(), style));
        }
        let mut first = true;
        for row in &mut text {
            let (number, sign) = if std::mem::take(&mut first) {
                (head.clone(), format!("{sign} "))
            } else {
                (" ".repeat(head.len()), " ".repeat(INSIDE))
            };
            row.spans.insert(0, Span::styled(sign, style));
            row.spans.insert(0, Span::styled(number, theme.muted()));
        }
        let number = u32::try_from(line.number).ok();
        self.item(Item {
            rows: text,
            mark: Some(Mark {
                part: part.clone(),
                document: document.cloned(),
                line: number,
                removed: line.kind == LineKind::Removed && matches!(part, Part::ChangedFile { .. }),
                words: line.text.to_string(),
            }),
            does: None,
            still: false,
        });
        self.notes(part, number.filter(|_| line.kind != LineKind::Removed));
    }

    fn folded(&mut self, name: String, says: &str) {
        let says = self.pen.clean(&format!("… {says}"));
        self.item(Item {
            rows: self.pen.muted(&says),
            does: Some(ItemAct::Fold { name, open: true }),
            ..Item::default()
        });
    }

    /// The lines of `part` that a person was taken to or wrote about.
    fn in_sight(&self, part: &Part) -> Vec<InSight> {
        let aimed = self.open.aim.iter().filter(|aim| aim.part == *part);
        let aimed = aimed.filter_map(|aim| {
            Some(InSight {
                line: aim.line?,
                removed: aim.removed,
            })
        });
        let notes = self.screen.window.notes(self.open.about.plan()).into_iter();
        let noted = notes
            .filter(|note| note.part == *part)
            .filter_map(|note| note.passage)
            .flat_map(|at| at.start..=at.end)
            .map(|line| InSight {
                line,
                removed: false,
            });
        aimed.chain(noted).collect()
    }

    /// The folds of `path` that somebody opened, by the first line of each.
    fn opened(&self, path: &str) -> Vec<usize> {
        let opened = self.open.folds.iter().filter(|(_, open)| **open);
        let opened = opened.filter_map(|(name, _)| name.strip_prefix(path)?.strip_prefix(':'));
        opened.filter_map(|line| line.parse().ok()).collect()
    }

    /// The lines of `path`, with a row for each stretch that rests folded.
    fn code(
        &mut self,
        path: &str,
        lines: &[Code<'_>],
        folds: &[Fold],
        part: &Part,
        document: Option<&Digest>,
    ) {
        let last = lines.iter().map(|line| line.number).max().unwrap_or(0);
        let digits = last.to_string().len();
        let mut folds = folds.iter().peekable();
        let mut hidden = 0;
        for (at, line) in (1..).zip(lines) {
            if let Some(fold) = folds.next_if(|fold| fold.first == at) {
                self.folded(format!("{path}:{at}"), &fold.says);
                hidden = fold.last;
            }
            if at > hidden {
                self.code_line(line, digits, part, document);
            }
        }
    }

    /// The code a plan proposes, whose first line goes by the number `from`.
    fn planned_code(&mut self, from: usize, code: &str, part: &Part, document: &Digest) {
        let planned = code_folds::planned_lines(code);
        let lines: Vec<Code<'_>> = (from..)
            .zip(&planned)
            .map(|(number, line)| Code {
                kind: line.kind,
                number,
                text: line.text,
            })
            .collect();
        self.code("", &lines, &[], part, Some(document));
    }

    /// The lines of a proof, with the functions of it that are no test folded.
    fn proof_file(&mut self, path: &str, source: &str, part: &Part, document: &Digest) {
        let mut in_sight = self.opened(path);
        in_sight.extend(self.in_sight(part).iter().map(|at| at.line as usize));
        let folds = code_folds::of_proof(path, source, &in_sight);
        let lines: Vec<Code<'_>> = (1..)
            .zip(split_lines(source))
            .map(|(number, text)| Code {
                kind: LineKind::Context,
                number,
                text,
            })
            .collect();
        self.code(path, &lines, &folds, part, Some(document));
        self.notes(part, None);
    }

    /// The lines of a file the run changed, with what it left alone far from a change folded.
    fn change(&mut self, path: &str, changed: &[ChangedLine], part: &Part) {
        let lines: Vec<Code<'_>> = (changed.iter())
            .map(|line| {
                let (kind, number) = match line.kind {
                    ChangedLineKind::Context => (LineKind::Context, line.new),
                    ChangedLineKind::Added => (LineKind::Added, line.new),
                    ChangedLineKind::Removed => (LineKind::Removed, line.old),
                };
                Code {
                    kind,
                    number: number.unwrap_or_default(),
                    text: &line.text,
                }
            })
            .collect();
        let held = self.in_sight(part);
        let is_held = |line: &Code<'_>| {
            let removed = line.kind == LineKind::Removed;
            let mut held = held.iter();
            held.any(|at| at.line as usize == line.number && at.removed == removed)
        };
        let mut in_sight = self.opened(path);
        in_sight.extend(
            (1..)
                .zip(&lines)
                .filter(|(_, line)| is_held(line))
                .map(|(at, _)| at),
        );
        let folds = folds_of_a_change(changed, &in_sight);
        self.code(path, &lines, &folds, part, None);
        self.notes(part, None);
    }

    // A file.

    fn file(&mut self, path: &str) {
        let held = self.screen.reads.files.get(path);
        let Some(changes) = self.read(held, "the change") else {
            return;
        };
        if let Some(why) = &changes.unavailable {
            self.quiet(why);
            return;
        }
        let Some(file) = changes.files.iter().find(|file| file.path == path) else {
            self.quiet(NO_CHANGE);
            return;
        };
        let mut row = counts(self.pen, file.added, file.removed);
        if let Some(before) = &file.previous_path {
            let says = self.pen.clean(&format!(" · {}", moved_says(before)));
            row = row.say(says, self.pen.theme.muted());
        }
        self.lines(vec![self.pen.end(row).line], None);
        if file.lines.is_empty() {
            self.quiet(NO_LINES);
            return;
        }
        self.space();
        let part = Part::ChangedFile {
            path: path.to_string(),
        };
        self.change(path, &file.lines, &part);
        if file.cut > 0 {
            self.space();
            self.quiet(&cut_says(file.cut));
        }
    }

    // What the reviewers found.

    fn findings(&mut self) {
        let findings = findings_of(self.screen.entries());
        if findings.is_empty() {
            self.quiet(NO_FINDINGS);
            return;
        }
        for finding in findings {
            self.space();
            self.finding(finding);
        }
    }

    fn finding(&mut self, finding: &FindingView) {
        let theme = self.pen.theme;
        let id = FindingId::parse(&finding.id).ok();
        let part = id.map(|id| Part::Finding { id });
        let mark = part.clone().map(|part| Mark {
            part,
            document: None,
            line: None,
            removed: false,
            words: finding.summary.clone(),
        });
        let severity = finding_severity_label(finding.severity);
        let head = (self.pen.row())
            .say(severity, theme.tone(severity_tone(finding.severity)))
            .gap(1)
            .say(self.pen.clean(&beside_a_finding(finding)), theme.muted());
        self.lines(vec![self.pen.end(head).line], mark.as_ref());
        self.lines(self.pen.bold(&finding.summary), mark.as_ref());
        if let Some(detail) = &finding.detail {
            self.lines(self.pen.body(detail), mark.as_ref());
        }
        if let Some(at) = &finding.location {
            match opens_at(self.screen, finding) {
                Some(open) => self.act(at, ItemAct::Open(Box::new(open))),
                None => self.quiet(at),
            }
        }
        for more in finding_adds(finding) {
            self.lines(self.pen.muted(&more), mark.as_ref());
        }
        if let Some(part) = &part {
            self.notes(part, None);
        }
    }
}

/// The evidence that shows where `finding` is, when the run changed that file.
fn opens_at(screen: &RunScreen, finding: &FindingView) -> Option<Evidence> {
    let (path, lines) = place_in_a_change(screen.entries(), finding)?;
    let path = path.to_string();
    let aim = lines.map(|lines| Aim {
        part: Part::ChangedFile { path: path.clone() },
        line: Some(lines.start),
        removed: false,
    });
    Some(Evidence {
        aim,
        ..Evidence::new(About::File { path })
    })
}
