//! Reads back what a frame painted, for the tests that run a script on the terminal: the cells
//! and how they are painted ([`Grid`]), the list open over a screen ([`PaintedPopup`]) and the
//! model picker in one ([`PaintedPicker`]), in the words the scripts state it. [`PressesPicker`]
//! takes the steps every picker shares, as the keys a person presses on it.
//!
//! Without optimization a frame costs far more than the keys, and most steps look at one screen
//! more than once. So [`Watched`] keeps what was read of each size until the terminal changes.
//!
//! The themes read here have no color, so a mark that color alone tells is one a test does not
//! see.

use std::fmt::Debug;
use std::ops::{Deref, DerefMut, Range};

use ratatui::backend::TestBackend;
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::Position;
use ratatui::style::Modifier;
use ratatui::Terminal;
use surco_term::GlyphSet;
use surco_tty::{KeyCode, KeyEvent, KeyModifiers};
use yunta_testkit::model_picker::{ShownDock, ShownFold, ShownList, ShownRow, ShownSection, Step};

use crate::state::new_run::PICKER_SIDE;
use crate::state::TuiApp;
use crate::theme::TuiTheme;
use crate::views::render_frame;

/// What keeps a step of a script from holding.
pub(in crate::views) type Outcome = Result<(), String>;

pub(in crate::views) fn same<T: PartialEq + Debug>(seen: &T, stated: &T) -> Outcome {
    if seen == stated {
        Ok(())
    } else {
        Err(format!("the screen has {seen:?}"))
    }
}

/// The rows of the models that stay in view between the search and the dock.
const LEAST_MODELS: usize = 4;

/// The most keys a step presses to reach a place, more than any screen or list of a script has.
pub(in crate::views) const MOST_KEYS: usize = 40;

/// A terminal, and what a test read of it since it last changed. Reaching it to change it forgets
/// what was read.
#[derive(Clone)]
pub(in crate::views) struct Watched<P> {
    app: TuiApp,
    /// By the size of the grid it was read from.
    read: Vec<((u16, u16), P)>,
}

impl<P> Deref for Watched<P> {
    type Target = TuiApp;

    fn deref(&self) -> &TuiApp {
        &self.app
    }
}

impl<P> DerefMut for Watched<P> {
    fn deref_mut(&mut self) -> &mut TuiApp {
        self.read.clear();
        &mut self.app
    }
}

impl<P: Clone> Watched<P> {
    pub(in crate::views) const fn new(app: TuiApp) -> Self {
        Self {
            app,
            read: Vec::new(),
        }
    }

    /// What `read` makes of the grid of `size`, given where its text cursor is.
    pub(in crate::views) fn paint(
        &mut self,
        size: (u16, u16),
        theme: &TuiTheme,
        read: impl FnOnce(&Grid<'_>, Option<Position>) -> P,
    ) -> P {
        if let Some((_, seen)) = self.read.iter().find(|(at, _)| *at == size) {
            return seen.clone();
        }
        let backend = TestBackend::new(size.0, size.1);
        let mut terminal = Terminal::new(backend).expect("a test terminal opens");
        terminal
            .draw(|frame| render_frame(frame, &mut self.app, theme))
            .expect("a test terminal draws");
        let backend = terminal.backend();
        let cursor = backend.cursor_visible().then(|| backend.cursor_position());
        let grid = Grid {
            buffer: backend.buffer(),
            theme,
        };
        if theme.glyphs == GlyphSet::Ascii {
            let symbols = grid.buffer.content().iter().map(Cell::symbol);
            let rich: Vec<&str> = symbols.filter(|symbol| !symbol.is_ascii()).collect();
            assert!(rich.is_empty(), "a plain terminal is given {rich:?}");
        }
        let seen = read(&grid, cursor);
        self.read.push((size, seen.clone()));
        seen
    }
}

/// How a run of cells is painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::views) enum Ink {
    Body,
    Muted,
    Warning,
    Selected,
}

pub(in crate::views) struct Grid<'a> {
    pub(in crate::views) buffer: &'a Buffer,
    pub(in crate::views) theme: &'a TuiTheme,
}

impl Grid<'_> {
    pub(in crate::views) fn cell(&self, x: usize, y: usize) -> Option<&Cell> {
        self.buffer
            .cell((u16::try_from(x).ok()?, u16::try_from(y).ok()?))
    }

    pub(in crate::views) fn text(&self, y: usize, columns: Range<usize>) -> String {
        let cells = columns.filter_map(|x| self.cell(x, y));
        cells.map(Cell::symbol).collect()
    }

    pub(in crate::views) fn ink(&self, x: usize, y: usize) -> Ink {
        let modifier = self
            .cell(x, y)
            .map_or(Modifier::empty(), |cell| cell.modifier);
        if modifier.contains(Modifier::REVERSED) {
            Ink::Selected
        } else if modifier.contains(Modifier::BOLD) {
            Ink::Warning
        } else if modifier.contains(Modifier::DIM) {
            Ink::Muted
        } else {
            Ink::Body
        }
    }

    /// Whether the cell has the underline of what a person changed or can take.
    pub(in crate::views) fn is_marked(&self, x: usize, y: usize) -> bool {
        let marked = |cell: &Cell| cell.modifier.contains(Modifier::UNDERLINED);
        self.cell(x, y).is_some_and(marked)
    }

    /// The words of `columns` in `y` that stand two cells or more apart, each with the column it
    /// starts at.
    pub(in crate::views) fn words(&self, y: usize, columns: Range<usize>) -> Vec<(usize, String)> {
        let mut words: Vec<(usize, String)> = Vec::new();
        let mut gap = 2;
        for x in columns {
            let symbol = self.cell(x, y).map_or(" ", Cell::symbol);
            if symbol == " " {
                gap += 1;
                continue;
            }
            match words.last_mut().filter(|_| gap < 2) {
                Some((_, word)) => {
                    word.push_str(&" ".repeat(gap));
                    word.push_str(symbol);
                }
                None => words.push((x, symbol.to_string())),
            }
            gap = 0;
        }
        words
    }

    /// `words` without the sign that says they open a list.
    pub(in crate::views) fn closed(&self, words: &str) -> String {
        let sign = format!(" {}", self.theme.opens_glyph());
        words.strip_suffix(&sign).unwrap_or(words).to_string()
    }
}

/// The list over a screen: the frame that starts past the edge of the screen's own.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::views) struct PaintedPopup {
    pub(in crate::views) heading: String,
    /// The rows between the lines that go across it.
    pub(in crate::views) parts: Vec<Range<usize>>,
    /// The cells inside it.
    pub(in crate::views) columns: Range<usize>,
    /// Whether its edges say of no line that it is left out.
    is_whole: bool,
}

impl PaintedPopup {
    /// The first frame with a heading whose left edge is at the column `edge` or past it, where
    /// the frame of the screen's own does not reach. A pane beside another is no list.
    pub(in crate::views) fn read(grid: &Grid<'_>, edge: usize) -> Option<Self> {
        let set = grid.theme.border_set();
        let area = grid.buffer.area;
        let (width, height) = (usize::from(area.width), usize::from(area.height));
        let is = |x: usize, y: usize, sign: &str| {
            let cell = grid.cell(x, y);
            cell.is_some_and(|cell| cell.symbol() == sign)
        };
        let cells = grid.buffer.content.iter().enumerate();
        let corners = cells.filter(|(_, cell)| cell.symbol() == set.top_left);
        let corners = corners.map(|(at, _)| (at % width, at / width));
        let beside = format!("{}{}", set.horizontal_top, set.top_right);
        let starts = |x: usize, y: usize| {
            let heading = grid.text(y, x + 1..x + 3);
            let is_pane = x > 1 && grid.text(y, x - 2..x) == beside;
            x >= edge.max(1) && heading.starts_with(' ') && heading.trim() != "" && !is_pane
        };
        // Without rich glyphs a corner is also the sign of something to add, which has no side
        // under it.
        let sides = |x: usize, y: usize| {
            let below = (y + 1..height).find(|y| !is(x, *y, set.vertical_left))?;
            let has_side = below > y + 1 && is(x, below, set.bottom_left);
            has_side.then_some(below)
        };
        let mut frames = corners.filter(|(x, y)| starts(*x, *y));
        let (left, top, bottom) = frames.find_map(|(x, y)| Some((x, y, sides(x, y)?)))?;
        let right = (left + 1..width).find(|x| is(*x, top, set.top_right))?;
        let heading = grid.text(top, left + 1..right);
        let heading = heading.split(set.horizontal_top).next();
        let columns = left + PICKER_SIDE..right + 1 - PICKER_SIDE;
        let is_rule = |y: &usize| {
            let row = grid.text(*y, columns.clone());
            row.replace(set.horizontal_top, "").is_empty()
        };
        let mut parts = Vec::new();
        let mut from = top + 1;
        for y in (top + 1..bottom).filter(is_rule).chain([bottom]) {
            parts.push(from..y);
            from = y + 1;
        }
        Some(Self {
            heading: heading.unwrap_or_default().trim().to_string(),
            parts,
            columns,
            is_whole: ![top, bottom]
                .map(|y| grid.text(y, left..right))
                .concat()
                .contains(" more "),
        })
    }

    /// Every row inside it but the lines that go across.
    pub(in crate::views) fn rows(&self) -> impl Iterator<Item = usize> + '_ {
        self.parts.iter().cloned().flatten()
    }
}

/// The two ends of the last line of a picker, which may stand one under the other: how far a pick
/// reaches, and what is at the right of it.
pub(in crate::views) fn read_footer(
    grid: &Grid<'_>,
    rows: Range<usize>,
    columns: &Range<usize>,
) -> (String, String) {
    let words = rows.flat_map(|y| grid.words(y, columns.clone()));
    let mut words: Vec<String> = words.map(|(_, words)| words).collect();
    let right = words.pop().unwrap_or_default();
    (words.join(" "), right)
}

/// An open model picker as a person reads it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::views) struct PaintedPicker {
    pub(in crate::views) title: String,
    pub(in crate::views) goes_back: bool,
    /// The lines over the search.
    pub(in crate::views) head: Vec<String>,
    pub(in crate::views) search: Option<String>,
    pub(in crate::views) sections: Vec<ShownSection>,
    pub(in crate::views) no_match: Option<String>,
    /// How many rows of the list show.
    pub(in crate::views) list_rows: usize,
    /// Whether every row of the list does.
    is_whole: bool,
    /// Its levels as they are painted, in lower case.
    pub(in crate::views) dock: ShownDock,
    pub(in crate::views) follow_latest: Option<String>,
    /// The keys a rule writes.
    pub(in crate::views) yaml: String,
    pub(in crate::views) scope: String,
    pub(in crate::views) checked: String,
    /// The provider of the fold the keys are on.
    pub(in crate::views) on_fold: Option<String>,
    /// The provider and the label of the row with the sign of the keys, where they pick nothing.
    pub(in crate::views) on_row: Option<(String, String)>,
    /// The words of the action the keys are on.
    pub(in crate::views) on_action: Option<String>,
}

impl PaintedPicker {
    pub(in crate::views) fn read(grid: &Grid<'_>, popup: &PaintedPopup) -> Option<Self> {
        let [head, list, dock, footer] = popup.parts.as_slice() else {
            return None;
        };
        let columns = &popup.columns;
        let back = format!("{} ", grid.theme.back_glyph());
        let title = popup.heading.strip_prefix(&back);
        let mut seen = Self {
            title: title.unwrap_or(&popup.heading).to_string(),
            goes_back: title.is_some(),
            list_rows: list.len(),
            is_whole: popup.is_whole,
            ..Self::default()
        };
        for y in head.clone() {
            let row = grid.text(y, columns.clone()).trim_end().to_string();
            match row.strip_prefix("/ ") {
                Some(text) => seen.search = Some(text.to_string()),
                None => seen.head.push(row),
            }
        }
        seen.read_list(grid, list.clone(), columns);
        seen.read_dock(grid, dock.clone(), columns);
        let (scope, checked) = read_footer(grid, footer.clone(), columns);
        let looks = grid.words(footer.end - 1, columns.clone()).pop();
        let looks = looks.filter(|(x, _)| grid.ink(*x, footer.end - 1) == Ink::Selected);
        seen.on_action = seen.on_action.or(looks.map(|(_, words)| words));
        Some(Self {
            scope,
            checked,
            ..seen
        })
    }

    /// The models open inside a list, in `rows`: their search, and the providers under it.
    pub(in crate::views) fn read_in_list(
        grid: &Grid<'_>,
        mut rows: Range<usize>,
        columns: &Range<usize>,
    ) -> Option<Self> {
        let search = grid.text(rows.next()?, columns.clone());
        let mut seen = Self {
            search: Some(search.trim_end().strip_prefix("/ ")?.to_string()),
            ..Self::default()
        };
        let is_blank = |y: &usize| grid.text(*y, columns.clone()).trim().is_empty();
        let from = rows.clone().find(|y| !is_blank(y)).unwrap_or(rows.end);
        seen.read_list(grid, from..rows.end, columns);
        Some(seen)
    }

    /// The provider's name and the label of each model, from the top, with whether it is picked.
    pub(in crate::views) fn models(&self) -> Vec<(String, ShownRow)> {
        let sections = self.sections.iter();
        let rows = sections.flat_map(|section| {
            let older = section.older.iter().flat_map(|older| &older.rows);
            let rows = section.rows.iter().chain(older);
            rows.map(|row| (section.provider.clone(), row.clone()))
        });
        rows.collect()
    }

    pub(in crate::views) fn picked(&self) -> Option<(String, String)> {
        let mut rows = self.models().into_iter().filter(|(_, row)| row.picked);
        rows.next().map(|(provider, row)| (provider, row.label))
    }

    /// The tab on screen, the one in brackets over the search.
    pub(in crate::views) fn tab(&self) -> Option<String> {
        let (_, tab) = self.head.first()?.split_once('[')?;
        Some(tab.split_once(']')?.0.to_string())
    }

    fn read_list(&mut self, grid: &Grid<'_>, rows: Range<usize>, columns: &Range<usize>) {
        let theme = grid.theme;
        let mut starts = true;
        // The last line of a section, while it can be the one no key stops at: it steps back as a
        // model that cannot be picked does, and nothing under it says why.
        let mut steps_back = false;
        for y in rows {
            let row = grid.text(y, columns.clone()).trim_end().to_string();
            if row.is_empty() {
                self.take_refused(steps_back);
                (starts, steps_back) = (true, false);
                continue;
            }
            let mut words = grid.words(y, columns.clone()).into_iter();
            let (sign, rest) = {
                let mut letters = row.chars();
                (letters.next().unwrap_or(' '), letters.as_str().to_string())
            };
            let signed = |glyph: &str| glyph.starts_with(sign) && rest.starts_with(' ');
            if starts && row.starts_with("No model matches") {
                self.no_match = Some(row);
                continue;
            }
            if starts {
                starts = false;
                self.sections.push(ShownSection {
                    provider: words.next().map(|(_, name)| name).unwrap_or_default(),
                    status: words.next().map(|(_, status)| status),
                    ..ShownSection::default()
                });
                continue;
            }
            let Some(section) = self.sections.last_mut() else {
                // The words of an empty list that take a second row.
                if let Some(words) = &mut self.no_match {
                    words.push(' ');
                    words.push_str(&row);
                }
                continue;
            };
            let rows = match &mut section.older {
                Some(older) => &mut older.rows,
                None => &mut section.rows,
            };
            let is_on = signed(theme.cursor_glyph());
            let is_fold = rest.contains(" older version");
            if signed("+") || signed("-") || (is_on && is_fold) {
                if is_on {
                    self.on_fold = Some(section.provider.clone());
                }
                section.older = Some(ShownFold {
                    label: rest.trim().to_string(),
                    rows: Vec::new(),
                });
            } else if row.starts_with("    ") {
                steps_back = false;
                let said = rows.last_mut().map(|row| &mut row.forbidden);
                match said {
                    Some(Some(why)) => *why = format!("{why} {}", row.trim()),
                    Some(why) => *why = Some(row.trim().to_string()),
                    None => {}
                }
            } else if sign == ' ' || is_on || signed(theme.in_force_glyph()) {
                steps_back = grid.ink(columns.start + 2, y) == Ink::Muted;
                let mut words = grid.words(y, columns.start + 2..columns.end).into_iter();
                let label = words.next().map(|(_, label)| label).unwrap_or_default();
                if is_on {
                    self.on_row = Some((section.provider.clone(), label.clone()));
                }
                rows.push(ShownRow {
                    label,
                    tag: words.next().map(|(_, tag)| tag),
                    picked: signed(theme.in_force_glyph()),
                    forbidden: None,
                });
            } else {
                section.status = Some(row);
            }
        }
        self.take_refused(steps_back);
    }

    /// Takes the last line of the last section as what it says of the models it leaves out, when
    /// `is_last` says it is that one.
    fn take_refused(&mut self, is_last: bool) {
        let Some(section) = self.sections.last_mut().filter(|_| is_last) else {
            return;
        };
        let older = section.older.as_mut().map(|older| &mut older.rows);
        let last = older.unwrap_or(&mut section.rows).pop();
        section.refused = last.map(|row| row.label);
    }

    fn read_dock(&mut self, grid: &Grid<'_>, rows: Range<usize>, columns: &Range<usize>) {
        let row = |y: usize| grid.text(y, columns.clone()).trim_end().to_string();
        let takes = |x: usize, y: usize| grid.is_marked(x, y) || grid.ink(x, y) == Ink::Selected;
        let is_effort = |y: &usize| row(*y).starts_with("Effort");
        let is_yaml = |y: &usize| row(*y).starts_with("provider: ");
        let yaml = rows.clone().find(is_yaml).unwrap_or(rows.end);
        let effort = rows.clone().find(is_effort).unwrap_or(yaml);
        let of_yaml: Vec<String> = (yaml..rows.end).map(row).collect();
        self.yaml = of_yaml.join(" ").replace("  ", " ");

        let mut about = Vec::new();
        let mut note = Vec::new();
        for y in rows.start..effort {
            let words = row(y);
            if words.is_empty() {
                continue;
            }
            if takes(columns.start, y) {
                if grid.ink(columns.start, y) == Ink::Selected {
                    self.on_action = Some(words.clone());
                }
                self.follow_latest = Some(words);
            } else if grid.ink(columns.start, y) == Ink::Muted {
                note.push(words);
            } else {
                about.push(words);
            }
        }
        self.dock.about = about.join(" ");

        let mut levels = String::new();
        for y in effort..yaml {
            if y == effort {
                let beside = grid.words(y, columns.clone()).into_iter().nth(1);
                match beside {
                    Some((x, words)) if takes(x, y) => {
                        if grid.ink(x, y) == Ink::Selected {
                            self.on_action = Some(words.clone());
                        }
                        self.dock.action = Some(words);
                    }
                    Some((_, words)) => note.push(words),
                    None => {}
                }
            } else if grid.ink(columns.start, y) == Ink::Muted {
                note.push(row(y));
            } else {
                levels.push_str(&row(y));
                levels.push_str("  ");
            }
        }
        self.dock.note = (!note.is_empty()).then(|| note.join(" "));
        for level in levels
            .replace('[', "  [")
            .replace(']', "]  ")
            .split("  ")
            .map(str::trim)
            .filter(|level| !level.is_empty())
        {
            let in_force = level.strip_prefix('[').and_then(|at| at.strip_suffix(']'));
            let level = in_force.unwrap_or(level).to_string();
            if in_force.is_some() {
                self.dock.level = Some(level.clone());
            }
            self.dock.levels.push(level);
        }
    }
}

/// Whether the models `seen` lists are the `stated` ones.
pub(in crate::views) fn lists(
    seen: PaintedPicker,
    stated: &ShownList,
    theme: &TuiTheme,
) -> Outcome {
    let shown = ShownList {
        sections: seen.sections,
        no_match: seen.no_match,
    };
    let sections = stated.sections.iter();
    let no_match = stated.no_match.as_ref();
    let stated = ShownList {
        sections: sections.map(|each| in_text(each, theme)).collect(),
        no_match: no_match.map(|words| theme.words(words)),
    };
    same(&shown, &stated)
}

/// `section` as this terminal paints it.
fn in_text(section: &ShownSection, theme: &TuiTheme) -> ShownSection {
    let words = |words: &Option<String>| words.as_ref().map(|words| theme.words(words));
    let rows = |rows: &[ShownRow]| {
        let row = |row: &ShownRow| ShownRow {
            label: theme.words(&row.label),
            tag: words(&row.tag),
            picked: row.picked,
            forbidden: words(&row.forbidden),
        };
        rows.iter().map(row).collect()
    };
    ShownSection {
        provider: section.provider.clone(),
        status: words(&section.status),
        rows: rows(&section.rows),
        older: section.older.as_ref().map(|older| ShownFold {
            label: older.label.clone(),
            rows: rows(&older.rows),
        }),
        refused: words(&section.refused),
    }
}

/// `dock` as this terminal paints it: its levels in one line and in lower case.
pub(in crate::views) fn dock_in_text(dock: &ShownDock, theme: &TuiTheme) -> ShownDock {
    let words = |words: &Option<String>| words.as_ref().map(|words| theme.words(words));
    ShownDock {
        about: theme.words(&dock.about),
        levels: dock.levels.iter().map(|at| at.to_lowercase()).collect(),
        level: dock.level.as_ref().map(|level| level.to_lowercase()),
        note: words(&dock.note),
        action: words(&dock.action),
    }
}

/// The keys of an open model picker.
///
/// The arrows pick each model they pass, so [`Self::pick`] goes the short way from the one picked,
/// and [`Self::fold`] comes back to it from the fold.
pub(in crate::views) trait PressesPicker {
    /// Gives `key` to the terminal, and the daemon what it sends.
    fn give(&mut self, key: KeyEvent);

    fn press(&mut self, code: KeyCode) {
        self.give(KeyEvent::plain(code));
    }

    /// Writes `text` in the place of what the field with the keys holds.
    fn write(&mut self, text: &str) {
        self.give(KeyEvent {
            modifiers: KeyModifiers::CONTROL,
            ..KeyEvent::plain(KeyCode::Char('u'))
        });
        for letter in text.chars() {
            self.press(KeyCode::Char(letter));
        }
    }

    /// Whether the keys write in a text.
    fn is_writing(&mut self) -> bool;

    /// The open picker on the terminal's own grid.
    fn seen_picker(&mut self) -> Option<PaintedPicker>;

    /// The open picker on a grid of the same width where nothing scrolls.
    fn whole_picker(&mut self) -> Option<PaintedPicker>;

    /// The open models, all of them. What does not scroll is the same on the terminal's own grid,
    /// with enough of the list to choose from.
    fn models(&mut self) -> Result<PaintedPicker, String> {
        let closed = "the models are not open";
        let seen = self.seen_picker().ok_or(closed)?;
        if seen.is_whole {
            return Ok(seen);
        }
        let whole = self.whole_picker().ok_or(closed)?;
        let fixed = |models: &PaintedPicker| PaintedPicker {
            sections: Vec::new(),
            no_match: None,
            list_rows: 0,
            is_whole: false,
            on_fold: None,
            ..models.clone()
        };
        same(&fixed(&seen), &fixed(&whole))?;
        if seen.list_rows < LEAST_MODELS.min(whole.list_rows) {
            return Err(format!("only {} rows of the list show", seen.list_rows));
        }
        Ok(whole)
    }

    fn until(&mut self, key: KeyCode, there: impl Fn(&PaintedPicker) -> bool) -> Outcome {
        for _ in 0..MOST_KEYS {
            let seen = self.seen_picker().ok_or("the models are not open")?;
            if there(&seen) {
                return Ok(());
            }
            self.press(key);
        }
        Err(format!("{key:?} does not reach it"))
    }

    fn go_to_search(&mut self) -> Outcome {
        self.models()?;
        if !self.is_writing() {
            self.press(KeyCode::Char('/'));
        }
        same(&self.is_writing(), &true)
    }

    /// Puts the keys on the list, without the arrow that would pick the first match.
    fn leave_search(&mut self) -> Outcome {
        self.models()?;
        for _ in 0..MOST_KEYS {
            let on_action = self.models()?.on_action;
            if !self.is_writing() && on_action.is_none() {
                return Ok(());
            }
            self.press(KeyCode::BackTab);
        }
        Err("Shift+Tab does not leave the search".into())
    }

    fn pick(&mut self, provider: &str, model: &str) -> Outcome {
        self.leave_search()?;
        let seen = self.models()?;
        let rows = seen.models();
        let at = |wanted: &(String, String)| {
            let mut rows = rows.iter();
            rows.position(|(provider, row)| (provider, &row.label) == (&wanted.0, &wanted.1))
        };
        let wanted = (provider.to_string(), model.to_string());
        let to = at(&wanted).ok_or("the provider has no such row")?;
        // From a fold, the row above it is the last one of its provider that is not older.
        let above_fold = seen.on_fold.as_ref().map(|fold| {
            let sections = seen.sections.iter();
            let before = sections.take_while(|section| section.provider != *fold);
            let older = |section: &ShownSection| {
                let older = section.older.as_ref();
                older.map_or(0, |older| older.rows.len())
            };
            let rows: usize = before.map(|at| at.rows.len() + older(at)).sum();
            let mut folded = seen.sections.iter();
            let folded = folded.find(|section| section.provider == *fold);
            rows + folded.map_or(0, |section| section.rows.len())
        });
        let from = above_fold.or_else(|| seen.picked().as_ref().and_then(at));
        let key = if from.is_some_and(|from| from > to) {
            KeyCode::Up
        } else {
            KeyCode::Down
        };
        // Text used as it is written becomes a model with a name of its own.
        let is_text = model.starts_with("Use ");
        self.until(key, |seen| {
            let picked = seen.picked().filter(|_| seen.on_fold.is_none());
            let here = |(provider, _): &(String, String)| is_text && *provider == wanted.0;
            picked.as_ref() == Some(&wanted) || picked.as_ref().is_some_and(here)
        })
    }

    /// Presses `key` once for the next model, and again where it stops at a fold.
    fn step_model(&mut self, key: KeyCode, back: KeyCode) -> Outcome {
        self.leave_search()?;
        self.press(key);
        while let Some(fold) = self.models()?.on_fold {
            self.press(key);
            if self.models()?.on_fold == Some(fold) {
                self.press(back);
                break;
            }
        }
        Ok(())
    }

    fn fold(&mut self, provider: &str) -> Outcome {
        self.leave_search()?;
        let seen = self.models()?;
        let place = |name: &str| seen.sections.iter().position(|each| each.provider == name);
        let to = place(provider).ok_or("no such provider")?;
        let picked = seen.picked();
        let is_after = picked.as_ref().is_some_and(|(name, label)| {
            let section = seen.sections.get(to);
            let older = section.and_then(|section| section.older.as_ref());
            let mut older = older.into_iter().flat_map(|older| &older.rows);
            place(name) > Some(to) || (name == provider && older.any(|row| row.label == *label))
        });
        let key = if is_after { KeyCode::Up } else { KeyCode::Down };
        self.until(key, |seen| seen.on_fold.as_deref() == Some(provider))?;
        self.press(KeyCode::Enter);
        match picked {
            Some((provider, model)) => self.pick(&provider, &model),
            None => Ok(()),
        }
    }

    fn take_effort(&mut self, level: &str) -> Outcome {
        let level = level.to_lowercase();
        let dock = self.models()?.dock;
        let at = |level: &String| dock.levels.iter().position(|each| each == level);
        let to = at(&level).ok_or("the model has no such level")?;
        let from = dock.level.as_ref().and_then(at);
        let key = if from.is_some_and(|from| from > to) {
            KeyCode::Left
        } else {
            KeyCode::Right
        };
        self.until(key, |seen| seen.dock.level.as_ref() == Some(&level))
    }

    /// Takes a step of the pickers outside New run that is about the open picker alone. Gives
    /// whether it was one: the others are about the place that opened it.
    fn take_in_picker(&mut self, step: &Step, theme: &TuiTheme) -> Result<bool, String> {
        match step {
            Step::PickModel { provider, model } => self.pick(provider, &theme.words(model))?,
            Step::NextModel {} => self.step_model(KeyCode::Down, KeyCode::Up)?,
            Step::PreviousModel {} => self.step_model(KeyCode::Up, KeyCode::Down)?,
            Step::SearchModels { text } => {
                self.go_to_search()?;
                self.write(text);
            }
            Step::EnterInSearch {} => {
                self.go_to_search()?;
                self.press(KeyCode::Enter);
            }
            Step::FoldOlder { provider } => self.fold(provider)?,
            Step::TakeEffort { level } => self.take_effort(level)?,
            Step::RaiseEffort {} => self.press(KeyCode::Right),
            Step::LowerEffort {} => self.press(KeyCode::Left),
            Step::LookForModels {} => {
                self.leave_search()?;
                self.press(KeyCode::Char('r'));
            }
            Step::ModelsOpen { open } => same(&self.seen_picker().is_some(), open)?,
            Step::ModelsShow(stated) => lists(self.models()?, stated, theme)?,
            Step::PickedModelIs { provider, model } => {
                self.models()?;
                let picked = self.seen_picker().and_then(|models| models.picked());
                same(&picked, &Some((provider.clone(), model.clone())))?;
            }
            Step::DockShows(stated) => {
                same(&self.models()?.dock, &dock_in_text(stated, theme))?;
            }
            Step::ModelsFooterSays { scope, checked } => {
                let seen = self.models()?;
                let stated = (scope.clone(), theme.words(checked));
                same(&(seen.scope, seen.checked), &stated)?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Walks with `key` to the action that gives the model's own effort back, and takes it.
    fn take_own_effort(&mut self, key: KeyCode) -> Outcome {
        let own = self.models()?.dock.action.ok_or("nothing offers it")?;
        self.until(key, |seen| seen.on_action.as_ref() == Some(&own))?;
        self.press(KeyCode::Enter);
        Ok(())
    }
}
