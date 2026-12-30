//! The drawings of a plan and the lanes of its steps, in characters.
//!
//! [`painted`] sets a [`Painted`] in the columns it is given, as lines of [`Run`]s. A run says
//! what it means with an [`Ink`] and never with a colour, so a document prints it in the tones it
//! has and the terminal app in its theme. The words and the signs say everything an ink says: a
//! reader without colour loses nothing.
//!
//! From [`WIDE`] columns on, a drawing sets side by side what a person compares. Under them it
//! goes one thing after another. No line passes its columns.
//!
//! A drawing holds no sentence of its own. Its words are the plan's or the ones its card brings.
//!
//! To draw a new kind, give it a function from its parts and a width to lines, and set every text
//! with `wrapped`, which is what keeps a line inside its columns.

use std::ops::Range;

use surco_term::display_width;
use yunta_domain::plan::card::{
    AmountBar, AmountChange, BranchView, LaneBar, LaneMark, LaneView, MoneyView, Painted,
    PieceLook, PieceView, RouteMap, ScreenCaseView, ScreenItemView, ScreenView, Share, StageEnd,
    StageFlow, StagePlaceIs, StageView, StepLine, StepRef, StepRow, StepsView, Tick,
    TreeResultView, UndoLook,
};
use yunta_domain::plan::picture::ScreenItemKind;

use crate::columns::{columns, joined, wrapped, Styled};

/// From how many columns on two things fit side by side with room for their words.
pub const WIDE: usize = 76;
/// The room between two columns of a drawing.
const GAP: usize = 2;
/// The shortest lane or bar whose length still tells it from another one.
const SHORTEST_BAR: usize = 10;

/// What a run of a drawing means.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Ink {
    /// Its words, and nothing else.
    Plain,
    /// What it is about: a name, what is true after.
    Strong,
    /// What goes with it: when, who, a label.
    Quiet,
    /// The lines that hold a drawing together.
    Faint,
    /// What the plan brings.
    Plan,
    /// At work now.
    Working,
    /// Waits for a person.
    You,
    /// Gets worse, or has no way back.
    Worse,
    /// Goes back at no cost, or is done.
    Free,
    /// The number of a step.
    Number,
    /// No longer true.
    Gone,
}

/// Some characters of a line with one meaning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    pub ink: Ink,
}

/// The runs of one line of a drawing. Not a line of the code of a plan, which a note can point at.
pub type Runs = Vec<Run>;

impl Styled for Run {
    fn text(&self) -> &str {
        &self.text
    }

    fn saying(&self, text: String) -> Self {
        Self {
            text,
            ink: self.ink,
        }
    }

    fn looks_like(&self, other: &Self) -> bool {
        self.ink == other.ink
    }
}

fn run(ink: Ink, text: impl Into<String>) -> Run {
    Run {
        text: text.into(),
        ink,
    }
}

fn blank(columns: usize) -> Run {
    run(Ink::Plain, " ".repeat(columns))
}

/// A drawing in lines of `width` columns at most.
///
/// A map has no text, so a route is its days with the places of each. An image is what it says.
#[must_use]
pub fn painted(drawing: &Painted, width: usize) -> Vec<Runs> {
    finished(match drawing {
        Painted::Words { was, now } => words(was, now, width),
        Painted::Screens {
            heads,
            today,
            after,
            choose,
        } => screens(heads, today.as_ref(), after, choose.as_deref(), width),
        Painted::Parts { parts } => pieces(parts, width),
        Painted::Stages {
            user,
            flows,
            stages,
        } => moments(user, flows, stages, width),
        Painted::Lanes { ticks, lanes } => strips(ticks, lanes, width),
        Painted::Calendar(steps) => timeline(steps, width),
        Painted::Route(route) => days(route, width),
        Painted::Amounts { heads, rows, total } => amounts(heads, rows, total, width),
        Painted::Tree {
            goal,
            today,
            results,
        } => tree(goal, today.as_deref(), results, width),
        Painted::Fork {
            question,
            step,
            branches,
        } => fork(question, step.as_ref(), branches, width),
        Painted::Image { says, .. } => wrapped(&[run(Ink::Plain, says)], width),
    })
}

/// Whether a drawing of this width names a step with its number alone, so whoever prints it says
/// what the numbers are.
#[must_use]
pub fn has_bare_numbers(drawing: &Painted, width: usize) -> bool {
    match drawing {
        Painted::Stages { stages, .. } => stages_side_by_side(stages, width).is_some(),
        Painted::Screens { .. } => true,
        _ => false,
    }
}

/// Lines as they print: no blank at their end, and neighbours with one meaning in one run.
fn finished(lines: Vec<Runs>) -> Vec<Runs> {
    let trimmed = lines.into_iter().map(|line| {
        let mut line = joined(line);
        while let Some(last) = line.last_mut() {
            last.text.truncate(last.text.trim_end().len());
            if !last.text.is_empty() {
                break;
            }
            line.pop();
        }
        line
    });
    trimmed.collect()
}

// Setting lines beside others.

fn padded(mut line: Runs, width: usize) -> Runs {
    let used = columns(&line);
    line.push(blank(width.saturating_sub(used)));
    line
}

/// `body` in what `width` leaves after `first`, which opens its first line. `next` opens the
/// others.
fn led(first: Runs, next: &Runs, body: &[Run], width: usize) -> Vec<Runs> {
    let taken = columns(&first).max(columns(next));
    let mut lines = wrapped(body, width.saturating_sub(taken));
    if lines.is_empty() {
        lines.push(Runs::new());
    }
    let mut first = Some(first);
    let lines = lines.into_iter().map(|line| {
        let mut whole = padded(first.take().unwrap_or_else(|| next.clone()), taken);
        whole.extend(line);
        whole
    });
    lines.collect()
}

fn indented(by: usize, body: &[Run], width: usize) -> Vec<Runs> {
    let indent = vec![blank(by)];
    led(indent.clone(), &indent, body, width)
}

fn shifted(by: usize, lines: Vec<Runs>) -> impl Iterator<Item = Runs> {
    lines.into_iter().map(move |mut line| {
        line.insert(0, blank(by));
        line
    })
}

/// `body` beside a name in a column of `label`. The longest name takes half of the line, and the
/// rest of it goes on under it.
fn labelled(name: Run, label: usize, body: &[Run], width: usize) -> Vec<Runs> {
    let label = label.min(width / 2);
    let rest = width.saturating_sub(label + GAP);
    beside(vec![
        (wrapped(&[name], label), label),
        (wrapped(body, rest), rest),
    ])
}

/// Columns of lines side by side, each with its width.
fn beside(cells: Vec<(Vec<Runs>, usize)>) -> Vec<Runs> {
    let height = cells.iter().map(|(lines, _)| lines.len()).max();
    let row = |at: usize| {
        let mut row = Runs::new();
        for (lines, width) in &cells {
            let line = lines.get(at).cloned().unwrap_or_default();
            row.extend(padded(line, width + GAP));
        }
        row
    };
    (0..height.unwrap_or_default()).map(row).collect()
}

/// The widest of `texts`.
fn widest<'a>(texts: impl IntoIterator<Item = &'a str>) -> usize {
    texts.into_iter().map(display_width).max().unwrap_or(0)
}

/// `step 1`, `steps 2, 3 and 4`. Empty when it is about none.
#[must_use]
pub fn naming(steps: &[StepRef]) -> Runs {
    let mut says = Runs::new();
    let last = steps.len().saturating_sub(1);
    for (at, step) in steps.iter().enumerate() {
        says.push(match at {
            0 if last == 0 => run(Ink::Quiet, "step\u{a0}"),
            0 => run(Ink::Quiet, "steps\u{a0}"),
            at if at == last => run(Ink::Quiet, " and "),
            _ => run(Ink::Quiet, ", "),
        });
        says.push(run(Ink::Number, step.number.to_string()));
    }
    says
}

/// `text`, then the steps it is about after two spaces.
fn with_steps(text: Run, steps: &[StepRef]) -> Runs {
    let mut line = vec![text];
    if !steps.is_empty() {
        line.push(blank(GAP));
        line.extend(naming(steps));
    }
    line
}

// Places along a line.

/// The cells of a line that go from one share of it to another.
///
/// Two stretches that touch share no cell. One of no length still marks the cell it is at, and
/// what is at the very end is in the last cell.
fn cells_of(from: Share, to: Share, cells: usize) -> Range<usize> {
    let edge = |at: Share| {
        let at = at.min(Share::WHOLE);
        usize::from(at.0) * cells / usize::from(Share::WHOLE.0)
    };
    let start = edge(from).min(cells.saturating_sub(1));
    start..edge(to).max(start + 1)
}

/// The cells of the bars of one row, each with one at least. A bar too short for its own cell
/// takes the next one, and the ones at the end make room.
fn bars_in(bars: &[LaneBar], cells: usize) -> Vec<Range<usize>> {
    let mut free = 0;
    let mut taken: Vec<Range<usize>> = Vec::new();
    for bar in bars {
        let own = cells_of(bar.from, bar.to, cells);
        let start = own.start.max(free);
        free = own.end.max(start + 1);
        taken.push(start..free);
    }
    let mut limit = cells;
    for range in taken.iter_mut().rev() {
        range.end = range.end.min(limit);
        range.start = range.start.min(range.end.saturating_sub(1));
        limit = range.start;
    }
    taken
}

/// How many cells a bar of this share of the longest one takes. Something takes one at least.
fn length(of: Share, cells: usize) -> usize {
    match of {
        Share(0) => 0,
        _ => cells_of(Share::default(), of, cells).len(),
    }
}

/// Signs, one for each cell, before they are a line.
struct Strip(Vec<(char, Ink)>);

impl Strip {
    fn new(cells: usize) -> Self {
        Self(vec![(' ', Ink::Plain); cells])
    }

    fn put(&mut self, at: Range<usize>, sign: char, ink: Ink) {
        for cell in self.0.get_mut(at).into_iter().flatten() {
            *cell = (sign, ink);
        }
    }

    fn line(self) -> Runs {
        let cells = self.0.into_iter();
        joined(cells.map(|(sign, ink)| run(ink, sign)).collect())
    }
}

/// What is said of a place along a line.
type Label<'a> = (Share, &'a str, Ink);

fn labels(ticks: &[Tick]) -> impl Iterator<Item = Label<'_>> {
    let ticks = ticks.iter();
    ticks.map(|tick| (tick.at, tick.label.as_str(), Ink::Quiet))
}

/// `labels` over or under a line of `cells`, each from the cell it marks, and the ones that have
/// no room there. One that would pass the end or run into another goes back while it is still over
/// its cell. The first ones take their room before the others.
fn axis<'a>(labels: impl IntoIterator<Item = Label<'a>>, cells: usize) -> (Runs, Vec<Label<'a>>) {
    let mut placed: Vec<(Range<usize>, &str, Ink)> = Vec::new();
    let mut left = Vec::new();
    for (at, label, ink) in labels {
        let long = display_width(label);
        let marks = cells_of(at, at, cells).start;
        let last = marks.min(cells.saturating_sub(long));
        let mut rooms = (marks.saturating_sub(long)..=last)
            .rev()
            .map(|start| start..start + long);
        let room = rooms.find(|room| {
            let clear =
                |it: &(Range<usize>, &str, Ink)| room.end < it.0.start || it.0.end < room.start;
            room.end <= cells && placed.iter().all(clear)
        });
        match room {
            Some(room) => placed.push((room, label, ink)),
            None => left.push((at, label, ink)),
        }
    }
    placed.sort_by_key(|(room, ..)| room.start);
    let mut line = Runs::new();
    for (room, label, ink) in placed {
        line.push(blank(room.start.saturating_sub(columns(&line))));
        line.push(run(ink, label));
    }
    (line, left)
}

// The steps over their time.

/// The lanes of the steps: one line of cells for each row, all as wide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lanes {
    /// The labels over the lanes, `now` among them while the plan is built.
    pub ticks: Runs,
    /// The cells of each row of the steps, in their order. A row with nothing in time, as the
    /// name of a phase, has none.
    pub rows: Vec<Option<Runs>>,
    /// The cell where the work is, for whoever goes on with its mark between two rows.
    pub now: Option<usize>,
}

/// How a mark looks.
const fn look(mark: LaneMark) -> (char, Ink) {
    match mark {
        LaneMark::Sets => ('█', Ink::Plan),
        LaneMark::Loose => ('▒', Ink::Plan),
        LaneMark::Done => ('█', Ink::Free),
        LaneMark::Working => ('▓', Ink::Working),
        LaneMark::Failed => ('▚', Ink::Worse),
        LaneMark::Held => ('▞', Ink::You),
        LaneMark::Stopped => ('▄', Ink::Quiet),
        LaneMark::Left => ('░', Ink::Quiet),
        LaneMark::After => ('═', Ink::Quiet),
        LaneMark::Wait => ('─', Ink::Quiet),
        LaneMark::Spare => ('·', Ink::Quiet),
        LaneMark::You => (YOU, Ink::You),
    }
}

/// Where a person is needed, in a lane and in front of a line.
pub const YOU: char = '◆';
/// The mark of now in a lane where nothing else happens.
pub const NOW: char = '│';

/// The lanes of `steps` in `cells` cells. None when they have no place in time.
#[must_use]
pub fn lanes(steps: &StepsView, cells: usize) -> Option<Lanes> {
    if steps.ticks.is_empty() || cells == 0 {
        return None;
    }
    let now = steps.now.map(|now| cells_of(now, now, cells).start);
    let rows = steps.rows.iter().map(|row| {
        let bars = match row {
            StepRow::Step(StepLine { bars, .. })
            | StepRow::Person { bars, .. }
            | StepRow::After { bars, .. } => bars,
            StepRow::Phase { .. } | StepRow::Line { .. } => return None,
        };
        if bars.is_empty() {
            return None;
        }
        let mut lane = Strip::new(cells);
        if let Some(now) = now {
            lane.put(now..now + 1, NOW, Ink::Working);
        }
        for (bar, at) in bars.iter().zip(bars_in(bars, cells)) {
            let (sign, ink) = look(bar.mark);
            // Whoever had to answer already did.
            let answered = matches!(row, StepRow::Person { past: true, .. });
            let ink = if ink == Ink::You && answered {
                Ink::Free
            } else {
                ink
            };
            lane.put(at, sign, ink);
        }
        Some(lane.line())
    });
    let at_work = steps.now.map(|now| (now, "now", Ink::Working));
    Some(Lanes {
        ticks: axis(at_work.into_iter().chain(labels(&steps.ticks)), cells).0,
        rows: rows.collect(),
        now,
    })
}

/// What each mark of the lanes means, as many in a line as fit.
#[must_use]
pub fn lane_key(steps: &StepsView, width: usize) -> Vec<Runs> {
    let mut says = Runs::new();
    for key in &steps.key {
        let (sign, ink) = look(key.mark);
        if !says.is_empty() {
            says.push(blank(GAP + 1));
        }
        let sample = match key.mark {
            // Its room goes with it, and has no line of its own in the key.
            LaneMark::Loose => format!("{sign}··"),
            LaneMark::Wait => format!("{sign}{sign}"),
            _ => sign.to_string(),
        };
        says.push(run(ink, format!("{sample}\u{a0}")));
        says.push(run(Ink::Quiet, key.says.replace(' ', "\u{a0}")));
    }
    wrapped(&says, width)
}

/// The lanes with the number of each step in front of them, for who has the steps in words beside
/// it, and then what the marks mean.
#[must_use]
pub fn timeline(steps: &StepsView, width: usize) -> Vec<Runs> {
    let numbers = steps.rows.iter().map(|row| match row {
        StepRow::Step(line) => run(Ink::Number, line.step.number.to_string()),
        StepRow::Person { .. } => run(Ink::You, YOU),
        StepRow::After { .. } => run(Ink::Quiet, "·"),
        StepRow::Phase { .. } | StepRow::Line { .. } => blank(0),
    });
    let numbers: Vec<Run> = numbers.collect();
    let gutter = widest(numbers.iter().map(|number| number.text.as_str())) + GAP;
    let Some(lanes) = lanes(steps, width.saturating_sub(gutter)) else {
        return Vec::new();
    };
    let mut lines = vec![[vec![blank(gutter)], lanes.ticks].concat()];
    let rows = numbers.into_iter().zip(lanes.rows);
    lines.extend(rows.filter_map(|(number, lane)| {
        let mut line = padded(vec![number], gutter);
        line.extend(lane?);
        Some(line)
    }));
    lines.extend(lane_key(steps, width));
    finished(lines)
}

// The ten drawings.

fn words(was: &str, now: &str, width: usize) -> Vec<Runs> {
    let says = [
        run(Ink::Gone, was),
        run(Ink::Quiet, "  →  "),
        run(Ink::Strong, now),
    ];
    wrapped(&says, width)
}

fn screens(
    heads: &[String],
    today: Option<&ScreenView>,
    after: &[ScreenCaseView],
    choose: Option<&str>,
    width: usize,
) -> Vec<Runs> {
    let side_by_side = width >= WIDE && today.is_some() && !after.is_empty();
    let half = if side_by_side {
        (width - GAP) / 2
    } else {
        width
    };
    let head = |name: Option<&String>| run(Ink::Quiet, name.cloned().unwrap_or_default());
    let mut sides = Vec::new();
    if let Some(screen) = today {
        let mut side = wrapped(&[head(heads.first())], half);
        side.extend(boxed(screen, half));
        sides.push((side, half));
    }
    let first = after.first();
    if let Some(case) = first {
        let mut says = vec![head(heads.last())];
        if after.len() > 1 {
            says.extend([blank(GAP), run(Ink::Strong, &case.when)]);
        }
        let mut side = wrapped(&says, half);
        side.extend(boxed(&case.screen, half));
        sides.push((side, half));
    }
    let mut lines = if side_by_side {
        beside(sides)
    } else {
        sides.into_iter().flat_map(|(side, _)| side).collect()
    };
    let Some(first) = first.filter(|_| after.len() > 1) else {
        return lines;
    };
    lines.push(Runs::new());
    lines.extend(wrapped(
        &[run(Ink::Quiet, choose.unwrap_or_default())],
        width,
    ));
    for case in after.iter().skip(1) {
        lines.extend(indented(GAP, &[run(Ink::Strong, &case.when)], width));
        let has = &first.screen.items;
        let own: Vec<_> = case.screen.items.iter().collect();
        let own: Vec<_> = own.into_iter().filter(|item| !has.contains(item)).collect();
        if own.is_empty() || case.screen.name != first.screen.name {
            let shown = boxed(&case.screen, width.saturating_sub(2 * GAP));
            lines.extend(shifted(2 * GAP, shown));
            continue;
        }
        for item in own {
            lines.extend(indented(2 * GAP, &item_says(item), width));
        }
    }
    lines
}

/// An item of a screen that is not a row of a table, with the number of its step after it.
fn item_says(item: &ScreenItemView) -> Runs {
    let says = item.says.join(", ");
    let mut line = match item.is {
        ScreenItemKind::Text => vec![run(Ink::Plain, says)],
        ScreenItemKind::Button => vec![run(Ink::Plan, format!("[{says}]"))],
        ScreenItemKind::Field => vec![
            run(Ink::Quiet, "‹"),
            run(Ink::Plain, says),
            run(Ink::Quiet, "›"),
        ],
        ScreenItemKind::Link => vec![run(Ink::Plan, format!("{says}\u{a0}↗"))],
        ScreenItemKind::Row => vec![run(Ink::Plain, item.says.join(" · "))],
    };
    if let Some(step) = &item.step {
        line.push(run(Ink::Number, format!("\u{a0}\u{a0}{}", step.number)));
    }
    line
}

/// A screen with a line around it and its name on top.
fn boxed(screen: &ScreenView, width: usize) -> Vec<Runs> {
    /// The line and the space at each side of what the box holds.
    const SIDES: usize = 4;
    let inside = width.saturating_sub(SIDES);
    let name = display_width(&screen.name);
    let mut lines = Vec::new();
    // `┌─ name ─┐` takes six columns beside the name.
    if name + 6 <= width {
        lines.push(vec![
            run(Ink::Faint, "┌─ "),
            run(Ink::Strong, &screen.name),
            run(Ink::Faint, format!(" {}┐", "─".repeat(width - name - 5))),
        ]);
    } else {
        lines.extend(wrapped(&[run(Ink::Strong, &screen.name)], width));
        let line = "─".repeat(width.saturating_sub(2));
        lines.push(vec![run(Ink::Faint, format!("┌{line}┐"))]);
    }
    let rows = table_rows(&screen.items, inside);
    for (item, row) in screen.items.iter().zip(rows) {
        let held = row.unwrap_or_else(|| wrapped(&item_says(item), inside));
        lines.extend(held.into_iter().map(|line| {
            let mut whole = vec![run(Ink::Faint, "│ ")];
            whole.extend(padded(line, inside));
            whole.push(run(Ink::Faint, " │"));
            whole
        }));
    }
    let line = "─".repeat(width.saturating_sub(2));
    lines.push(vec![run(Ink::Faint, format!("└{line}┘"))]);
    lines
}

/// The rows of the tables of a screen with their columns in line, the last one at the right. None
/// for what is not a row, and for every row when they do not fit.
fn table_rows(items: &[ScreenItemView], width: usize) -> Vec<Option<Vec<Runs>>> {
    let is_row = |item: &&ScreenItemView| item.is == ScreenItemKind::Row;
    let rows = || items.iter().filter(is_row);
    let count = rows().map(|row| row.says.len()).max().unwrap_or(0);
    let widths = (0..count).map(|at| {
        let cells = rows().filter_map(|row| row.says.get(at));
        widest(cells.map(String::as_str))
    });
    let widths: Vec<usize> = widths.collect();
    let taken = widths.iter().sum::<usize>() + GAP * count.saturating_sub(1);
    let set = |item: &ScreenItemView| {
        let mut line = Runs::new();
        for (at, (says, wide)) in item.says.iter().zip(&widths).enumerate() {
            if at + 1 == count && count > 1 {
                let used = columns(&line) + display_width(says);
                line.push(blank(width.saturating_sub(used)));
                line.push(run(Ink::Plain, says));
            } else {
                let ink = if at == 0 { Ink::Plain } else { Ink::Quiet };
                line.extend(padded(vec![run(ink, says)], wide + GAP));
            }
        }
        vec![line]
    };
    let fits = |item: &&ScreenItemView| is_row(item) && item.step.is_none() && taken <= width;
    let rows = items.iter().map(|item| Some(item).filter(fits).map(set));
    rows.collect()
}

/// The parts of something in the order it goes through them. A plan also has them under how it
/// works.
#[must_use]
pub fn pieces(parts: &[PieceView], width: usize) -> Vec<Runs> {
    let ink = |is: PieceLook| match is {
        PieceLook::New => Ink::Free,
        PieceLook::Changes => Ink::Plan,
        PieceLook::AsToday => Ink::Quiet,
    };
    let names = widest(parts.iter().map(|part| part.name.as_str())) + GAP;
    let states = widest(parts.iter().map(|part| part.says.as_str())) + GAP;
    let lead = GAP + names + states;
    let mut lines = Vec::new();
    for (at, part) in parts.iter().enumerate() {
        let arrow = run(Ink::Quiet, if at == 0 { "" } else { "↓" });
        let does = with_steps(run(Ink::Plain, &part.does), &part.steps);
        let state = run(ink(part.is), &part.says);
        // What it does needs a third of the line at least to read as a sentence.
        if lead * 3 <= width * 2 {
            let mut first = padded(vec![arrow], GAP);
            first.extend(padded(vec![run(Ink::Strong, &part.name)], names));
            first.extend(padded(vec![state], states));
            lines.extend(led(first, &vec![blank(lead)], &does, width));
        } else {
            let title = [run(Ink::Strong, &part.name), blank(GAP), state];
            let first = padded(vec![arrow], GAP);
            lines.extend(led(first, &vec![blank(GAP)], &title, width));
            lines.extend(indented(GAP, &does, width));
        }
    }
    finished(lines)
}

const fn back(undo: UndoLook) -> Ink {
    match undo {
        UndoLook::Free => Ink::Free,
        UndoLook::Until => Ink::You,
        UndoLook::Never => Ink::Worse,
    }
}

/// In a place of a move that nothing goes to or from, where the places are a line each. Under
/// that width a moment names the ones it uses, and what it says tells what became of the others.
const NOTHING: &str = "─";

/// The room of each moment when they all fit side by side.
fn stages_side_by_side(stages: &[StageView], width: usize) -> Option<(usize, usize)> {
    /// Under this a sentence takes more lines than a person follows.
    const NARROWEST: usize = 13;
    let names = stages.iter().flat_map(|stage| &stage.places);
    let label = widest(names.map(|place| place.name.as_str())).min(width / 4);
    let room = width.checked_sub(label + GAP * stages.len())?;
    let each = room.checked_div(stages.len())?;
    (width >= WIDE && each >= NARROWEST).then_some((label, each))
}

/// The moments of a move: what goes where in each, and how far there is a way back.
fn moments(user: &str, flows: &[String], stages: &[StageView], width: usize) -> Vec<Runs> {
    if let Some((label, each)) = stages_side_by_side(stages, width) {
        return moments_beside(user, flows, stages, label, each);
    }
    let named = |stage: &StageView, end: StageEnd| match end {
        StageEnd::User => user.to_owned(),
        StageEnd::Place { at } => {
            let place = stage.places.get(at as usize);
            place.map(|place| place.name.clone()).unwrap_or_default()
        }
    };
    let label = widest(flows.iter().map(String::as_str));
    let mut lines = Vec::new();
    for (at, stage) in stages.iter().enumerate() {
        if at > 0 {
            lines.push(Runs::new());
        }
        let name = with_steps(run(Ink::Strong, &stage.name), &stage.steps);
        lines.extend(wrapped(&name, width));
        let mut row = |flow: Run, says: Runs| {
            let goes = labelled(flow, label, &says, width.saturating_sub(GAP));
            lines.extend(shifted(GAP, goes));
        };
        for (flow, name) in (0_u32..).zip(flows) {
            let goes: Vec<&StageFlow> = stage.flows.iter().filter(|it| it.flow == flow).collect();
            let mut says = Runs::new();
            for (at, it) in goes.iter().enumerate() {
                let same = at.checked_sub(1).and_then(|before| goes.get(before));
                if same.is_some_and(|before| before.from == it.from) {
                    says.push(run(Ink::Quiet, ", "));
                } else {
                    let apart = if at == 0 { "" } else { " · " };
                    says.push(run(Ink::Quiet, apart));
                    says.push(run(Ink::Plain, named(stage, it.from)));
                    says.push(run(Ink::Quiet, " → "));
                }
                says.push(run(Ink::Plain, named(stage, it.to)));
            }
            if !goes.is_empty() {
                row(run(Ink::Plan, name), says);
            }
        }
        lines.extend(indented(GAP, &[run(Ink::Plain, &stage.says)], width));
        if let Some(way) = &stage.way_back {
            lines.extend(indented(GAP, &[run(back(way.undo), &way.says)], width));
        }
    }
    lines
}

/// The same with the moments side by side, a line for each place, and the way back once under the
/// moments that share it.
fn moments_beside(
    user: &str,
    flows: &[String],
    stages: &[StageView],
    label: usize,
    each: usize,
) -> Vec<Runs> {
    let row = |head: &str, cell: &dyn Fn(&StageView) -> Runs| {
        let mut cells = vec![(wrapped(&[run(Ink::Quiet, head)], label), label)];
        cells.extend(stages.iter().map(|it| (wrapped(&cell(it), each), each)));
        beside(cells)
    };
    let mut lines = row(user, &|stage| vec![run(Ink::Strong, &stage.name)]);
    if stages.iter().any(|stage| !stage.steps.is_empty()) {
        lines.extend(row("", &|stage| {
            let numbers = stage.steps.iter().map(|step| step.number.to_string());
            vec![run(Ink::Number, numbers.collect::<Vec<_>>().join(" "))]
        }));
    }
    let places = stages.first().map(|stage| stage.places.len());
    for at in 0..places.unwrap_or_default() {
        let name = stages.first().and_then(|stage| stage.places.get(at));
        let name = name.map(|place| place.name.as_str()).unwrap_or_default();
        lines.extend(row(name, &|stage| place_does(flows, stage, at)));
    }
    lines.extend(row("", &|stage| vec![run(Ink::Quiet, &stage.says)]));
    let mut under = vec![vec![blank(label + GAP)]];
    let mut says = vec![(Vec::new(), label)];
    for stage in stages {
        match &stage.way_back {
            Some(way) if way.covers > 0 => {
                let covers = way.covers as usize;
                let wide = each * covers + GAP * (covers - 1);
                let line = format!("└{}┘", "─".repeat(wide.saturating_sub(2)));
                if let Some(under) = under.first_mut() {
                    under.extend(padded(vec![run(back(way.undo), line)], wide + GAP));
                }
                says.push((wrapped(&[run(back(way.undo), &way.says)], wide), wide));
            }
            // An earlier moment draws the line that passes under this one.
            Some(_) => {}
            None => {
                if let Some(under) = under.first_mut() {
                    under.push(blank(each + GAP));
                }
                says.push((Vec::new(), each));
            }
        }
    }
    if stages.iter().any(|stage| stage.way_back.is_some()) {
        lines.extend(under);
        lines.extend(beside(says));
    }
    lines
}

/// What goes to and from a place in a moment: `writes · reads`, `writes · copies ← Main`.
fn place_does(flows: &[String], stage: &StageView, at: usize) -> Runs {
    match stage.places.get(at).map(|place| place.is) {
        Some(StagePlaceIs::Idle) => return vec![run(Ink::Quiet, NOTHING)],
        Some(StagePlaceIs::Absent) | None => return Runs::new(),
        Some(StagePlaceIs::Used) => {}
    }
    let here = |end: StageEnd| matches!(end, StageEnd::Place { at: place } if place as usize == at);
    let mut says = Runs::new();
    for flow in &stage.flows {
        let from = match (here(flow.from), here(flow.to), flow.from) {
            (_, true, StageEnd::User) => None,
            (_, true, StageEnd::Place { at }) => stage.places.get(at as usize),
            (true, _, _) if flow.to == StageEnd::User => None,
            // The place at the other end says it.
            _ => continue,
        };
        if !says.is_empty() {
            says.push(run(Ink::Quiet, " · "));
        }
        let name = flows.get(flow.flow as usize);
        says.push(run(Ink::Plan, name.cloned().unwrap_or_default()));
        if let Some(from) = from {
            says.push(run(Ink::Quiet, format!(" ←\u{a0}{}", from.name)));
        }
    }
    says
}

/// When each thing happens, today and after, on one line of time.
fn strips(ticks: &[Tick], lanes: &[LaneView], width: usize) -> Vec<Runs> {
    let named = |lane: &LaneView| {
        let mut says = vec![run(Ink::Strong, &lane.name), blank(GAP)];
        says.push(run(Ink::Quiet, &lane.says));
        says
    };
    // The steps it is about go under what it says of itself, for the strip to keep its cells.
    let about = |lane: &LaneView| {
        let mut says = vec![blank(display_width(&lane.name) + GAP)];
        says.extend(naming(&lane.steps));
        says
    };
    let label = lanes
        .iter()
        .flat_map(|lane| [columns(&named(lane)), columns(&about(lane))])
        .max();
    let label = label.unwrap_or_default() + GAP;
    // The names go over the strips when they would leave them under two thirds of the line.
    let over = label * 3 > width;
    let label = if over { 0 } else { label };
    let cells = width.saturating_sub(label);
    let mut lines = Vec::new();
    let mut names: Option<Runs> = None;
    for lane in lanes {
        lines.extend(names.take());
        let ink = if lane.after { Ink::Plan } else { Ink::Quiet };
        let mut strip = Strip::new(cells);
        let start = Share::default();
        let last = cells_of(lane.end, lane.end, cells).start;
        strip.put(0..last + 1, '─', Ink::Faint);
        for at in &lane.at {
            strip.put(cells_of(*at, *at, cells), '┼', ink);
        }
        strip.put(cells_of(start, start, cells), '├', ink);
        strip.put(last..last + 1, '┤', ink);
        let mut under = None;
        if let Some(gap) = &lane.gap {
            let from = cells_of(gap.from, gap.from, cells).start + 1;
            let to = cells_of(gap.to, gap.to, cells).start;
            let says = format!(" {} ", gap.says.trim());
            let long = display_width(&says);
            let room = to.saturating_sub(from);
            let middle = from + room / 2;
            let plain = long == says.chars().count();
            if plain && long <= room {
                for (cell, sign) in (middle - long / 2..).zip(says.chars()) {
                    strip.put(cell..cell + 1, sign, Ink::Quiet);
                }
            } else {
                let start = middle.saturating_sub(long / 2);
                let start = start.min(cells.saturating_sub(long));
                under = Some(indented(
                    label + start,
                    &[run(Ink::Quiet, says.trim())],
                    width,
                ));
            }
        }
        if over {
            let mut says = named(lane);
            if !lane.steps.is_empty() {
                says.push(blank(GAP));
                says.extend(naming(&lane.steps));
            }
            lines.extend(wrapped(&says, width));
            lines.push(strip.line());
        } else {
            let mut line = padded(named(lane), label);
            line.extend(strip.line());
            lines.push(line);
            names = (!lane.steps.is_empty()).then(|| about(lane));
        }
        lines.extend(under.into_iter().flatten());
    }
    // The marks go beside the steps of the last strip. They are names and not a scale, so the ones
    // with no room there go under it, still at their place.
    let mut under = padded(names.unwrap_or_default(), label);
    let (line, mut left) = axis(labels(ticks), cells);
    under.extend(line);
    lines.push(under);
    while !left.is_empty() {
        let (line, still) = axis(left, cells);
        if line.is_empty() {
            // Each of these is wider than the whole line.
            for (_, says, ink) in still {
                lines.extend(indented(label, &[run(ink, says)], width));
            }
            break;
        }
        let mut under = vec![blank(label)];
        under.extend(line);
        lines.push(under);
        left = still;
    }
    lines
}

/// The days of a route, each with the places it goes through and what happens in them.
fn days(route: &RouteMap, width: usize) -> Vec<Runs> {
    let name_of = |place: &u32| route.places.get(*place as usize).map(|it| it.name.clone());
    let rows = route.days.iter().flat_map(|day| &day.rows);
    let when = widest(rows.map(|row| row.at.as_str()));
    let mut lines = Vec::new();
    for (at, day) in route.days.iter().enumerate() {
        if at > 0 {
            lines.push(Runs::new());
        }
        let path: Vec<String> = day.path.iter().filter_map(name_of).collect();
        let name = [
            run(Ink::Strong, &day.name),
            blank(GAP + 1),
            run(Ink::Quiet, path.join(" → ")),
        ];
        lines.extend(wrapped(&name, width));
        for row in &day.rows {
            let mut says = vec![run(Ink::Plain, &row.what)];
            // On a map a number leads to the place. Without one, its name says it.
            let place = row.place.as_ref().and_then(name_of);
            says.extend(place.map(|name| run(Ink::Quiet, format!(" · {name}"))));
            lines.extend(labelled(run(Ink::Quiet, &row.at), when, &says, width));
        }
    }
    lines
}

/// Each amount today and after, one bar under the other, and the two sums.
fn amounts(
    heads: &[String],
    rows: &[AmountChange],
    total: &AmountChange,
    width: usize,
) -> Vec<Runs> {
    let all = || rows.iter().chain([total]);
    let name = widest(heads.iter().map(String::as_str));
    let amount = widest(all().flat_map(|row| [row.today.as_str(), row.after.as_str()]));
    let what = |row: &AmountChange, ink| with_steps(run(ink, &row.what), &row.steps);
    let label = all().map(|row| columns(&what(row, Ink::Plain))).max();
    let label = label.unwrap_or_default().min(width / 3);
    let beside_it = width >= WIDE;
    let room = width.saturating_sub(if beside_it { label } else { 0 } + GAP);
    let cells = room.saturating_sub(name + amount + 2 * GAP);
    let mut lines = Vec::new();
    for (at, row) in all().enumerate() {
        let is_total = at == rows.len();
        let ink = if is_total { Ink::Strong } else { Ink::Plain };
        let sides = [
            (heads.first(), &row.today, row.today_bar, '░', Ink::Quiet),
            (heads.last(), &row.after, row.after_bar, '█', Ink::Plan),
        ];
        let bars = sides
            .into_iter()
            .flat_map(|(head, says, bar, sign, bar_ink)| {
                let head = run(Ink::Quiet, head.cloned().unwrap_or_default());
                let ink = if sign == '█' {
                    Ink::Strong
                } else {
                    Ink::Quiet
                };
                // No bar goes beside texts that take the whole line.
                if cells == 0 {
                    return labelled(head, name, &[run(ink, says)], room);
                }
                let mut line = padded(vec![head], name + GAP);
                let bar = sign.to_string().repeat(length(bar, cells));
                line.extend(padded(vec![run(bar_ink, bar)], cells + GAP));
                let before = amount.saturating_sub(display_width(says));
                line.extend([blank(before), run(ink, says)]);
                vec![line]
            });
        let bars: Vec<Runs> = bars.collect();
        if beside_it {
            let says = wrapped(&what(row, ink), label);
            lines.extend(beside(vec![(says, label), (bars, room)]));
        } else {
            lines.extend(wrapped(&what(row, ink), width));
            lines.extend(shifted(GAP, bars));
        }
    }
    lines
}

/// What opens a branch and what goes on beside the lines under it.
fn branch(is_last: bool) -> (Runs, Runs) {
    let (first, next) = if is_last {
        ("└─ ", "   ")
    } else {
        ("├─ ", "│  ")
    };
    (vec![run(Ink::Faint, first)], vec![run(Ink::Faint, next)])
}

/// What it is for, the results that bring it, and the steps that bring each result.
fn tree(goal: &str, today: Option<&str>, results: &[TreeResultView], width: usize) -> Vec<Runs> {
    let mut says = vec![run(Ink::Strong, goal)];
    says.extend(today.into_iter().flat_map(|today| {
        let today = run(Ink::Quiet, today);
        [blank(GAP), today]
    }));
    let mut lines = wrapped(&says, width);
    for (at, result) in results.iter().enumerate() {
        let (first, next) = branch(at + 1 == results.len());
        let says = [
            run(Ink::Strong, &result.what),
            blank(GAP),
            run(Ink::Quiet, &result.measure),
        ];
        lines.extend(led(first, &next, &says, width));
        for (at, action) in result.actions.iter().enumerate() {
            let (first, after) = branch(at + 1 == result.actions.len());
            let mut says = vec![run(Ink::Plain, &action.what), blank(GAP)];
            says.push(run(Ink::Quiet, format!("{} · ", action.who)));
            says.extend(naming(std::slice::from_ref(&action.step)));
            let first = [next.clone(), first].concat();
            let after = [next.clone(), after].concat();
            lines.extend(led(first, &after, &says, width));
        }
    }
    lines
}

/// A question and where each answer leads.
fn fork(
    question: &str,
    step: Option<&StepRef>,
    branches: &[BranchView],
    width: usize,
) -> Vec<Runs> {
    let steps: Vec<StepRef> = step.cloned().into_iter().collect();
    let mut lines = wrapped(&with_steps(run(Ink::Strong, question), &steps), width);
    let answers = widest(branches.iter().map(|branch| branch.answer.as_str()));
    let answers = answers.min(width / 2);
    for (at, it) in branches.iter().enumerate() {
        let (first, next) = branch(at + 1 == branches.len());
        let (answer, then) = if it.odd {
            (Ink::Quiet, Ink::Quiet)
        } else {
            (Ink::Plain, Ink::Strong)
        };
        let answer = [run(answer, &it.answer)];
        let then = [run(then, &it.then)];
        let arrow = vec![run(Ink::Quiet, "→ ")];
        if width >= WIDE {
            let left = led(first, &next, &answer, answers + 3);
            let rest = width.saturating_sub(answers + 3 + GAP);
            let right = led(arrow, &vec![blank(GAP)], &then, rest);
            let more = right.len().saturating_sub(left.len());
            let left = left.into_iter().chain(vec![next; more]).collect();
            lines.extend(beside(vec![(left, answers + 3), (right, rest)]));
        } else {
            lines.extend(led(first, &next, &answer, width));
            let first = [next.clone(), arrow].concat();
            let after = [next, vec![blank(GAP)]].concat();
            lines.extend(led(first, &after, &then, width));
        }
    }
    lines
}

// Money.

/// What each thing costs, with a bar beside it, and how much of the limit is left.
#[must_use]
pub fn money(view: &MoneyView, width: usize) -> Vec<Runs> {
    let mut lines = Vec::new();
    if let Some(cap) = &view.cap {
        let used = length(cap.used, width);
        lines.push(vec![
            run(Ink::Plan, "█".repeat(used)),
            run(Ink::Faint, "░".repeat(width - used)),
        ]);
        lines.extend(wrapped(&[run(Ink::Quiet, &cap.says)], width));
        lines.push(Runs::new());
    }
    lines.extend(amount_bars(&view.rows, width));
    finished(lines)
}

/// Amounts of one thing beside the others, each with its bar.
#[must_use]
pub fn amount_bars(rows: &[AmountBar], width: usize) -> Vec<Runs> {
    each_amount(rows, width).concat()
}

/// The lines of each of `rows`, for whoever has something to say about one of them.
#[must_use]
pub fn each_amount(rows: &[AmountBar], width: usize) -> Vec<Vec<Runs>> {
    let what = |row: &AmountBar| with_steps(run(Ink::Plain, &row.what), &row.steps);
    let amount = widest(rows.iter().map(|row| row.amount.as_str()));
    let label = rows.iter().map(|row| columns(&what(row))).max();
    let label = label.unwrap_or_default().min(width * 2 / 5);
    let cells = width.saturating_sub(label + amount + 2 * GAP);
    let bar = |row: &AmountBar, cells: usize| {
        let bar = "█".repeat(length(row.bar, cells));
        let mut line = padded(vec![run(Ink::Plan, bar)], cells + GAP);
        let before = amount.saturating_sub(display_width(&row.amount));
        line.extend([blank(before), run(Ink::Strong, &row.amount)]);
        line
    };
    let rows = rows.iter().map(|row| {
        if cells >= SHORTEST_BAR {
            let rest = width.saturating_sub(label + 2 * GAP);
            let says = wrapped(&what(row), label);
            return finished(beside(vec![(says, label), (vec![bar(row, cells)], rest)]));
        }
        let mut lines = wrapped(&what(row), width);
        lines.push(bar(row, width.saturating_sub(amount + GAP)));
        finished(lines)
    });
    rows.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(of: u64, whole: u64) -> Share {
        Share::of(of, whole)
    }

    fn tick(of: u64, label: &str) -> Tick {
        Tick {
            at: at(of, 100),
            label: label.to_owned(),
        }
    }

    fn says(line: &Runs) -> String {
        line.iter().map(|run| run.text.as_str()).collect()
    }

    fn bars(edges: &[(u64, u64)]) -> Vec<LaneBar> {
        let bars = edges.iter().map(|(from, to)| LaneBar {
            from: at(*from, 100),
            to: at(*to, 100),
            mark: LaneMark::Sets,
        });
        bars.collect()
    }

    #[test]
    fn a_share_of_a_line_is_cells_of_it() {
        let whole = Share::default()..Share::WHOLE;
        for (from, to, cells) in [
            (whole.start, whole.end, 0..10),
            // Two that touch share no cell.
            (at(0, 4), at(2, 4), 0..5),
            (at(2, 4), at(4, 4), 5..10),
            (at(1, 3), at(2, 3), 3..6),
            // What is shorter than a cell has one, wherever it is.
            (at(50, 100), at(51, 100), 5..6),
            (at(999, 1000), whole.end, 9..10),
            // A moment at the very end is inside.
            (whole.end, whole.end, 9..10),
            (whole.start, whole.start, 0..1),
        ] {
            assert_eq!(cells_of(from, to, 10), cells, "{from:?} to {to:?}");
        }
    }

    #[test]
    fn every_bar_of_a_row_has_a_cell_of_its_own() {
        // Three short ones in the first cell, two in the last one.
        let crowded = bars(&[(0, 1), (1, 2), (2, 3), (50, 60), (97, 98), (98, 100)]);
        assert_eq!(bars_in(&crowded, 10), [0..1, 1..2, 2..3, 5..6, 8..9, 9..10]);
        // One that begins where the one before ends begins in the next cell.
        assert_eq!(bars_in(&bars(&[(0, 50), (50, 100)]), 10), [0..5, 5..10]);
    }

    #[test]
    fn a_bar_of_something_is_never_empty() {
        assert_eq!(length(Share::default(), 20), 0);
        assert_eq!(length(at(1, 1000), 20), 1);
        assert_eq!(length(at(1, 2), 20), 10);
        assert_eq!(length(Share::WHOLE, 20), 20);
    }

    #[test]
    fn a_label_at_the_end_goes_back_and_one_without_room_stays_out() {
        let ticks = [tick(0, "0 min"), tick(10, "2 min"), tick(100, "20 min")];
        let (line, left) = axis(labels(&ticks), 20);
        assert_eq!(says(&line), "0 min         20 min");
        assert_eq!(left, [(at(10, 100), "2 min", Ink::Quiet)]);
    }

    #[test]
    fn a_mark_with_no_room_under_the_lanes_goes_on_a_line_more() {
        let lane = LaneView {
            name: "Today".to_owned(),
            says: "3 tries".to_owned(),
            after: false,
            steps: Vec::new(),
            end: Share::WHOLE,
            at: vec![Share::default(), at(1, 2), Share::WHOLE],
            gap: None,
        };
        let under = |ticks: &[Tick]| -> Vec<String> {
            let lines = strips(ticks, std::slice::from_ref(&lane), 20);
            lines.iter().skip(2).map(says).collect()
        };
        assert_eq!(
            under(&[tick(0, "Monday"), tick(30, "Tuesday"), tick(100, "Friday")]),
            ["Monday        Friday", "      Tuesday"]
        );
        // One wider than all the lanes has lines of its own.
        assert_eq!(
            under(&[tick(0, "Monday"), tick(100, "The day after the holidays")]),
            ["Monday", "The day after the", "holidays"]
        );
    }
}
