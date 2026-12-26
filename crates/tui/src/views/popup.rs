//! Lines with a focus, and the list a screen opens over itself.
//!
//! A [`Region`] is a part of a screen that knows the lines the focus is on, and that is all a
//! scroll follows: no state of the painter outlives a frame. A [`Popup`] is three of them in a
//! frame: a head and a foot that stay, and a list that scrolls between them. Every list over a
//! screen is one, so where it opens and how it says what it leaves out are decided once, in
//! [`Popup::paint`].

use std::ops::Range;

use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;

use super::{cell_at, render_key_bar};
use crate::geometry::display_width;
use crate::state::new_run::PICKER_SIDE;
use crate::state::TuiApp;
use crate::theme::TuiTheme;

/// Lines of one part of the screen, and where the focus is in them.
#[derive(Default)]
pub(super) struct Region {
    pub(super) lines: Vec<Line<'static>>,
    /// The lines of what has the focus.
    pub(super) focus: Option<Range<usize>>,
    /// The column it starts at.
    pub(super) focus_column: usize,
    /// The line and the column of the text cursor.
    pub(super) cursor: Option<(usize, usize)>,
}

impl Region {
    pub(super) fn push(&mut self, line: impl Into<Line<'static>>) {
        self.lines.push(line.into());
    }

    pub(super) fn gap(&mut self) {
        self.push(Line::default());
    }

    pub(super) fn extend(&mut self, rows: impl IntoIterator<Item = String>, style: Style) {
        let lines = rows.into_iter().map(|row| Line::styled(row, style));
        self.lines.extend(lines);
    }

    /// Appends `other`, whose focus and cursor count from its own first line.
    pub(super) fn append(&mut self, other: Self) {
        let from = self.lines.len();
        if let Some(focus) = other.focus {
            self.focus = Some(from + focus.start..from + focus.end);
            self.focus_column = other.focus_column;
        }
        if let Some((row, at)) = other.cursor {
            self.cursor = Some((from + row, at));
        }
        self.lines.extend(other.lines);
    }

    /// The same lines, `cells` further right.
    pub(super) fn indented(mut self, cells: usize) -> Self {
        for line in &mut self.lines {
            // The style of a line covers all of its cells, so it goes to its words alone.
            let style = std::mem::take(&mut line.style);
            for span in &mut line.spans {
                span.style = style.patch(span.style);
            }
            line.spans.insert(0, Span::raw(" ".repeat(cells)));
        }
        self.focus_column += cells;
        self.cursor = self.cursor.map(|(row, at)| (row, at + cells));
        self
    }

    /// The first line to show when only `rows` fit: the top while the focus is there, else as far
    /// down as the focus needs, with a line at each cut end to say how much it leaves out.
    fn first_shown(&self, rows: usize) -> usize {
        let last = self.lines.len().saturating_sub(rows);
        let focus = self.focus.clone().unwrap_or(0..1);
        if focus.end < rows {
            return 0;
        }
        (focus.end + 1)
            .saturating_sub(rows)
            .min(focus.start.saturating_sub(1))
            .min(last)
    }

    /// Paints the lines that fit in `area`, and returns where the focus and the cursor are on the
    /// screen.
    pub(super) fn paint(self, frame: &mut Frame<'_>, area: Rect, theme: &TuiTheme) -> Painted {
        let rows = usize::from(area.height);
        let top = self.first_shown(rows);
        let total = self.lines.len();
        let mut shown: Vec<Line<'static>> = self.lines.into_iter().skip(top).take(rows).collect();
        let more = |left: usize| {
            let words = format!("{} {left} more", theme.ellipsis());
            Line::styled(words, theme.muted())
        };
        let below = total.saturating_sub(top + rows);
        if below > 0 && rows > 1 {
            if let Some(line) = shown.last_mut() {
                *line = more(below + 1);
            }
        }
        if top > 0 && rows > 1 {
            if let Some(line) = shown.first_mut() {
                *line = more(top + 1);
            }
        }
        frame.render_widget(Paragraph::new(shown), area);
        let at = |line: usize, column: usize| {
            let row = line.checked_sub(top).filter(|row| *row < rows)?;
            Some(cell_at(area, column, row))
        };
        Painted {
            focus: self
                .focus
                .and_then(|focus| at(focus.start, self.focus_column)),
            cursor: self.cursor.and_then(|(line, column)| at(line, column)),
        }
    }
}

/// Where a region put the focus and the cursor.
pub(super) struct Painted {
    pub(super) focus: Option<Position>,
    pub(super) cursor: Option<Position>,
}

pub(super) fn cells(count: usize) -> u16 {
    u16::try_from(count).unwrap_or(u16::MAX)
}

/// Lays `items` out in rows of `width` cells, `gap` cells apart. An item never breaks unless it is
/// wider than a row by itself.
pub(super) fn flow(
    items: impl IntoIterator<Item = (Vec<Span<'static>>, bool)>,
    gap: usize,
    width: usize,
) -> Region {
    let mut region = Region::default();
    let mut row: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for (item, on) in items {
        let cells: usize = item.iter().map(Span::width).sum();
        if used > 0 && used + gap + cells > width {
            region.push(Line::from(std::mem::take(&mut row)));
            used = 0;
        } else if used > 0 {
            row.push(Span::raw(" ".repeat(gap)));
            used += gap;
        }
        if on {
            let line = region.lines.len();
            region.focus = Some(line..line + 1);
            region.focus_column = used;
        }
        used += cells;
        row.extend(item);
    }
    if !row.is_empty() {
        region.push(Line::from(row));
    }
    region
}

/// A list over the screen, between a head and a foot that stay while it scrolls.
pub(super) struct Popup {
    /// On the border. Empty when the head says it.
    pub(super) heading: String,
    pub(super) head: Region,
    pub(super) list: Region,
    pub(super) foot: Region,
    /// The cells it takes, its border included.
    pub(super) width: usize,
    /// The rows it needs under what opened it, or it opens over it when there is more room there.
    pub(super) least: usize,
    /// Whether it covers what opened it when neither side has [`Self::least`], up to the whole of
    /// its area.
    pub(super) covers: bool,
}

impl Popup {
    /// The cells of a line inside a popup of `width`.
    pub(super) const fn inside(width: usize) -> usize {
        width.saturating_sub(2 * PICKER_SIDE)
    }

    /// Opens it in `area` under `anchor`, or over it where there is more room, and returns where
    /// the text cursor is.
    pub(super) fn paint(
        self,
        frame: &mut Frame<'_>,
        anchor: Position,
        area: Rect,
        theme: &TuiTheme,
    ) -> Option<Position> {
        let fixed = 2 + self.head.lines.len() + self.foot.lines.len();
        let wanted = fixed + self.list.lines.len();
        let below = usize::from(area.bottom().saturating_sub(anchor.y + 1));
        let above = usize::from(anchor.y.saturating_sub(area.y));
        let least = wanted.min(self.least);
        let room = if below >= least || below >= above {
            below
        } else {
            above
        };
        let covers = self.covers && room < least;
        let height = wanted.min(if covers {
            usize::from(area.height)
        } else {
            room
        });
        let y = if covers {
            area.bottom().saturating_sub(cells(height))
        } else if room == below {
            anchor.y + 1
        } else {
            anchor.y.saturating_sub(cells(height))
        };
        let right = area.right().saturating_sub(cells(self.width) + 1);
        let popup = Rect {
            x: anchor
                .x
                .saturating_sub(cells(PICKER_SIDE))
                .clamp(area.x, right.max(area.x)),
            y,
            width: cells(self.width),
            height: cells(height),
        };
        let list_rows = height.saturating_sub(fixed);
        let top = self.list.first_shown(list_rows);
        let left_out = self.list.lines.len().saturating_sub(top + list_rows);
        let cut = |rows: usize| match rows {
            0 => Line::default(),
            _ => Line::styled(format!(" {rows} more "), theme.muted()).right_aligned(),
        };
        let mut border = Block::default()
            .borders(Borders::ALL)
            .border_set(theme.border_set())
            .border_style(theme.border(true))
            .style(theme.overlay());
        if !self.heading.is_empty() {
            let heading = format!(" {} ", self.heading);
            border = border.title(Line::styled(heading, theme.primary()));
        }
        border = border.title(cut(top)).title_bottom(cut(left_out));

        frame.render_widget(Clear, popup);
        frame.render_widget(border, popup);
        let inside = Rect {
            x: popup.x.saturating_add(cells(PICKER_SIDE)),
            y: popup.y.saturating_add(1),
            width: cells(Self::inside(self.width)),
            height: popup.height.saturating_sub(2),
        };
        let list_area = Rect {
            y: inside.y + cells(self.head.lines.len()),
            height: cells(list_rows),
            ..inside
        };
        let foot_area = Rect {
            y: list_area.bottom(),
            height: cells(self.foot.lines.len()),
            ..inside
        };
        let list_cursor = self
            .list
            .cursor
            .and_then(|(row, column)| Some((row.checked_sub(top)?, column)));
        let cursor = match (self.head.cursor, list_cursor) {
            (Some((row, column)), _) => Some(cell_at(inside, column, row)),
            (None, Some((row, column))) => Some(cell_at(list_area, column, row)),
            (None, None) => None,
        };
        let shown: Vec<Line<'static>> = self.list.lines.into_iter().skip(top).collect();
        frame.render_widget(Paragraph::new(self.head.lines), inside);
        frame.render_widget(Paragraph::new(shown), list_area);
        frame.render_widget(Paragraph::new(self.foot.lines), foot_area);
        cursor
    }
}

/// Paints `popup` beside `anchor` in all of `area` but its last row, which says the `mode` and the
/// keys. The text cursor is its own unless something covers the screen.
pub(super) fn paint_with_keys(
    frame: &mut Frame<'_>,
    app: &TuiApp,
    popup: Popup,
    anchor: Position,
    area: Rect,
    (mode, hints): (&str, &[(&str, &str)]),
    theme: &TuiTheme,
) {
    let above_keys = Rect {
        height: area.height.saturating_sub(1),
        ..area
    };
    let keys = Rect {
        y: above_keys.bottom(),
        height: 1,
        ..area
    };
    render_key_bar(frame, keys, mode, hints, theme);
    let cursor = popup.paint(frame, anchor, above_keys, theme);
    if let Some(cursor) = cursor.filter(|_| !app.is_covered()) {
        frame.set_cursor_position(cursor);
    }
}

/// A line across a popup, between two of its parts.
pub(super) fn rule(width: usize, theme: &TuiTheme) -> Line<'static> {
    let line = theme.border_set().horizontal_top;
    Line::styled(line.repeat(width), theme.border(false))
}

/// `left` and `right` at the two ends of a row of `width` cells, or one under the other when they
/// do not fit in it.
pub(super) fn ends(left: Span<'static>, right: Span<'static>, width: usize) -> Vec<Line<'static>> {
    let used = left.width() + right.width();
    // Closer than two cells they read as one text.
    if used + 2 > width && used > 0 && right.width() > 0 {
        return vec![Line::from(left), Line::from(right)];
    }
    let gap = " ".repeat(width.saturating_sub(used));
    vec![Line::from(vec![left, Span::raw(gap), right])]
}

/// `heading` for a border of `width` cells, or empty when it does not fit there and the head has
/// to say it.
pub(super) fn on_border(heading: &str, width: usize) -> String {
    if display_width(heading) + 4 <= width {
        heading.to_string()
    } else {
        String::new()
    }
}
