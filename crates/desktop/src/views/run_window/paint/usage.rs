//! What the run used, in the record: its meter, what each model, step and session took, and the
//! same figures in rows.
//!
//! A length here is a part of what everything of the run came to, and no limit, so none of these
//! bars is a meter. Whoever points at a part of one reads what it is, and whoever hears the window
//! gets all of it as one sentence. The same figures are in rows under them, see
//! [`Piece::Figures`].
//!
//! [`Piece::Figures`]: super::super::piece::Piece::Figures

use gpui::{div, prelude::*, px, relative, Context, Div, FontWeight, Role, SharedString, Stateful};
use surco_tokens::Tone;
use yunta_domain::meter::Meter;
use yunta_domain::spend::tokens_reading;
use yunta_render::usage::{Bar, ModelRow, StepRow, TokenKind};

use super::super::piece::{Does, SessionLine};
use super::super::roll::Row;
use super::super::RunWindowView;
use super::{chevron, heading, Piece};
use crate::theme::DesktopTheme;
use crate::views::components::{agent_mark, figure_parts, tip};
use crate::views::usage_meter::{share, usage_meter, MeterSize};

/// How tall a bar of amounts is.
const BAR: f32 = 14.;

/// The width of `Tokens`, the longer of the two names a model has beside its bars.
const NAME: f32 = 52.;

/// What the names of the steps take of the page: the bars line up after them.
const STEP_SHARE: f32 = 0.34;

/// What the subject of a session takes of its row, so who worked in each lines up.
const SESSION_SHARE: f32 = 0.38;

/// The width of a figure of a table: `$1,244 + 21.4M tokens` breaks, and any figure alone fits.
const FIGURE: f32 = 92.;

pub(super) fn meter(key: &SharedString, meter: &Meter, t: &DesktopTheme) -> Stateful<Div> {
    let surface = t.surface_base();
    usage_meter(key.clone(), "Used", meter, MeterSize::Page, surface, t)
}

fn shade(kind: Option<TokenKind>, t: &DesktopTheme) -> gpui::Hsla {
    t.tone_fg(kind.map_or(Tone::Accent, TokenKind::tone))
}

/// `words` as a heading, with the shade of each kind of token beside it.
pub(super) fn kinds_heading(key: &SharedString, words: &SharedString, t: &DesktopTheme) -> Div {
    let kinds = TokenKind::ALL.map(|kind| {
        let square = div()
            .size(t.scaled(10.))
            .rounded(t.scaled(3.))
            .bg(shade(Some(kind), t));
        div()
            .flex()
            .items_center()
            .gap(t.scaled(6.))
            .child(square)
            .child(kind.name())
    });
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_x(t.scaled(16.))
        .child(heading(key, words, t))
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_x(t.scaled(14.))
                .text_size(t.scaled(12.))
                .line_height(t.scaled(18.))
                .text_color(t.ink_muted())
                .children(kinds),
        )
}

/// `bar` in its parts. Whoever points at one reads what it is.
fn parts_bar(id: &str, name: &str, bar: &Bar, t: &DesktopTheme) -> Stateful<Div> {
    let theme = *t;
    let last = bar.parts.len().saturating_sub(1);
    let round = t.scaled(3.);
    let parts = bar.parts.iter().enumerate().map(|(at, part)| {
        let id = SharedString::from(format!("{id}/{at}"));
        let selector = id.to_string();
        let says = SharedString::from(part.says.clone());
        div()
            .id(id)
            .debug_selector(move || selector.clone())
            .flex_basis(relative(share(part.amount, bar.of)))
            .flex_shrink_1()
            .min_w(px(2.))
            .h_full()
            .bg(shade(part.kind, t))
            .when(at == 0, |part| part.rounded_l(round))
            .when(at == last, |part| part.rounded_r(round))
            .tooltip(move |_, cx| tip(says.clone(), theme, cx))
    });
    let selector = id.to_string();
    div()
        .id(SharedString::from(id.to_string()))
        .debug_selector(move || selector.clone())
        .role(Role::Image)
        .aria_label(format!("{name}: {}", bar.reader))
        .flex()
        .gap(px(2.))
        .w_full()
        .min_w_0()
        .h(t.scaled(BAR))
        .children(parts)
}

/// `amount` at the end of its row, as wide as the widest of the rows it is one of, so what stands
/// before them lines up.
fn at_the_end(amount: SharedString, widest: &SharedString) -> Div {
    div()
        .flex_shrink_0()
        .text_right()
        .whitespace_nowrap()
        .child(amount)
        .child(div().h_0().overflow_hidden().child(widest.clone()))
}

/// What one model used of each measure. `widest` is the longest amount of all of them.
pub(super) fn of_a_model(
    key: &SharedString,
    row: &ModelRow,
    widest: &SharedString,
    t: &DesktopTheme,
) -> Div {
    let about = [
        Some(&row.model_name),
        Some(&row.sessions),
        row.in_progress.as_ref(),
    ];
    let about: Vec<&str> = about.into_iter().flatten().map(String::as_str).collect();
    let about = about.join(", ");
    let who = div()
        .id(SharedString::from(format!("{key}/who")))
        .role(Role::Label)
        .aria_label(format!("{} {about}", row.provider_name))
        .flex()
        .items_start()
        .gap(t.scaled(8.))
        .mb(t.scaled(4.))
        .child(
            div()
                .flex_shrink_0()
                .h(t.scaled(20.))
                .flex()
                .items_center()
                .child(agent_mark(row.cli, t, 15., t.ink_primary())),
        )
        .child(
            div()
                .min_w_0()
                .flex()
                .flex_wrap()
                .gap_x(t.scaled(6.))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.ink_primary())
                        .child(SharedString::from(row.provider_name.clone())),
                )
                .child(SharedString::from(about)),
        );
    let tokens = tokens_reading(length(&row.tokens));
    let measured = |name: &'static str, bar: &Bar, amount: SharedString, strong: bool| {
        div()
            .flex()
            .items_center()
            .gap(t.scaled(10.))
            .min_h(t.scaled(24.))
            .child(div().flex_shrink_0().w(t.scaled(NAME)).child(name))
            .child(parts_bar(&format!("{key}/{name}"), name, bar, t).flex_1())
            .child(
                at_the_end(amount, widest)
                    .min_w(t.scaled(58.))
                    .when(strong, |amount| {
                        amount
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.ink_primary())
                    }),
            )
    };
    let cost = row
        .cost
        .as_ref()
        .map(|cost| measured("Cost", cost, cost.says.clone().into(), true));
    div()
        .text_size(t.scaled(13.))
        .line_height(t.scaled(20.))
        .text_color(t.ink_muted())
        .child(who)
        .child(measured("Tokens", &row.tokens, tokens.into(), false))
        .children(cost)
}

/// What `bar` comes to, in its own unit.
pub(in crate::views::run_window) fn length(bar: &Bar) -> u64 {
    let amounts = bar.parts.iter().map(|part| part.amount);
    amounts.fold(0, u64::saturating_add)
}

pub(super) fn of_a_step(
    key: &SharedString,
    row: &StepRow,
    widest: &SharedString,
    t: &DesktopTheme,
) -> Div {
    let open = row.in_progress.clone().map(|says| {
        div()
            .text_size(t.scaled(12.))
            .line_height(t.scaled(17.))
            .text_color(t.ink_muted())
            .child(SharedString::from(says))
    });
    div()
        .flex()
        .items_center()
        .gap(t.scaled(14.))
        .min_h(t.scaled(22.))
        .text_size(t.scaled(13.))
        .line_height(t.scaled(19.))
        .text_color(t.ink_primary())
        .child(
            div()
                .flex_shrink_0()
                .w(relative(STEP_SHARE))
                .child(SharedString::from(row.node.to_string()))
                .children(open),
        )
        .child(parts_bar(&format!("{key}/bar"), "Used", &row.bar, t).flex_1())
        .child(at_the_end(row.bar.says.clone().into(), widest).font_weight(FontWeight::SEMIBOLD))
}

/// A line of a table: what it is about, then its figures, each in a column.
pub(super) fn figures(
    key: &SharedString,
    cells: &[SharedString],
    titles: bool,
    t: &DesktopTheme,
) -> Stateful<Div> {
    let words: Vec<&str> = cells.iter().map(|cell| &**cell).collect();
    let mut line = div()
        .id(key.clone())
        .role(Role::Row)
        .aria_label(words.join(", "))
        .flex()
        .items_baseline()
        .gap(t.scaled(12.))
        .py(t.scaled(3.))
        .text_size(t.scaled(13.))
        .line_height(t.scaled(19.));
    line = if titles {
        line.border_t_1()
            .border_color(t.border_subtle())
            .font_weight(FontWeight::MEDIUM)
            .text_color(t.ink_primary())
    } else {
        line.pl(t.scaled(14.)).text_color(t.ink_muted())
    };
    for (at, cell) in cells.iter().enumerate() {
        line = line.child(if at == 0 {
            div().flex_1().min_w_0().child(cell.clone())
        } else {
            div()
                .flex_shrink_0()
                .w(t.scaled(FIGURE))
                .text_right()
                .child(cell.clone())
        });
    }
    line
}

impl RunWindowView {
    /// `words` as a heading, with a way to the rest of what is under it at the end.
    pub(super) fn heading_and(
        &mut self,
        key: &SharedString,
        words: &SharedString,
        (label, does): (&SharedString, &Does),
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Div {
        let id = format!("{key}/0").into();
        div()
            .flex()
            .items_baseline()
            .justify_between()
            .gap(t.scaled(16.))
            .child(heading(key, words, t))
            .child(self.link(&id, label, does, 13., t, cx))
    }

    /// What one session used, which opens into every count of it.
    pub(super) fn of_a_session(
        &mut self,
        row: &Row<Piece>,
        line: &SessionLine,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let turn = Does::Turn {
            row: row.key.clone(),
            open: !line.open,
        };
        self.control(&row.key, Role::Button, line.heard.clone(), &turn, t, cx)
            .aria_expanded(line.open)
            .flex()
            .items_center()
            .gap(t.scaled(12.))
            .min_h(t.scaled(36.))
            .py(t.scaled(4.))
            .border_t_1()
            .border_color(t.border_subtle())
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.))
            .text_color(t.ink_muted())
            .hover(|row| row.bg(t.control_highlight()))
            .child(
                div()
                    .flex_shrink_0()
                    .w(relative(SESSION_SHARE))
                    .flex()
                    .items_center()
                    .gap(t.scaled(5.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.ink_primary())
                    .children(
                        line.agent_profile
                            .as_ref()
                            .map(|agent_profile| agent_profile.draw(&row.key, t, 18.)),
                    )
                    .child(div().min_w_0().child(line.about.clone())),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .gap_x(t.scaled(8.))
                    .children(figure_parts(&line.figure, 20., t))
                    .child(line.visit.clone()),
            )
            .child(
                at_the_end(line.cost.clone(), &line.widest)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.ink_primary()),
            )
            .child(chevron(line.open, t))
    }
}
