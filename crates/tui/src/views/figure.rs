//! Who answers, drawn: the model a person picked and the one that answers now.
//!
//! `yunta_domain::relay::Figure` has the parts and their order. Here each part is an item that
//! never breaks inside, so a figure wraps between two models and the arrow stays with the one that
//! stopped. Weight says who answers where a terminal has no color: that model stands out and the
//! other one steps back.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use yunta_domain::relay::{Figure, Joint};

use super::popup::flow;
use crate::geometry::{display_width, keep_end};
use crate::theme::TuiTheme;

/// Something that stays whole in a row that wraps.
pub(super) type Item = Vec<Span<'static>>;

/// How the models of a figure stand among the words around them.
#[derive(Debug, Clone, Copy)]
pub(super) struct Inks {
    /// A model with no other to tell it from.
    alone: Style,
    /// Of several, the one that answers.
    answers: Style,
    quiet: Style,
}

impl Inks {
    pub(super) fn of(theme: &TuiTheme) -> Self {
        Self {
            alone: theme.body(),
            answers: theme.primary(),
            quiet: theme.muted(),
        }
    }

    /// Nobody answers yet.
    pub(super) fn waiting(theme: &TuiTheme) -> Self {
        let quiet = theme.muted();
        Self {
            alone: quiet,
            answers: quiet,
            quiet,
        }
    }

    /// In the row the keys are on.
    pub(super) fn selected(theme: &TuiTheme) -> Self {
        let on = theme.selected();
        let quiet = on.remove_modifier(Modifier::BOLD);
        Self {
            alone: quiet,
            answers: on,
            quiet,
        }
    }
}

/// The models of `figure`, each no wider than `width`.
pub(super) fn models(figure: &Figure, width: usize, inks: Inks, theme: &TuiTheme) -> Vec<Item> {
    let parts: Vec<_> = figure.parts().collect();
    let joint_of = |at: usize| parts.get(at).and_then(|(joint, _)| *joint);
    let sign = |joint: Option<Joint>, wanted: Joint| {
        let sign = joint.filter(|joint| *joint == wanted)?.sign();
        Some(theme.words(sign))
    };
    let items = parts.iter().enumerate().map(|(at, (_, part))| {
        let ink = match (parts.len(), part.muted) {
            (1, _) => inks.alone,
            (_, true) => inks.quiet,
            (_, false) => inks.answers,
        };
        // `+` begins what it adds, and an arrow ends what it leaves.
        let before = sign(joint_of(at), Joint::And).map(|sign| format!("{sign} "));
        let after = sign(joint_of(at + 1), Joint::Then).map(|sign| format!(" {sign}"));
        let signs = [&before, &after].into_iter().flatten();
        let room = width.saturating_sub(signs.map(|sign| display_width(sign)).sum());
        let name = keep_end(&theme.words(&part.words()), room, theme.ellipsis());
        let quiet = |sign: String| Span::styled(sign, inks.quiet);
        let name = [Span::styled(name, ink)];
        let item = before.map(quiet).into_iter().chain(name);
        item.chain(after.map(quiet)).collect()
    });
    items.collect()
}

/// `figure` in rows of `width` cells.
pub(super) fn rows(
    figure: &Figure,
    width: usize,
    inks: Inks,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    let items = models(figure, width, inks, theme).into_iter();
    flow(items.map(|item| (item, false)), 1, width).lines
}

/// `figure` in one row of `width` cells: whole, or with the model that answers alone where they do
/// not all fit, because that is what a short row is read for.
pub(super) fn in_a_row(figure: &Figure, width: usize, inks: Inks, theme: &TuiTheme) -> Item {
    let mut whole = rows(figure, width, inks, theme);
    if whole.len() == 1 {
        return whole.remove(0).spans;
    }
    let answers = figure.parts().find(|(_, part)| !part.muted);
    let answers = answers.map_or_else(String::new, |(_, part)| theme.words(&part.words()));
    let name = keep_end(&answers, width, theme.ellipsis());
    vec![Span::styled(name, inks.answers)]
}
