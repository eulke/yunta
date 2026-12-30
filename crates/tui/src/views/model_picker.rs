//! The model picker in text, for its three places: a row of New run, the model a stopped run goes
//! on with, and the rule of an agent profile in Settings.
//!
//! [`popup`] turns an [`OpenModels`] and where its keys are into a [`Popup`]: the search over the
//! list, the providers with their models, and under them the dock and the last line, which stay
//! while the list scrolls. A place says the title and what only it has in [`Extras`].
//!
//! A provider has no mark here: its name heads its models. What the web says with color is a sign
//! or a word too: the picked row, the level in force, what cannot be picked.

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use surco_tokens::Tone;
use yunta_domain::id::ProviderId;
use yunta_render::model_picker::{
    About, EffortNote, EffortView, Footer, Row, Section, EFFORT, LOOK_FOR_NEW_MODELS,
};

use super::popup::{ends, flow, on_border, rule, Popup, Region};
use super::text_box::{wrapped, written_text};
use crate::geometry::{display_width, pad_to_width, truncate_to_width};
use crate::intent::TextEditBuffer;
use crate::state::model_picker::{ModelKeys, OpenModels, Spot};
use crate::state::new_run::picker_cells;
use crate::theme::TuiTheme;

/// The widest the picker gets: a model and its tag read as one line, and the widest set of effort
/// levels of today takes one row.
const MODEL_CELLS: usize = 56;

/// The rows of a list that stay in view beside what opened it: a provider with its models, and the
/// start of the next one. Who takes over from an agent profile has as many, which hold what an empty list
/// says and what it can take.
pub(super) const LIST_ROWS: usize = 8;

/// The rows what a model is for takes. Most models say it in one, and the dock keeps its place
/// when the next one needs two.
const ABOUT_ROWS: usize = 2;

/// The rows the effort takes at least: its heading and its levels. A model without levels keeps
/// them, so the dock does not move.
const EFFORT_ROWS: usize = 2;

/// The cells before the name of a model: its sign and a space.
const SIGN_CELLS: usize = 2;

/// What a place puts in the picker beside what every picker has.
#[derive(Default)]
pub(super) struct Extras {
    pub(super) title: String,
    /// Over the search.
    pub(super) head: Vec<Line<'static>>,
    /// Under the effort.
    pub(super) dock: Vec<Line<'static>>,
}

/// The width of a picker in a terminal of `cols`.
pub(super) fn model_cells(cols: usize) -> usize {
    picker_cells(cols).min(MODEL_CELLS)
}

/// The keys every picker has, the ones a person needs first at the front.
pub(super) fn keys<P>(
    keys: &ModelKeys,
    open: &OpenModels<'_, P>,
    theme: &TuiTheme,
) -> Vec<(&'static str, &'static str)> {
    let enter = match keys.spot(open) {
        Spot::Older(provider) => {
            let mut sections = open.sections.iter();
            let section = sections.find(|section| section.provider == provider);
            let older = section.and_then(|section| section.older.as_ref());
            if older.is_some_and(|older| older.open) {
                "close"
            } else {
                "open"
            }
        }
        Spot::FollowLatest | Spot::OwnEffort | Spot::LookForNew => "take it",
        Spot::Search => "first match",
        Spot::List | Spot::Effort => "done",
    };
    if keys.writes(open) {
        return vec![
            ("Enter", enter),
            (theme.down_key(), "list"),
            (
                "Esc",
                if keys.search.is_empty() {
                    "back"
                } else {
                    "clear"
                },
            ),
        ];
    }
    let mut hints = vec![
        (theme.up_down_keys(), "model"),
        (theme.left_right_keys(), "effort"),
    ];
    hints.extend(open.search.map(|_| ("/", "search")));
    hints.push(("Enter", enter));
    hints
}

pub(super) fn popup<P>(
    keys: &ModelKeys,
    open: &OpenModels<'_, P>,
    footer: &Footer,
    extras: Extras,
    width: usize,
    theme: &TuiTheme,
) -> Popup {
    let picker = Painter {
        open,
        spot: keys.spot(open),
        theme,
        width: Popup::inside(width),
    };
    let heading = theme.words(&extras.title);
    let mut head = Region::default();
    let on_the_border = on_border(&heading, width);
    if on_the_border.is_empty() {
        head.extend(wrapped(&heading, picker.width), theme.primary());
    }
    head.lines.extend(extras.head);
    if let Some(placeholder) = open.search {
        let writes = picker.spot == Spot::Search;
        head.append(search(
            &keys.search,
            placeholder,
            writes,
            picker.width,
            theme,
        ));
    }
    if !head.lines.is_empty() {
        head.push(rule(picker.width, theme));
    }
    let mut foot = Region::default();
    foot.push(rule(picker.width, theme));
    foot.lines.extend(picker.about());
    foot.lines.extend(picker.effort());
    foot.lines.extend(extras.dock);
    foot.push(rule(picker.width, theme));
    foot.lines.extend(picker.footer(footer));
    let fixed = 2 + head.lines.len() + foot.lines.len();
    Popup {
        heading: on_the_border,
        head,
        list: picker.list(),
        foot,
        width,
        least: fixed + LIST_ROWS,
        covers: true,
    }
}

/// The line of a search, whose text cursor shows while the person `writes` there.
pub(super) fn search(
    text: &TextEditBuffer,
    placeholder: &str,
    writes: bool,
    width: usize,
    theme: &TuiTheme,
) -> Region {
    let sign = "/ ";
    let column = display_width(sign);
    let text = written_text(text, placeholder, width.saturating_sub(column), 1, theme);
    let style = if writes {
        theme.border(true)
    } else {
        theme.muted()
    };
    let mut lines = text.lines;
    for line in &mut lines {
        line.spans.insert(0, Span::styled(sign, style));
    }
    let (row, at) = text.cursor;
    Region {
        lines,
        cursor: writes.then_some((row, column + at)),
        ..Region::default()
    }
}

/// How a model stands in its list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mark {
    None,
    /// It is the choice in force, and `keys` says whether the arrows go on from it.
    Picked {
        keys: bool,
    },
    /// The keys are on it and nothing is chosen yet.
    Cursor,
}

/// The providers of a list with their models, which every place paints the same.
pub(super) struct Sections<'a, P> {
    pub(super) marks: &'a dyn Fn(&Row<P>) -> Mark,
    /// The provider whose fold of older versions the keys are on.
    pub(super) on_fold: Option<&'a ProviderId>,
    pub(super) theme: &'a TuiTheme,
    pub(super) width: usize,
}

impl<P> Sections<'_, P> {
    /// `sections`, or the words of `no_match` in their place.
    pub(super) fn paint(&self, sections: &[Section<P>], no_match: Option<&str>) -> Region {
        let mut list = Region::default();
        if let Some(words) = no_match {
            let rows = wrapped(&self.theme.words(words), self.width);
            list.extend(rows, self.theme.muted());
        }
        for (at, section) in sections.iter().enumerate() {
            if at > 0 {
                list.gap();
            }
            list.append(self.section(section));
        }
        list
    }

    fn section(&self, section: &Section<P>) -> Region {
        let theme = self.theme;
        let mut region = Region::default();
        // With nothing to pick, the whole provider steps back.
        let starts = !section.rows.is_empty() || section.older.is_some();
        let (name, status) = if starts {
            (theme.primary(), theme.tone(Tone::Warning))
        } else {
            (theme.muted(), theme.muted())
        };
        let words = theme.words(section.status.as_deref().unwrap_or_default());
        region.lines.extend(ends(
            Span::styled(section.name.clone(), name),
            Span::styled(words, status),
            self.width,
        ));
        for row in &section.rows {
            region.append(self.row(row));
        }
        if let Some(older) = &section.older {
            let on = self.on_fold == Some(&section.provider);
            let sign = match (on, older.open) {
                (true, _) => theme.cursor_glyph(),
                (false, true) => "-",
                (false, false) => "+",
            };
            let words = pad_to_width(&older.label, self.width - SIGN_CELLS, theme.ellipsis());
            let style = if on { theme.selected() } else { theme.muted() };
            let line = region.lines.len();
            if on {
                region.focus = Some(line..line + 1);
            }
            region.push(Line::styled(format!("{sign} {words}"), style));
            for row in &older.rows {
                region.append(self.row(row));
            }
        }
        if let Some(refused) = &section.refused {
            let indent = " ".repeat(SIGN_CELLS);
            let rows = wrapped(&theme.words(refused), self.width - SIGN_CELLS).into_iter();
            region.extend(rows.map(|row| format!("{indent}{row}")), theme.muted());
        }
        region
    }

    fn row(&self, row: &Row<P>) -> Region {
        let theme = self.theme;
        let mark = (self.marks)(row);
        let sign = match mark {
            Mark::None => " ",
            Mark::Picked { .. } => theme.in_force_glyph(),
            Mark::Cursor => theme.cursor_glyph(),
        };
        let on = matches!(mark, Mark::Picked { keys: true } | Mark::Cursor);
        let room = self.width - SIGN_CELLS;
        let tag = theme.words(row.tag.as_deref().unwrap_or_default());
        let tag = truncate_to_width(&tag, room / 2, theme.ellipsis());
        let gap = if tag.is_empty() { 0 } else { 2 };
        let label = room - display_width(&tag) - gap;
        let label = pad_to_width(&theme.words(&row.label), label, theme.ellipsis());
        let plain = if row.forbidden.is_some() {
            theme.muted()
        } else {
            theme.body()
        };
        let line = Line::from(vec![
            Span::styled(format!("{sign} {label}"), plain),
            Span::styled(format!("{}{tag}", " ".repeat(gap)), theme.muted()),
        ]);
        let mut region = Region::default();
        region.push(if on {
            Line::styled(line.to_string(), theme.selected())
        } else {
            line
        });
        if let Some(why) = &row.forbidden {
            // Deeper than the name it is about, so it does not read as one more model.
            let indent = " ".repeat(2 * SIGN_CELLS);
            let rows = wrapped(&theme.words(why), room - SIGN_CELLS).into_iter();
            region.extend(rows.map(|row| format!("{indent}{row}")), theme.muted());
        }
        if mark != Mark::None && self.on_fold.is_none() {
            region.focus = Some(0..region.lines.len());
        }
        region
    }
}

struct Painter<'a, P> {
    open: &'a OpenModels<'a, P>,
    spot: Spot,
    theme: &'a TuiTheme,
    width: usize,
}

impl<P> Painter<'_, P> {
    /// The words of an action, which Enter takes while the keys are on it.
    fn action(&self, spot: &Spot, words: &str) -> Span<'static> {
        let style = if self.spot == *spot {
            self.theme.selected()
        } else {
            self.theme.changed()
        };
        Span::styled(self.theme.words(words), style)
    }

    fn list(&self) -> Region {
        let marks = |row: &Row<P>| match (row.picked, &self.spot) {
            (false, _) => Mark::None,
            (true, Spot::List) => Mark::Picked { keys: true },
            (true, _) => Mark::Picked { keys: false },
        };
        let on_fold = match &self.spot {
            Spot::Older(provider) => Some(provider),
            _ => None,
        };
        let sections = Sections {
            marks: &marks,
            on_fold,
            theme: self.theme,
            width: self.width,
        };
        let mut list = sections.paint(self.open.sections, self.open.no_match);
        // A person who writes reads from the top, whatever is picked.
        if self.spot == Spot::Search {
            list.focus = None;
        }
        list
    }

    /// What the picked model is for, and the way back to its family.
    fn about(&self) -> Vec<Line<'static>> {
        let (About::Words(about) | About::Id(about)) = &self.open.dock.about;
        let rows = wrapped(&self.theme.words(about), self.width).into_iter();
        let mut lines: Vec<Line<'static>> = rows
            .map(|row| Line::styled(row, self.theme.body()))
            .collect();
        let latest = self.open.follow_latest;
        lines.extend(latest.map(|words| Line::from(self.action(&Spot::FollowLatest, words))));
        while lines.len() < ABOUT_ROWS {
            lines.push(Line::default());
        }
        lines
    }

    fn effort(&self) -> Vec<Line<'static>> {
        let theme = self.theme;
        let mut lines = Vec::new();
        match &self.open.dock.effort {
            EffortView::Unsaid => {}
            EffortView::None(words) => {
                let rows = wrapped(&theme.words(words), self.width).into_iter();
                lines.extend(rows.map(|row| Line::styled(row, theme.muted())));
            }
            EffortView::Levels { levels, note } => {
                let heading = Span::styled(EFFORT, theme.muted());
                match note {
                    None => lines.push(Line::from(heading)),
                    Some(EffortNote::TakeOwn(words)) => {
                        let own = self.action(&Spot::OwnEffort, words);
                        lines.extend(ends(heading, own, self.width));
                    }
                    Some(EffortNote::Says(words)) => {
                        let words = theme.words(words);
                        if display_width(&words) + display_width(EFFORT) + 2 <= self.width {
                            let says = Span::styled(words, theme.muted());
                            lines.extend(ends(heading, says, self.width));
                        } else {
                            lines.push(Line::from(heading));
                            let rows = wrapped(&words, self.width).into_iter();
                            lines.extend(rows.map(|row| Line::styled(row, theme.muted())));
                        }
                    }
                }
                let levels = levels.iter().map(|level| {
                    let name = level.label.to_lowercase();
                    let (words, style) = match (level.picked, &self.spot) {
                        (true, Spot::Effort) => (format!("[{name}]"), theme.selected()),
                        (true, _) => (format!("[{name}]"), self.level_in_force()),
                        (false, _) => (format!(" {name} "), theme.body()),
                    };
                    (vec![Span::styled(words, style)], false)
                });
                lines.extend(flow(levels, 0, self.width).lines);
            }
        }
        while lines.len() < EFFORT_ROWS {
            lines.push(Line::default());
        }
        lines
    }

    fn level_in_force(&self) -> Style {
        let accent = self.theme.tone(Tone::Accent);
        accent.add_modifier(ratatui::style::Modifier::BOLD)
    }

    /// How far a pick reaches, and when the lists came: the action that looks for new ones takes
    /// that place while the keys are on it.
    fn footer(&self, footer: &Footer) -> Vec<Line<'static>> {
        let muted = self.theme.muted();
        let scope = Span::styled(self.theme.words(footer.scope), muted);
        let checked = if self.spot == Spot::LookForNew && !footer.checking {
            self.action(&Spot::LookForNew, LOOK_FOR_NEW_MODELS)
        } else {
            Span::styled(self.theme.words(&footer.checked), muted)
        };
        ends(scope, checked, self.width)
    }
}

// The script comes from a crate that builds on Unix alone.
#[cfg(unix)]
#[cfg(test)]
mod tests;
