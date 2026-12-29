//! The amounts of a limit in the box: the ones that raise it, where one leaves it, and what the
//! rest of a plan may use of it.

use gpui::{
    div, prelude::*, px, relative, App, Context, Div, Focusable, FontWeight, Role, SharedString,
    Window,
};
use yunta_domain::meter::Meter;
use yunta_domain::spend::MeterLevel;
use yunta_render::run_window::{Action, AmountField, Granted, PlanFit};

use super::fields::Field;
use super::piece::Does;
use super::RunWindowView;
use crate::theme::DesktopTheme;
use crate::views::usage_meter::{level_words, measured, LimitBar, MeterSize, Part};

/// What the text beside the amounts to tap is for.
pub(super) const ANOTHER: &str = "Another amount";

/// How an amount is written, for the text of one whose limit does not say it yet.
pub(super) const AN_AMOUNT: &str = "$5";

/// The least a text takes that shows an amount of tokens whole.
const TEXT_LEAST: f32 = 130.;

/// The line that says where an amount leaves the limit, and the bar over it with the air between
/// both. They take this much while nobody said it, so nothing under them moves.
const LINE: f32 = 21.;
const LINE_AND_BAR: f32 = 43.;

/// `bar`, which is `meter`, to who hears it too.
fn block(id: &'static str, name: &str, meter: &Meter, bar: &LimitBar, t: &DesktopTheme) -> Div {
    let bar = bar.draw(MeterSize::Block, t.surface_raised(), t);
    div().child(measured(id, name, meter).child(bar))
}

/// The band of the box one of these stands in.
pub(super) fn band(t: &DesktopTheme) -> Div {
    div().px(t.scaled(15.)).pt(t.scaled(12.))
}

/// What the rest of a plan may use beside what is left.
pub(super) fn may_not_fit(fit: &PlanFit, t: &DesktopTheme) -> Div {
    let line = SharedString::from(fit.line.clone());
    let bar = LimitBar::of(&fit.meter).map(|bar| bar.part(Part::Expected, fit.expected));
    div()
        .flex()
        .flex_col()
        .gap(t.scaled(8.))
        .text_size(t.scaled(13.))
        .line_height(t.scaled(20.))
        .child(
            div()
                .id("run-may-not-fit")
                .role(Role::Heading)
                .aria_level(3)
                .aria_label(fit.title)
                .debug_selector(|| "run-may-not-fit".to_string())
                .font_weight(FontWeight::SEMIBOLD)
                .child(level_words(fit.title, MeterLevel::Near, t.ink_body(), t)),
        )
        .children(bar.map(|bar| block("run-fit-meter", "Used", &fit.meter, &bar, t)))
        .child(
            div()
                .id("run-fit-line")
                .role(Role::Label)
                .aria_label(line.clone())
                .text_color(t.ink_body())
                .child(line),
        )
}

impl RunWindowView {
    /// Whether the person writes an amount: one of the amounts to tap can be on the way to theirs,
    /// `$2` before `$25`.
    pub(super) fn writes_an_amount(&self, window: &Window, cx: &App) -> bool {
        let input = self.input(&Field::Amount);
        input.is_some_and(|input| {
            let input = input.read(cx);
            input.focus_handle(cx).is_focused(window) && !input.text().is_empty()
        })
    }

    /// Where a grant leaves the limit. It takes the same room while the daemon has not said it.
    pub(super) fn granted(&mut self, granted: Option<&Granted>, t: &DesktopTheme) -> Div {
        // No meter shows a limit of every session, and then there is no bar to wait for.
        if let Some(granted) = granted {
            self.grants_show_a_bar = granted.meter.is_some();
        }
        let least = if self.grants_show_a_bar {
            LINE_AND_BAR
        } else {
            LINE
        };
        let bar = granted.and_then(|granted| {
            let meter = granted.meter.as_ref()?;
            let bar = LimitBar::of(meter)?.raised_from(granted.was);
            Some(block("run-granted-meter", "Used after it", meter, &bar, t))
        });
        let line = granted.map(|granted| {
            let line = SharedString::from(granted.line.clone());
            div()
                .id("run-granted-line")
                .role(Role::Status)
                .aria_label(line.clone())
                .debug_selector(|| "run-granted-line".to_string())
                .text_color(t.ink_body())
                .child(line)
        });
        div()
            .debug_selector(|| "run-granted".to_string())
            .min_h(t.scaled(least))
            .flex()
            .flex_col()
            .justify_end()
            .gap(t.scaled(8.))
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.))
            .children(bar)
            .children(line)
    }

    /// The amount that raises a limit: the ones to tap, which sign nothing, and a text for another
    /// one. What is tapped stays out of the text, which a person finds empty to write in.
    pub(super) fn amount_to_add(
        &mut self,
        amount: &AmountField,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Div {
        let label = SharedString::from(amount.label);
        let several = !amount.choices.is_empty();
        let granted = several.then(|| self.granted(amount.granted.as_ref(), t));
        let chips = several.then(|| {
            let mut chips = div()
                .id("run-amounts")
                .role(Role::RadioGroup)
                .aria_label(label.clone())
                .debug_selector(|| "run-amounts".to_string())
                .flex()
                .flex_wrap()
                .gap(t.scaled(6.));
            for (at, choice) in amount.choices.iter().enumerate() {
                let id = format!("run-amount-{at}").into();
                let words = SharedString::from(choice.amount.clone());
                let taps = Does::Act(Action::SetAmount(choice.amount.clone()));
                chips = chips.child(self.choice_chip(&id, &words, choice.chosen, &taps, t, cx));
            }
            chips
        });
        let text = self.input(&Field::Amount).map(|input| {
            div()
                .debug_selector(|| "run-amount".to_string())
                .flex_grow_1()
                .flex_shrink_1()
                .flex_basis(t.scaled(TEXT_LEAST))
                .min_w(px(0.))
                .child(input)
        });
        let field = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(t.scaled(12.))
            .gap_y(t.scaled(8.))
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.))
            .child(
                div()
                    .flex_shrink_0()
                    .max_w(relative(0.5))
                    .text_color(t.ink_muted())
                    .child(label),
            )
            .children(chips)
            .children(text);
        div()
            .flex()
            .flex_col()
            .gap(t.scaled(10.))
            .children(granted)
            .child(field)
    }
}
