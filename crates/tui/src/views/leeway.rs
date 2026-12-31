//! What a step does outside its plan, in Settings: its lines in the list of fields, and the
//! control over it.
//!
//! The control opens over the list because it takes most of a small terminal: whom the layer speaks
//! for, who is stricter, the options with what each says, and the cases of the one picked under it.
//! The daemon says all of it. The sign of the cursor goes right before the line the keys are on, so
//! a place under an option reads apart from the option itself.

use ratatui::layout::{Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::Frame;
use surco_tokens::Tone;
use yunta_domain::settings::{LeewayChoice, LeewayFiles, LeewayPlaces};

use super::popup::{ends, flow, on_border, paint_with_keys, rule, Popup, Region};
use super::text_box::{wrapped, written_text};
use super::ways::{Way, Ways, NAMES_AT};
use crate::geometry::{display_width, sanitize_terminal_text};
use crate::intent::TextEditBuffer;
use crate::state::settings::leeway::{LeewayKeys, LeewayView, Stop};
use crate::state::settings::Edit;
use crate::state::TuiApp;
use crate::theme::TuiTheme;

/// The cells before a line: the sign of the cursor and a space.
const CURSOR_CELLS: usize = 2;

/// The widest the control gets. Past it, what an option says is one long row far from its name.
const WIDEST: usize = 96;

/// The rows a place being written has: more than any path a person writes by hand takes in a narrow
/// terminal.
const PLACE_ROWS: usize = 3;

/// The lines of the field in the list: its name, and the option picked under it. The name says a
/// whole situation and is longer than the column of names, so it has a line of its own.
pub(super) fn lines(
    view: &LeewayView,
    active: bool,
    left: usize,
    width: usize,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    let clean = |text: &str| theme.words(&sanitize_terminal_text(text));
    let (cursor, style) = if active {
        (theme.cursor_glyph(), theme.selected())
    } else {
        (" ", theme.body())
    };
    let room = width.saturating_sub(CURSOR_CELLS).max(1);
    let name = wrapped(&clean(&view.label), room).into_iter().enumerate();
    let mut lines: Vec<Line<'static>> = name
        .map(|(row, name)| {
            let sign = if row == 0 { cursor } else { " " };
            Line::styled(format!("{sign} {name}"), style)
        })
        .collect();
    let picked = view.way();
    let mut says = vec![match picked {
        Some(way) => Span::styled(clean(&way.name), style),
        // Until the daemon says what the other layers have, nobody knows.
        None => Span::styled("Inherited", theme.muted()),
    }];
    if view.lacks {
        let needs = picked.and_then(|way| way.needs.as_deref());
        let needs = clean(needs.unwrap_or_default());
        says.push(Span::styled(needs, theme.tone(Tone::Danger)));
    } else if !view.setting.status.is_empty() && !view.is_set_here() {
        let status = clean(&format!("· {}", view.setting.status));
        says.push(Span::styled(status, theme.muted()));
    }
    let says = says.into_iter().map(|span| (vec![span], false));
    let room = width.saturating_sub(left).max(1);
    lines.extend(flow(says, 1, room).indented(left).lines);
    lines
}

/// Paints the control over the screen while it is open.
pub(super) fn paint_open(
    frame: &mut Frame<'_>,
    app: &TuiApp,
    anchor: Position,
    area: Rect,
    theme: &TuiTheme,
) {
    let Some(Edit::Leeway(keys)) = &app.editing_field else {
        return;
    };
    let Some(view) = app.config_state(app.settings_scope).fields.leeway() else {
        return;
    };
    let width = usize::from(area.width.saturating_sub(2)).min(WIDEST);
    let popup = control(&view, keys, width, theme);
    let hints = hints(&view, keys, theme);
    let hints: Vec<(&str, &str)> = hints.iter().map(|(key, does)| (*key, &**does)).collect();
    paint_with_keys(frame, app, popup, anchor, area, ("SETTINGS", &hints), theme);
}

fn hints(view: &LeewayView, keys: &LeewayKeys, theme: &TuiTheme) -> Vec<(&'static str, String)> {
    let enter = keys.enter(view).map(|does| ("Enter", does.to_owned()));
    if keys.writes().is_some() {
        let mut hints: Vec<_> = enter.into_iter().collect();
        hints.push(("Esc", "cancel".to_owned()));
        hints.push(("Ctrl+U", "clear".to_owned()));
        return hints;
    }
    let mut hints = vec![(theme.up_down_keys(), "choose".to_owned())];
    hints.extend(enter);
    if keys.removes(view) {
        hints.push(("x", "remove".to_owned()));
    }
    // A narrow row leaves its last keys out, and nobody stays without the way back.
    hints.push(("Esc", "done".to_owned()));
    if view.is_set_here() {
        hints.push(("r", "Use default".to_owned()));
    }
    let places = view.with_cases().and_then(|way| way.places.as_ref());
    // Whoever is among the places has them at the arrows.
    let is_there = matches!(keys.on(view), Stop::Place(_) | Stop::AddPlace);
    if let Some(list) = places.filter(|_| !is_there) {
        let does = match &list.opens {
            Some(opens) if list.places.is_empty() => opens.to_lowercase(),
            _ => "edit the places".to_owned(),
        };
        hints.push(("e", does));
    }
    hints
}

fn control(view: &LeewayView, keys: &LeewayKeys, width: usize, theme: &TuiTheme) -> Popup {
    let inside = Popup::inside(width);
    let clean = |text: &str| theme.words(&sanitize_terminal_text(text));
    let setting = &view.setting;
    let label = clean(&view.label);
    let heading = on_border(&label, width);
    let mut head = Region::default();
    if heading.is_empty() {
        head.extend(wrapped(&label, inside), theme.primary());
    }
    let about = format!("{} {}", setting.whom, setting.locked);
    head.extend(wrapped(&clean(&about), inside), theme.muted());
    if let Some(note) = &setting.note {
        head.extend(wrapped(&clean(note), inside), theme.tone(Tone::Warning));
    }
    head.gap();

    let on = keys.on(view);
    let ways: Vec<Way<'_>> = (setting.options.iter().enumerate())
        .map(|(at, way)| Way {
            name: &way.name,
            tag: way.tag.as_deref(),
            says: &way.says,
            picked: way.picked,
            blocked: way.blocked.as_deref(),
            is_on: on == Stop::Way(at),
        })
        .collect();
    let painter = Ways::of(&ways, inside.saturating_sub(CURSOR_CELLS), theme);
    let cases = view.with_cases();
    let mut list = Region::default();
    for (way, choice) in ways.iter().zip(&setting.options) {
        let mut rows = painter.rows(way);
        if way.is_on {
            let name = rows.first_mut().and_then(|row| row.spans.get_mut(1));
            name.into_iter()
                .for_each(|name| name.style = theme.selected());
        }
        let lines = Region {
            lines: rows,
            ..Region::default()
        };
        list.append(beside_the_cursor(lines, way.is_on, theme));
        if let Some(choice) = cases.filter(|_| choice.picked) {
            let cells = painter.under();
            let cases = Cases {
                view,
                keys,
                on,
                cells,
                theme,
            };
            list.append(cases.of(choice).indented(CURSOR_CELLS + NAMES_AT));
        }
    }

    let mut foot = Region::default();
    foot.push(rule(inside, theme));
    let status = if view.is_set_here() {
        theme.tone(Tone::Accent)
    } else {
        theme.body()
    };
    foot.lines.extend(ends(
        Span::styled(clean(&setting.status), status),
        Span::styled(view.path(), theme.muted()),
        inside,
    ));
    let least = 2 + head.lines.len() + list.lines.len() + foot.lines.len();
    Popup {
        heading,
        head,
        list,
        foot,
        width,
        least,
        covers: true,
    }
}

/// `region` after the column of the cursor, which has its sign there when the keys are `on` it.
fn beside_the_cursor(mut region: Region, on: bool, theme: &TuiTheme) -> Region {
    if on {
        region.focus = Some(0..region.lines.len());
    }
    let mut region = region.indented(CURSOR_CELLS);
    let before = region.lines.first_mut().and_then(|it| it.spans.first_mut());
    if let Some(before) = before.filter(|_| on) {
        *before = Span::styled(format!("{} ", theme.cursor_glyph()), theme.primary());
    }
    region
}

/// What the option picked holds, a line for each case.
struct Cases<'a> {
    view: &'a LeewayView,
    keys: &'a LeewayKeys,
    on: Stop,
    /// The cells of a line, the column of the cursor included.
    cells: usize,
    theme: &'a TuiTheme,
}

impl Cases<'_> {
    fn of(&self, way: &LeewayChoice) -> Region {
        let mut region = Region::default();
        if let Some(list) = &way.places {
            region.append(self.places(list));
        }
        if let Some(files) = &way.files {
            region.append(self.files(files));
        }
        if self.view.lacks {
            let needs = self.clean(way.needs.as_deref().unwrap_or_default());
            let rows = wrapped(&needs, self.cells.max(1));
            region.extend(rows, self.theme.tone(Tone::Danger));
        }
        region
    }

    fn clean(&self, text: &str) -> String {
        self.theme.words(&sanitize_terminal_text(text))
    }

    /// The cells of a line, after the column of the cursor.
    fn room(&self) -> usize {
        self.cells.saturating_sub(CURSOR_CELLS).max(1)
    }

    /// What the person writes at `stop`, when the keys are writing there.
    fn writes(&self, stop: Stop) -> Option<&TextEditBuffer> {
        self.keys.writes().filter(|_| self.on == stop)
    }

    fn places(&self, list: &LeewayPlaces) -> Region {
        let mut region = Region::default();
        let is_adding = self.writes(Stop::AddPlace).is_some();
        // A list nobody opened is one line, which opens it.
        let opens = list.opens.as_ref();
        let opens = opens.filter(|_| list.places.is_empty() && !is_adding);
        if opens.is_none() {
            let title = wrapped(&self.clean(&list.title), self.cells.max(1));
            region.extend(title, self.theme.muted());
        }
        for (at, place) in list.places.iter().enumerate() {
            let place = self.clean(place.as_str());
            region.append(self.place(Stop::Place(at), &place, list, false));
        }
        let add = self.clean(opens.unwrap_or(&list.add));
        region.append(self.place(Stop::AddPlace, &add, list, true));
        region
    }

    /// The line at `stop`: what the person writes in it, else `says`. One that `acts` adds a line.
    fn place(&self, stop: Stop, says: &str, list: &LeewayPlaces, acts: bool) -> Region {
        let on = self.on == stop;
        let mut region = Region::default();
        if let Some(text) = self.writes(stop) {
            let written = written_text(text, &list.example, self.room(), PLACE_ROWS, self.theme);
            region.lines = written.lines;
            region.cursor = Some(written.cursor);
            self.refusal(&mut region);
        } else {
            let ink = match (on, acts) {
                (true, _) => self.theme.selected(),
                (false, true) => self.theme.tone(Tone::Accent),
                (false, false) => self.theme.body(),
            };
            region.extend(wrapped(says, self.room()), ink);
        }
        beside_the_cursor(region, on, self.theme)
    }

    /// `Or past [ 4 ] files in one step`.
    fn files(&self, files: &LeewayFiles) -> Region {
        let on = self.on == Stop::Files;
        let theme = self.theme;
        let words = |text: &str| (vec![Span::styled(self.clean(text), theme.body())], false);
        let writes = self.writes(Stop::Files);
        let most = match (writes, files.most) {
            (Some(text), _) => text.as_str().to_owned(),
            (None, Some(most)) => most.to_string(),
            (None, None) => "-".to_owned(),
        };
        let ink = match (on, writes) {
            (true, None) => theme.selected(),
            _ => theme.body(),
        };
        let edge = |side: &'static str| Span::styled(side, theme.muted());
        // One more cell for the text cursor, after the last digit.
        let after = if writes.is_some() { "  ]" } else { " ]" };
        let field = vec![edge("[ "), Span::styled(most, ink), edge(after)];
        let items = [words(&files.before), (field, true), words(&files.after)];
        let mut region = flow(items, 1, self.room());
        if let (Some(text), Some(focus)) = (writes, &region.focus) {
            let (before, _) = text.split_at_cursor();
            let column = region.focus_column + 2 + display_width(before);
            region.cursor = Some((focus.start, column));
        }
        region.focus = None;
        if on {
            self.refusal(&mut region);
        }
        beside_the_cursor(region, on, theme)
    }

    /// Why what the person wrote is no value, under it.
    fn refusal(&self, region: &mut Region) {
        let why = self.keys.refused.as_deref();
        let rows = why.map(|why| wrapped(&self.clean(why), self.room()));
        region.extend(rows.into_iter().flatten(), self.theme.tone(Tone::Danger));
    }
}

// What reads the screen is in tests that build on Unix alone.
#[cfg(unix)]
#[cfg(test)]
mod tests;
