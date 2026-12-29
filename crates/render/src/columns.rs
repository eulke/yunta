//! Styled text set in a number of columns, for whatever prints in cells of one width.
//!
//! Words are kept whole while they fit. A space that must not break (`\u{a0}`) holds two words
//! together and prints as a plain one, so a number never parts from the noun before it.
//!
//! [`fitted`] is a document that a terminal prints whole. A terminal gives each row of a table one
//! line and cuts what is longer, which is right for names and counts and loses the end of a
//! sentence. It also goes back to the first column when a numbered line wraps.

use surco_core::{
    Block, ColumnWidth, Document, KeyValueRow, ListItem, RichText, TableColumn, TableRow, TextRun,
    WrapMode,
};
use surco_term::{display_width, truncate_graphemes};
use surco_tokens::Tone;

/// A stretch of text with one style, whatever a style is for whoever prints it.
pub trait Styled: Clone {
    fn text(&self) -> &str;
    /// Other words in the same style.
    #[must_use]
    fn saying(&self, text: String) -> Self;
    fn looks_like(&self, other: &Self) -> bool;
}

impl Styled for surco_core::TextRun {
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
        self.saying(String::new()) == other.saying(String::new())
    }
}

/// The columns `line` takes.
#[must_use]
pub fn columns<S: Styled>(line: &[S]) -> usize {
    line.iter().map(|run| display_width(run.text())).sum()
}

/// What a line is made of, before it is known where it breaks.
enum Token<S> {
    /// Letters with no space between them, whatever their styles.
    Word(Vec<S>),
    Gap(Vec<S>),
    Break,
}

fn tokens<S: Styled>(runs: &[S]) -> Vec<Token<S>> {
    let mut tokens: Vec<Token<S>> = Vec::new();
    for run in runs {
        let mut rest = run.text();
        while let Some(first) = rest.chars().next() {
            let is_gap = |c: char| c.is_whitespace() && c != HELD;
            let ends = rest.find(|c: char| c == '\n' || is_gap(c) != is_gap(first));
            let (now, later) = match (first, ends) {
                ('\n', _) => rest.split_at(first.len_utf8()),
                (_, Some(at)) => rest.split_at(at),
                (_, None) => (rest, ""),
            };
            rest = later;
            if first == '\n' {
                tokens.push(Token::Break);
                continue;
            }
            let says: String = now
                .chars()
                .map(|c| if c.is_whitespace() { ' ' } else { c })
                .filter(|c| !c.is_control())
                .collect();
            let piece = run.saying(says);
            match tokens.last_mut() {
                Some(Token::Word(word)) if !is_gap(first) => word.push(piece),
                Some(Token::Gap(gap)) if is_gap(first) => gap.push(piece),
                _ if is_gap(first) => tokens.push(Token::Gap(vec![piece])),
                _ => tokens.push(Token::Word(vec![piece])),
            }
        }
    }
    tokens
}

fn longest_word<S: Styled>(runs: &[S]) -> usize {
    let words = tokens(runs).into_iter().map(|token| match token {
        Token::Word(word) => columns(&word),
        Token::Gap(_) | Token::Break => 0,
    });
    words.max().unwrap_or(0)
}

/// `word` in lines of `width` columns, for one no line has room for.
fn cut<S: Styled>(word: &[S], width: usize) -> Vec<Vec<S>> {
    let whole: String = word.iter().map(Styled::text).collect();
    let mut lines = Vec::new();
    let mut from = 0;
    while let Some(rest) = whole.get(from..).filter(|rest| !rest.is_empty()) {
        let to = from + first_line(rest, width).len();
        let mut start = 0;
        let parts = word.iter().filter_map(|run| {
            let text = run.text();
            let here = |at: usize| at.saturating_sub(start).min(text.len());
            let part = text.get(here(from)..here(to)).filter(|it| !it.is_empty());
            start += text.len();
            part.map(|part| run.saying(part.to_owned()))
        });
        lines.push(parts.collect());
        from = to;
    }
    lines
}

/// What of `word` goes on its first line of `width` columns. It ends after a sign that joins two
/// parts of the word when that fills over half of the line, as a person would break a path.
fn first_line(word: &str, width: usize) -> &str {
    let fits = word.get(..truncate_graphemes(word, width, "").len());
    match fits {
        // One sign wider than a whole line still goes somewhere.
        None | Some("") => word,
        Some(fits) if fits.len() == word.len() => word,
        Some(fits) => {
            let after = |signs: &[char]| {
                let end = fits.rfind(signs).map(|at| at + 1);
                end.filter(|end| end * 2 > fits.len())
            };
            // A dot comes last, because it holds a name and its ending together.
            let end = after(&['/', '-', '_']).or_else(|| after(&['.']));
            end.and_then(|end| fits.get(..end)).unwrap_or(fits)
        }
    }
}

/// Neighbours of the same style as one run.
#[must_use]
pub fn joined<S: Styled>(line: Vec<S>) -> Vec<S> {
    let mut joined: Vec<S> = Vec::new();
    for run in line {
        match joined.last_mut() {
            _ if run.text().is_empty() => {}
            Some(last) if last.looks_like(&run) => {
                *last = last.saying(format!("{}{}", last.text(), run.text()));
            }
            _ => joined.push(run),
        }
    }
    joined
}

/// `runs` in lines of `width` columns at most. A new line in the text starts one. Nothing to say
/// takes no line.
#[must_use]
pub fn wrapped<S: Styled>(runs: &[S], width: usize) -> Vec<Vec<S>> {
    let width = width.max(1);
    let mut lines: Vec<Vec<S>> = Vec::new();
    let mut line: Vec<S> = Vec::new();
    let mut gap: Vec<S> = Vec::new();
    for token in tokens(runs) {
        match token {
            Token::Break => {
                lines.push(std::mem::take(&mut line));
                gap.clear();
            }
            Token::Gap(space) => gap = space,
            Token::Word(word) => {
                let fits = columns(&line) + columns(&gap) + columns(&word) <= width;
                if line.is_empty() || !fits {
                    gap.clear();
                }
                if !line.is_empty() && !fits {
                    lines.push(std::mem::take(&mut line));
                }
                line.append(&mut gap);
                let mut cut = cut(&word, width);
                let last = cut.pop().unwrap_or_default();
                lines.extend(cut);
                line.extend(last);
            }
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines.into_iter().map(joined).collect()
}

/// A space where no line breaks, and that a terminal keeps at the start of one.
const HELD: char = '\u{a0}';
/// The room between two columns of a table.
const GAP: usize = 2;
/// The columns a callout keeps at its side for its mark.
const CALLOUT: usize = 2;
/// The columns the mark of a list takes.
const BULLET: usize = 2;
/// Under these columns a terminal prints a table of three or more columns as the facts of each row,
/// and a row in several lines would be several.
const NARROWEST_TABLE: usize = 34;

/// `doc` for a terminal of `width` columns: a table with a column of sentences
/// ([`ColumnWidth::Grow`]) has them in as many lines as they need, and what goes after the number
/// or the sign of a line stays beside it.
#[must_use]
pub fn fitted(doc: &Document, width: usize) -> Document {
    Document {
        blocks: fitted_blocks(&doc.blocks, width),
        ..doc.clone()
    }
}

/// What a terminal printed of a [`fitted`] document, with plain spaces alone, so a person who
/// copies or searches it finds the text as it reads.
#[must_use]
pub fn plain_spaces(printed: &str) -> String {
    printed.replace(HELD, " ")
}

fn fitted_blocks(blocks: &[Block], width: usize) -> Vec<Block> {
    blocks
        .iter()
        .flat_map(|it| fitted_block(it, width))
        .collect()
}

fn fitted_block(block: &Block, width: usize) -> Vec<Block> {
    vec![match block {
        Block::Section {
            level,
            title,
            subtitle,
            children,
        } => Block::Section {
            level: *level,
            title: title.clone(),
            subtitle: subtitle.clone(),
            children: fitted_blocks(children, width),
        },
        Block::Callout {
            tone,
            icon,
            title,
            body,
        } => Block::Callout {
            tone: *tone,
            icon: *icon,
            title: title.clone(),
            body: fitted_blocks(body, width.saturating_sub(CALLOUT)),
        },
        Block::List { items, .. } => match hung(items.iter().map(|it| &it.content), width) {
            Some(lines) if items.iter().all(|it| it.children.is_empty()) => Block::paragraph(lines),
            _ => list_with(block, |it| fitted_blocks(it, width.saturating_sub(BULLET))),
        },
        Block::Paragraph {
            role,
            wrap: WrapMode::Wrap,
            content,
        } => Block::Paragraph {
            role: *role,
            wrap: WrapMode::Wrap,
            content: hung([content], width).unwrap_or_else(|| content.clone()),
        },
        // A terminal gives the keys half of its columns and cuts the ones that need more.
        Block::KeyValue { rows } if rows.iter().any(|it| display_width(&it.key) > width / 2) => {
            return rows.iter().map(as_line).collect();
        }
        Block::Table {
            caption,
            columns,
            rows,
            empty,
        } if columns
            .iter()
            .any(|it| matches!(it.width, ColumnWidth::Grow(_))) =>
        {
            return match in_lines(columns, rows, width) {
                Some(rows) => vec![Block::Table {
                    caption: caption.clone(),
                    columns: columns.clone(),
                    rows,
                    empty: empty.clone(),
                }],
                None => {
                    let facts = rows.iter().flat_map(|it| as_facts(columns, it));
                    fitted_blocks(&facts.collect::<Vec<_>>(), width)
                }
            };
        }
        _ => block.clone(),
    }]
}

/// `key: value` in as many lines as it takes.
fn as_line(row: &KeyValueRow) -> Block {
    let key = TextRun::plain(format!("{}: ", row.key)).tone(Tone::Muted);
    let value = row.value.runs.iter().cloned();
    let hint = row.hint.iter().map(|hint| {
        let hint = TextRun::plain(format!(" ({hint})"));
        hint.tone(Tone::Muted)
    });
    Block::paragraph(RichText {
        runs: [key].into_iter().chain(value).chain(hint).collect(),
    })
}

fn list_with(list: &Block, children: impl Fn(&[Block]) -> Vec<Block>) -> Block {
    let Block::List { ordered, items } = list else {
        return list.clone();
    };
    let items = items.iter().map(|item| ListItem {
        children: children(&item.children),
        ..item.clone()
    });
    Block::List {
        ordered: *ordered,
        items: items.collect(),
    }
}

/// The lines of `texts`, each beside the mark it opens with, when each text opens with one. A
/// line that opens with none goes on under the one before it.
fn hung<'a>(texts: impl IntoIterator<Item = &'a RichText>, width: usize) -> Option<RichText> {
    let mut rows: Vec<(TextRun, Vec<Vec<TextRun>>)> = Vec::new();
    for text in texts {
        let mut opens = true;
        for line in lines_of(text) {
            match marked(&line) {
                Some((mark, rest)) => rows.push((mark, vec![rest])),
                None if opens => return None,
                None => rows.last_mut()?.1.push(line),
            }
            opens = false;
        }
    }
    let marks = rows.iter().map(|(mark, _)| display_width(&mark.text));
    let column = marks.max()? + 1;
    let room = width.saturating_sub(column);
    let mut runs: Vec<TextRun> = Vec::new();
    for (mark, lines) in rows {
        let mut lines = lines.into_iter();
        let mut body = wrapped(&lines.next().unwrap_or_default(), room);
        body.extend(lines.flat_map(|line| goes_under(line, room)));
        for line in beside(&mark, column, body) {
            if !runs.is_empty() {
                runs.push(TextRun::plain("\n"));
            }
            runs.extend(line);
        }
    }
    Some(RichText { runs: joined(runs) })
}

/// `lines` from `column` on, the first one after `mark`.
fn beside(mark: &TextRun, column: usize, lines: Vec<Vec<TextRun>>) -> Vec<Vec<TextRun>> {
    let after = column.saturating_sub(display_width(&mark.text));
    let mut lines = lines.into_iter();
    let mut first = vec![mark.clone(), TextRun::plain(" ".repeat(after))];
    first.extend(lines.next().unwrap_or_default());
    // A terminal drops the plain spaces a line opens with.
    let rest = lines.map(|mut line| {
        line.insert(0, TextRun::plain(HELD.to_string().repeat(column)));
        line
    });
    [first].into_iter().chain(rest).collect()
}

/// A line under a marked one, in lines of `width`. The mark of a list is the one a terminal prints.
fn goes_under(mut line: Vec<TextRun>, width: usize) -> Vec<Vec<TextRun>> {
    let Some(first) = line.first_mut() else {
        return Vec::new();
    };
    let text = first.text.trim_start();
    let Some(item) = text.strip_prefix("- ") else {
        first.text = text.to_owned();
        return wrapped(&line, width);
    };
    first.text = item.to_owned();
    let lines = wrapped(&line, width.saturating_sub(BULLET));
    beside(&TextRun::plain("•"), BULLET, lines)
}

fn lines_of(text: &RichText) -> Vec<Vec<TextRun>> {
    let mut lines = vec![Vec::new()];
    for run in &text.runs {
        for (at, piece) in run.text.split('\n').enumerate() {
            if at > 0 {
                lines.push(Vec::new());
            }
            if let Some(line) = lines.last_mut().filter(|_| !piece.is_empty()) {
                line.push(run.saying(piece.to_owned()));
            }
        }
    }
    lines
}

/// The mark a line opens with and what goes after it: `12.`, or a sign alone that is no letter.
fn marked(line: &[TextRun]) -> Option<(TextRun, Vec<TextRun>)> {
    let (first, rest) = line.split_first()?;
    let (mark, after) = first.text.split_once(' ')?;
    let number = mark.strip_suffix('.').unwrap_or_default();
    let numbered = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
    let signed = !mark.is_ascii() && mark.chars().count() == 1;
    let signed = signed && !mark.chars().any(char::is_alphanumeric);
    if !numbered && !signed {
        return None;
    }
    let after = first.saying(after.to_owned());
    let after = (!after.text.is_empty()).then_some(after);
    Some((
        first.saying(mark.to_owned()),
        after.into_iter().chain(rest.to_vec()).collect(),
    ))
}

/// The rows of a table with each cell in as many lines as it needs. None when its columns have no
/// room side by side for their names and for the longest word of each.
fn in_lines(titles: &[TableColumn], rows: &[TableRow], width: usize) -> Option<Vec<TableRow>> {
    if titles.len() > 2 && width < NARROWEST_TABLE {
        return None;
    }
    let cells = |at: usize| rows.iter().filter_map(move |row| row.cells.get(at));
    let widest = |at: usize| cells(at).map(|cell| columns(&cell.runs)).max().unwrap_or(0);
    let floors = titles.iter().enumerate().map(|(at, title)| {
        let words = cells(at).map(|cell| longest_word(&cell.runs));
        words.max().unwrap_or(0).max(display_width(&title.title))
    });
    let floors: Vec<usize> = floors.collect();
    let gaps = GAP * titles.len().saturating_sub(1);
    // What is left once every column has its least.
    let mut spare = width.checked_sub(gaps + floors.iter().sum::<usize>())?;
    // The narrow columns take what they need, and the wide ones share the rest.
    let mut wants: Vec<(usize, usize)> = floors
        .iter()
        .enumerate()
        .map(|(at, floor)| (widest(at).saturating_sub(*floor), at))
        .collect();
    wants.sort_unstable();
    let mut widths = floors.clone();
    let mut left = wants.len();
    for (want, at) in wants {
        let given = want.min(spare / left.max(1));
        spare -= given;
        left -= 1;
        if let Some(width) = widths.get_mut(at) {
            *width += given;
        }
    }
    let wrap = |row: &TableRow| {
        let cells = row.cells.iter().zip(&widths);
        let cells: Vec<Vec<Vec<TextRun>>> = cells
            .map(|(cell, wide)| wrapped(&cell.runs, *wide))
            .collect();
        let height = cells.iter().map(Vec::len).max().unwrap_or(0);
        let line = |at: usize| {
            let runs = cells.iter().map(|cell| cell.get(at).cloned());
            let cells = runs.map(|runs| RichText {
                runs: runs.unwrap_or_default(),
            });
            TableRow {
                cells: cells.collect(),
                tone: row.tone,
            }
        };
        (0..height).map(line).collect::<Vec<_>>()
    };
    let rows: Vec<Vec<TableRow>> = rows.iter().map(wrap).collect();
    // One line each needs nothing between them. Longer ones run into each other without it.
    let apart = rows.iter().any(|lines| lines.len() > 1);
    let mut all = Vec::new();
    for lines in rows {
        if apart && !all.is_empty() {
            all.push(TableRow::new(Vec::new()));
        }
        all.extend(lines);
    }
    Some(all)
}

/// A row of a table that does not fit: its first cell, then each of the others by its name.
fn as_facts(titles: &[TableColumn], row: &TableRow) -> Vec<Block> {
    let mut cells = titles.iter().zip(&row.cells);
    let first = cells.next().map(|(_, cell)| Block::paragraph(cell.clone()));
    let facts = cells.map(|(column, cell)| KeyValueRow::new(column.title.clone(), cell.clone()));
    let facts = Block::KeyValue {
        rows: facts.collect(),
    };
    first.into_iter().chain([facts]).collect()
}

#[cfg(test)]
mod tests {
    use surco_cli::{ColorDepth, GlyphSet, Terminal};
    use surco_tokens::Theme;

    use super::*;

    fn texts(lines: Vec<Vec<TextRun>>) -> Vec<String> {
        let texts = lines.into_iter().map(|runs| RichText { runs }.plain_text());
        texts.collect()
    }

    fn plain(text: &str, width: usize) -> Vec<String> {
        texts(wrapped(&[TextRun::plain(text)], width))
    }

    #[test]
    fn words_stay_whole_until_one_is_wider_than_the_line() {
        assert_eq!(
            plain("the old table is gone", 9),
            ["the old", "table is", "gone"]
        );
        assert_eq!(
            plain("a migrations/0084.sql b", 8),
            ["a", "migratio", "ns/0084.", "sql b"]
        );
        assert_eq!(plain("one\ntwo", 20), ["one", "two"]);
        assert_eq!(plain("", 20), Vec::<String>::new());
        // Two columns for each sign: four of them do not fit in seven.
        assert_eq!(plain("発票発票", 7), ["発票発", "票"]);
    }

    #[test]
    fn a_word_no_line_has_room_for_breaks_where_its_parts_join() {
        assert_eq!(
            plain("see invoices-from-october-to-december-2026.pdf", 40),
            ["see", "invoices-from-october-to-december-", "2026.pdf"]
        );
        assert_eq!(
            plain("com.example.invoices.Exporter", 22),
            ["com.example.invoices.", "Exporter"]
        );
        // One that joins too early would leave the line almost empty.
        assert_eq!(plain("/abcdefghijkl", 8), ["/abcdefg", "hijkl"]);
        let styles = [
            TextRun::plain("src/"),
            TextRun::plain("a_long_name").strong(),
        ];
        let lines = wrapped(&styles, 12);
        assert_eq!(texts(lines.clone()), ["src/a_long_", "name"]);
        assert_eq!(lines[0].len(), 2, "the styles stay: {lines:?}");
    }

    #[test]
    fn a_word_of_two_styles_is_one_word_and_a_held_space_does_not_break() {
        let runs = [
            TextRun::plain("see "),
            TextRun::plain("step\u{a0}"),
            TextRun::plain("12").strong(),
            TextRun::plain(", then go"),
        ];
        assert_eq!(texts(wrapped(&runs, 9)), ["see", "step 12,", "then go"]);
        let first = wrapped(&runs, 40);
        assert_eq!(first[0].len(), 3, "the styles stay: {first:?}");
    }

    /// `blocks` as a terminal of `width` columns prints them, once they are fitted to it.
    fn printed(blocks: Vec<Block>, width: u16) -> String {
        let doc = blocks.into_iter().fold(Document::new(), Document::with);
        let doc = fitted(&doc, usize::from(width));
        let (theme, glyphs) = (Theme::dark(), GlyphSet::Unicode);
        let terminal = Terminal::new(width, theme, ColorDepth::Plain, glyphs, false);
        plain_spaces(&terminal.draw(&doc))
    }

    fn table(columns: &[&str], rows: &[&[&str]]) -> Block {
        let columns = columns.iter().map(|title| {
            let column = TableColumn::new(*title);
            column.width(ColumnWidth::Grow(1))
        });
        let row = |cells: &&[&str]| {
            let cells = cells.iter().map(|cell| RichText::plain(*cell));
            TableRow::new(cells.collect())
        };
        Block::Table {
            caption: None,
            columns: columns.collect(),
            rows: rows.iter().map(row).collect(),
            empty: None,
        }
    }

    #[test]
    fn a_table_of_sentences_breaks_them_where_a_terminal_would_cut_them() {
        let says = [
            [
                "The longest wait",
                "512 seconds between two tries",
                "30 seconds",
            ],
            [
                "Tries in a day",
                "28",
                "144 for one address that never answers",
            ],
        ];
        let rows: Vec<&[&str]> = says.iter().map(|row| &row[..]).collect();
        let printed = |width| printed(vec![table(&["What", "Today", "After"], &rows)], width);
        for width in [20, 36, 60, 120] {
            let printed = printed(width);
            assert!(!printed.contains('…'), "at {width}:\n{printed}");
            for word in says.iter().flatten().flat_map(|cell| cell.split(' ')) {
                assert!(printed.contains(word), "{word} at {width}:\n{printed}");
            }
            for line in printed.lines() {
                assert!(
                    display_width(line) <= usize::from(width),
                    "at {width}: {line}"
                );
            }
        }
        assert_eq!(
            printed(120).lines().count(),
            4,
            "a wide one has a line each"
        );
    }

    #[test]
    fn a_key_wider_than_half_of_the_terminal_is_not_cut() {
        let rows = || {
            let row = KeyValueRow::new("What could go wrong here", RichText::plain("It stops."));
            vec![Block::KeyValue { rows: vec![row] }]
        };
        assert_eq!(
            printed(rows(), 36).trim_end(),
            "What could go wrong here: It stops."
        );
        assert_eq!(
            printed(rows(), 60).trim_end(),
            "What could go wrong here  It stops."
        );
    }

    #[test]
    fn what_wraps_after_a_number_or_a_sign_stays_beside_it() {
        let numbered = Block::paragraph(RichText::plain(
            "9. Cap the wait at thirty seconds\n   - It also says why\n10. Say it in the guide",
        ));
        let signed = Block::List {
            ordered: false,
            items: vec![
                ListItem::new("● One constant in the code"),
                ListItem::new("○ A key"),
            ],
        };
        let words = Block::paragraph(RichText::plain("I read 3 files. Then I stopped there."));
        let printed = printed(vec![numbered, signed, words], 20);
        let lines: Vec<&str> = printed.lines().map(str::trim_end).collect();
        assert_eq!(
            lines,
            [
                "9.  Cap the wait at",
                "    thirty seconds",
                "    • It also says",
                "      why",
                "10. Say it in the",
                "    guide",
                "",
                "● One constant in",
                "  the code",
                "○ A key",
                "",
                "I read 3 files. Then",
                "I stopped there.",
            ],
            "{printed}"
        );
    }
}
