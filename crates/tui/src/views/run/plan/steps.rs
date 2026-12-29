//! The steps of a plan in their order, with who is needed between them, where there is no way
//! back, and when each one happens.
//!
//! Where two things fit side by side, the lanes stand at the right of the words, and a step says
//! nothing of its time that its lane draws. Under that width the words say it. A plan whose
//! picture is its calendar keeps the lanes at any width, each under its row. The mark of now goes
//! down the lanes, and stops at the rows that have none: the name of a phase, and a line with no way
//! back.

use surco_tokens::Tone;
use yunta_domain::id::Timestamp;
use yunta_domain::mark::{Mark, Marked};
use yunta_domain::plan::card::{StepLine, StepRow, StepsView, UndoLook};
use yunta_render::columns::columns;
use yunta_render::mark::tone_of_a_step;
use yunta_render::plan::drawing::{self, Ink, Lanes, Run, Runs, NOW, WIDE};

use super::super::pen::SIGN_CELLS;
use super::words::{beside, indented, Lines, Words};
use super::{undo_sign, Card, GAP};
use crate::geometry::display_width;

/// The part of the width the lanes take beside the words, in hundredths.
const LANES_PART: usize = 33;

/// Where the lanes of the steps go.
enum Drawn {
    /// At the right of the words, which end at this cell.
    Beside(Lanes, usize),
    /// Under the words of each row.
    Under(Lanes),
    /// Nowhere: the words say when.
    Not,
}

/// The cells every row starts with: what it is and, once one of them began, how it stands.
#[derive(Clone, Copy)]
struct Gutter {
    /// The cells of the widest number, or of the glyph of another row.
    kinds: usize,
    has_signs: bool,
}

impl Gutter {
    fn of(view: &StepsView) -> Self {
        let numbers = view.rows.iter().map(|row| match row {
            StepRow::Step(line) => display_width(&line.step.number.to_string()),
            _ => 1,
        });
        Self {
            kinds: numbers.max().unwrap_or(1),
            has_signs: view.rows.iter().any(|row| mark_of(row).is_some()),
        }
    }

    const fn cells(self) -> usize {
        let signs = if self.has_signs { SIGN_CELLS } else { 0 };
        self.kinds + signs + GAP
    }
}

/// How a row stands, once it began.
fn mark_of(row: &StepRow) -> Option<Mark> {
    match row {
        StepRow::Step(line) => Some(line.state.mark()).filter(|mark| *mark != Mark::NotStarted),
        StepRow::Person { past: true, .. } => Some(Mark::Done),
        _ => None,
    }
}

impl<'a> Card<'a> {
    pub(super) fn steps(&mut self, view: &StepsView, is_calendar: bool) {
        let cells = self.cells();
        let gutter = Gutter::of(view);
        let drawn = if cells >= WIDE {
            let lane = cells * LANES_PART / 100;
            let lanes = drawing::lanes(view, lane);
            lanes.map(|lanes| Drawn::Beside(lanes, cells - lane - GAP))
        } else if is_calendar {
            drawing::lanes(view, cells.saturating_sub(gutter.cells())).map(Drawn::Under)
        } else {
            None
        };
        let drawn = drawn.unwrap_or(Drawn::Not);
        self.push("key", self.key(view, &drawn, gutter.cells()));
        // What stands between two steps goes by the one before it, for the rows of a plan at work to
        // keep their names when one comes or goes over them.
        let (mut after, mut nth) = (String::new(), 0);
        for (at, row) in view.rows.iter().enumerate() {
            let words = match &drawn {
                Drawn::Beside(_, ends) => *ends,
                Drawn::Under(_) | Drawn::Not => cells,
            };
            let says = match row {
                StepRow::Step(line) => {
                    let says = self.step(line, &drawn, words.saturating_sub(gutter.cells()));
                    let number = line.step.number.to_string();
                    let number = self.words().tone(Tone::Accent, &number);
                    self.with_gutter(gutter, number, mark_of(row), says)
                }
                StepRow::Phase { name } => self.words().quiet(name).wrapped(cells),
                StepRow::Person {
                    who,
                    what,
                    when,
                    until,
                    past,
                    ..
                } => {
                    let says = self.person(who, what, when.as_deref(), *until, *past);
                    let says = says.wrapped(words.saturating_sub(gutter.cells()));
                    let kind = match past {
                        true => self.words(),
                        false => self
                            .words()
                            .tone(Tone::Warning, self.pen.theme.gate_glyph()),
                    };
                    self.with_gutter(gutter, kind, mark_of(row), says)
                }
                StepRow::After { says, .. } => {
                    let says = self.words().quiet(says);
                    let says = says.wrapped(words.saturating_sub(gutter.cells()));
                    let kind = self.words().quiet(self.pen.theme.sep());
                    self.with_gutter(gutter, kind, mark_of(row), says)
                }
                StepRow::Line { says, undo } => self.line(says, *undo, gutter.cells()),
            };
            let name = if let StepRow::Step(line) = row {
                (after, nth) = (line.place.to_string(), 0);
                after.clone()
            } else {
                nth += 1;
                format!("{after}+{nth}")
            };
            let lines = self.with_its_lane(says, at, &drawn, gutter.cells());
            self.push(name, lines);
        }
    }

    /// What the marks mean, and the labels over the lanes.
    fn key(&self, view: &StepsView, drawn: &Drawn, gutter: usize) -> Lines {
        let (lanes, starts) = match drawn {
            Drawn::Beside(lanes, ends) => (lanes, ends + GAP),
            Drawn::Under(lanes) => (lanes, gutter),
            Drawn::Not => return Lines::new(),
        };
        let mut lines = drawing::lane_key(view, self.cells());
        lines.push(lanes.ticks.clone());
        let last = lines.len() - 1;
        let lines = lines.iter().enumerate().map(|(at, runs)| {
            let line = self.words().drawn(runs, |_| None).line();
            let by = if at == last { starts } else { 0 };
            indented(by, vec![line])
        });
        lines.flatten().collect()
    }

    /// `says` with the lane of the row `at`, when it has one.
    fn with_its_lane(&self, mut says: Lines, at: usize, drawn: &Drawn, gutter: usize) -> Lines {
        let paint = |runs: &Runs| self.words().drawn(runs, |_| None).line();
        let lane = |lanes: &Lanes| lanes.rows.get(at).cloned().flatten();
        match drawn {
            Drawn::Not => says,
            Drawn::Under(lanes) => {
                if let Some(lane) = lane(lanes) {
                    says.extend(indented(gutter, vec![paint(&lane)]));
                }
                says
            }
            Drawn::Beside(lanes, ends) => {
                let Some(lane) = lane(lanes) else {
                    return says;
                };
                let mut lines = vec![paint(&lane)];
                if let Some(now) = lanes.now {
                    // The mark of now goes on beside the rest of what the row says.
                    let mark = Run {
                        text: NOW.to_string(),
                        ink: Ink::Working,
                    };
                    let mark = indented(now, vec![paint(&vec![mark])]);
                    let more = says.len().saturating_sub(1);
                    lines.extend(std::iter::repeat_n(mark, more).flatten());
                }
                beside(vec![(says, *ends), (lines, 0)], GAP)
            }
        }
    }

    /// `says` after what its row is, a number or a kind, and after the sign of how that stands once
    /// it began.
    fn with_gutter(
        &self,
        gutter: Gutter,
        kind: Words<'a>,
        stands: Option<Mark>,
        says: Lines,
    ) -> Lines {
        if !gutter.has_signs {
            return kind.before(gutter.cells(), says);
        }
        let theme = self.pen.theme;
        let sign = stands.map_or_else(
            || self.words(),
            |mark| self.words().like(theme.sign(mark), theme.glyph(mark)),
        );
        let kinds = gutter.kinds + 1;
        kind.before(kinds, sign.before(gutter.cells() - kinds, says))
    }

    fn step(&mut self, line: &StepLine, drawn: &Drawn, cells: usize) -> Lines {
        let title = self.at(&line.place);
        let title = if line.state.mark() == Mark::NotNeeded {
            title.quiet(&line.title.text)
        } else {
            Self::worded(title, &line.title)
        };
        let title = title.off().changed(line.title.changed);
        let mut lines = title.wrapped(cells);
        let says_when = matches!(drawn, Drawn::Not);
        lines.extend(self.beside_the_title(line, says_when).wrapped(cells));
        for also in &line.also {
            // It opens the step too, so it is one thing to press with the title.
            lines.extend(self.at(&line.place).quiet(also).wrapped(cells));
        }
        lines
    }

    /// What stands under the title: its files, or who does it, which the card says before the rest,
    /// then when it happens. What it is doing now, or needs, comes last and stands out.
    fn beside_the_title(&self, line: &StepLine, says_when: bool) -> Words<'a> {
        let tone = tone_of_a_step(line.state.mark());
        let last = line.says.len().saturating_sub(1);
        let mut says = line.says.iter().enumerate().map(|(at, says)| {
            let tone = if at == last { tone } else { Tone::Muted };
            (says.as_str(), tone)
        });
        let mut parts: Vec<(&str, Tone)> = Vec::new();
        let files = line.files.join(", ");
        // Who does it stands where the files of another step do.
        if files.is_empty() {
            parts.extend(says.next());
        } else {
            parts.push((&files, Tone::Muted));
        }
        let when = line.when.as_deref().map(|when| (when, Tone::Muted));
        if files.is_empty() {
            parts.extend(when);
            parts.extend(says);
        } else {
            parts.extend(says);
            parts.extend(when.filter(|_| says_when));
        }
        let parts = parts.into_iter();
        parts.fold(self.words(), |words, (text, tone)| {
            words.dot().tone(tone, text)
        })
    }

    /// What a person decides or does between two steps, and how long is left when a moment is set.
    fn person(
        &self,
        who: &str,
        what: &str,
        when: Option<&str>,
        until: Option<Timestamp>,
        past: bool,
    ) -> Words<'a> {
        let who = if past {
            self.words().strong(who)
        } else {
            self.words().like(self.bold(Tone::Warning), who)
        };
        let mut says = who.plain(" ").plain(what);
        if let Some(when) = when {
            says = says.apart().quiet(when);
        }
        let waits = until.filter(|_| !past);
        if let Some(left) = waits.and_then(|until| self.now.left_until(until)) {
            let after = if when.is_some() { " · " } else { "  " };
            says = says.quiet(after).tone(Tone::Warning, left);
        }
        says
    }

    /// Where there is no way back, or it starts to cost, across the whole width.
    fn line(&self, says: &str, undo: UndoLook, gutter: usize) -> Lines {
        let theme = self.pen.theme;
        let (sign, tone) = undo_sign(theme, undo);
        let says = self.words().like(self.bold(tone), says);
        let says = says.wrapped(self.cells().saturating_sub(gutter));
        let mut lines = self.words().tone(tone, sign).before(gutter, says);
        if let Some(last) = lines.last_mut() {
            let left = self.cells().saturating_sub(columns(last) + 1);
            if left > 0 {
                let rule = theme.border_set().horizontal_top.repeat(left);
                last.extend(self.words().plain(" ").tone(tone, &rule).line());
            }
        }
        lines
    }
}
