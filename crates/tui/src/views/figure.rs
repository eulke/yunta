//! Who answers, drawn: the model a person picked and the one that answers now.
//!
//! `yunta_domain::relay::Figure` has the parts and their order. Here each part is an item that
//! never breaks inside, so a figure wraps between two models and the arrow stays with the one that
//! stopped. Weight says who answers where a terminal has no color: that model stands out and the
//! other one steps back.

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use yunta_domain::relay::{Figure, Joint};

use super::popup::flow;
use crate::geometry::{display_width, keep_end};
use crate::theme::TuiTheme;

/// Something that stays whole in a row that wraps.
type Item = Vec<Span<'static>>;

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
}

/// The models of `figure`, each no wider than `width`.
fn models(figure: &Figure, width: usize, inks: Inks, theme: &TuiTheme) -> Vec<Item> {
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

/// `figure` with why it changed and then `sign`, in rows of `width` cells. Why is in the last row
/// of the models where it fits whole.
pub(super) fn explained(
    figure: &Figure,
    agent_profile: Option<String>,
    sign: Span<'static>,
    width: usize,
    inks: Inks,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    let mut rows = rows(figure, width, inks, theme);
    let between = Span::styled(format!(" {} ", theme.sep()), inks.quiet);
    if let Some(name) = agent_profile {
        let name = Span::styled(name, inks.quiet);
        match rows.first_mut() {
            Some(first) if name.width() + between.width() + first.width() <= width => {
                first.spans.splice(..0, [name, between.clone()]);
            }
            _ => rows.insert(0, Line::from(name)),
        }
    }
    let label = figure
        .label()
        .map(|label| Span::styled(format!("{label} "), inks.quiet));
    let why: Vec<Span<'static>> = label.into_iter().chain([sign]).collect();
    let cells: usize = why.iter().map(Span::width).sum();
    match rows.last_mut() {
        Some(last) if last.width() + between.width() + cells <= width => {
            last.push_span(between);
            last.extend(why);
        }
        _ => rows.push(Line::from(why)),
    }
    rows
}
