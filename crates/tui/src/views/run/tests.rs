//! Runs the window of a run on the terminal, by the keys a person presses and the grid they read.
//!
//! - [`script`]: every case every screen of a run runs.
//! - [`states`]: the states the engine leaves a run at, whole.
//! - [`reading`]: what stays under the eyes of a person while the run goes on.
//! - [`answering`]: what a person has to have seen before a key signs.
//! - [`keys`]: that the row of keys and `?` say what each key does.
//! - [`leeway`]: how far the run goes by itself, where a person says yes to its plan.
//! - [`models`]: the model a stopped run goes on with, and the picker it is chosen in.
//! - [`relay`]: another model in the row of a step.
//! - [`usage_pictures`]: what the run used and what limits it, as a terminal paints it.
//! - [`visits`]: a step the run came back to, with its earlier visits inside.
//!
//! [`Seen`] is the grid in the parts a person tells apart. It is read by the lines and the frames
//! that divide them, so a part that is not where it should be is not found. A [`Terminal`] is
//! somebody at one: they press and read, and what a scroll away holds they read in a copy of the
//! app, which leaves their own as it was. [`recorded::Watched`] is that person with one of the
//! runs the engine recorded, and a daemon that answers what the window reads.

use std::fmt::Debug;

use ratatui::backend::TestBackend;
use ratatui::layout::Position;
use ratatui::Terminal as Drawn;
use serde_json::{json, Value};
use surco_tty::{KeyCode, KeyEvent, KeyModifiers};
use yunta_domain::document::Part;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::views::DaemonStatusView;

use crate::state::run::laid::Stop;
use crate::state::run::{Keyboard, RunScreen};
use crate::state::TuiApp;
use crate::theme::TuiTheme;
use crate::views::render_frame;
use crate::views::tests::painted::{Grid, PaintedPicker, PaintedPopup};

mod answering;
mod keys;
mod leeway;
mod models;
mod plans;
mod reading;
mod recorded;
mod relay;
mod script;
mod states;
mod usage_pictures;
mod visits;

/// The grid most people have.
const WIDE: (u16, u16) = (110, 34);

/// The smallest terminal the window paints on.
const SMALL: (u16, u16) = (60, 24);

/// The most rows of a terminal that shows at once what a scroll away holds.
const TALL: u16 = 400;

/// The rows of a terminal where no list of models scrolls.
const PICKER_ROWS: u16 = 120;

/// The first column a frame over the window starts at: one past the frame of the box.
const PICKER_EDGE: usize = 2;

/// The most keys that go to one place: more than any window here has to stop at, with the most a
/// drawing may hold in it.
const MOST_KEYS: usize = 400;

/// Whether `stop` is the title of a step on the card of a plan.
fn is_a_step(stop: &Stop) -> bool {
    matches!(stop, Stop::PlanPlace { place, .. } if matches!(place.part, Part::Step { .. }))
}

/// What keeps a step from holding.
type Outcome = Result<(), String>;

fn same<T: PartialEq + Debug>(seen: &T, stated: &T) -> Outcome {
    if seen == stated {
        Ok(())
    } else {
        Err(format!("the screen has {seen:?}"))
    }
}

/// `words` as they compare whatever rows they were broken in: with no space, no frame, no line
/// along what another model says and no backtick, in the glyphs of `theme`.
fn squash(words: &str, theme: &TuiTheme) -> String {
    let words = theme.words(words);
    let kept = words
        .chars()
        .filter(|letter| !letter.is_whitespace() && !"`│┌┐└┘─|+┆:".contains(*letter));
    kept.collect()
}

/// The grid a person sees, and where they are in it.
struct Seen {
    rows: Vec<String>,
    /// Where the text cursor is, while they write.
    cursor: Option<Position>,
    /// The words the keys are on.
    lit: String,
    /// The row of the line under the header.
    line: usize,
    theme: TuiTheme,
}

impl Seen {
    fn of(drawn: &Drawn<TestBackend>, theme: &TuiTheme) -> Self {
        let backend = drawn.backend();
        let buffer = backend.buffer();
        let selected = theme.selected();
        let is_lit = |cell: &&ratatui::buffer::Cell| {
            let by_color = selected.bg.is_some_and(|color| cell.bg == color);
            let reversed = ratatui::style::Modifier::REVERSED;
            by_color || (selected.bg.is_none() && cell.modifier.contains(reversed))
        };
        let lit = buffer.content().iter().filter(is_lit);
        let mut rows = crate::views::buffer_to_plain_lines(buffer);
        rows.iter_mut()
            .for_each(|row| row.truncate(row.trim_end().len()));
        // The parts of the card that is read stand on the line once they left the thread, and the
        // one that is read is underlined.
        let whole = theme.border_set().horizontal_top.repeat(8);
        let width = usize::from(buffer.area.width).max(1);
        let mut cells = buffer.content().chunks(width);
        let is_line = |row: &String| {
            let underlined = ratatui::style::Modifier::UNDERLINED;
            let mut cells = cells.next().into_iter().flatten();
            row.starts_with(&whole) || cells.any(|cell| cell.modifier.contains(underlined))
        };
        let line = rows.iter().position(is_line).unwrap_or(0);
        Self {
            rows,
            line,
            cursor: backend.cursor_visible().then(|| backend.cursor_position()),
            lit: lit.map(ratatui::buffer::Cell::symbol).collect(),
            theme: theme.clone(),
        }
    }

    /// The rows of the frame of the box, from its top to its bottom.
    fn frame(&self) -> Option<std::ops::Range<usize>> {
        let set = self.theme.border_set();
        let starts = |at: usize, corner: &str| {
            let row = self.rows.get(at).map_or("", |row| row.trim_start());
            row.starts_with(corner)
        };
        let bottom = (0..self.rows.len()).rfind(|at| starts(*at, set.bottom_left))?;
        let top = (0..bottom).rfind(|at| starts(*at, set.top_left))?;
        Some(top..bottom + 1)
    }

    fn joined(&self, rows: std::ops::Range<usize>) -> String {
        self.rows.get(rows).unwrap_or_default().join("\n")
    }

    /// The title, how the run stands and the rail.
    fn header(&self) -> String {
        self.joined(1..self.line)
    }

    /// The thread, or what is open over it.
    fn thread(&self) -> String {
        let end = self.frame().map_or(self.rows.len(), |frame| frame.start);
        self.joined(self.line..end)
    }

    /// The box, with its frame.
    fn the_box(&self) -> String {
        self.frame()
            .map(|rows| self.joined(rows))
            .unwrap_or_default()
    }

    /// What stands between the box and the keys.
    fn over_the_keys(&self) -> String {
        let last = self.rows.len().saturating_sub(1);
        let from = self.frame().map_or(self.line + 1, |frame| frame.end);
        self.joined(from.min(last)..last)
    }

    fn keys(&self) -> &str {
        self.rows.last().map_or("", String::as_str)
    }

    fn grid(&self) -> String {
        self.rows.join("\n")
    }

    /// Whether `part` of the grid says `words`.
    fn says(&self, part: &str, words: &str) -> Outcome {
        let there = squash(part, &self.theme).contains(&squash(words, &self.theme));
        there
            .then_some(())
            .ok_or_else(|| format!("it does not say {words:?} in:\n{part}"))
    }

    /// Whether `part` of the grid says each of `words`, wherever it is.
    fn says_each(&self, part: &str, words: impl IntoIterator<Item = String>) -> Outcome {
        let held = squash(part, &self.theme);
        let mut words = words.into_iter();
        match words.find(|words| !held.contains(&squash(words, &self.theme))) {
            Some(words) => Err(format!("it does not say {words:?} in:\n{part}")),
            None => Ok(()),
        }
    }

    /// Whether `part` says all of `words`, one after another.
    fn says_in_order<'a>(&self, part: &str, words: impl IntoIterator<Item = &'a str>) -> Outcome {
        let held = squash(part, &self.theme);
        let mut rest = held.as_str();
        for words in words {
            let sought = squash(words, &self.theme);
            let at = rest.find(&sought);
            let at = at.ok_or_else(|| format!("it does not say {words:?} there, in:\n{part}"))?;
            rest = rest.get(at + sought.len()..).unwrap_or_default();
        }
        Ok(())
    }
}

/// What a person can be asked to go to in the run's column or in the side chat.
type Sought<'a> = &'a dyn Fn(&Stop) -> bool;

/// Somebody at a terminal with a run on it. What the keys send is left for whoever holds it.
#[derive(Clone)]
struct Terminal {
    app: TuiApp,
    size: (u16, u16),
    theme: TuiTheme,
}

impl Terminal {
    fn screen(&self) -> Result<&RunScreen, String> {
        let shown = self.app.run_screens.shown();
        shown.ok_or_else(|| "no window of a run is on display".to_string())
    }

    /// Paints the window, which is what the next key acts on.
    fn paint(&mut self) -> Drawn<TestBackend> {
        let backend = TestBackend::new(self.size.0, self.size.1);
        let mut drawn = Drawn::new(backend).expect("a test terminal opens");
        let (app, theme) = (&mut self.app, &self.theme);
        drawn
            .draw(|frame| render_frame(frame, app, theme))
            .expect("a test terminal draws");
        drawn
    }

    fn look(&mut self) -> Seen {
        let drawn = self.paint();
        Seen::of(&drawn, &self.theme)
    }

    /// The picker of models open on the window, as a person reads it.
    fn models(&self) -> Option<PaintedPicker> {
        let mut other = self.clone();
        let drawn = other.paint();
        let grid = Grid {
            buffer: drawn.backend().buffer(),
            theme: &self.theme,
        };
        PaintedPicker::read(&grid, &PaintedPopup::read(&grid, PICKER_EDGE)?)
    }

    /// The same with room for all of its models.
    fn every_model(&self) -> Option<PaintedPicker> {
        let mut other = self.clone();
        other.size.1 = PICKER_ROWS;
        other.models()
    }

    /// Presses a key on the window as it is painted, and paints what came of it.
    fn key(&mut self, key: KeyEvent) -> Vec<crate::intent::Effect> {
        let outcome = self.app.handle_key(key, false);
        let _ = self.paint();
        outcome.effects
    }

    fn press(&mut self, code: KeyCode) -> Vec<crate::intent::Effect> {
        self.key(KeyEvent::plain(code))
    }

    /// The same terminal with as many rows as everything needs, which a person has a few of at a
    /// time. It is another one: nothing done there comes back.
    fn taller(&self) -> Self {
        let mut other = self.clone();
        other.size.1 = self.rows_it_needs();
        let _ = other.paint();
        other
    }

    /// The rows it has and those of everything that scrolls in it, as it was last painted.
    fn rows_it_needs(&self) -> u16 {
        let Ok(screen) = self.screen() else {
            return TALL;
        };
        let laid = &screen.laid;
        let evidence = screen.sheet.items.iter().map(|item| item.rows.len());
        let scrolls = [&laid.thread, &laid.chat, &laid.above_text];
        let scrolls = scrolls.map(|pane| pane.roll.rows());
        let rows = scrolls.into_iter().chain(evidence).sum::<usize>();
        let rows = u16::try_from(rows).unwrap_or(TALL);
        rows.saturating_add(self.size.1).min(TALL)
    }

    /// The same terminal with nothing open over the thread or the box.
    fn uncovered(&self) -> Self {
        let mut other = self.clone();
        // Esc takes a search back before it closes the picker.
        for _ in 0..2 {
            if other.screen().is_ok_and(|screen| screen.models().is_some()) {
                other.press(KeyCode::Esc);
            }
        }
        for _ in 0..MOST_KEYS {
            let Ok(screen) = other.screen() else {
                break;
            };
            let beside = screen.evidence.is_some()
                || screen.window.side_chat_is_open()
                || screen.usage_card().is_some();
            if !beside {
                break;
            }
            let confirming = screen.confirmation().is_some();
            if confirming && screen.keyboard == Keyboard::Run {
                break;
            }
            other.press(KeyCode::Esc);
        }
        other
    }

    /// The run's column as it is, and with everything in it on display.
    fn the_run(&self) -> (Seen, Seen) {
        let mut here = self.uncovered();
        let whole = here.taller().look();
        (here.look(), whole)
    }
}

const fn ctrl(letter: char) -> KeyEvent {
    KeyEvent {
        modifiers: KeyModifiers::CONTROL,
        ..KeyEvent::plain(KeyCode::Char(letter))
    }
}

fn value<T: serde::Serialize>(answer: T) -> Value {
    serde_json::to_value(answer).expect("an answer of the daemon serializes")
}

fn refusal(code: ErrorCode, fix: &str) -> ProtocolError {
    ProtocolError::new(code, None, fix)
}

/// How the daemon says it is, and why it takes no work when it does not.
fn daemon(maintenance_reason: Option<String>) -> DaemonStatusView {
    let answered = json!({
        "version": "0",
        "uptime_secs": 1,
        "sandbox_backend": "seatbelt",
        "live_runs": 1,
        "waiting_runs": 0,
        "socket_path": "/tmp/yunta.sock",
        "maintenance_reason": maintenance_reason,
    });
    serde_json::from_value(answered).expect("the status of a daemon reads")
}
