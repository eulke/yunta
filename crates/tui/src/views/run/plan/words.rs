//! The words of a plan's card, in lines that know what a key presses in them.
//!
//! [`Words`] is a line in the making, and [`Lines`] what it takes in so many cells. Both hold a
//! [`Said`] for each stretch of one look, with the [`Stop`] it is part of, so a sentence that
//! breaks in two rows is still one thing to press. [`rows`] turns lines into the rows a window
//! paints.
//!
//! The lines break where the text of the same plan breaks in a command, because both are set by
//! `yunta_render::columns`.

use ratatui::style::{Modifier, Style};
use surco_tokens::Tone;
use yunta_domain::mark::Mark;
use yunta_render::columns::{columns, plain_spaces, wrapped, Styled};
use yunta_render::mark::tone_of;
use yunta_render::plan::card::sign;
use yunta_render::plan::drawing::{Ink, Runs};

use super::super::pen::{code_apart, RowInk};
use crate::geometry::sanitize_terminal_text;
use crate::state::run::laid::{Row, Stop};
use crate::theme::TuiTheme;

/// The room between two things of a line that are not one sentence: what tells one name of two words
/// from two names.
pub(in crate::views::run) const APART: &str = "  ";

/// A stretch of a line with one look.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::views::run) struct Said {
    text: String,
    style: Style,
    stop: Option<Stop>,
}

impl Said {
    fn blank(cells: usize) -> Self {
        Self {
            text: " ".repeat(cells),
            style: Style::default(),
            stop: None,
        }
    }
}

impl Styled for Said {
    fn text(&self) -> &str {
        &self.text
    }

    fn saying(&self, text: String) -> Self {
        Self {
            text,
            ..self.clone()
        }
    }

    fn looks_like(&self, other: &Self) -> bool {
        self.style == other.style && self.stop == other.stop
    }
}

pub(in crate::views::run) type Lines = Vec<Vec<Said>>;

/// A line in the making. What it says goes through it on the way to a row, so nothing in the text
/// of a plan moves the cursor.
#[derive(Clone)]
pub(in crate::views::run) struct Words<'t> {
    theme: &'t TuiTheme,
    said: Vec<Said>,
    stop: Option<Stop>,
}

impl<'t> Words<'t> {
    pub(in crate::views::run) const fn new(theme: &'t TuiTheme) -> Self {
        Self {
            theme,
            said: Vec::new(),
            stop: None,
        }
    }

    /// From here on, the words are part of `stop`.
    pub(in crate::views::run) fn on(self, stop: Stop) -> Self {
        Self {
            stop: Some(stop),
            ..self
        }
    }

    /// From here on, the words are nothing to press.
    pub(in crate::views::run) fn off(self) -> Self {
        Self { stop: None, ..self }
    }

    pub(in crate::views::run) fn like(mut self, style: Style, text: &str) -> Self {
        for (at, line) in text.split('\n').enumerate() {
            let line = self.theme.words(&sanitize_terminal_text(line));
            let line = if at > 0 { format!("\n{line}") } else { line };
            let spans = code_apart(self.theme, &line, style).into_iter();
            self.said.extend(spans.map(|span| Said {
                text: span.content.into_owned(),
                style: span.style,
                stop: self.stop.clone(),
            }));
        }
        self
    }

    pub(in crate::views::run) fn plain(self, text: &str) -> Self {
        let style = self.theme.body();
        self.like(style, text)
    }

    pub(in crate::views::run) fn strong(self, text: &str) -> Self {
        let style = self.theme.primary();
        self.like(style, text)
    }

    pub(in crate::views::run) fn quiet(self, text: &str) -> Self {
        let style = self.theme.muted();
        self.like(style, text)
    }

    pub(in crate::views::run) fn tone(self, tone: Tone, text: &str) -> Self {
        let style = self.theme.tone(tone);
        self.like(style, text)
    }

    /// What it said before and no longer does.
    pub(in crate::views::run) fn gone(self, text: &str) -> Self {
        let style = ink(self.theme, Ink::Gone);
        self.like(style, text)
    }

    pub(in crate::views::run) fn apart(self) -> Self {
        if self.said.is_empty() {
            return self;
        }
        self.like(Style::default(), APART)
    }

    /// What parts one thing of a line from the next. Nothing opens with it.
    pub(in crate::views::run) fn dot(self) -> Self {
        if self.said.is_empty() {
            return self;
        }
        self.quiet(" · ")
    }

    pub(in crate::views::run) fn changed(self, changed: bool) -> Self {
        if changed {
            let style = self.theme.changed();
            self.apart().like(style, sign::CHANGED)
        } else {
            self
        }
    }

    /// The runs of a drawing, as this terminal shows them. `step` is what the number of a step
    /// opens.
    pub(in crate::views::run) fn drawn(
        mut self,
        runs: &Runs,
        mut step: impl FnMut(u32) -> Option<Stop>,
    ) -> Self {
        for run in runs {
            let style = ink(self.theme, run.ink);
            let text = self.theme.drawn(&sanitize_terminal_text(&run.text));
            if run.ink != Ink::Number {
                self.said.push(Said {
                    text,
                    style,
                    stop: self.stop.clone(),
                });
                continue;
            }
            for piece in text.split_inclusive(|sign: char| !sign.is_ascii_digit()) {
                let digits = piece.trim_end_matches(|sign: char| !sign.is_ascii_digit());
                let (digits, after) = piece.split_at(digits.len());
                self.said.push(Said {
                    text: digits.to_string(),
                    style,
                    stop: digits.parse().ok().and_then(&mut step),
                });
                self.said.push(Said {
                    text: after.to_string(),
                    style,
                    stop: None,
                });
            }
        }
        self
    }

    pub(in crate::views::run) fn then(mut self, other: Self) -> Self {
        self.said.extend(other.said);
        self
    }

    pub(in crate::views::run) fn wrapped(&self, cells: usize) -> Lines {
        wrapped(&self.said, cells)
    }

    /// The words in one line, as they are.
    pub(in crate::views::run) fn line(self) -> Vec<Said> {
        self.said
    }

    /// `lines` after these words, which take `column` cells. The rest line up under the first.
    pub(in crate::views::run) fn before(self, column: usize, lines: Lines) -> Lines {
        let mut first = Some(self.said);
        let lines = if lines.is_empty() {
            vec![Vec::new()]
        } else {
            lines
        };
        let lines = lines.into_iter().map(|line| {
            let mut whole = padded(first.take().unwrap_or_default(), column);
            whole.extend(line);
            whole
        });
        lines.collect()
    }
}

/// What each ink of a drawing looks like here.
fn ink(theme: &TuiTheme, ink: Ink) -> Style {
    match ink {
        Ink::Plain => theme.body(),
        Ink::Strong => theme.primary(),
        Ink::Quiet => theme.muted(),
        Ink::Faint => theme.border(false),
        Ink::Plan | Ink::Number => theme.tone(Tone::Accent),
        Ink::Working => theme.tone(tone_of(Mark::Running)),
        Ink::You => theme.tone(Tone::Warning),
        Ink::Worse => theme.tone(Tone::Danger),
        Ink::Free => theme.tone(Tone::Success),
        Ink::Gone => theme.muted().add_modifier(Modifier::CROSSED_OUT),
    }
}

fn padded(mut line: Vec<Said>, cells: usize) -> Vec<Said> {
    let used = columns(&line);
    if used < cells {
        line.push(Said::blank(cells - used));
    }
    line
}

pub(in crate::views::run) fn indented(by: usize, lines: Lines) -> Lines {
    let lines = lines.into_iter().map(|mut line| {
        if !line.is_empty() {
            line.insert(0, Said::blank(by));
        }
        line
    });
    lines.collect()
}

/// Columns of lines side by side, each with its width, and `gap` cells between them.
pub(in crate::views::run) fn beside(cells: Vec<(Lines, usize)>, gap: usize) -> Lines {
    let height = cells.iter().map(|(lines, _)| lines.len()).max();
    let last = cells.len().saturating_sub(1);
    let row = |at: usize| {
        let mut row = Vec::new();
        for (column, (lines, width)) in cells.iter().enumerate() {
            let line = lines.get(at).cloned().unwrap_or_default();
            let ends = column == last;
            row.extend(if ends {
                line
            } else {
                padded(line, width + gap)
            });
        }
        row
    };
    (0..height.unwrap_or_default()).map(row).collect()
}

/// `lines` as rows of one piece of a window, where a space that held two words together is one like
/// any other. A thing to press starts where its first words in the piece are.
pub(in crate::views::run) fn rows(lines: Lines) -> Vec<Row> {
    let mut started: Vec<Stop> = Vec::new();
    let rows = lines.into_iter().map(|line| {
        let mut row = RowInk::default();
        let mut here = Vec::new();
        for Said { text, style, stop } in line {
            let text = plain_spaces(&text);
            row = match stop {
                Some(stop) => {
                    let goes_on = started.contains(&stop);
                    here.push(stop.clone());
                    row.some_of(stop, goes_on, text, style)
                }
                None => row.say(text, style),
            };
        }
        started.append(&mut here);
        row.end()
    });
    rows.collect()
}
