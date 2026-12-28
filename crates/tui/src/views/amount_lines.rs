//! The lines of Settings that hold more than one amount: a limit with its cost and its tokens, and
//! a model with what each kind of token costs.
//!
//! The fields come with the name of the line they share, [`ConfigField::row`], and each of them is
//! edited by itself, so the cursor is on one amount and never on the line. Where the amounts of a
//! section do not fit beside its names they go under them, for all of its lines alike.

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use yunta_domain::settings::ConfigField;

use super::popup::flow;
use crate::geometry::{display_width, pad_to_width};
use crate::theme::TuiTheme;

/// The cells between two amounts, more than between the words of one.
const APART: usize = 3;

/// The cells the sign of the cursor takes before a name.
const CURSOR: usize = 2;

/// An amount as the line says it.
#[derive(Debug, Clone)]
pub(super) struct Amount {
    pub(super) words: String,
    pub(super) ink: Style,
}

/// How wide the names and the amounts of a section are.
#[derive(Debug, Clone)]
pub(super) struct Columns {
    name: usize,
    /// Empty where the amounts go under the names.
    amounts: Vec<usize>,
}

impl Columns {
    /// The columns of the `lines` of a section, in `width` cells.
    pub(super) fn of<'a>(
        lines: impl IntoIterator<Item = &'a [ConfigField]>,
        says: impl Fn(&ConfigField) -> Amount,
        width: usize,
    ) -> Self {
        let (mut name, mut amounts): (usize, Vec<usize>) = (0, Vec::new());
        for line in lines {
            name = name.max(display_width(name_of(line)));
            amounts.resize(amounts.len().max(line.len()), 0);
            for (cells, field) in amounts.iter_mut().zip(line) {
                *cells = (*cells).max(display_width(&labelled(field, &says(field))));
            }
        }
        let taken: usize = amounts.iter().map(|cells| APART + cells).sum();
        if CURSOR + name + taken > width {
            amounts.clear();
        }
        Self { name, amounts }
    }

    /// `line` with the cursor on the amount `on`, or on none of it.
    pub(super) fn paint(
        &self,
        line: &[ConfigField],
        says: impl Fn(&ConfigField) -> Amount,
        on: Option<usize>,
        width: usize,
        theme: &TuiTheme,
    ) -> Vec<Line<'static>> {
        let cursor = if on.is_some() {
            theme.cursor_glyph()
        } else {
            " "
        };
        let cells = CURSOR.saturating_sub(display_width(cursor));
        let name = pad_to_width(name_of(line), self.name, theme.ellipsis());
        let name = format!("{cursor}{}{name}", " ".repeat(cells));
        let ink = if on.is_some() {
            theme.primary()
        } else {
            theme.body()
        };
        let amounts = line.iter().enumerate().map(|(at, field)| {
            let amount = says(field);
            let words = theme.words(&labelled(field, &amount));
            let ink = if on == Some(at) {
                theme.selected()
            } else {
                amount.ink
            };
            Span::styled(words, ink)
        });
        if self.amounts.is_empty() {
            let indent = CURSOR + APART;
            let under = flow(
                amounts.map(|amount| (vec![amount], false)),
                APART,
                width.saturating_sub(indent).max(1),
            );
            let under = under.lines.into_iter().map(|mut line| {
                line.spans.insert(0, Span::raw(" ".repeat(indent)));
                line
            });
            return std::iter::once(Line::styled(name, ink))
                .chain(under)
                .collect();
        }
        let mut spans = vec![Span::styled(name, ink)];
        for (amount, cells) in amounts.zip(&self.amounts) {
            let blank = cells.saturating_sub(amount.width());
            spans.push(Span::raw(" ".repeat(APART)));
            spans.push(amount);
            spans.push(Span::raw(" ".repeat(blank)));
        }
        vec![Line::from(spans)]
    }
}

fn name_of(line: &[ConfigField]) -> &str {
    let row = line.first().and_then(|field| field.row.as_deref());
    row.unwrap_or_default()
}

fn labelled(field: &ConfigField, amount: &Amount) -> String {
    format!("{} {}", field.label, amount.words)
}
