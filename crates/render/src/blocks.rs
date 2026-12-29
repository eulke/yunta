//! Ergonomic `surco-core` [`Document`] and [`Block`] builders shared across
//! `yunta-render` views, plan documents, and protocol method renderers.

use surco_core::{
    Badge, BadgeVariant, Block, CodeLine, ColumnAlign, ColumnWidth, Document, HeadingLevel,
    IconKind, KeyValueRow, ListItem, RichText, TableColumn, TableRow, TextRun, WrapMode,
};
use surco_tokens::{Tone, TypeRole};

/// Builds a [`Document`] with a plain title.
#[must_use]
pub(crate) fn titled_doc(title: impl Into<String>) -> Document {
    Document::new().title(title)
}

/// Builds a [`Document`] with a title and a single status badge row.
#[must_use]
pub(crate) fn headline_doc(
    tone: Tone,
    icon: Option<IconKind>,
    title: impl Into<String>,
    state: impl Into<String>,
) -> Document {
    let mut badge = Badge::new(state).variant(BadgeVariant::Soft).tone(tone);
    if let Some(ic) = icon {
        badge = badge.icon(ic);
    }
    Document::new().title(title).with(Block::BadgeRow {
        badges: vec![badge],
    })
}

/// Builds a [`Document`] with a ribbon-like header (title, status badge, and edge counter).
#[must_use]
pub(crate) fn ribbon_doc(
    title: impl Into<String>,
    state: impl Into<String>,
    tone: Tone,
    edge: impl Into<String>,
) -> Document {
    let state_badge = Badge::new(state).variant(BadgeVariant::Soft).tone(tone);
    let edge_badge = Badge::new(edge)
        .variant(BadgeVariant::Outline)
        .tone(Tone::Muted);
    Document::new().title(title).with(Block::BadgeRow {
        badges: vec![state_badge, edge_badge],
    })
}

/// Builds a plain body [`Block::Paragraph`].
#[must_use]
pub(crate) fn prose(text: impl Into<String>) -> Block {
    Block::Paragraph {
        role: TypeRole::Body,
        wrap: WrapMode::Wrap,
        content: RichText::plain(text),
    }
}

/// Builds a muted single-note [`Block::Paragraph`].
#[must_use]
pub(crate) fn note(text: impl Into<String>) -> Block {
    Block::Paragraph {
        role: TypeRole::Body,
        wrap: WrapMode::Wrap,
        content: RichText::toned(Tone::Muted, text),
    }
}

/// Builds a muted [`Block::Paragraph`] that names `code`, a command or a setting to look at.
#[must_use]
pub(crate) fn hint(before: &str, code: &str, after: &str) -> Block {
    Block::Paragraph {
        role: TypeRole::Body,
        wrap: WrapMode::Wrap,
        content: RichText::toned(Tone::Muted, before)
            .push_code(code)
            .push_tone(Tone::Muted, after),
    }
}

/// Builds a [`KeyValueRow`] with plain value text.
#[must_use]
pub(crate) fn kv(key: impl Into<String>, value: impl Into<String>) -> KeyValueRow {
    KeyValueRow::new(key, RichText::plain(value))
}

/// Builds a [`KeyValueRow`] with inline-code styled value text for identifiers, paths, or tokens.
#[must_use]
pub(crate) fn kv_code(key: impl Into<String>, value: impl Into<String>) -> KeyValueRow {
    KeyValueRow::new(key, RichText::new().push_code(value))
}

/// Wraps key/value rows in a [`Block::KeyValue`].
#[must_use]
pub(crate) fn kv_block(rows: Vec<KeyValueRow>) -> Block {
    Block::KeyValue { rows }
}

/// Builds a level-2 [`Block::Section`] with a strong heading.
#[must_use]
pub(crate) fn section(title: impl Into<String>, children: Vec<Block>) -> Block {
    section_of_words(RichText::toned(Tone::Strong, title), children)
}

/// Builds a level-2 [`Block::Section`] whose heading has styles of its own.
#[must_use]
pub(crate) const fn section_of_words(title: RichText, children: Vec<Block>) -> Block {
    Block::Section {
        level: Some(HeadingLevel::H2),
        title,
        subtitle: None,
        children,
    }
}

/// Builds a level-2 [`Block::Section`] with an explicitly toned heading.
#[must_use]
pub(crate) fn section_toned(tone: Tone, title: impl Into<String>, children: Vec<Block>) -> Block {
    Block::Section {
        level: Some(HeadingLevel::H2),
        title: RichText::toned(tone, title),
        subtitle: None,
        children,
    }
}

/// Builds a level-3 subsection [`Block::Section`].
#[must_use]
pub(crate) fn subsection(tone: Tone, title: impl Into<String>, children: Vec<Block>) -> Block {
    Block::Section {
        level: Some(HeadingLevel::H3),
        title: RichText::toned(tone, title),
        subtitle: None,
        children,
    }
}

/// Builds an error [`Block::Callout`] with an optional fix hint.
#[must_use]
pub(crate) fn problem_callout(title: impl Into<String>, fix: Option<&str>) -> Block {
    Block::Callout {
        tone: Tone::Danger,
        icon: Some(IconKind::Warning),
        title: Some(RichText::toned(Tone::Danger, title)),
        body: fix.and_then(fix_line).map(prose).into_iter().collect(),
    }
}

/// `fix: Pick a version.`, as every surface says what to do about a problem. `None` when there is
/// nothing to say.
#[must_use]
pub(crate) fn fix_line(fix: &str) -> Option<String> {
    (!fix.trim().is_empty()).then(|| format!("fix: {fix}"))
}

/// Builds a numbered or bulleted [`Block::List`] from plain string items.
#[must_use]
pub(crate) fn list_block(ordered: bool, items: Vec<String>) -> Block {
    Block::List {
        ordered,
        items: items
            .into_iter()
            .map(|text| ListItem::new(RichText::plain(text)))
            .collect(),
    }
}

/// Builds a plain [`Block::CodeBlock`] from raw text.
#[must_use]
pub(crate) fn code_block(
    title: impl Into<String>,
    language: Option<String>,
    content: &str,
) -> Block {
    let lines = content
        .lines()
        .enumerate()
        .map(|(idx, line)| {
            let num = u32::try_from(idx + 1).unwrap_or(u32::MAX);
            CodeLine::new(RichText::plain(line)).number(num)
        })
        .collect();
    Block::CodeBlock {
        title: Some(title.into()),
        caption: None,
        language,
        lines,
    }
}

/// Builds a left-aligned table column.
#[must_use]
pub(crate) fn col_left(title: impl Into<String>) -> TableColumn {
    TableColumn::new(title).align(ColumnAlign::Left)
}

/// Builds a right-aligned numeric table column.
#[must_use]
pub(crate) fn col_right(title: impl Into<String>) -> TableColumn {
    TableColumn::new(title)
        .align(ColumnAlign::Right)
        .width(ColumnWidth::Shrink)
}

/// Builds a [`Block::Table`] from columns and rows.
#[must_use]
pub(crate) fn table_block(columns: Vec<TableColumn>, rows: Vec<TableRow>) -> Block {
    Block::Table {
        caption: None,
        columns,
        rows,
        empty: None,
    }
}

/// Builds a plain table cell.
#[must_use]
pub(crate) fn cell_plain(text: impl Into<String>) -> RichText {
    RichText::plain(text)
}

/// Builds a table cell in code, which a forge never reads as Markdown or as somebody's name.
#[must_use]
pub(crate) fn cell_code(text: impl Into<String>) -> RichText {
    RichText::new().push_code(text)
}

/// Builds a toned table cell.
#[must_use]
pub(crate) fn cell_toned(tone: Tone, text: impl Into<String>) -> RichText {
    RichText::toned(tone, text)
}

/// Builds a strong table cell.
#[must_use]
pub(crate) fn cell_strong(text: impl Into<String>) -> RichText {
    RichText::from(TextRun::plain(text).tone(Tone::Strong).strong())
}
