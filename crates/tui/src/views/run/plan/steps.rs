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
use yunta_domain::plan::card::{PlanStepState, StepLine, StepRow, StepsView, UndoLook};
use yunta_render::columns::columns;
use yunta_render::plan::drawing::{self, Ink, Lanes, Run, Runs, NOW, WIDE};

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

impl<'a> Card<'a> {
    pub(super) fn steps(&mut self, view: &StepsView, is_calendar: bool) {
        let cells = self.cells();
        let numbers = view.rows.iter().map(|row| match row {
            StepRow::Step(line) => display_width(&line.step.number.to_string()),
            _ => 1,
        });
        // What a row says starts after its number or its sign.
        let gutter = numbers.max().unwrap_or(1) + GAP;
        let drawn = if cells >= WIDE {
            let lane = cells * LANES_PART / 100;
            let lanes = drawing::lanes(view, lane);
            lanes.map(|lanes| Drawn::Beside(lanes, cells - lane - GAP))
        } else if is_calendar {
            drawing::lanes(view, cells.saturating_sub(gutter)).map(Drawn::Under)
        } else {
            None
        };
        let drawn = drawn.unwrap_or(Drawn::Not);
        self.push("key", self.key(view, &drawn, gutter));
        // What stands between two steps goes by the one before it, for the rows of a plan at work to
        // keep their names when one comes or goes over them.
        let (mut after, mut nth) = (String::new(), 0);
        for (at, row) in view.rows.iter().enumerate() {
            let words = match &drawn {
                Drawn::Beside(_, ends) => *ends,
                Drawn::Under(_) | Drawn::Not => cells,
            };
            let says = match row {
                StepRow::Step(line) => self.step(line, &drawn, gutter, words),
                StepRow::Phase { name } => self.words().quiet(name).wrapped(cells),
                StepRow::Person {
                    who,
                    what,
                    when,
                    until,
                    past,
                    ..
                } => {
                    let (sign, says) = self.person(who, what, when.as_deref(), *until, *past);
                    sign.before(gutter, says.wrapped(words.saturating_sub(gutter)))
                }
                StepRow::After { says, .. } => {
                    let sign = self.words().quiet(self.pen.theme.sep());
                    let says = self.words().quiet(says);
                    sign.before(gutter, says.wrapped(words.saturating_sub(gutter)))
                }
                StepRow::Line { says, undo } => self.line(says, *undo, gutter),
            };
            let name = if let StepRow::Step(line) = row {
                (after, nth) = (line.place.to_string(), 0);
                after.clone()
            } else {
                nth += 1;
                format!("{after}+{nth}")
            };
            let lines = self.with_its_lane(says, at, &drawn, gutter);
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

    fn step(&mut self, line: &StepLine, drawn: &Drawn, gutter: usize, cells: usize) -> Lines {
        let theme = self.pen.theme;
        let number = line.step.number.to_string();
        let left = line.state == PlanStepState::LeftOut;
        let sign = match line.state {
            PlanStepState::Done => self.words().tone(Tone::Success, theme.node_glyph("done")),
            PlanStepState::Failed => self.words().tone(Tone::Danger, theme.node_glyph("failed")),
            PlanStepState::Stopped => self.words().quiet(theme.node_glyph("stopped")),
            PlanStepState::LeftOut => self.words().quiet(&number),
            PlanStepState::Working => self.words().tone(Tone::Info, &number),
            PlanStepState::NeedsYou => self.words().tone(Tone::Warning, &number),
            PlanStepState::Proposed | PlanStepState::Waiting => {
                self.words().tone(Tone::Accent, &number)
            }
        };
        let cells = cells.saturating_sub(gutter);
        let title = self.at(&line.place);
        let title = if left {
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
        sign.before(gutter, lines)
    }

    /// What stands under the title: its files, or who does it, which the card says before the rest,
    /// then when it happens. What it is doing now, or needs, comes last and stands out.
    fn beside_the_title(&self, line: &StepLine, says_when: bool) -> Words<'a> {
        let tone = match line.state {
            PlanStepState::Working => Some(Tone::Info),
            PlanStepState::NeedsYou => Some(Tone::Warning),
            PlanStepState::Failed => Some(Tone::Danger),
            _ => None,
        };
        let last = line.says.len().saturating_sub(1);
        let mut says = line.says.iter().enumerate().map(|(at, says)| {
            let tone = tone.filter(|_| at == last);
            (says.as_str(), tone)
        });
        let mut parts: Vec<(&str, Option<Tone>)> = Vec::new();
        let files = line.files.join(", ");
        // Who does it stands where the files of another step do.
        if files.is_empty() {
            parts.extend(says.next());
        } else {
            parts.push((&files, None));
        }
        let when = line.when.as_deref().map(|when| (when, None));
        if files.is_empty() {
            parts.extend(when);
            parts.extend(says);
        } else {
            parts.extend(says);
            parts.extend(when.filter(|_| says_when));
        }
        parts
            .into_iter()
            .fold(self.words(), |words, (text, tone)| match tone {
                Some(tone) => words.dot().tone(tone, text),
                None => words.dot().quiet(text),
            })
    }

    /// The sign and the words of what a person decides or does between two steps, and how long is
    /// left when a moment is set.
    fn person(
        &self,
        who: &str,
        what: &str,
        when: Option<&str>,
        until: Option<Timestamp>,
        past: bool,
    ) -> (Words<'a>, Words<'a>) {
        let theme = self.pen.theme;
        let sign = if past {
            self.words().tone(Tone::Success, theme.node_glyph("done"))
        } else {
            self.words()
                .tone(Tone::Warning, theme.node_glyph("waiting"))
        };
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
        (sign, says)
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
