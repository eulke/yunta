//! The window of a run: its header, its thread, the box under it, and what is open beside them.
//!
//! The parts know nothing of the screen. Each gives rows in a width ([`thread`], [`side_chat`],
//! [`evidence`]) or a box with what scrolls in it apart ([`writing_box`]), and this module gives
//! them their place, paints the cursor over them, and leaves in
//! [`Laid`] what it painted, which is what the keys act on.
//!
//! The run has one column, at most [`COLUMN`] cells wide. What opens stands at its right where
//! there is room and over it where there is not. With the keys in the run's column, only the
//! thread is covered, so a person writes with what they write about in sight.
//!
//! What the run uses is in its header at every moment, and [`usage_card`] opens under it with what
//! it is made of.
//!
//! Rows give way in one order when there are few: the title keeps one, the rail keeps the one
//! where the run is, and the box scrolls what explains and keeps its question, its text and its
//! buttons, so that the thread never has fewer than [`THREAD_ROWS`].

mod evidence;
mod pen;
mod plan;
mod record;
mod side_chat;
mod thread;
mod usage_card;
mod writing_box;

#[cfg(unix)]
#[cfg(test)]
mod tests;

use std::ops::Range;

use ratatui::layout::{Position as Cell, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;
use surco_tokens::Tone;
use yunta_domain::mark::Marked;
use yunta_render::mark::tone_of;
use yunta_render::run_window::{Header, RESUME_FROM_CHECKPOINT};

use self::evidence::Around;
use self::pen::{Pen, RowInk, SIDES_GAP};
use self::plan::words::APART;
use self::writing_box::{line_tone, Desk};
use super::model_picker::{self, Extras};
use super::popup::paint_with_keys;
use super::rail::rail_around_now;
use super::{cell_at, error_summary_rows, render_key_bar, usage};
use crate::geometry::display_width;
use crate::state::model_picker::as_open;
use crate::state::run::evidence::Sheet;
use crate::state::run::keys::Key;
use crate::state::run::laid::{Laid, Pane, PieceId, Position, Roll, Row, Spot, Stop};
use crate::state::run::plan::indexed;
use crate::state::run::{Keyboard, Landing, RunScreen};
use crate::state::TuiApp;
use crate::theme::TuiTheme;

/// The widest a column of words is: a longer line loses the eye on its way back.
const COLUMN: u16 = 100;

/// The fewest rows of the thread: a card's title with a row or two of what it says.
const THREAD_ROWS: u16 = 6;

/// From this width on, what opens stands beside the thread.
const BESIDE_FROM: u16 = 120;

/// From this width on, the evidence and the side chat both stand beside it.
const BOTH_BESIDE_FROM: u16 = 160;

/// The side chat reads as a column of short lines, and never takes the thread's place.
const CHAT_CELLS: Range<u16> = 44..61;

/// The part of the screen the side chat takes, in hundredths.
const CHAT_PART: u16 = 31;

/// The rows from which a title and a rail that need more than one have them.
const ROOMY_ROWS: u16 = 30;

/// The cells of the bar in the header: enough to tell the parts of a run apart, and far from the
/// width of the words around it.
const HEADER_BAR: usize = 16;

/// The cells between what the run uses and what opens beside it, which are two things.
const HEADER_GAP: usize = 3;

/// The rows a long title takes where there is room.
const TITLE_ROWS: usize = 2;

/// The rows a long rail takes where there is room.
const RAIL_ROWS: usize = 3;

/// The rows of the text a person writes: enough to read a sentence back on a short terminal, and
/// not the whole box on a tall one.
const TEXT_ROWS: Range<usize> = 2..11;

/// The rows what could not be done takes at most over the keys.
const MESSAGE_ROWS: usize = 3;

/// The rows of a list that opens over the window.
const PICKER_ROWS: usize = 12;

/// The cells at each side of the words of the column. The first is where the cursor stands.
const SIDE: u16 = 1;

pub(crate) fn render_run(frame: &mut Frame<'_>, area: Rect, app: &mut TuiApp, theme: &TuiTheme) {
    // The notice needs the focused field to tell which keys still work.
    let messages = Window::messages(area.width, app, theme);
    let Some(mut screen) = app.run_screens.take_shown() else {
        return;
    };
    Window {
        frame,
        theme,
        screen: &mut screen,
        pill: None,
        meter: None,
    }
    .paint(area, app, &messages);
    app.run_screens.put_back(screen);
}

struct Window<'a, 'b> {
    frame: &'a mut Frame<'b>,
    theme: &'a TuiTheme,
    screen: &'a mut RunScreen,
    /// Where the pill that says a model was painted, which its picker opens beside.
    pill: Option<Cell>,
    /// Where the meter of the run was painted, which its card opens under.
    meter: Option<Cell>,
}

/// The rows at the top of the run's column.
struct Top {
    rows: Vec<Row>,
    stops: Vec<Stop>,
    /// The row and the cell where the meter starts.
    meter: Option<(usize, usize)>,
}

struct Places {
    run: Rect,
    evidence: Option<Rect>,
    chat: Option<Rect>,
    /// The pane over the run's column.
    over: Option<Keyboard>,
}

impl Places {
    fn of(area: Rect, evidence: bool, chat: bool, keys: Keyboard) -> Self {
        let chat_cells = (area.width * CHAT_PART / 100).clamp(CHAT_CELLS.start, CHAT_CELLS.end - 1);
        let alone = Self {
            run: area,
            evidence: None,
            chat: None,
            over: None,
        };
        if area.width < BESIDE_FROM {
            let over = match keys {
                Keyboard::Chat if chat => Some(Keyboard::Chat),
                _ if evidence => Some(Keyboard::Evidence),
                _ => chat.then_some(Keyboard::Chat),
            };
            return Self { over, ..alone };
        }
        let mut places = alone;
        if chat {
            let (run, pane) = split(places.run, chat_cells);
            places.run = run;
            places.chat = Some(pane);
        }
        if evidence && (!chat || area.width >= BOTH_BESIDE_FROM) {
            let (run, pane) = split(places.run, places.run.width / 2);
            places.run = run;
            places.evidence = Some(pane);
        } else if evidence {
            places.over = Some(Keyboard::Evidence);
        }
        places
    }
}

/// `area` in two, the second one `cells` wide at the right.
fn split(area: Rect, cells: u16) -> (Rect, Rect) {
    let left = area.width.saturating_sub(cells);
    (
        Rect {
            width: left,
            ..area
        },
        Rect {
            x: area.x + left,
            width: area.width - left,
            ..area
        },
    )
}

/// The column of the run in the middle of `area`, or all of it on a narrow terminal.
fn centered(area: Rect) -> Rect {
    let width = area.width.min(COLUMN);
    Rect {
        x: area.x + (area.width - width) / 2,
        width,
        ..area
    }
}

fn rows_from(area: Rect, from: u16, rows: u16) -> Rect {
    let from = from.min(area.height);
    Rect {
        y: area.y + from,
        height: rows.min(area.height - from),
        ..area
    }
}

impl Window<'_, '_> {
    fn paint(&mut self, area: Rect, app: &TuiApp, messages: &[Row]) {
        self.strip(rows_from(area, 0, 1), app);
        let below = u16::try_from(messages.len()).unwrap_or(0) + 1;
        let body = rows_from(area, 1, area.height.saturating_sub(1 + below));
        let evidence = self.screen.evidence.is_some();
        let chat = self.screen.window.side_chat_is_open();
        let places = Places::of(body, evidence, chat, self.screen.keyboard);
        let mut laid = Laid {
            covers: places.over,
            ..Laid::default()
        };
        self.column(places.run, places.over, app, &mut laid);
        if let Some(pane) = places.evidence {
            self.evidence(pane, true, app);
        }
        if let Some(pane) = places.chat {
            self.chat(pane, true, &mut laid);
        }
        for (at, row) in messages.iter().enumerate() {
            let at = u16::try_from(at).unwrap_or(u16::MAX);
            let place = rows_from(area, 1 + body.height + at, 1);
            self.row(place, row, None);
            laid.desk
                .extend(row.spots.iter().map(|spot| spot.stop.clone()));
        }
        self.screen.laid = laid;
        self.screen.keeps_in_view = false;
        self.keys(rows_from(area, area.height.saturating_sub(1), 1));
        if self.screen.picking.is_some() {
            self.list(body);
        }
        self.models(area, app);
        self.usage_card(body);
    }

    /// Paints `row` in `area`, a cell in from its start. That first cell has the sign of what the
    /// cursor is on, and in a row with several things to press the sign is beside the one.
    fn row(&mut self, area: Rect, row: &Row, sign: Option<Span<'static>>) {
        let words = Rect {
            x: area.x + SIDE.min(area.width),
            width: area.width.saturating_sub(SIDE),
            ..area
        };
        if words.height == 0 {
            return;
        }
        self.frame
            .render_widget(Paragraph::new(row.line.clone()), words);
        let pill = row.spots.iter().find(|spot| spot.stop == Stop::Model);
        self.pill = (pill.map(|pill| cell_at(words, pill.column, 0))).or(self.pill);
        let on = self.cursor();
        let spot = on.and_then(|on| row.spots.iter().find(|spot| spot.stop == on));
        let starts = spot.is_some_and(|spot| !spot.goes_on);
        let mut signed_at = area.x;
        if let Some(spot) = spot {
            let place = words_of(area, spot);
            // The words keep their own color, which can say something.
            let selected = self.theme.selected();
            let style = Style {
                fg: None,
                ..selected
            };
            self.frame.buffer_mut().set_style(place, style);
            let before = place.x.saturating_sub(1);
            let is_free = |cell: &ratatui::buffer::Cell| cell.symbol() == " ";
            let held = self.frame.buffer_mut().cell((before, words.y));
            if row.spots.len() > 1 && held.is_some_and(is_free) {
                signed_at = before;
            }
        }
        let cursor = Span::styled(self.theme.cursor_glyph(), self.theme.border(true));
        // Words of several rows have the sign where they start.
        if let Some(sign) = starts.then_some(cursor).or(sign) {
            let place = Rect {
                x: signed_at,
                width: SIDE.min(area.width),
                height: 1,
                ..area
            };
            self.frame.render_widget(Paragraph::new(sign), place);
        }
    }

    /// What the cursor is on, where the keys are. A field being written has the text cursor.
    fn cursor(&self) -> Option<Stop> {
        let screen = &*self.screen;
        if screen.picking.is_some() || screen.field().is_some() {
            return None;
        }
        match screen.keyboard {
            Keyboard::Run => screen.on.clone(),
            Keyboard::Evidence => None,
            Keyboard::Chat => Some(screen.chat_on.clone()),
        }
    }

    // Around the window.

    /// Where the person is, and how the terminal stands with the daemon.
    fn strip(&mut self, area: Rect, app: &TuiApp) {
        let theme = self.theme;
        let pen = Pen {
            theme,
            cells: usize::from(area.width.saturating_sub(2 * SIDE)),
        };
        let path = format!(" / {} / {}", app.run_origin(), self.screen.id.short_id());
        let left = pen
            .row()
            .say("yunta", theme.primary())
            .say(path, theme.body());
        let (words, tone) = if !app.connection.connected {
            ("Offline", Tone::Danger)
        } else if app.is_in_maintenance() {
            ("Maintenance", Tone::Warning)
        } else if app.connection.resyncing {
            ("Resyncing", Tone::Warning)
        } else {
            ("Connected", Tone::Muted)
        };
        let right = pen.row().say(words, theme.tone(tone));
        self.frame
            .render_widget(Block::default().style(theme.subtle()), area);
        let row = pen.between(left, right);
        self.row(area, &row, None);
    }

    /// What stands in the way of the person, over the row of keys: the link, a run that could not
    /// be read, a worker that is gone, and what came of what they last did.
    fn messages(width: u16, app: &TuiApp, theme: &TuiTheme) -> Vec<Row> {
        let Some(screen) = app.run_screens.shown() else {
            return Vec::new();
        };
        let pen = Pen {
            theme,
            cells: usize::from(width.saturating_sub(2 * SIDE)),
        };
        let mut rows: Vec<Row> = Vec::new();
        if let Some(error) = error_summary_rows(app, pen.cells) {
            rows.extend(
                error
                    .into_iter()
                    .map(|text| Row::plain(Line::styled(text, theme.tone(Tone::Danger)))),
            );
        }
        let header = screen.header();
        let confirming = screen.confirmation().is_some();
        let in_the_thread = thread::why_there_is_none(screen);
        if let Some(header) = &header {
            for line in header
                .lines
                .iter()
                .filter(|line| !in_the_thread.contains(line))
            {
                rows.extend(pen::rows(
                    pen.prose(&line.text, theme.tone(line_tone(line.tone))),
                ));
            }
            if header.offers_checkpoint && !confirming {
                let link = theme.tone(Tone::Accent);
                let row = pen
                    .row()
                    .stop(Stop::Checkpoint, RESUME_FROM_CHECKPOINT, link);
                rows.push(pen.end(row));
            }
        }
        let quiet = header.as_ref().is_none_or(|header| header.lines.is_empty());
        let says = [
            screen
                .says
                .as_ref()
                .map(|says| (says.clone(), Tone::Default)),
            app.notice
                .as_ref()
                .map(|notice| (notice.clone(), Tone::Default)),
            app.connection
                .stale_notice
                .as_ref()
                .filter(|_| quiet)
                .map(|stale| (stale.clone(), Tone::Warning)),
        ];
        for (says, tone) in says.into_iter().flatten() {
            rows.extend(pen::rows(pen.prose(&says, theme.tone(tone))));
        }
        rows.truncate(MESSAGE_ROWS);
        rows
    }

    /// The keys that work here, as many as fit. The way back and the one that lists them all are
    /// always there.
    fn keys(&mut self, area: Rect) {
        let theme = self.theme;
        let keys = self.screen.keys();
        let shown: Vec<(String, String)> = (keys.iter().filter(|key| key.in_row()))
            .map(|key: &Key| (theme.words(&key.keys), theme.words(&key.word)))
            .collect();
        let cells = |(key, word): &(String, String)| display_width(key) + display_width(word) + 3;
        let stays = |(key, _): &&(String, String)| key == "Esc" || key == "?";
        let kept: usize = shown.iter().filter(stays).map(cells).sum();
        let mut room = usize::from(area.width).saturating_sub(kept);
        let mut hints: Vec<(&str, &str)> = Vec::new();
        for hint in &shown {
            if !stays(&hint) {
                let left = room.checked_sub(cells(hint));
                // What comes after one that does not fit matters less than it.
                room = left.unwrap_or(0);
                if left.is_none() {
                    continue;
                }
            }
            hints.push((&hint.0, &hint.1));
        }
        render_key_bar(self.frame, area, "", &hints, theme);
    }

    /// The open picker of models, beside the pill that opened it, with its keys in the last row
    /// of `area`.
    fn models(&mut self, area: Rect, app: &TuiApp) {
        let (Some(pill), Some(models)) = (self.pill, self.screen.models()) else {
            return;
        };
        let (keys, open) = (&self.screen.model_keys, as_open(&models));
        let mut hints = model_picker::keys(keys, &open, self.theme);
        if !keys.writes(&open) {
            // The way back stays named where not all of them fit. The search says its own key.
            let search = hints.iter().position(|(key, _)| *key == "/");
            let search = search.map(|at| hints.remove(at));
            hints.push(("Esc", "close"));
            hints.extend(search);
            hints.push(("r", "look for new"));
        }
        let model = self.screen.writing().and_then(|writing| {
            writing
                .buttons
                .iter()
                .find_map(|button| button.model.as_ref())
        });
        let title = match model.filter(|model| model.icon.is_some()) {
            Some(model) => format!(
                "Model for {}",
                crate::theme::with_agent_profile_icon(model.role.as_str(), model.icon)
            ),
            None => "Model".to_string(),
        };
        let extras = Extras {
            title,
            ..Extras::default()
        };
        let width = model_picker::model_cells(usize::from(area.width));
        let popup = model_picker::popup(keys, &open, &models.footer, extras, width, self.theme);
        paint_with_keys(
            self.frame,
            app,
            popup,
            pill,
            area,
            ("MODEL", &hints),
            self.theme,
        );
    }

    /// The list a person picks from, over the box that opened it.
    fn list(&mut self, area: Rect) {
        let Some(picking) = &self.screen.picking else {
            return;
        };
        let theme = self.theme;
        let widest = picking.rows.iter().map(|row| display_width(row)).max();
        let cells = widest.unwrap_or(0).max(display_width(picking.title) + 2) + 5;
        let width = u16::try_from(cells).unwrap_or(u16::MAX).min(area.width);
        let fits = usize::from(area.height.saturating_sub(2)).clamp(1, PICKER_ROWS);
        let shown = picking.rows.len().min(fits);
        let first = (picking.at + 1).saturating_sub(shown);
        let height = u16::try_from(shown + 2).unwrap_or(u16::MAX);
        let place = Rect {
            x: area.x + SIDE,
            y: area.bottom().saturating_sub(height),
            width: width.min(area.width.saturating_sub(SIDE)),
            height,
        };
        let more = picking.rows.len() - shown;
        let mut frame = Block::default()
            .borders(Borders::ALL)
            .border_set(theme.border_set())
            .border_style(theme.border(true))
            .style(theme.overlay())
            .title(format!(" {} ", picking.title));
        if more > 0 {
            let of = format!(" {} of {} ", picking.at + 1, picking.rows.len());
            frame = frame.title_bottom(Line::from(of).right_aligned());
        }
        let inner = frame.inner(place);
        let pen = Pen {
            theme,
            cells: usize::from(inner.width.saturating_sub(2)),
        };
        let lines: Vec<Line<'static>> = (picking.rows.iter().enumerate())
            .skip(first)
            .take(shown)
            .map(|(at, row)| {
                let on = at == picking.at;
                let sign = if on { theme.cursor_glyph() } else { " " };
                let style = if on { theme.selected() } else { theme.body() };
                Line::styled(format!("{sign} {}", pen.short(row)), style)
            })
            .collect();
        self.frame.render_widget(Clear, place);
        self.frame.render_widget(frame, place);
        self.frame.render_widget(Paragraph::new(lines), inner);
    }

    // The run's column.

    fn column(&mut self, area: Rect, over: Option<Keyboard>, app: &TuiApp, laid: &mut Laid) {
        let column = centered(area);
        let pen = Pen {
            theme: self.theme,
            cells: usize::from(column.width.saturating_sub(2 * SIDE)),
        };
        let top = self.top(pen, area.height);
        laid.header = top.stops;
        for (at, row) in top.rows.iter().enumerate() {
            let at = u16::try_from(at).unwrap_or(u16::MAX);
            self.row(rows_from(column, at, 1), row, None);
        }
        self.meter = (top.meter).map(|(row, cell)| cell_at(column, cell + usize::from(SIDE), row));
        let above = u16::try_from(top.rows.len()).unwrap_or(u16::MAX);
        let line = rows_from(area, above, 1);
        let rest = rows_from(area, above + 1, area.height);

        // With the keys in it, what lies over the column takes the place of the box too.
        if let Some(over) = over.filter(|over| *over == self.screen.keyboard) {
            self.rule(line, "");
            // The box is where it was, and nothing in it is on screen.
            match over {
                Keyboard::Evidence => self.evidence(rest, false, app),
                _ => self.chat(rest, false, laid),
            }
            laid.text_cells = self.screen.laid.text_cells;
            return;
        }

        let most = rest.height.saturating_sub(THREAD_ROWS + 1);
        let text_rows = usize::from(most / 3).clamp(TEXT_ROWS.start, TEXT_ROWS.end - 1);
        let boxed = Pen {
            cells: usize::from(column.width),
            ..pen
        };
        laid.text_cells = boxed.narrower(writing_box::FRAME_CELLS).cells;
        let desk = writing_box::desk(self.screen, boxed, text_rows);
        let rows = |rows: usize| u16::try_from(rows).unwrap_or(u16::MAX);
        let height = rows(desk.rows()).min(most.max(rows(desk.stay())));
        let height = height.min(rest.height);
        let thread = rest.height - height;
        let place = rows_from(rest, 0, thread);
        match over {
            Some(Keyboard::Evidence) => {
                self.rule(line, "");
                self.evidence(place, false, app);
            }
            Some(_) => {
                self.rule(line, "");
                self.chat(place, false, laid);
            }
            None => self.thread(line, place, column, pen, laid),
        }
        let desk_place = Rect {
            y: rest.y + thread,
            height,
            ..column
        };
        self.desk(desk_place, desk, laid);
    }

    /// A thin line across `area`, with `says` near its right end.
    fn rule(&mut self, area: Rect, says: &str) {
        let theme = self.theme;
        let line = theme.border_set().horizontal_top;
        let width = usize::from(area.width);
        let cells = display_width(says);
        let words = if cells == 0 || cells + 4 > width {
            line.repeat(width)
        } else {
            let left = width - cells - 4;
            format!("{} {says} {}", line.repeat(left), line.repeat(2))
        };
        if area.height > 0 {
            let line = Line::styled(words, theme.border(false));
            self.frame.render_widget(Paragraph::new(line), area);
        }
    }

    fn top(&self, pen: Pen<'_>, height: u16) -> Top {
        let theme = self.theme;
        let roomy = height >= ROOMY_ROWS;
        let screen = &*self.screen;
        let mut top = Top {
            rows: Vec::new(),
            stops: Vec::new(),
            meter: None,
        };
        let Some(header) = screen.header() else {
            let title = format!("Run {}", screen.id.short_id());
            let title = pen.row().say(title, theme.primary());
            let says = if screen.says.is_none() {
                "Reading the run…"
            } else {
                ""
            };
            let says = pen.row().say(pen.clean(says), theme.muted());
            top.rows = vec![pen.end(title), pen.end(says)];
            return top;
        };
        let most = if roomy { TITLE_ROWS } else { 1 };
        let title = pen.bold(&header.title);
        if title.len() <= most {
            top.rows.extend(pen::rows(title));
        } else if roomy {
            // What is left of it goes in the last row, which is cut where it ends.
            let (first, rest) = title.split_at(most - 1);
            top.rows.extend(pen::rows(first.to_vec()));
            let rest: Vec<String> = rest.iter().map(ToString::to_string).collect();
            let rest = pen.row().say(rest.join(" "), theme.primary());
            top.rows.push(pen.end(rest));
        } else {
            let title = pen.row().say(pen.clean(&header.title), theme.primary());
            top.rows.push(pen.end(title));
        }
        let (standing, meter) = self.standing(pen, &header);
        top.meter = meter.map(|cell| (top.rows.len(), cell));
        top.rows.push(standing);

        let stops = screen.window.run().map(|run| run.route.stops.as_slice());
        let stops = stops.unwrap_or_default();
        let rows = if roomy { RAIL_ROWS } else { 1 };
        let (lines, places) = rail_around_now(stops, pen.cells, rows, theme);
        let mut rail = pen::rows(lines);
        for (at, place) in places {
            let node = stops.get(at).and_then(|stop| stop.node.clone());
            // A step the run did not come to yet has nowhere to go.
            let Some(node) = node.filter(|node| screen.window.entry_of(node).is_some()) else {
                continue;
            };
            let stop = Stop::Route(node);
            top.stops.push(stop.clone());
            if let Some(row) = rail.get_mut(place.row) {
                row.spots.push(Spot {
                    stop,
                    column: place.column,
                    cells: place.cells,
                    goes_on: false,
                });
            }
        }
        top.rows.extend(rail);
        top
    }

    /// How the run stands, when it needs the person, what it uses, and the two things that open
    /// from here. Gives back the cell where the meter starts.
    ///
    /// The amount is always whole. Where there is little room the bar goes first, then the names
    /// of what opens, and then the end of how the run stands.
    fn standing(&self, pen: Pen<'_>, header: &Header) -> (Row, Option<usize>) {
        let theme = self.theme;
        let tone = tone_of(header.standing.mark());
        let style = theme.tone(tone).patch(Style {
            add_modifier: theme.primary().add_modifier,
            ..Style::default()
        });
        let left = (pen.row())
            .say(&header.says, style)
            .gap(2)
            .say(pen.clean(&header.calm), theme.muted());
        let key = theme.tone(Tone::Accent).patch(Style {
            add_modifier: theme.primary().add_modifier,
            ..Style::default()
        });
        let named = |row: RowInk, letter: &str, words: &str| {
            let gap = if row.used == 0 { 0 } else { 2 };
            row.gap(gap)
                .say(letter, key)
                .gap(1)
                .say(words, theme.body())
        };
        let mut right = named(pen.row(), "r", "Record");
        if !self.screen.window.side_chat_is_open() {
            right = named(right, "a", "Side chat");
        }
        let Some(meter) = &header.meter else {
            // The row of keys says them too, so they are the first to go.
            let fits = left.used + right.used + SIDES_GAP <= pen.cells;
            return (
                pen.between(left, if fits { right } else { pen.row() }),
                None,
            );
        };
        let mut used = pen.row().all(usage::amount(meter, theme));
        let hints = right.used + HEADER_GAP;
        let taken = left.used + SIDES_GAP + used.used;
        let free = pen.cells.saturating_sub(taken + hints);
        let bar = usage::bar(meter, free.saturating_sub(1).min(HEADER_BAR), theme);
        if !bar.is_empty() {
            used = used.gap(1).all(bar);
        }
        if taken + hints <= pen.cells {
            used = used.gap(HEADER_GAP).then(right);
        }
        let starts = pen.cells.saturating_sub(used.used);
        (pen.between(left, used), Some(starts))
    }

    /// The card of the meter, under it.
    fn usage_card(&mut self, area: Rect) {
        let (Some(meter), Some(card)) = (self.meter, self.screen.usage_card()) else {
            return;
        };
        let popup = usage_card::popup(&card, usize::from(area.width), self.screen.now, self.theme);
        popup.paint(self.frame, meter, area, self.theme);
    }

    // What scrolls.

    /// The thread in `area`, under `line`, which says how much there is above it and holds the
    /// index of a card while the card's own one is out of sight.
    fn thread(&mut self, line: Rect, area: Rect, column: Rect, pen: Pen<'_>, laid: &mut Laid) {
        let mut memo = std::mem::take(&mut self.screen.memo);
        memo.begin(pen.look());
        let roll = thread::tell(self.screen, &mut memo, pen);
        memo.end();
        self.screen.memo = memo;

        let height = area.height.saturating_sub(1);
        let starts_at = self.screen.window.starts_at().map(str::to_string);
        let on = self
            .screen
            .on
            .clone()
            .filter(|_| self.screen.keyboard == Keyboard::Run);
        let mut pane = Pane {
            top: 0,
            height: usize::from(height),
            roll,
        };
        pane.top = (self.screen.position).top(&pane.roll, pane.height, starts_at.as_deref());
        let held = on.as_ref().and_then(|on| self.top_that_holds(&pane, on));
        if let Some(top) = held {
            self.screen.position = Position::at(&pane, top, &self.screen.position);
            pane.top = top;
        }
        if self.screen.keeps_in_view {
            let written = pane.roll.cursor().map(|(row, _)| row..row + 1);
            let rows = on.and_then(|on| pane.roll.rows_with(&on)).or(written);
            if let Some(top) = rows.and_then(|rows| top_that_shows(&pane, &rows)) {
                self.screen.position = Position::at(&pane, top, &self.screen.position);
                pane.top = top;
            }
        }
        let above = match pane.above() {
            0 => String::new(),
            rows => format!("{rows} more above"),
        };
        let part = self.screen.part_read(&pane);
        let part = part.map(|(entry, block)| (entry.to_string(), block.to_string()));
        let index = part.as_ref().and_then(|(entry, block)| {
            let own = pane.roll.row_of(&PieceId::part(entry, "index"))?;
            (own < pane.top).then(|| self.index(pen, entry, block))
        });
        let from = usize::from(column.x - line.x);
        let taken = index.as_ref().map_or(0, |index| index.width() + from);
        let room = usize::from(line.width).saturating_sub(taken);
        self.rule(
            line,
            if display_width(&above) + 4 > room {
                ""
            } else {
                &above
            },
        );
        if let Some(index) = index {
            // It takes the place of the line, for nothing to move when it comes.
            let place = Rect {
                x: column.x,
                width: u16::try_from(index.width())
                    .unwrap_or(u16::MAX)
                    .min(column.width),
                ..line
            };
            self.frame.render_widget(Clear, place);
            let canvas = Block::default().style(self.theme.canvas());
            self.frame.render_widget(canvas, place);
            self.frame.render_widget(Paragraph::new(index), place);
        }
        let place = Rect {
            x: column.x,
            width: column.width,
            ..rows_from(area, 0, height)
        };
        let marked = self.screen.mark.clone();
        let part = part.map(|(entry, block)| Stop::PlanPart { entry, block });
        self.pane(place, &pane, marked.as_ref(), part.as_ref());

        let below = pane.below();
        if below > 0 {
            let theme = self.theme;
            let new = match self.screen.position.unread(&pane) {
                0 => String::new(),
                new => format!(" · {new} new"),
            };
            let words = pen.clean(&format!("{below} more below{new} ·"));
            let row = (pen.row())
                .say(words, theme.muted())
                .gap(1)
                .say("G", theme.tone(Tone::Accent))
                .say(" goes to the end", theme.muted());
            let row = pen.end(row);
            let at = Rect {
                x: column.x,
                width: column.width,
                ..rows_from(area, height, 1)
            };
            self.row(at, &row, None);
        }
        laid.thread = pane;
    }

    /// The top of `pane` that leaves `on` where the person had it, when a card that puts its parts
    /// in another order, or says more over them, moved it from there. Nothing where they scrolled
    /// since, or where it was out of their sight.
    fn top_that_holds(&self, pane: &Pane, on: &Stop) -> Option<usize> {
        let before = &self.screen.laid.thread;
        let position = &self.screen.position;
        let scrolled = || position.top(&before.roll, before.height, None) != before.top;
        if position.follows() || scrolled() {
            return None;
        }
        let was = before.roll.row_with(on)?;
        let is = pane.roll.row_with(on)?;
        if !before.shown().contains(&was) || is.checked_sub(pane.top) == Some(was - before.top) {
            return None;
        }
        Some(is.saturating_sub(was - before.top).min(pane.last_top()))
    }

    /// The names of the parts of the card of `entry` in one line, with the one that is read
    /// marked. Where not all of them fit, the ones around it stay.
    fn index(&self, pen: Pen<'_>, entry: &str, read: &str) -> Line<'static> {
        let theme = self.theme;
        let mut plans = self.screen.plans();
        let Some(plan) = plans.find(|plan| plan.id == entry) else {
            return Line::default();
        };
        let names: Vec<(bool, String)> = indexed(plan.card)
            .map(|(block, name)| (block == read, pen.clean(name)))
            .collect();
        let at = names.iter().position(|(is_read, _)| *is_read);
        let shown = around(
            &names,
            at.unwrap_or(0),
            pen.cells.saturating_sub(2 * APART.len()),
        );
        let more = |more: bool| more.then(|| Span::styled(theme.ellipsis(), theme.muted()));
        let mut parts: Vec<Span<'static>> = more(shown.start > 0).into_iter().collect();
        let last = more(shown.end < names.len());
        for (is_read, name) in names.into_iter().skip(shown.start).take(shown.len()) {
            let style = if is_read {
                self.part_in_sight()
            } else {
                theme.muted()
            };
            parts.push(Span::styled(name, style));
        }
        parts.extend(last);
        let gap = || Span::raw(APART);
        let parts = parts.into_iter().flat_map(|part| [gap(), part]);
        let side = || std::iter::once(Span::raw(" "));
        Line::from_iter(side().chain(parts.skip(1)).chain(side()))
    }

    /// How the name of the part that is read stands out in an index, also without color.
    fn part_in_sight(&self) -> Style {
        self.theme.primary().add_modifier(Modifier::UNDERLINED)
    }

    /// The rows `pane` shows, in `area`, with the text cursor when it is in one. `marked` is where
    /// the person was just taken to, and `part` the name of the part of a card they read.
    fn pane(&mut self, area: Rect, pane: &Pane, marked: Option<&Landing>, part: Option<&Stop>) {
        let bar = Span::styled(self.theme.passage_bar(), self.theme.tone(Tone::Accent));
        let rows: Vec<(Row, bool)> = (pane.roll.shown(pane.top, pane.height))
            .map(|(piece, row)| {
                let is_marked = marked.is_some_and(|mark| mark.holds(&piece.id)) && !row.is_blank();
                (row.clone(), is_marked)
            })
            .collect();
        for (at, (row, is_marked)) in rows.iter().enumerate() {
            let at = u16::try_from(at).unwrap_or(u16::MAX);
            let sign = is_marked.then(|| bar.clone());
            let place = rows_from(area, at, 1);
            self.row(place, row, sign);
            let read = row.spots.iter().find(|spot| Some(&spot.stop) == part);
            if let Some(name) = read {
                let style = self.part_in_sight();
                let name = words_of(place, name);
                self.frame.buffer_mut().set_style(name, style);
            }
        }
        let shown = pane.shown();
        if let Some((row, cell)) = pane.roll.cursor().filter(|(row, _)| shown.contains(row)) {
            self.text_cursor(area, row - pane.top, cell);
        }
    }

    fn text_cursor(&mut self, area: Rect, row: usize, cell: usize) {
        let words = Rect {
            x: area.x + SIDE.min(area.width),
            width: area.width.saturating_sub(SIDE),
            ..area
        };
        if self.screen.picking.is_none() {
            self.frame.set_cursor_position(cell_at(words, cell, row));
        }
    }

    // The box.

    fn desk(&mut self, area: Rect, desk: Desk, laid: &mut Laid) {
        let Desk {
            title,
            corner,
            top,
            scrolls,
            stays,
            cursor,
            framed,
        } = desk;
        let writes = self.screen.keyboard == Keyboard::Run && self.screen.field().is_some();
        let inside = if framed {
            Rect {
                x: area.x + 1,
                y: area.y + 1,
                width: area.width.saturating_sub(2),
                height: area.height.saturating_sub(2),
            }
        } else {
            area
        };
        let count = |rows: usize| u16::try_from(rows).unwrap_or(u16::MAX);
        let under = count(stays.len()).min(inside.height);
        let over = count(top.len()).min(inside.height - under);
        let room = usize::from(inside.height - under - over);

        let pane = self.box_pane(scrolls, room);
        if framed {
            self.frame_of(area, title, corner.as_ref(), writes);
            if pane.roll.rows() > pane.height {
                self.more_of_the_box(area, &pane, laid);
            }
        }
        for (at, row) in top.iter().take(usize::from(over)).enumerate() {
            self.row(rows_from(inside, count(at), 1), row, None);
        }
        self.pane(rows_from(inside, over, count(room)), &pane, None, None);
        let bottom = rows_from(inside, inside.height - under, under);
        for (at, row) in stays.iter().enumerate() {
            self.row(rows_from(bottom, count(at), 1), row, None);
        }
        if let Some((row, cell)) = cursor.filter(|_| writes) {
            self.text_cursor(bottom, row, cell);
        }

        self.screen.saw(pane.top + pane.height);
        let stops = |rows: &[Row]| -> Vec<Stop> {
            let spots = rows.iter().flat_map(|row| &row.spots);
            spots.map(|spot| spot.stop.clone()).collect()
        };
        laid.question = corner.map(|corner| stops(&[corner])).unwrap_or_default();
        laid.question.extend(stops(&top));
        laid.desk.extend(stops(&stays));
        laid.above_text = pane;
    }

    /// What scrolls in the box, where the person left it or where the cursor needs it.
    fn box_pane(&mut self, roll: Roll, height: usize) -> Pane {
        let mut pane = Pane {
            top: 0,
            height,
            roll,
        };
        pane.top = self.screen.desk_top.min(pane.last_top());
        if self.screen.keeps_in_view && height > 0 {
            let on = self.screen.on.as_ref();
            if matches!(on, Some(Stop::Way(_))) {
                // Whoever chooses compares them, so as many as fit show, from their title on.
                let rows = pane.roll.rows_of_the_ways();
                pane.top = rows
                    .and_then(|rows| top_that_shows(&pane, &rows))
                    .unwrap_or(pane.top);
            }
            let written = pane.roll.cursor().map(|(row, _)| row..row + 1);
            let rows = written.or_else(|| on.and_then(|on| pane.roll.rows_with(on)));
            if let Some(top) = rows.and_then(|rows| top_that_shows(&pane, &rows)) {
                pane.top = top;
            }
        }
        self.screen.desk_top = pane.top;
        pane
    }

    fn frame_of(&mut self, area: Rect, title: Option<Row>, corner: Option<&Row>, writes: bool) {
        let theme = self.theme;
        let frame = Block::default()
            .borders(Borders::ALL)
            .border_set(theme.border_set())
            .border_style(theme.border(writes));
        self.frame.render_widget(frame, area);
        let on_the_frame = |spans: Vec<Span<'static>>| {
            let mut line = vec![Span::raw(" ")];
            line.extend(spans);
            line.push(Span::raw(" "));
            Line::from(line)
        };
        if let Some(title) = title {
            let line = on_the_frame(title.line.spans);
            let width = u16::try_from(line.width()).unwrap_or(u16::MAX);
            let place = Rect {
                x: area.x + 1,
                width: width.min(area.width.saturating_sub(2)),
                height: 1,
                ..area
            };
            self.frame.render_widget(Paragraph::new(line), place);
        }
        if let Some(corner) = corner {
            self.on_the_right(rows_from(area, 0, 1), corner);
        }
    }

    /// `row` near the right end of a side of the frame.
    fn on_the_right(&mut self, side: Rect, row: &Row) {
        let cells = u16::try_from(row.line.width()).unwrap_or(u16::MAX);
        // A cell for the cursor's sign and one before the frame goes on.
        let width = cells.saturating_add(2).min(side.width.saturating_sub(2));
        let place = Rect {
            x: side.right().saturating_sub(width + 2).max(side.x + 1),
            width,
            height: side.height.min(1),
            ..side
        };
        self.frame.render_widget(Clear, place);
        let canvas = Block::default().style(self.theme.canvas());
        self.frame.render_widget(canvas, place);
        self.row(place, row, None);
    }

    /// How much of what scrolls in the box is out of sight, on the bottom of its frame.
    fn more_of_the_box(&mut self, area: Rect, pane: &Pane, laid: &mut Laid) {
        let theme = self.theme;
        let pen = Pen {
            theme,
            cells: usize::from(area.width.saturating_sub(6)),
        };
        let words = match (pane.above(), pane.below()) {
            (0, below) => format!("{below} more below"),
            (above, 0) => format!("{above} more above"),
            (above, below) => format!("{above} more above, {below} below"),
        };
        let row = pen.row().stop(Stop::ReadOn, words, theme.muted());
        let row = pen.end(row);
        self.on_the_right(rows_from(area, area.height.saturating_sub(1), 1), &row);
        // A confirmation reads on by the key that signs it.
        if self.screen.confirmation().is_none() {
            laid.desk.insert(0, Stop::ReadOn);
        }
    }

    // What opens beside the thread.

    /// The frame of a pane: a line at its left when it is beside the thread, its name with how to
    /// close it, and a line under them. Gives back what is left for its rows: over the thread they
    /// start where the rows of the thread do.
    fn side(&mut self, area: Rect, beside: bool, has_keys: bool, name: Row) -> Rect {
        let theme = self.theme;
        let mut inside = area;
        if beside {
            let line = Block::default()
                .borders(Borders::LEFT)
                .border_set(theme.border_set())
                .border_style(theme.border(has_keys));
            inside = line.inner(area);
            self.frame.render_widget(line, area);
        }
        let column = if beside { inside } else { centered(inside) };
        self.row(rows_from(column, 0, 1), &name, None);
        self.rule(rows_from(inside, 1, 1), "");
        rows_from(column, 2, column.height)
    }

    /// The name of a pane, and at its right the key that closes it or that goes to it.
    fn name_of(&self, pen: Pen<'_>, name: &str, more: &str, key: &str, does: &str) -> Row {
        let theme = self.theme;
        let left = pen.row().all(pen.line(name, theme.primary()));
        let left = if more.is_empty() {
            left
        } else {
            left.gap(1).say(pen.clean(more), theme.muted())
        };
        let right = if key.is_empty() {
            pen.row()
        } else {
            let right = pen.row().say(key.to_string(), theme.tone(Tone::Accent));
            right.gap(1).say(does.to_string(), theme.body())
        };
        pen.between(left, right)
    }

    fn evidence(&mut self, area: Rect, beside: bool, app: &TuiApp) {
        let theme = self.theme;
        let has_keys = self.screen.keyboard == Keyboard::Evidence;
        let line = u16::from(beside);
        let width = area.width.saturating_sub(line).min(COLUMN);
        let pen = Pen {
            theme,
            cells: usize::from(width.saturating_sub(2 * SIDE)),
        };
        let all = self.screen.beside_the_evidence();
        let at = (self.screen.evidence.as_ref())
            .and_then(|open| all.iter().position(|about| *about == open.about));
        let of = match at {
            Some(at) if all.len() > 1 => format!("{} of {}", at + 1, all.len()),
            _ => String::new(),
        };
        let title = evidence::title(self.screen);
        let (key, does) = if has_keys || beside || self.screen.keyboard == Keyboard::Run {
            ("Esc", "Close")
        } else {
            ("", "")
        };
        let name = self.name_of(pen, &title, &of, key, does);
        let rows = self.side(area, beside, has_keys, name);

        let around = Around {
            graph: app.run_graphs.get(&self.screen.id),
        };
        let mut memo = std::mem::take(&mut self.screen.talk_memo);
        let sheet = evidence::sheet(self.screen, &mut memo, around, pen);
        self.screen.talk_memo = memo;
        self.sheet(rows, sheet, has_keys);
    }

    /// The rows of the evidence, with the item the keys are on in sight and the range marked.
    fn sheet(&mut self, area: Rect, mut sheet: Sheet, has_keys: bool) {
        let theme = self.theme;
        // The last row says how much there is, so it is there when there is more.
        let all: usize = sheet.items.iter().map(|item| item.rows.len()).sum();
        let fits = all <= usize::from(area.height);
        let height = area.height.saturating_sub(u16::from(!fits));
        sheet.height = usize::from(height);
        let Some(open) = &mut self.screen.evidence else {
            return;
        };
        if let Some(aim) = open.aim.as_ref().filter(|_| !open.arrived) {
            if let Some(at) = sheet.find(aim) {
                open.on = at;
                open.arrived = true;
                self.screen.keeps_in_view = true;
            }
        }
        let last = sheet.last();
        open.on = open.on.clamp(sheet.first(), last.max(sheet.first()));
        let mut starts = Vec::with_capacity(sheet.items.len());
        let mut total = 0;
        for item in sheet.items.iter() {
            starts.push(total);
            total += item.rows.len();
        }
        let lowest = total.saturating_sub(sheet.height);
        if self.screen.keeps_in_view {
            let start = starts.get(open.on).copied().unwrap_or(0);
            let rows = sheet.items.get(open.on).map_or(1, |item| item.rows.len());
            if open.on == sheet.first() {
                open.top = 0;
            } else if start < open.top {
                open.top = start;
            } else if start + rows > open.top + sheet.height {
                open.top = (start + rows).saturating_sub(sheet.height).min(start);
            }
        }
        open.top = open.top.min(lowest);
        let (top, on, range) = (open.top, open.on, open.range());
        let ranged = open.from.is_some();

        let first = starts
            .partition_point(|start| *start <= top)
            .saturating_sub(1);
        let mut skipped = top - starts.get(first).copied().unwrap_or(0);
        let mut at = 0_u16;
        for (index, item) in sheet.items.iter().enumerate().skip(first) {
            for (nth, line) in item
                .rows
                .iter()
                .enumerate()
                .skip(std::mem::take(&mut skipped))
            {
                if at >= height {
                    break;
                }
                let is_on = has_keys && index == on;
                let sign = if is_on && nth == 0 {
                    Some(theme.cursor_glyph())
                } else if is_on || (has_keys && ranged && range.contains(&index)) {
                    Some(theme.passage_bar())
                } else {
                    None
                };
                let sign = sign.map(|sign| Span::styled(sign, theme.border(true)));
                self.row(rows_from(area, at, 1), &Row::plain(line.clone()), sign);
                at += 1;
            }
        }
        if !fits {
            let below = total.saturating_sub(top + sheet.height);
            let words = match (top, below) {
                (0, below) => format!("{below} more below"),
                (above, 0) => format!("{above} more above"),
                (above, below) => format!("{above} more above, {below} below"),
            };
            let row = Row::plain(Line::styled(words, theme.muted()));
            self.row(rows_from(area, height, 1), &row, None);
        }
        self.screen.sheet = sheet;
    }

    fn chat(&mut self, area: Rect, beside: bool, laid: &mut Laid) {
        let theme = self.theme;
        let has_keys = self.screen.keyboard == Keyboard::Chat;
        let line = u16::from(beside);
        let width = area.width.saturating_sub(line).min(COLUMN);
        let pen = Pen {
            theme,
            cells: usize::from(width.saturating_sub(2 * SIDE)),
        };
        let (key, does) = if has_keys {
            ("Esc", "Close")
        } else {
            ("a", "Ask")
        };
        let name = self.name_of(pen, "Side chat", "", key, does);
        let rows = self.side(area, beside, has_keys, name);
        let rows = Rect { width, ..rows };

        let text = pen.narrower(writing_box::FRAME_CELLS - usize::from(2 * SIDE));
        let chat = side_chat::chat(self.screen, pen, text);
        let count = |rows: usize| u16::try_from(rows).unwrap_or(u16::MAX);
        let framed = count(chat.text.len() + 2);
        let under = count(chat.under.len());
        // The suggestions give way before the last answer does.
        let over_rows = (rows.height).saturating_sub(framed + under + THREAD_ROWS);
        let over = &chat.over;
        let over_rows = count(over.len()).min(over_rows.max(1));
        let first_over = over.len() - usize::from(over_rows).min(over.len());
        let over = over.get(first_over..).unwrap_or_default();
        let height = (rows.height).saturating_sub(framed + under + count(over.len()));

        let mut pane = Pane {
            top: 0,
            height: usize::from(height.saturating_sub(1)),
            roll: chat.roll,
        };
        pane.top =
            (self.screen.chat_position).top(&pane.roll, pane.height, chat.starts_at.as_deref());
        if self.screen.keeps_in_view && has_keys {
            let rows = pane.roll.rows_with(&self.screen.chat_on);
            if let Some(top) = rows.and_then(|rows| top_that_shows(&pane, &rows)) {
                self.screen.chat_position = Position::at(&pane, top, &self.screen.chat_position);
                pane.top = top;
            }
        }
        self.pane(
            rows_from(rows, 0, height.saturating_sub(1)),
            &pane,
            None,
            None,
        );
        let words = match (pane.above(), pane.below()) {
            (0, 0) => None,
            (0, below) => Some(format!("{below} more below")),
            (above, 0) => Some(format!("{above} more above")),
            (above, below) => Some(format!("{above} more above, {below} below")),
        };
        if let Some(words) = words {
            let row = Row::plain(Line::styled(words, theme.muted()));
            self.row(rows_from(rows, height.saturating_sub(1), 1), &row, None);
        }

        let mut at = height;
        for row in over {
            self.row(rows_from(rows, at, 1), row, None);
            at += 1;
        }
        let place = rows_from(rows, at, framed);
        let writes = has_keys && self.screen.field() == Some(Stop::ChatText);
        self.frame_of(place, None, None, writes);
        let inside = Rect {
            x: place.x + 1,
            y: place.y + 1,
            width: place.width.saturating_sub(2),
            height: place.height.saturating_sub(2),
        };
        for (nth, row) in chat.text.iter().enumerate() {
            self.row(rows_from(inside, count(nth), 1), row, None);
        }
        if writes {
            self.text_cursor(inside, chat.cursor.0, chat.cursor.1);
        }
        at += framed;
        for row in &chat.under {
            self.row(rows_from(rows, at, 1), row, None);
            at += 1;
        }

        let desk = over.iter().chain(&chat.text);
        let spots = desk.flat_map(|row| &row.spots);
        laid.chat_desk = spots.map(|spot| spot.stop.clone()).collect();
        laid.chat_cells = text.cells;
        laid.chat = pane;
    }
}

/// Where the words of `spot` are, in a row painted in `area`.
fn words_of(area: Rect, spot: &Spot) -> Rect {
    let cells = |cells: usize| u16::try_from(cells).unwrap_or(u16::MAX);
    let from = SIDE.saturating_add(cells(spot.column)).min(area.width);
    Rect {
        x: area.x + from,
        width: cells(spot.cells).min(area.width - from),
        height: area.height.min(1),
        ..area
    }
}

/// The names around the one at `at` that fit in `cells`, in one row: the ones after it first.
fn around(names: &[(bool, String)], at: usize, cells: usize) -> Range<usize> {
    let wide = |at: usize| {
        names
            .get(at)
            .map(|(_, name)| display_width(name) + APART.len())
    };
    let mut shown = at..(at + 1).min(names.len());
    let mut used = wide(at).unwrap_or(0);
    loop {
        let after = wide(shown.end);
        let before = shown.start.checked_sub(1).and_then(wide);
        let fits = |more: &usize| used + more <= cells;
        if let Some(more) = after.filter(fits) {
            shown.end += 1;
            used += more;
        } else if let Some(more) = before.filter(fits) {
            shown.start -= 1;
            used += more;
        } else {
            return shown;
        }
    }
}

/// The nearest top of `pane` that shows `rows`, or nothing when they show already. Where they do
/// not fit, the first ones do.
fn top_that_shows(pane: &Pane, rows: &Range<usize>) -> Option<usize> {
    if rows.start < pane.top {
        // A row of what is over it tells where one is.
        return Some(rows.start.saturating_sub(1));
    }
    let shown = pane.top + pane.height;
    (rows.end > shown).then(|| rows.end.saturating_sub(pane.height).min(rows.start))
}
