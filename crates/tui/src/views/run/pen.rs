//! Rows of words, which every part of a run's window is made of.
//!
//! A [`Pen`] writes in rows of so many cells, in the glyphs and the colors the terminal has. What
//! a person, an agent or a tool wrote goes through it on the way to a row, so nothing in a text
//! moves the cursor or paints over another part. Of what it could mean, only its line breaks and
//! its code between backticks count, as on every screen.
//!
//! A [`RowInk`] is a row in the making. It knows where each thing to press starts, which is what
//! the keys go by.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use yunta_domain::breakdown::{counted, Breakdown, BreakdownPart};
use yunta_domain::mark::Mark;

use crate::geometry::{
    display_width, grapheme_cells, hard_wrap_tokens, sanitize_terminal_text, truncate_to_width,
};
use crate::state::run::laid::{Look, Row, Spot, Stop};
use crate::theme::TuiTheme;
use crate::views::totals::filled;

/// The cells a tab of a source file takes: more would push code out of a narrow pane.
const TAB: &str = "    ";

/// The widest mark a line of a list can start with for its other rows to line up under its words,
/// as `12. ` does.
const LIST_MARK_CELLS: usize = 4;

/// The cells the sign of a state takes, with the space after it.
pub(super) const SIGN_CELLS: usize = 2;

/// The fewest cells between the two sides of a row, so that they read as two.
pub(super) const SIDES_GAP: usize = 2;

#[derive(Clone, Copy)]
pub(super) struct Pen<'a> {
    pub(super) theme: &'a TuiTheme,
    pub(super) cells: usize,
}

impl Pen<'_> {
    /// Everything about this pen that shows in what it paints.
    pub(super) const fn look(self) -> Look {
        Look {
            cells: self.cells,
            depth: self.theme.depth,
            glyphs: self.theme.glyphs,
        }
    }

    pub(super) fn narrower(self, by: usize) -> Self {
        Self {
            cells: self.cells.saturating_sub(by).max(1),
            ..self
        }
    }

    /// `text` in one line, as this terminal shows it.
    pub(super) fn clean(self, text: &str) -> String {
        let line = text.trim_end().replace('\n', " ");
        self.theme.words(&sanitize_terminal_text(&line))
    }

    /// `text` in one row at most, with a sign where it was cut.
    pub(super) fn short(self, text: &str) -> String {
        truncate_to_width(&self.clean(text), self.cells, self.theme.ellipsis())
    }

    /// The words of one line, its code apart.
    pub(super) fn line(self, text: &str, style: Style) -> Vec<Span<'static>> {
        code_apart(self.theme, &self.clean(text), style)
    }

    /// `text` in rows that break between words. The rows of a list's item line up under its words.
    pub(super) fn prose(self, text: &str, style: Style) -> Vec<Line<'static>> {
        let lines = text.trim_end().lines();
        lines
            .flat_map(|line| flow(self.line(line, style), self.cells, hang(line)))
            .collect()
    }

    /// `text` as it is, in rows that break where they are full.
    pub(super) fn verbatim(self, text: &str, style: Style) -> Vec<Line<'static>> {
        let lines = text.trim_end_matches('\n').lines();
        lines
            .flat_map(|line| hard_wrap_tokens(&line.replace('\t', TAB), self.cells))
            .map(|row| Line::styled(row, style))
            .collect()
    }

    pub(super) fn muted(self, text: &str) -> Vec<Line<'static>> {
        self.prose(text, self.theme.muted())
    }

    pub(super) fn body(self, text: &str) -> Vec<Line<'static>> {
        self.prose(text, self.theme.body())
    }

    pub(super) fn bold(self, text: &str) -> Vec<Line<'static>> {
        self.prose(text, self.theme.primary())
    }

    /// `lines` after the sign of a state, which only the first row has.
    pub(super) fn with_sign(self, mark: Mark, lines: Vec<Line<'static>>) -> Vec<Row> {
        let sign = Span::styled(self.theme.glyph(mark), self.theme.sign(mark));
        let mut sign = Some(sign);
        // The space is a cell of its own: reversed, it would make the sign two cells wide.
        let painted = indented(1, lines).into_iter();
        let painted = painted.map(|row| behind(sign.take().unwrap_or_else(|| Span::raw(" ")), row));
        painted.collect()
    }

    /// A total that fills up, as every screen draws it: `✓ 2/3  ✕ 1`.
    pub(super) fn filled(self, total: &Breakdown) -> RowInk {
        self.row().all(filled(total, self.theme))
    }

    /// A total that stays open, of things that are over: `7 tools · ✕ 1 failed`, all of it muted.
    pub(super) fn total_of_the_past(self, total: &Breakdown, (one, many): (&str, &str)) -> String {
        let theme = self.theme;
        let said = |part: &BreakdownPart| format!("{} {}", theme.glyph(part.mark), part.said());
        let all = counted(total.total() as usize, one, many);
        let beside = total.exceptions().map(said);
        let said: Vec<String> = std::iter::once(all).chain(beside).collect();
        said.join(&format!(" {} ", theme.sep()))
    }

    pub(super) fn row(self) -> RowInk {
        RowInk::default()
    }

    /// Ends a row with `right` against its right side. The rest gives way to it.
    pub(super) fn between(self, left: RowInk, right: RowInk) -> Row {
        let room = match right.used {
            0 => self.cells,
            used => self.cells.saturating_sub(used + SIDES_GAP),
        };
        let mut row = left.cut(room, self.theme.ellipsis());
        if right.used > 0 {
            let gap = self.cells.saturating_sub(row.used + right.used);
            row = row.gap(gap).then(right);
        }
        row.end()
    }

    /// `row` in the width there is.
    pub(super) fn end(self, row: RowInk) -> Row {
        self.between(row, RowInk::default())
    }
}

/// `clean` in `style`, with what stands between two backticks in the ink of code.
pub(super) fn code_apart(theme: &TuiTheme, clean: &str, style: Style) -> Vec<Span<'static>> {
    let code = Style {
        fg: theme.primary().fg,
        ..style
    };
    let ticks = clean.matches('`').count();
    // One backtick alone is a backtick.
    let pairs = ticks - ticks % 2;
    let mut spans = Vec::new();
    for (at, piece) in clean.splitn(pairs + 1, '`').enumerate() {
        if !piece.is_empty() {
            let style = if at % 2 == 1 { code } else { style };
            spans.push(Span::styled(piece.to_string(), style));
        }
    }
    spans
}

/// The cells the rows after the first of `line` start at.
fn hang(line: &str) -> usize {
    let words = line.trim_start();
    let indent = line.len() - words.len();
    let mark = words.split_once(' ').map_or("", |(mark, _)| mark);
    let number = mark.strip_suffix(['.', ')']).unwrap_or("");
    let is_number = !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit());
    let is_mark = matches!(mark, "-" | "*" | "•") || is_number;
    let mark = display_width(mark) + 1;
    if is_mark && mark <= LIST_MARK_CELLS {
        indent + mark
    } else {
        indent
    }
}

/// A run of cells no row breaks in, unless it alone is wider than one.
#[derive(Default)]
struct Word {
    parts: Vec<Span<'static>>,
    cells: usize,
    space: bool,
}

/// `spans` in rows of `cells` that break between words. The rows after the first start `hang`
/// cells in.
pub(super) fn flow(spans: Vec<Span<'static>>, cells: usize, hang: usize) -> Vec<Line<'static>> {
    let cells = cells.max(1);
    let hang = if hang * 2 > cells { 0 } else { hang };
    let mut rows = Vec::new();
    let mut row = RowInk::default();
    // The space before the next word, which a break leaves out.
    let mut space: Option<Word> = None;
    let mut starts = 0;
    let mut broken = false;
    for word in words(spans) {
        if word.space {
            if row.used > starts || !broken {
                space = Some(word);
            }
            continue;
        }
        let gap = space.as_ref().map_or(0, |space| space.cells);
        if row.used > starts && row.used + gap + word.cells > cells {
            rows.push(std::mem::take(&mut row));
            row = row.gap(hang);
            (starts, broken, space) = (hang, true, None);
        }
        if let Some(space) = space.take() {
            row = row.all(space.parts);
        }
        if row.used + word.cells <= cells {
            row = row.all(word.parts);
            continue;
        }
        for part in word.parts {
            for grapheme in part.content.graphemes(true) {
                if row.used + grapheme_cells(grapheme) > cells && row.used > starts {
                    rows.push(std::mem::take(&mut row));
                    row = row.gap(hang);
                    (starts, broken) = (hang, true);
                }
                row = row.say(grapheme, part.style);
            }
        }
    }
    rows.push(row);
    rows.into_iter().map(|row| Line::from(row.spans)).collect()
}

fn words(spans: Vec<Span<'static>>) -> Vec<Word> {
    let mut words: Vec<Word> = Vec::new();
    for span in spans {
        for piece in span.content.split_inclusive(' ') {
            let word = piece.trim_end_matches(' ');
            let spaces = piece.len() - word.len();
            if !word.is_empty() {
                let part = Span::styled(word.to_string(), span.style);
                let cells = display_width(word);
                match words.last_mut() {
                    Some(last) if !last.space => {
                        last.parts.push(part);
                        last.cells += cells;
                    }
                    _ => words.push(Word {
                        parts: vec![part],
                        cells,
                        space: false,
                    }),
                }
            }
            if spaces > 0 {
                let part = Span::styled(" ".repeat(spaces), span.style);
                match words.last_mut() {
                    Some(last) if last.space => {
                        last.parts.push(part);
                        last.cells += spaces;
                    }
                    _ => words.push(Word {
                        parts: vec![part],
                        cells: spaces,
                        space: true,
                    }),
                }
            }
        }
    }
    words
}

/// Rows with nothing to press.
pub(super) fn rows(lines: Vec<Line<'static>>) -> Vec<Row> {
    lines.into_iter().map(Row::plain).collect()
}

/// `lines` after `mark`, which only the first row has. The rest line up under its words.
pub(super) fn after(mark: Span<'static>, lines: Vec<Line<'static>>) -> Vec<Row> {
    let under = " ".repeat(mark.width());
    let mut mark = Some(mark);
    let lines = lines.into_iter().map(|mut line| {
        let mark = mark.take().unwrap_or_else(|| Span::raw(under.clone()));
        line.spans.insert(0, mark);
        Row::plain(line)
    });
    lines.collect()
}

pub(super) fn indented(by: usize, lines: Vec<Line<'static>>) -> Vec<Row> {
    after(Span::raw(" ".repeat(by)), lines)
}

/// The words of a row as one thing to press.
pub(super) fn pressing(stop: Stop, row: Row) -> Row {
    let words = row.line.to_string();
    let column = words.len() - words.trim_start().len();
    Row {
        spots: vec![Spot {
            stop,
            column,
            cells: display_width(words.trim()),
            goes_on: false,
        }],
        ..row
    }
}

/// The rows of what warns of files, as one link in the ink they have: it opens the change at
/// `path`.
pub(super) fn warning(said: Vec<Row>, path: &str) -> Vec<Row> {
    let said = said.into_iter().enumerate().map(|(at, row)| {
        let mut row = pressing(Stop::Warning(path.to_string()), row);
        for spot in &mut row.spots {
            spot.goes_on = at > 0;
        }
        let spans = row.line.spans.iter_mut();
        for words in spans.skip_while(|span| span.content.trim().is_empty()) {
            words.style = words.style.add_modifier(Modifier::UNDERLINED);
        }
        row
    });
    said.collect()
}

/// `row` after `sign`.
pub(super) fn behind(sign: Span<'static>, mut row: Row) -> Row {
    let cells = sign.width();
    row.line.spans.insert(0, sign);
    for spot in &mut row.spots {
        spot.column += cells;
    }
    row
}

#[derive(Default)]
pub(super) struct RowInk {
    spans: Vec<Span<'static>>,
    spots: Vec<Spot>,
    pub(super) used: usize,
}

impl RowInk {
    /// Words that are clean already.
    pub(super) fn say(mut self, words: impl Into<String>, style: Style) -> Self {
        let words = words.into();
        self.used += display_width(&words);
        if let Some(last) = self.spans.last_mut().filter(|last| last.style == style) {
            last.content.to_mut().push_str(&words);
        } else if !words.is_empty() {
            self.spans.push(Span::styled(words, style));
        }
        self
    }

    pub(super) fn all(mut self, spans: impl IntoIterator<Item = Span<'static>>) -> Self {
        for span in spans {
            self = self.say(span.content.into_owned(), span.style);
        }
        self
    }

    pub(super) fn then(mut self, other: Self) -> Self {
        let column = self.used;
        self.spots.extend(other.spots.into_iter().map(|spot| Spot {
            column: spot.column + column,
            ..spot
        }));
        self.all(other.spans)
    }

    pub(super) fn gap(self, cells: usize) -> Self {
        self.say(" ".repeat(cells), Style::default())
    }

    /// Words that are something to press.
    pub(super) fn stop(self, stop: Stop, words: impl Into<String>, style: Style) -> Self {
        self.some_of(stop, false, words, style)
    }

    /// Some of the words of `stop`, which can have several looks in a row and go on from a row
    /// above.
    pub(super) fn some_of(
        self,
        stop: Stop,
        goes_on: bool,
        words: impl Into<String>,
        style: Style,
    ) -> Self {
        let column = self.used;
        let mut row = self.say(words, style);
        let used = row.used;
        match row.spots.last_mut().filter(|spot| spot.stop == stop) {
            Some(spot) => spot.cells = used - spot.column,
            None => row.spots.push(Spot {
                stop,
                column,
                cells: used - column,
                goes_on,
            }),
        }
        row
    }

    fn cut(self, cells: usize, ellipsis: &str) -> Self {
        if self.used <= cells {
            return self;
        }
        let mut cut = Self::default();
        let sign = display_width(ellipsis);
        for span in self.spans {
            let left = cells.saturating_sub(cut.used);
            if display_width(&span.content) + sign <= left {
                cut = cut.say(span.content.into_owned(), span.style);
                continue;
            }
            let start = truncate_to_width(&span.content, left.saturating_sub(sign), "");
            cut = cut.say(format!("{}{ellipsis}", start.trim_end()), span.style);
            break;
        }
        let shown = self.spots.into_iter().filter(|spot| spot.column < cells);
        cut.spots = shown
            .map(|spot| Spot {
                cells: spot.cells.min(cells - spot.column),
                ..spot
            })
            .collect();
        cut
    }

    pub(super) fn end(self) -> Row {
        Row {
            line: Line::from(self.spans),
            spots: self.spots,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pen(theme: &TuiTheme, cells: usize) -> Pen<'_> {
        Pen { theme, cells }
    }

    fn painted(lines: Vec<Line<'static>>) -> Vec<String> {
        lines.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn words_break_between_them_and_a_list_lines_up_under_its_words() {
        let theme = TuiTheme::plain_unicode();
        let text = "The delay has no ceiling.\n\n- one constant and a checked shift\n  indented";
        assert_eq!(
            painted(pen(&theme, 16).body(text)),
            [
                "The delay has no",
                "ceiling.",
                "",
                "- one constant",
                "  and a checked",
                "  shift",
                "  indented",
            ]
        );
    }

    #[test]
    fn a_word_wider_than_a_row_breaks_where_the_row_ends() {
        let theme = TuiTheme::plain_unicode();
        let rows = painted(pen(&theme, 8).body("a src/retry/backoff.rs b"));
        assert_eq!(rows, ["a", "src/retr", "y/backof", "f.rs b"]);
        assert_eq!(
            painted(pen(&theme, 4).body("重试重试重")),
            ["重试", "重试", "重"]
        );
    }

    #[test]
    fn what_a_text_carries_moves_nothing_and_its_code_reads_without_backticks() {
        let theme = TuiTheme::plain_unicode();
        let text = "\u{1b}[2Jcalls `delay()`\u{202e} once, a ` alone";
        let rows = painted(pen(&theme, 60).body(text));
        assert_eq!(rows, ["calls delay() once, a ` alone"]);
        let rows = painted(pen(&theme, 10).verbatim("\tif x {\n\t}", theme.body()));
        assert_eq!(rows, ["    if x {", "    }"]);
    }

    #[test]
    fn a_row_keeps_what_ends_it_and_says_where_its_stops_are() {
        let theme = TuiTheme::plain_unicode();
        let left = RowInk::default().say("1  ", theme.muted()).stop(
            Stop::Text,
            "Cap the delay at 30 seconds",
            theme.body(),
        );
        let right = RowInk::default().stop(Stop::Receipt, "3fa91c2", theme.muted());
        let row = pen(&theme, 24).between(left, right);
        assert_eq!(row.line.to_string(), "1  Cap the del…  3fa91c2");
        let spots: Vec<_> = row
            .spots
            .iter()
            .map(|spot| (spot.column, spot.cells))
            .collect();
        assert_eq!(spots, [(3, 12), (17, 7)]);
    }
}
