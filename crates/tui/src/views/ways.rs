//! The ways a run can go on with what its plan does not name, one under another.
//!
//! Settings offers them for a layer and the box of a plan for that plan alone, so both paint them
//! from here and a person reads the same list in the two places. The daemon says every word of
//! them.
//!
//! A sign says which one is picked, so nobody has to tell it by a color. One that cannot be picked
//! keeps its place in the quiet ink. Why is said to whoever stands on it: beside each of them it
//! would be the same sentence several times.

use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use surco_tokens::Tone;

use super::text_box::wrapped;
use crate::geometry::{display_width, sanitize_terminal_text};
use crate::theme::TuiTheme;

/// The cell a name starts at, after the sign, and everything under it.
pub(super) const NAMES_AT: usize = 3;

/// The cells between a name and its tag, and between the names and what they say.
const GAP: usize = 2;

/// From this width on, what each one says stands beside its name. In less, the names leave it a
/// column of too few words.
const BESIDE_FROM: usize = 70;

pub(super) struct Way<'a> {
    pub(super) name: &'a str,
    /// What stands beside the name.
    pub(super) tag: Option<&'a str>,
    pub(super) says: &'a str,
    pub(super) picked: bool,
    /// Why nobody can pick it here.
    pub(super) blocked: Option<&'a str>,
    /// The keys are on it.
    pub(super) is_on: bool,
}

/// A list of them in so many cells.
#[derive(Clone, Copy)]
pub(super) struct Ways<'t> {
    theme: &'t TuiTheme,
    cells: usize,
    /// The cells of the widest name, where what they say stands beside them.
    names: Option<usize>,
}

impl<'t> Ways<'t> {
    pub(super) fn of<'a>(
        ways: impl IntoIterator<Item = &'a Way<'a>>,
        cells: usize,
        theme: &'t TuiTheme,
    ) -> Self {
        let named = ways.into_iter().map(|way| named(way, theme));
        let widest = named.map(|(name, tag)| cells_of(&name, &tag)).max();
        let names = widest.filter(|_| cells >= BESIDE_FROM);
        Self {
            theme,
            cells,
            names,
        }
    }

    /// The cells what a way holds has, under its name.
    pub(super) const fn under(&self) -> usize {
        self.cells.saturating_sub(NAMES_AT)
    }

    /// `way` in rows. Its name starts the first one, after the sign.
    pub(super) fn rows(&self, way: &Way<'_>) -> Vec<Line<'static>> {
        let theme = self.theme;
        let (sign, tone) = if way.picked {
            (theme.in_force_glyph(), theme.tone(Tone::Accent))
        } else {
            (theme.not_in_force_glyph(), theme.muted())
        };
        let ink = match (way.blocked, way.picked) {
            // Under the cursor its reason is beside it, and the quiet ink is not read over the
            // color of the cursor.
            (Some(_), _) if !way.is_on => theme.muted(),
            (_, true) => theme.primary(),
            // A light terminal of 16 colors has one gray for the body and the quiet ink.
            (_, false) => theme.primary().remove_modifier(Modifier::BOLD),
        };
        let (name, tag) = named(way, theme);
        let mut first = vec![
            Span::styled(format!("{sign:<NAMES_AT$}"), tone),
            Span::styled(name.clone(), ink),
        ];
        let used = cells_of(&name, &tag);
        if !tag.is_empty() {
            first.push(Span::styled(
                format!("{}{tag}", " ".repeat(GAP)),
                theme.muted(),
            ));
        }
        let column = self.names.map_or(0, |names| names + GAP);
        let room = self.under().saturating_sub(column).max(1);
        let quiet = |text: &str| {
            let text = theme.words(&sanitize_terminal_text(text));
            let rows = wrapped(&text, room).into_iter();
            rows.map(|row| Span::styled(row, theme.muted()))
                .collect::<Vec<_>>()
        };
        let mut says = quiet(way.says);
        says.extend((way.blocked.filter(|_| way.is_on)).map_or_else(Vec::new, quiet));
        let mut says = says.into_iter();
        if self.names.is_some() {
            first.push(Span::raw(" ".repeat(column.saturating_sub(used))));
            first.extend(says.next());
        }
        let indent = " ".repeat(NAMES_AT + column);
        let rest = says.map(|says| Line::from(vec![Span::raw(indent.clone()), says]));
        std::iter::once(Line::from(first)).chain(rest).collect()
    }
}

/// The name of `way` and its tag, as this terminal shows them.
fn named(way: &Way<'_>, theme: &TuiTheme) -> (String, String) {
    let clean = |text: &str| theme.words(&sanitize_terminal_text(text));
    (clean(way.name), clean(way.tag.unwrap_or_default()))
}

fn cells_of(name: &str, tag: &str) -> usize {
    let tag = match display_width(tag) {
        0 => 0,
        cells => GAP + cells,
    };
    display_width(name) + tag
}
