//! Lines of code a person reads and points at: of a file, of a change, or of what a plan writes.
//!
//! A line keeps the number a note names it by. A line the run took out has the number of the base,
//! so two lines of one change can have the same one, and [`Pointed::removed`] tells them apart.

use std::ops::Range;
use std::rc::Rc;

use gpui::SharedString;
use yunta_domain::document::{split_lines, Part, Passage};
use yunta_domain::id::Digest;
use yunta_protocol::thread::{ChangedLine, ChangedLineKind};
use yunta_render::run_window::Quoted;

use crate::run_window::Pointed;
use crate::syntax::{highlight_lines, DiffLineKind, SyntaxSpan};
use crate::views::run_window::piece::{Piece, Telling};

/// The unchanged lines that stay in sight on each side of a change: what a patch gives.
const AROUND_A_CHANGE: usize = 3;

/// Fewer unchanged lines than this take the room their fold would.
const WORTH_A_FOLD: usize = 6;

/// A helper of fewer lines than this takes the room its fold would.
const LONG_HELPER: usize = 4;

/// Where the text of a line starts, past its number and its sign: what stands under a line
/// starts there too.
pub(in crate::views::run_window) const CODE_STARTS: f32 = 52.;

/// One line, as a screen shows it.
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
    /// The code it is of.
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

    /// Whether `pointed` takes it in.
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
pub(super) enum Folds {
    /// The long stretches a change left as they were.
    Unchanged,
    /// The functions of a proof that are no test, so what a person signs comes first.
    Helpers,
}

/// A stretch of lines on show, or one that rests folded.
enum Stretch<'a> {
    Shown(&'a [CodeLine]),
    Folded { says: String, lines: &'a [CodeLine] },
}

/// The lines of a whole file, or of a piece of code.
pub(super) fn lines_of_text(path: &str, text: &str, part: Part) -> Rc<Vec<CodeLine>> {
    let lines = split_lines(text).into_iter().enumerate();
    let lines = lines.map(|(at, text)| (DiffLineKind::Context, at + 1, None, text));
    Rc::new(colored(path, lines.collect(), part))
}

/// The lines of a file the run changed.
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
    let lines = split_lines(code);
    let has = |head: &str| lines.iter().any(|line| line.starts_with(head));
    let is_patch = lines.iter().any(|line| is_hunk(line)) || (has("--- ") && has("+++ "));
    if !is_patch {
        return lines_of_text(path, code, part);
    }
    let lines = lines.iter().enumerate().map(|(at, line)| {
        let (kind, text) = if is_hunk(line) || line.starts_with("+++ ") || line.starts_with("--- ")
        {
            (DiffLineKind::HunkHeader, *line)
        } else if let Some(text) = line.strip_prefix('+') {
            (DiffLineKind::Added, text)
        } else if let Some(text) = line.strip_prefix('-') {
            (DiffLineKind::Removed, text)
        } else {
            (
                DiffLineKind::Context,
                line.strip_prefix(' ').unwrap_or(line),
            )
        };
        (kind, at + 1, None, text)
    });
    let mut lines = colored(path, lines.collect(), part);
    mark_what_changed(&mut lines);
    Rc::new(lines)
}

/// `@@ -1,4 +1,6 @@`
fn is_hunk(line: &str) -> bool {
    line.starts_with("@@ -") && line.get(4..).is_some_and(|rest| rest.contains(" @@"))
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

/// Marks what changed inside the lines that took the place of others.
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

/// Folds the long stretches a change left as they were. A line `pinned` says a person chose, or
/// that has a note, keeps its stretch open.
fn unchanged(lines: &[CodeLine], pinned: impl Fn(&CodeLine) -> bool) -> Vec<Stretch<'_>> {
    let runs = runs(lines);
    let last = runs.len().saturating_sub(1);
    let mut stretches = Vec::new();
    for (at, run) in runs.into_iter().enumerate() {
        let shown = lines.get(run).unwrap_or_default();
        let around = |edge: bool| if edge { 0 } else { AROUND_A_CHANGE };
        let from = around(at == 0).min(shown.len());
        let to = shown.len().saturating_sub(around(at == last)).max(from);
        let (before, rest) = shown.split_at(from);
        let (hidden, after) = rest.split_at(to - from);
        let is_context = shown.first().map(|line| line.kind) == Some(DiffLineKind::Context);
        if !is_context || hidden.len() < WORTH_A_FOLD || hidden.iter().any(&pinned) {
            stretches.push(Stretch::Shown(shown));
            continue;
        }
        stretches.push(Stretch::Shown(before));
        stretches.push(Stretch::Folded {
            says: format!("{} unchanged lines", hidden.len()),
            lines: hidden,
        });
        stretches.push(Stretch::Shown(after));
    }
    stretches
}

/// Folds the functions of a proof that are no test. It knows the languages whose functions are
/// between braces, and leaves the others whole.
fn helpers(lines: &[CodeLine], pinned: impl Fn(&CodeLine) -> bool) -> Vec<Stretch<'_>> {
    let mut stretches = Vec::new();
    let (mut from, mut at) = (0, 0);
    let mut after_a_test_mark = false;
    while let Some(line) = lines.get(at) {
        let text = line.text.trim_start();
        if starts_a_test(text) {
            after_a_test_mark = true;
            at += 1;
            continue;
        }
        let starts = !after_a_test_mark && starts_a_function(text) && text.contains('{');
        if !text.is_empty() && !text.starts_with("#[") {
            after_a_test_mark = false;
        }
        let rest = lines.get(at..).unwrap_or_default();
        let helper = starts.then(|| end_of_block(rest)).flatten();
        let helper = helper.and_then(|end| rest.get(..=end)).unwrap_or_default();
        if helper.len() < LONG_HELPER || helper.iter().any(&pinned) {
            at += 1;
            continue;
        }
        stretches.push(Stretch::Shown(lines.get(from..at).unwrap_or_default()));
        let signature = text.split('{').next().unwrap_or(text).trim_end();
        stretches.push(Stretch::Folded {
            says: format!("{signature} · {} lines", helper.len()),
            lines: helper,
        });
        at += helper.len();
        from = at;
    }
    stretches.push(Stretch::Shown(lines.get(from..).unwrap_or_default()));
    stretches
}

fn starts_a_test(text: &str) -> bool {
    const MARKS: [&str; 8] = [
        "#[test]",
        "#[tokio::test",
        "#[cfg(test)]",
        "def test_",
        "func Test",
        "describe(",
        "it(",
        "test(",
    ];
    MARKS.iter().any(|mark| text.starts_with(mark))
}

fn starts_a_function(text: &str) -> bool {
    let mut words = text.split_whitespace();
    let Some(word) = words.find(|word| !word.starts_with("pub") && *word != "async") else {
        return false;
    };
    let named = words.next().unwrap_or_default();
    matches!(word, "fn" | "function" | "def" | "func") && !named.starts_with("test_")
}

/// The line where the braces that open in the first one close.
fn end_of_block(lines: &[CodeLine]) -> Option<usize> {
    let mut depth: i64 = 0;
    for (at, line) in lines.iter().enumerate() {
        for mark in line.text.chars() {
            match mark {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
        }
        if depth <= 0 {
            return (depth == 0).then_some(at);
        }
    }
    None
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

/// Code in a page of evidence: its lines, how they fold, and the plan they are of.
pub(super) struct Block<'a> {
    pub(super) name: &'a str,
    pub(super) lines: &'a [CodeLine],
    pub(super) folds: Folds,
    /// Side by side, which only a change can be.
    pub(super) split: bool,
    pub(super) document: Option<&'a Digest>,
}

/// Writes `block`: its lines with what folds, the notes under their line, and what a person does
/// with the lines they point at.
pub(super) fn code(tell: &mut Telling, block: &Block) {
    let Some(part) = block.lines.first().map(|line| Rc::clone(&line.part)) else {
        return;
    };
    let screen = tell.screen;
    let pointed = screen.pointed().filter(|pointed| pointed.part == *part);
    let noted = tell.has_notes_on(&part);
    let stretches = {
        let pinned = |line: &CodeLine| {
            pointed.is_some_and(|pointed| line.is_in(pointed)) || (noted && is_noted(tell, line))
        };
        match block.folds {
            Folds::Unchanged => unchanged(block.lines, pinned),
            Folds::Helpers => helpers(block.lines, pinned),
        }
    };
    for stretch in stretches {
        match stretch {
            Stretch::Shown(lines) => shown(tell, block, lines),
            Stretch::Folded { says, lines } => {
                let first = lines.first().map(|line| line.number).unwrap_or_default();
                let name = format!("{}/fold:{first}", block.name);
                if tell.is_open(&tell.key(&name), false) {
                    shown(tell, block, lines);
                } else {
                    tell.press(&name, 0., Piece::Folded(says.into()));
                }
            }
        }
    }
    tell.notes_on(block.name, 6., &part, None);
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
        let words: Vec<&str> = (block.lines.iter())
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
            tell.inside(CODE_STARTS, |tell| {
                tell.acts(&format!("{name}/acts"), 0., quoted);
            });
        });
    }
    if !place.removed && tell.has_notes_on(&place.part) {
        tell.inside(CODE_STARTS, |tell| {
            tell.notes_on(&name, 4., &place.part, place.passage);
        });
    }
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
    fn a_long_stretch_left_alone_folds_and_a_pinned_one_does_not() {
        let mut lines: Vec<(ChangedLineKind, usize, usize, &str)> = (1..=20)
            .map(|at| (ChangedLineKind::Context, at, at, "same"))
            .collect();
        lines.push((ChangedLineKind::Added, 0, 21, "more"));
        let lines = change(&lines);
        let folded = |pinned: usize| {
            unchanged(&lines, |line| line.number == pinned)
                .iter()
                .filter_map(|stretch| match stretch {
                    Stretch::Folded { says, .. } => Some(says.clone()),
                    Stretch::Shown(_) => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(folded(0), vec!["17 unchanged lines"]);
        assert_eq!(folded(5), Vec::<String>::new());
    }

    /// What the functions of `text` that are no test fold to, between the lines that show.
    fn folds(path: &str, text: &str) -> Vec<String> {
        let lines = lines_of_text(path, text, Part::Plan);
        let stretches = helpers(&lines, |_| false).into_iter();
        let said = stretches.map(|stretch| match stretch {
            Stretch::Shown(lines) => format!("{} shown", lines.len()),
            Stretch::Folded { says, .. } => says,
        });
        said.collect()
    }

    #[test]
    fn a_helper_of_a_proof_folds_and_its_test_does_not() {
        let rust = "fn world() -> World {\n    a();\n    b()\n}\n\n#[test]\nfn it_holds() {\n    \
                    a();\n    b();\n    c();\n}\n";
        assert_eq!(
            folds("tests/a.rs", rust),
            ["0 shown", "fn world() -> World · 4 lines", "7 shown"]
        );
        let web = "function world() {\n  a();\n  b();\n}\n\ndescribe(\"it\", function () {\n  \
                   a();\n  b();\n  c();\n});\n";
        assert_eq!(
            folds("tests/a.test.ts", web),
            ["0 shown", "function world() · 4 lines", "6 shown"]
        );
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
