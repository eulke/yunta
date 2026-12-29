//! The text a person writes in a box, on New run and in a run's conversation.

use ratatui::text::{Line, Span};

use crate::geometry::{display_width, truncate_to_width};
use crate::intent::TextEditBuffer;
use crate::theme::TuiTheme;

/// The rows of a text, and where the cursor is in them.
pub(crate) struct WrittenText {
    pub(crate) lines: Vec<Line<'static>>,
    pub(crate) cursor: (usize, usize),
}

/// Paints `text` as it wraps at `width`, at most `height` rows of it around the cursor, or the
/// first words of `placeholder` while it is empty.
pub(crate) fn written_text(
    text: &TextEditBuffer,
    placeholder: &str,
    width: usize,
    height: usize,
    theme: &TuiTheme,
) -> WrittenText {
    if text.is_empty() {
        return WrittenText {
            lines: read_text("", placeholder, width, height, theme),
            cursor: (0, 0),
        };
    }
    let ink = if text.is_selected() {
        theme.selected()
    } else {
        theme.body()
    };
    let window = text.window(width, height);
    let (row, column) = text.caret(width);
    let rows = rows_of(text, width).into_iter();
    let rows = rows.skip(window.start).take(window.len());
    WrittenText {
        lines: rows.map(|row| Line::from(Span::styled(row, ink))).collect(),
        cursor: (row - window.start, column),
    }
}

/// Paints the start of a text nobody is writing in, at most `height` rows of it, or the first
/// words of `placeholder` while it is empty.
pub(crate) fn read_text(
    text: &str,
    placeholder: &str,
    width: usize,
    height: usize,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    let (mut rows, style) = if text.is_empty() {
        (wrapped(&theme.words(placeholder), width), theme.muted())
    } else {
        (wrapped(text, width), theme.body())
    };
    if rows.len() > height {
        rows.truncate(height);
        if let Some(last) = rows.last_mut() {
            *last = cut_short(last, width, theme);
        }
    }
    rows.into_iter()
        .map(|row| Line::from(Span::styled(row, style)))
        .collect()
}

/// `row` with the sign that something follows it, in at most `width` cells.
pub(crate) fn cut_short(row: &str, width: usize, theme: &TuiTheme) -> String {
    let sign = theme.ellipsis();
    let start = truncate_to_width(row, width.saturating_sub(display_width(sign)), "");
    format!("{}{sign}", start.trim_end())
}

/// `text` in rows of `width` cells that break where a written text breaks, so what a person reads
/// around the box and what they write in it line up the same way.
pub(crate) fn wrapped(text: &str, width: usize) -> Vec<String> {
    rows_of(&TextEditBuffer::from_lines(text), width)
}

/// The spaces at a break stay at the end of their row, past the width, so they are not painted.
fn rows_of(text: &TextEditBuffer, width: usize) -> Vec<String> {
    let rows = text.rows(width).into_iter();
    rows.map(|row| truncate_to_width(row.trim_end(), width, ""))
        .collect()
}
