//! Lines of code a person reads and points at: of a file, of a change, or of what a plan writes.
//!
//! A line keeps the number a note names it by. A line the run took out has the number of the base,
//! so two lines of one change can have the same one, and [`Pointed::removed`] tells them apart.

use std::ops::Range;
use std::rc::Rc;

use gpui::SharedString;
use yunta_domain::code_folds::{self, planned_lines, Fold, LineKind};
use yunta_domain::document::{split_lines, Part, Passage};
use yunta_domain::id::Digest;
use yunta_domain::plan::{PlannedFile, PlannedPiece};
use yunta_protocol::thread::{ChangedLine, ChangedLineKind};
use yunta_render::run_window::Quoted;

use crate::run_window::Pointed;
use crate::syntax::{highlight_lines, DiffLineKind, SyntaxSpan};
use crate::views::run_window::piece::{Piece, Telling};

/// Where the text of a line starts, past its number and its sign: what stands under a line
/// starts there too.
pub(in crate::views::run_window) const CODE_STARTS: f32 = 52.;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::views::run_window) struct CodeLine {
    pub(in crate::views::run_window) kind: DiffLineKind,
    /// The number a person points at it by.
    pub(in crate::views::run_window) number: usize,
    /// Its number at the base, for a line both sides have.
    pub(in crate::views::run_window) old: Option<usize>,
    pub(in crate::views::run_window) text: SharedString,
    pub(in crate::views::run_window) spans: Vec<SyntaxSpan>,
    /// What tells it from the line it took the place of.
    pub(in crate::views::run_window) emphasis: Option<Range<usize>>,
    pub(in crate::views::run_window) part: Rc<Part>,
}

impl CodeLine {
    /// What pointing at it names. `None` for the head of a stretch, which is no code.
    pub(in crate::views::run_window) fn place(&self) -> Option<Pointed> {
        let line = u32::try_from(self.number).ok()?;
        (self.kind != DiffLineKind::HunkHeader).then(|| Pointed {
            part: (*self.part).clone(),
            passage: Some(Passage {
                start: line,
                end: line,
            }),
            removed: self.kind == DiffLineKind::Removed && self.is_of_a_change(),
        })
    }

    /// The lines a plan proposes keep the number they have in its text, whatever they do.
    fn is_of_a_change(&self) -> bool {
        matches!(*self.part, Part::ChangedFile { .. })
    }

    pub(in crate::views::run_window) fn is_in(&self, pointed: &Pointed) -> bool {
        let Some(place) = self.place() else {
            return false;
        };
        let holds = |at: Passage| (at.start as usize..=at.end as usize).contains(&self.number);
        place.part == pointed.part
            && place.removed == pointed.removed
            && pointed.passage.is_some_and(holds)
    }

    /// Whether it is the last line of `pointed`, where what a person does with it stands.
    pub(in crate::views::run_window) fn ends(&self, pointed: &Pointed) -> bool {
        let last = pointed.passage.map(|at| at.end as usize);
        self.is_in(pointed) && last == Some(self.number)
    }
}

/// `pointed`, made to reach `line` of the same code.
pub(in crate::views::run_window) fn reaching(pointed: &Pointed, line: &Pointed) -> Pointed {
    let together = pointed.part == line.part && pointed.removed == line.removed;
    let Some((from, to)) = pointed.passage.zip(line.passage).filter(|_| together) else {
        return line.clone();
    };
    Pointed {
        passage: Some(Passage {
            start: from.start.min(to.start),
            end: from.end.max(to.end),
        }),
        ..line.clone()
    }
}

/// What rests folded until a person opens it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Folds<'a> {
    /// The long stretches a change left as they were.
    Unchanged,
    /// The functions of a proof that are no test.
    Helpers { path: &'a str, source: &'a str },
}

pub(super) fn lines_of_text(path: &str, text: &str, part: Part) -> Rc<Vec<CodeLine>> {
    let lines = split_lines(text).into_iter().enumerate();
    let lines = lines.map(|(at, text)| (DiffLineKind::Context, at + 1, None, text));
    Rc::new(colored(path, lines.collect(), part))
}

pub(super) fn lines_of_change(path: &str, lines: &[ChangedLine]) -> Rc<Vec<CodeLine>> {
    let part = Part::ChangedFile {
        path: path.to_string(),
    };
    let lines = lines.iter().map(|line| {
        let (kind, number) = match line.kind {
            ChangedLineKind::Context => (DiffLineKind::Context, line.new),
            ChangedLineKind::Added => (DiffLineKind::Added, line.new),
            ChangedLineKind::Removed => (DiffLineKind::Removed, line.old),
        };
        let number = number.unwrap_or_default();
        (kind, number, line.old, line.text.as_str())
    });
    let mut lines = colored(path, lines.collect(), part);
    mark_what_changed(&mut lines);
    Rc::new(lines)
}

/// The lines of the code a plan proposes, which can be a patch.
pub(super) fn lines_of_planned_code(path: &str, code: &str, part: Part) -> Rc<Vec<CodeLine>> {
    Rc::new(planned(path, code, 1, part))
}

/// The lines of all that a step does to a file, piece after piece, each with the number it has in
/// the file. A piece with no code has the lines of its words.
pub(super) fn lines_of_a_planned_file(file: &PlannedFile, part: &Part) -> Rc<Vec<CodeLine>> {
    let lines = file.pieces.iter().flat_map(|piece| match piece {
        PlannedPiece::Code { from, code, .. } => {
            planned(&file.path, code, *from as usize, part.clone())
        }
        PlannedPiece::Words { .. } => {
            let part = Rc::new(part.clone());
            let lines = piece.lines().map(|(number, text)| CodeLine {
                kind: DiffLineKind::Context,
                number: number as usize,
                old: None,
                text: text.to_string().into(),
                spans: Vec::new(),
                emphasis: None,
                part: Rc::clone(&part),
            });
            lines.collect()
        }
    });
    Rc::new(lines.collect())
}

/// The lines of `code`, whose first one is the number `from`.
fn planned(path: &str, code: &str, from: usize, part: Part) -> Vec<CodeLine> {
    let lines = planned_lines(code).into_iter().zip(from..);
    let lines = lines.map(|(line, number)| {
        let kind = match line.kind {
            LineKind::Context => DiffLineKind::Context,
            LineKind::Added => DiffLineKind::Added,
            LineKind::Removed => DiffLineKind::Removed,
            LineKind::Hunk => DiffLineKind::HunkHeader,
        };
        (kind, number, None, line.text)
    });
    let mut lines = colored(path, lines.collect(), part);
    mark_what_changed(&mut lines);
    lines
}

type Line<'a> = (DiffLineKind, usize, Option<usize>, &'a str);

fn colored(path: &str, lines: Vec<Line<'_>>, part: Part) -> Vec<CodeLine> {
    let mut source = String::new();
    for (kind, _, _, text) in &lines {
        if *kind != DiffLineKind::HunkHeader {
            source.push_str(text);
        }
        source.push('\n');
    }
    let mut colors = highlight_lines(path, &source).into_iter();
    let part = Rc::new(part);
    lines
        .into_iter()
        .map(|(kind, number, old, text)| CodeLine {
            kind,
            number,
            old,
            text: text.to_string().into(),
            spans: colors.next().unwrap_or_default(),
            emphasis: None,
            part: Rc::clone(&part),
        })
        .collect()
}

/// The places where the kind of the lines changes, first and last included.
fn runs(lines: &[CodeLine]) -> Vec<Range<usize>> {
    let mut runs: Vec<Range<usize>> = Vec::new();
    let mut kind = None;
    for (at, line) in lines.iter().enumerate() {
        match runs.last_mut().filter(|_| kind == Some(line.kind)) {
            Some(run) => run.end = at + 1,
            None => runs.push(at..at + 1),
        }
        kind = Some(line.kind);
    }
    runs
}

fn mark_what_changed(lines: &mut [CodeLine]) {
    let mut marks = Vec::new();
    let runs = runs(lines);
    for (before, after) in runs.iter().zip(runs.iter().skip(1)) {
        let removed = lines.get(before.clone()).unwrap_or_default();
        let added = lines.get(after.clone()).unwrap_or_default();
        let one_for_another = removed.first().map(|line| line.kind) == Some(DiffLineKind::Removed)
            && added.first().map(|line| line.kind) == Some(DiffLineKind::Added);
        if !one_for_another {
            continue;
        }
        for (at, (old, new)) in removed.iter().zip(added).enumerate() {
            let (was, is) = what_differs(&old.text, &new.text);
            marks.push((before.start + at, was));
            marks.push((after.start + at, is));
        }
    }
    for (at, mark) in marks {
        if let Some(line) = lines.get_mut(at) {
            line.emphasis = mark;
        }
    }
}

/// What parts two lines where one took the place of the other, in each of them.
fn what_differs(removed: &str, added: &str) -> (Option<Range<usize>>, Option<Range<usize>>) {
    if removed.is_empty() || added.is_empty() || removed == added {
        return (None, None);
    }
    let same = |(one, other): &(char, char)| one == other;
    let start: usize = (removed.chars().zip(added.chars()))
        .take_while(same)
        .map(|(letter, _)| letter.len_utf8())
        .sum();
    let (rest_removed, rest_added) = (
        removed.get(start..).unwrap_or_default(),
        added.get(start..).unwrap_or_default(),
    );
    let end: usize = (rest_removed.chars().rev().zip(rest_added.chars().rev()))
        .take_while(same)
        .map(|(letter, _)| letter.len_utf8())
        .sum();
    let between = |text: &str| Some(start..text.len() - end).filter(|range| !range.is_empty());
    (between(removed), between(added))
}

/// Lines of a change side by side: what the base has, and what took its place.
fn side_by_side(lines: &[CodeLine]) -> Vec<(Option<CodeLine>, Option<CodeLine>)> {
    let runs = runs(lines);
    let of = |run: Option<&Range<usize>>, kind| {
        let lines = run.and_then(|run| lines.get(run.clone()))?;
        (lines.first()?.kind == kind).then_some(lines)
    };
    let mut pairs = Vec::new();
    let mut at = 0;
    while let Some(run) = runs.get(at) {
        let removed = of(Some(run), DiffLineKind::Removed);
        let next = runs.get(at + usize::from(removed.is_some()));
        let added = of(next, DiffLineKind::Added);
        at += 1 + usize::from(removed.is_some() && added.is_some());
        if removed.is_none() && added.is_none() {
            let same = lines.get(run.clone()).unwrap_or_default().iter();
            pairs.extend(same.map(|line| (Some(line.clone()), Some(line.clone()))));
            continue;
        }
        let (removed, added) = (removed.unwrap_or_default(), added.unwrap_or_default());
        for row in 0..removed.len().max(added.len()) {
            pairs.push((removed.get(row).cloned(), added.get(row).cloned()));
        }
    }
    pairs
}

pub(super) struct Block<'a> {
    pub(super) name: &'a str,
    pub(super) lines: &'a [CodeLine],
    /// The lines of all the blocks a person reads as one text, this one among them: what they
    /// choose can go from one to the next.
    pub(super) whole: &'a [CodeLine],
    pub(super) folds: Folds<'a>,
    /// Side by side, which only a change can be.
    pub(super) split: bool,
    pub(super) document: Option<&'a Digest>,
}

pub(super) fn code(tell: &mut Telling, block: &Block) {
    let Some(part) = block.lines.first().map(|line| Rc::clone(&line.part)) else {
        return;
    };
    let mut shown_to = 0;
    for Fold { first, last, says } in folds_of(tell, block, &part) {
        let before = block.lines.get(shown_to..first.saturating_sub(1));
        shown(tell, block, before.unwrap_or_default());
        let lines = block.lines.get(first.saturating_sub(1)..last);
        let lines = lines.unwrap_or_default();
        let starts = lines.first().map(|line| line.number).unwrap_or_default();
        let name = format!("{}/fold:{starts}", block.name);
        if tell.is_open(&tell.key(&name), false) {
            shown(tell, block, lines);
        } else {
            tell.press(&name, 0., Piece::Folded(says.into()));
        }
        shown_to = last;
    }
    let rest = block.lines.get(shown_to..).unwrap_or_default();
    shown(tell, block, rest);
}

/// The words of a block that has no code: a person points at all of them at once.
pub(super) fn words(tell: &mut Telling, block: &Block) {
    let Some(first) = block.lines.first() else {
        return;
    };
    let name = format!("{}/{}", block.name, name_of(first));
    tell.put(&name, 0., Piece::Told(block.lines.to_vec()));
    let pointed = tell.screen.pointed();
    let pointed = pointed.filter(|pointed| block.lines.iter().any(|line| line.ends(pointed)));
    if let Some(pointed) = pointed {
        acts_on(tell, block, &name, pointed, 0.);
    }
    for line in block.lines {
        if let Some(place) = line.place() {
            let name = format!("{}/{}", block.name, name_of(line));
            tell.notes_on(&name, 4., &place.part, place.passage);
        }
    }
}

/// A line a person chose, or that has a note, stays in sight.
fn folds_of(tell: &Telling, block: &Block, part: &Part) -> Vec<Fold> {
    let pointed = tell.screen.pointed();
    let pointed = pointed.filter(|pointed| pointed.part == *part);
    let noted = tell.has_notes_on(part);
    let lines = block.lines.iter().enumerate();
    let in_sight = lines.filter(|(_, line)| {
        pointed.is_some_and(|pointed| line.is_in(pointed)) || (noted && is_noted(tell, line))
    });
    let in_sight: Vec<usize> = in_sight.map(|(at, _)| at + 1).collect();
    match block.folds {
        Folds::Unchanged => {
            let kinds = block.lines.iter().map(|line| match line.kind {
                DiffLineKind::Context => LineKind::Context,
                DiffLineKind::Added => LineKind::Added,
                DiffLineKind::Removed => LineKind::Removed,
                DiffLineKind::HunkHeader => LineKind::Hunk,
            });
            code_folds::of_change(&kinds.collect::<Vec<_>>(), &in_sight)
        }
        Folds::Helpers { path, source } => code_folds::of_proof(path, source, &in_sight),
    }
}

fn is_noted(tell: &Telling, line: &CodeLine) -> bool {
    line.place().is_some_and(|at| {
        let ends = at.passage.map(|passage| passage.end).unwrap_or_default();
        !at.removed && tell.is_noted(&at.part, ends)
    })
}

fn shown(tell: &mut Telling, block: &Block, lines: &[CodeLine]) {
    if block.split {
        for (left, right) in side_by_side(lines) {
            let [was, is] =
                [&left, &right].map(|line| line.as_ref().map(name_of).unwrap_or_default());
            let name = format!("{}/{was}|{is}", block.name);
            let both = left.is_some() && left == right;
            let under: Vec<CodeLine> = if both {
                right.iter().cloned().collect()
            } else {
                left.iter().chain(&right).cloned().collect()
            };
            tell.put(&name, 0., Piece::Split(Box::new((left, right))));
            for line in &under {
                under_a_line(tell, block, line);
            }
        }
        return;
    }
    for line in lines {
        let name = format!("{}/{}", block.name, name_of(line));
        tell.put(&name, 0., Piece::Code(line.clone()));
        under_a_line(tell, block, line);
    }
}

/// Two lines of a change can have the same number, one of them at the base.
fn name_of(line: &CodeLine) -> String {
    match line.kind {
        DiffLineKind::Removed => format!("base:{}", line.number),
        DiffLineKind::HunkHeader => format!("head:{}", line.number),
        _ => line.number.to_string(),
    }
}

fn under_a_line(tell: &mut Telling, block: &Block, line: &CodeLine) {
    let Some(place) = line.place() else {
        return;
    };
    let name = format!("{}/{}", block.name, name_of(line));
    let screen = tell.screen;
    if let Some(pointed) = screen.pointed().filter(|pointed| line.ends(pointed)) {
        acts_on(tell, block, &name, pointed, CODE_STARTS);
    }
    if !place.removed && tell.has_notes_on(&place.part) {
        tell.inside(CODE_STARTS, |tell| {
            tell.notes_on(&name, 4., &place.part, place.passage);
        });
    }
}

/// What a person does with the lines they chose, under the last one.
fn acts_on(tell: &mut Telling, block: &Block, name: &str, pointed: &Pointed, inset: f32) {
    let words: Vec<&str> = (block.whole.iter())
        .filter(|line| line.is_in(pointed))
        .map(|line| &*line.text)
        .collect();
    let quoted = Quoted {
        part: pointed.part.clone(),
        passage: pointed.passage,
        document: block.document.cloned(),
        removed: pointed.removed,
        words: words.join("\n"),
    };
    tell.chosen(|tell| {
        tell.inside(inset, |tell| {
            tell.acts(&format!("{name}/acts"), 0., quoted);
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(lines: &[(ChangedLineKind, usize, usize, &str)]) -> Rc<Vec<CodeLine>> {
        let some = |number: usize| (number > 0).then_some(number);
        let lines: Vec<ChangedLine> = (lines.iter())
            .map(|(kind, old, new, text)| ChangedLine {
                kind: *kind,
                old: some(*old),
                new: some(*new),
                text: (*text).to_string(),
            })
            .collect();
        lines_of_change("src/a.rs", &lines)
    }

    #[test]
    fn a_line_taken_out_is_named_as_the_base_has_it() {
        let lines = change(&[
            (ChangedLineKind::Removed, 8, 0, "let a = 1;"),
            (ChangedLineKind::Added, 0, 8, "let a = 2;"),
        ]);
        let places: Vec<(u32, bool)> = (lines.iter())
            .filter_map(CodeLine::place)
            .map(|at| {
                (
                    at.passage.map(|at| at.start).unwrap_or_default(),
                    at.removed,
                )
            })
            .collect();
        assert_eq!(places, vec![(8, true), (8, false)]);
        let differs: Vec<_> = lines.iter().map(|line| line.emphasis.clone()).collect();
        assert_eq!(differs, vec![Some(8..9), Some(8..9)]);
    }

    #[test]
    fn a_patch_in_a_plan_keeps_the_numbers_of_its_text() {
        let part = Part::Plan;
        let code = "@@ -1,2 +1,2 @@\n fn a() {\n-    1\n+    2\n }\n";
        let lines = lines_of_planned_code("src/a.rs", code, part);
        let said: Vec<(DiffLineKind, usize, &str)> = (lines.iter())
            .map(|line| (line.kind, line.number, &*line.text))
            .collect();
        assert_eq!(
            said,
            vec![
                (DiffLineKind::HunkHeader, 1, "@@ -1,2 +1,2 @@"),
                (DiffLineKind::Context, 2, "fn a() {"),
                (DiffLineKind::Removed, 3, "    1"),
                (DiffLineKind::Added, 4, "    2"),
                (DiffLineKind::Context, 5, "}"),
            ]
        );
        assert!((lines.iter())
            .filter_map(CodeLine::place)
            .all(|at| !at.removed));
    }

    #[test]
    fn side_by_side_puts_what_changed_against_what_it_replaced() {
        let lines = change(&[
            (ChangedLineKind::Context, 1, 1, "same"),
            (ChangedLineKind::Removed, 2, 0, "one"),
            (ChangedLineKind::Added, 0, 2, "two"),
            (ChangedLineKind::Added, 0, 3, "three"),
        ]);
        let said: Vec<(Option<String>, Option<String>)> = side_by_side(&lines)
            .into_iter()
            .map(|(left, right)| {
                (
                    left.map(|line| line.text.to_string()),
                    right.map(|line| line.text.to_string()),
                )
            })
            .collect();
        let some = |text: &str| Some(text.to_string());
        assert_eq!(
            said,
            vec![
                (some("same"), some("same")),
                (some("one"), some("two")),
                (None, some("three")),
            ]
        );
    }
}
