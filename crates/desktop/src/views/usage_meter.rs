//! What was used of a limit, as every screen of the app draws it.
//!
//! The daemon says all of it: the words, the level and the length of each part. A screen picks a
//! [`MeterSize`] and never a threshold, a rounding or a phrase.
//!
//! The surer it is that an amount is gone, the more solid its part: what was spent is full, what is
//! in progress is lighter, what is set aside is an outline, and what is only expected is dashed.
//! The lighter part does not move. A step that works has a mark that turns beside it, and a bar
//! that moved in every row of a list would paint the window all the time.

use gpui::{
    canvas, div, point, prelude::*, px, relative, Div, FontWeight, HighlightStyle, Hsla,
    PathBuilder, Role, SharedString, Stateful, StyledText,
};
use surco_tokens::Tone;
use yunta_domain::meter::{Meter, MeterBar};
use yunta_domain::spend::MeterLevel;
use yunta_render::usage::split_amount;

use super::components::{tip, Icon};
use crate::theme::DesktopTheme;

/// What a full bar stands for when it is a share.
pub(crate) const ALL_OF_IT: u64 = 100;

/// The width of the bar that stands in a row with its words: enough to see a quarter of it.
const BAR_IN_A_LINE: f32 = 56.;

/// The least of a part that shows, and the least of what is left while something is.
const LEAST: f32 = 2.;

/// What parts one amount from the next.
const GAP: f32 = 2.;

/// How far the mark of a limit goes over and under its bar.
const PAST_THE_BAR: f32 = 3.;

/// The width of a meter in a list: `$22.31 of $25` after its sign fits in one line.
const CELL_WIDTH: f32 = 152.;

/// The words beside a meter are not worth reading under this width, so the meter goes below them.
const WORDS_LEAST: f32 = 260.;

/// Beside a meter the words take what is free, and a meter alone in its line takes the line.
const WORDS_TAKE: f32 = 1_000.;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MeterSize {
    /// The amount over a thin bar, for a list.
    Cell,
    /// Both in one row, for a control, a header or a status bar.
    Line,
    /// The whole meter, with what is left at its end beside the sign of its level.
    Block,
    /// The same at the head of a page about nothing else.
    Page,
}

impl MeterSize {
    /// How tall the bar is, and how round.
    const fn bar(self) -> (f32, f32) {
        match self {
            Self::Cell => (4., 2.),
            Self::Line => (6., 3.),
            Self::Block | Self::Page => (14., 5.),
        }
    }
}

/// How sure an amount is, from the surest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    Spent,
    InProgress,
    Reserved,
    Expected,
}

impl Part {
    /// What a test finds it by.
    const fn id(self) -> &'static str {
        match self {
            Self::Spent => "meter-part-spent",
            Self::InProgress => "meter-part-in-progress",
            Self::Reserved => "meter-part-reserved",
            Self::Expected => "meter-part-expected",
        }
    }
}

/// Amounts against a limit, all in one unit. Once they pass it, the whole bar is what they add up
/// to and a mark stands where the limit is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LimitBar {
    parts: Vec<(Part, u64)>,
    limit: u64,
    was: Option<u64>,
    level: MeterLevel,
    at_the_end: bool,
}

impl LimitBar {
    pub(crate) fn new(limit: u64, level: MeterLevel) -> Self {
        Self {
            parts: Vec::new(),
            limit,
            was: None,
            level,
            at_the_end: false,
        }
    }

    /// The bar of `meter`. `None` when there is no limit to draw it against.
    pub(crate) fn of(meter: &Meter) -> Option<Self> {
        Some(Self::from_parts(meter.bar?, meter.level))
    }

    pub(crate) fn from_parts(bar: MeterBar, level: MeterLevel) -> Self {
        Self::new(bar.limit, level)
            .part(Part::Spent, bar.spent)
            .part(Part::InProgress, bar.in_progress)
            .part(Part::Reserved, bar.reserved)
    }

    /// `amount` after the parts it has. Nothing is no part.
    pub(crate) fn part(mut self, part: Part, amount: u64) -> Self {
        if amount > 0 {
            self.parts.push((part, amount));
        }
        self
    }

    /// Marks where the limit was before it rose.
    pub(crate) const fn raised_from(mut self, was: Option<u64>) -> Self {
        self.was = was;
        self
    }

    /// The parts are what the end of the limit keeps, and not what its start used.
    pub(crate) const fn at_the_end(mut self) -> Self {
        self.at_the_end = true;
        self
    }

    fn total(&self) -> u64 {
        let amounts = self.parts.iter().map(|(_, amount)| *amount);
        amounts.fold(0, u64::saturating_add)
    }

    /// The bar of `whose`. Its name says the level it is painted for, which a test cannot read off
    /// a color.
    pub(crate) fn draw_of(
        &self,
        whose: &str,
        size: MeterSize,
        surface: Hsla,
        t: &DesktopTheme,
    ) -> Div {
        let name = level_selector(whose, self.level);
        self.draw(size, surface, t).debug_selector(move || name)
    }

    /// The bar over `surface`, as wide as what holds it.
    pub(crate) fn draw(&self, size: MeterSize, surface: Hsla, t: &DesktopTheme) -> Div {
        let (height, round) = size.bar();
        let total = self.total();
        let whole = self.limit.max(total);
        let last = self.parts.len().saturating_sub(1);
        let round = t.scaled(round);
        let parts = self.parts.iter().enumerate().map(|(at, (part, amount))| {
            let (starts, ends) = if self.at_the_end {
                (at == last, true)
            } else {
                (at == 0, at == last)
            };
            let painted = painted(*part, self.level, t)
                .size_full()
                .when(starts, |part| part.rounded_l(round))
                .when(ends, |part| part.rounded_r(round));
            let parted = at > 0;
            let id = part.id();
            div()
                .debug_selector(move || id.to_string())
                .flex_basis(relative(share(*amount, whole)))
                .flex_shrink_1()
                .min_w(px(LEAST + if parted { GAP } else { 0. }))
                .h_full()
                .when(parted, |part| part.pl(px(GAP)).bg(surface))
                .child(painted)
        });
        let mark = |name: &'static str, at: u64| {
            div()
                .debug_selector(move || name.to_string())
                .absolute()
                .left(relative(share(at, whole)))
                .top(t.scaled(-PAST_THE_BAR))
                .bottom(t.scaled(-PAST_THE_BAR))
                .w(px(LEAST))
                .ml(px(-LEAST / 2.))
                .rounded(px(LEAST / 2.))
                .bg(t.ink_primary())
                .shadow(vec![
                    gpui::BoxShadow::new(px(0.), px(0.), surface).spread_radius(px(GAP))
                ])
        };
        div()
            .debug_selector(|| "meter-bar".to_string())
            .relative()
            .flex()
            .when(self.at_the_end, Styled::flex_row_reverse)
            .w_full()
            .min_w_0()
            .h(t.scaled(height))
            .rounded(round)
            .bg(t.track())
            .children(parts)
            .when(total < whole, |bar| {
                bar.child(div().flex_grow_1().flex_shrink_0().flex_basis(px(LEAST)))
            })
            .when(whole > self.limit, |bar| {
                bar.child(mark("meter-limit", self.limit))
            })
            .children(self.was.map(|was| mark("meter-was", was)))
    }
}

/// How much of `whole` `amount` is, from 0 to 1.
pub(crate) fn share(amount: u64, whole: u64) -> f32 {
    if whole == 0 {
        return 0.;
    }
    (amount as f64 / whole as f64) as f32
}

const fn tone_of(level: MeterLevel) -> Tone {
    match level {
        MeterLevel::Clear => Tone::Accent,
        MeterLevel::Near => Tone::Warning,
        MeterLevel::Reached => Tone::Danger,
    }
}

fn painted(part: Part, level: MeterLevel, t: &DesktopTheme) -> Div {
    let tone = tone_of(level);
    match part {
        Part::Spent => div().bg(t.tone_fg(tone)),
        Part::InProgress => div().bg(t.tone_soft(tone)),
        Part::Reserved => div().border_1().border_color(t.tone_soft(tone)),
        Part::Expected => (div().border_1().border_dashed()).border_color(t.ink_muted()),
    }
}

/// A square of the color of `part`, for the line that names it.
pub(crate) fn part_key(part: Part, level: MeterLevel, t: &DesktopTheme) -> Div {
    painted(part, level, t)
        .size(t.scaled(10.))
        .flex_shrink_0()
        .rounded(t.scaled(3.))
}

fn level_selector(whose: &str, level: MeterLevel) -> String {
    let level = match level {
        MeterLevel::Clear => "clear",
        MeterLevel::Near => "near",
        MeterLevel::Reached => "reached",
    };
    format!("{whose}/{level}")
}

/// The ink of the words of `level`, or `plain` while the limit is far.
fn level_ink(level: MeterLevel, plain: Hsla, t: &DesktopTheme) -> Hsla {
    match level {
        MeterLevel::Clear => plain,
        MeterLevel::Near | MeterLevel::Reached => t.tone_fg(tone_of(level)),
    }
}

/// The sign that goes with the color of a level. None while the limit is far.
pub(crate) fn level_mark(level: MeterLevel, size: f32, t: &DesktopTheme) -> Option<Div> {
    let (name, icon) = match level {
        MeterLevel::Clear => return None,
        MeterLevel::Near => ("meter-near", Icon::Warning),
        MeterLevel::Reached => ("meter-reached", Icon::Octagon),
    };
    let ink = t.tone_fg(tone_of(level));
    let mark = div().flex_shrink_0().debug_selector(|| name.to_string());
    Some(mark.child(icon.draw(t, size, ink)))
}

/// `$22.31 of $25`, the figure first and what it is measured against with less weight.
fn amount_words(amount: &str, ink: Hsla, compact: bool) -> StyledText {
    let (figure, against) = split_amount(amount);
    let limit = against.and_then(|words| words.strip_prefix("of "));
    let text = match limit {
        Some(limit) if compact && limit.starts_with(|c: char| c == '$' || c.is_ascii_digit()) => {
            format!("{figure} / {limit}")
        }
        _ => amount.to_string(),
    };
    let strong = HighlightStyle {
        color: Some(ink),
        font_weight: Some(FontWeight::SEMIBOLD),
        ..HighlightStyle::default()
    };
    StyledText::new(text).with_highlights([(0..figure.len(), strong)])
}

/// The amount of a large meter, whose figure is `letter` tall.
fn large_amount(amount: &str, letter: f32, t: &DesktopTheme) -> Div {
    let (figure, against) = split_amount(amount);
    div()
        .flex()
        .items_baseline()
        .gap(t.scaled(6.))
        .child(
            div()
                .text_size(t.scaled(letter))
                .line_height(t.scaled((letter * 1.25).round()))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.ink_primary())
                .child(SharedString::from(figure.to_string())),
        )
        .children(against.map(|against| SharedString::from(against.to_string())))
}

/// `meter` with its words, over `surface`. `name` is what it measures, for who hears it: `Used`,
/// `Used today`.
pub(crate) fn usage_meter(
    id: impl Into<SharedString>,
    name: &str,
    meter: &Meter,
    size: MeterSize,
    surface: Hsla,
    t: &DesktopTheme,
) -> Stateful<Div> {
    let theme = *t;
    let says = SharedString::from(meter.reader.clone());
    let id = id.into();
    let drawn = measured(id.clone(), name, meter).text_color(t.ink_muted());
    let bar = || Some(LimitBar::of(meter)?.draw_of(&id, size, surface, t));
    match size {
        MeterSize::Cell => drawn
            .flex()
            .flex_col()
            .gap(t.scaled(6.))
            .text_size(t.scaled(13.))
            .line_height(t.scaled(17.))
            .child(small_words(meter, t))
            .children(bar())
            .tooltip(move |_, cx| tip(says.clone(), theme, cx)),
        MeterSize::Line => drawn
            .child(meter_line(&id, meter, surface, t))
            .tooltip(move |_, cx| tip(says.clone(), theme, cx)),
        MeterSize::Block | MeterSize::Page => {
            let figure = if size == MeterSize::Page { 28. } else { 22. };
            drawn
                .flex()
                .flex_col()
                .gap(t.scaled(10.))
                .text_size(t.scaled(13.))
                .line_height(t.scaled(20.))
                .child(large_words(meter, figure, t))
                .children(bar())
        }
    }
}

/// The `words` of a row of a list, and beside them what it used, in a column that lines up from row
/// to row. Where both do not fit side by side the meter goes under the words, as wide as them, and
/// a row with no meter leaves all of it to the words.
pub(crate) fn beside_its_meter(
    words: Div,
    id: impl Into<SharedString>,
    meter: Option<&Meter>,
    surface: Hsla,
    t: &DesktopTheme,
) -> Div {
    let Some(meter) = meter else {
        return words.flex_1().min_w_0();
    };
    let meter = usage_meter(id, "Used", meter, MeterSize::Cell, surface, t);
    let fits = |part: Div, least: f32, takes: f32| {
        part.flex_grow(takes)
            .flex_shrink_1()
            .flex_basis(t.scaled(least))
            .min_w_0()
    };
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(t.scaled(20.))
        .gap_y(t.scaled(8.))
        .child(fits(words, WORDS_LEAST, WORDS_TAKE))
        .child(fits(div().child(meter), CELL_WIDTH, 1.))
}

/// The `meter` of `whose` in one row, for a control that says it by itself.
pub(crate) fn meter_line(whose: &str, meter: &Meter, surface: Hsla, t: &DesktopTheme) -> Div {
    let bar = LimitBar::of(meter);
    let bar = bar.map(|bar| bar.draw_of(whose, MeterSize::Line, surface, t));
    div()
        .min_w_0()
        .flex()
        .items_center()
        .gap(t.scaled(9.))
        .whitespace_nowrap()
        .text_color(t.ink_muted())
        .children(bar.map(|bar| bar.w(t.scaled(BAR_IN_A_LINE)).flex_shrink_0()))
        .child(small_words(meter, t))
}

/// The run's share in the space of an icon. The card it opens shows the parts of the bar.
pub(crate) fn compact_meter(whose: &str, meter: &Meter, t: &DesktopTheme) -> Div {
    let level = meter.level;
    let name = level_selector(whose, level);
    let mark = match meter.percent {
        Some(percent) => ring(percent, level, t),
        None => level_mark(level, 13., t).unwrap_or_else(|| div().child("Used")),
    };
    let ink = level_ink(level, t.ink_body(), t);
    let words = div()
        .min_w_0()
        .flex()
        .flex_wrap()
        .justify_end()
        .gap_x(t.scaled(5.))
        .child(amount_words(&meter.amount, ink, true))
        .children(meter.aside.clone().map(SharedString::from));
    div()
        .min_w_0()
        .flex()
        .items_center()
        .gap(t.scaled(6.))
        .text_size(t.scaled(13.))
        .line_height(t.scaled(18.))
        .text_color(t.ink_muted())
        .child(mark.flex_shrink_0().debug_selector(move || name))
        .child(words)
}

fn ring(percent: u32, level: MeterLevel, t: &DesktopTheme) -> Div {
    let ink = level_ink(level, t.ink_muted(), t);
    let radius = t.scaled(6.75);
    let stroke = t.scaled(2.25);
    let paints = move |bounds: gpui::Bounds<gpui::Pixels>,
                       (),
                       window: &mut gpui::Window,
                       _: &mut gpui::App| {
        let center = bounds.center();
        let top = center - point(px(0.), radius);
        let radii = point(radius, radius);
        let mut arc = |share: f32, color: Hsla| {
            let mut path = PathBuilder::stroke(stroke);
            path.move_to(top);
            if share == 1. {
                // A single arc with equal endpoints has no length.
                path.arc_to(radii, px(0.), false, true, center + point(px(0.), radius));
                path.arc_to(radii, px(0.), false, true, top);
                path.close();
            } else {
                let (sin, cos) = (share * std::f32::consts::TAU).sin_cos();
                let end = center + point(radius * sin, radius * -cos);
                path.arc_to(radii, px(0.), share > 0.5, true, end);
            }
            if let Ok(path) = path.build() {
                window.paint_path(path, color);
            }
        };
        arc(1., ink.opacity(0.23));
        if percent > 0 {
            arc((percent as f32 / ALL_OF_IT as f32).min(1.), ink);
        }
    };
    div()
        .relative()
        .size(t.scaled(18.))
        .flex()
        .items_center()
        .justify_center()
        .child(canvas(|_, _, _| (), paints).absolute().size_full())
        .when(level != MeterLevel::Clear, |mark| {
            mark.text_color(ink)
                .text_size(t.scaled(11.))
                .font_weight(FontWeight::BOLD)
                .child("!")
        })
}

/// What a control that shows `meter` is called: it starts with the words on the screen, which are
/// the ones a person says to press it.
pub(crate) fn spoken(meter: &Meter) -> String {
    let seen = [Some(&meter.amount), meter.aside.as_ref()];
    let seen: Vec<&str> = seen.into_iter().flatten().map(String::as_str).collect();
    let seen = seen.join(" ");
    if meter.reader.starts_with(&seen) {
        meter.reader.clone()
    } else {
        format!("{seen}, {}", meter.reader)
    }
}

/// How much of a plan or of a session is used, of which only the percentage is known. `says` is all
/// of it, for who hears it.
pub(crate) fn percent_bar(
    id: impl Into<SharedString>,
    name: impl Into<SharedString>,
    says: impl Into<SharedString>,
    (percent, level): (u8, MeterLevel),
    surface: Hsla,
    t: &DesktopTheme,
) -> Stateful<Div> {
    let id = id.into();
    let selector = id.to_string();
    let percent = u64::from(percent).min(ALL_OF_IT);
    let bar = LimitBar::new(ALL_OF_IT, level).part(Part::Spent, percent);
    let bar = bar.draw_of(&id, MeterSize::Line, surface, t);
    div()
        .id(id)
        .debug_selector(move || selector.clone())
        .role(Role::Meter)
        .aria_label(name)
        .aria_value(says)
        .aria_min_numeric_value(0.)
        .aria_max_numeric_value(ALL_OF_IT as f64)
        .aria_numeric_value(percent as f64)
        .min_w_0()
        .child(bar)
}

/// `says` in the ink of `level`, after its sign.
pub(crate) fn level_words(
    says: impl Into<SharedString>,
    level: MeterLevel,
    plain: Hsla,
    t: &DesktopTheme,
) -> Div {
    div()
        .flex()
        .items_center()
        .gap(t.scaled(5.))
        .text_color(level_ink(level, plain, t))
        .children(level_mark(level, 13., t))
        .child(says.into())
}

/// What a meter is to who does not see it. One with no limit is an amount and no meter.
pub(crate) fn measured(id: impl Into<SharedString>, name: &str, meter: &Meter) -> Stateful<Div> {
    let id = id.into();
    let selector = id.to_string();
    let drawn = div()
        .id(id)
        .debug_selector(move || selector.clone())
        .min_w_0();
    let Some(bar) = &meter.bar else {
        let says = format!("{name} {}", meter.reader);
        return drawn.role(Role::Label).aria_label(says);
    };
    let used = bar.spent.saturating_add(bar.in_progress).min(bar.limit);
    let percent = share(used, bar.limit) * ALL_OF_IT as f32;
    drawn
        .role(Role::Meter)
        .aria_label(name.to_string())
        .aria_value(meter.reader.clone())
        .aria_min_numeric_value(0.)
        .aria_max_numeric_value(ALL_OF_IT as f64)
        .aria_numeric_value(f64::from(percent.round()))
}

fn small_words(meter: &Meter, t: &DesktopTheme) -> Div {
    div()
        .min_w_0()
        .flex()
        .items_center()
        .gap(t.scaled(5.))
        .children(level_mark(meter.level, 13., t))
        .child(amounts(meter, t))
}

/// The amount and what reads beside it, in two lines where they do not fit in one.
fn amounts(meter: &Meter, t: &DesktopTheme) -> Div {
    let aside = meter.aside.clone().map(SharedString::from);
    div()
        .min_w_0()
        .flex()
        .flex_wrap()
        .gap_x(t.scaled(6.))
        .child(amount_words(&meter.amount, t.ink_primary(), false))
        .children(aside)
}

fn large_words(meter: &Meter, figure: f32, t: &DesktopTheme) -> Div {
    let left =
        (meter.left.clone()).map(|left| level_words(left, meter.level, t.ink_muted(), t).ml_auto());
    let alone = left.is_none().then(|| level_mark(meter.level, 18., t));
    let aside = meter.aside.clone().map(SharedString::from);
    div()
        .flex()
        .flex_wrap()
        .items_end()
        .gap_x(t.scaled(6.))
        .children(alone.flatten())
        .child(large_amount(&meter.amount, figure, t))
        .children(aside)
        .children(left)
}

#[cfg(test)]
mod tests {
    use gpui::{size, AvailableSpace, Bounds, Pixels, TestAppContext};
    use yunta_domain::meter::Metered;
    use yunta_domain::spend::{Measure, SpendLimit, Usd, Used};

    use super::*;

    /// A bar as wide as this, so a dollar of twenty five is eight pixels.
    const WIDE: f32 = 200.;

    fn dollars(cost: &str) -> Used {
        Used {
            cost: Usd::parse(cost).expect("dollars"),
            tokens: 1_000,
            unpriced_tokens: 0,
        }
    }

    fn of_25(spent: &str, in_progress: &str, reserved: &str) -> LimitBar {
        let meter = Meter::read(Metered {
            spent: dollars(spent),
            in_progress: dollars(in_progress),
            reserved: dollars(reserved),
            limit: SpendLimit::only(Measure::Cost, dollars("25").cost.micros()),
            ..Metered::default()
        });
        LimitBar::of(&meter.expect("a meter")).expect("a bar")
    }

    fn painted_at(
        bar: LimitBar,
        cx: &mut TestAppContext,
    ) -> impl Fn(&'static str) -> Option<Bounds<Pixels>> {
        let ui = cx.add_empty_window();
        let t = DesktopTheme::default();
        let room = size(
            AvailableSpace::Definite(px(WIDE)),
            AvailableSpace::Definite(px(20.)),
        );
        ui.draw(gpui::point(px(10.), px(10.)), room, move |_, _| {
            bar.draw(MeterSize::Block, t.surface_base(), &t)
        });
        let names = [
            "meter-bar",
            "meter-part-spent",
            "meter-part-in-progress",
            "meter-part-reserved",
            "meter-part-expected",
            "meter-limit",
            "meter-was",
        ];
        let found = names.map(|name| (name, ui.debug_bounds(name)));
        move |name| {
            let at = found.iter().find(|(held, _)| *held == name);
            at.and_then(|(_, bounds)| *bounds)
        }
    }

    fn width(bounds: Option<Bounds<Pixels>>) -> f32 {
        bounds.map_or(0., |bounds| f32::from(bounds.size.width))
    }

    #[gpui::test]
    fn each_part_is_as_long_as_its_amount_of_the_limit(cx: &mut TestAppContext) {
        let at = painted_at(of_25("10", "5", "2.5"), cx);
        assert_eq!(width(at("meter-part-spent")), 80.);
        assert_eq!(width(at("meter-part-in-progress")), 40.);
        assert_eq!(width(at("meter-part-reserved")), 20.);
        assert_eq!(at("meter-limit"), None, "the end of the bar is the limit");
    }

    #[gpui::test]
    fn a_little_shows_and_almost_all_is_not_all(cx: &mut TestAppContext) {
        let at = painted_at(of_25("0.01", "0", "0"), cx);
        assert_eq!(width(at("meter-part-spent")), LEAST);

        let at = painted_at(of_25("24.999", "0", "0"), cx);
        assert_eq!(width(at("meter-part-spent")), WIDE - LEAST);
    }

    #[gpui::test]
    fn past_the_limit_the_bar_is_what_was_used_and_a_mark_says_where_the_limit_is(
        cx: &mut TestAppContext,
    ) {
        let at = painted_at(of_25("30", "20", "0"), cx);
        let bar = at("meter-bar").expect("a bar");
        assert_eq!(width(at("meter-part-spent")), 120.);
        assert_eq!(width(at("meter-part-in-progress")), 80.);
        let mark = at("meter-limit").expect("a mark");
        assert_eq!(f32::from(mark.center().x - bar.left()), WIDE / 2.);
        assert!(mark.top() < bar.top() && mark.bottom() > bar.bottom());
    }

    #[gpui::test]
    fn an_estimate_goes_on_after_what_was_used_and_a_raise_says_where_the_limit_was(
        cx: &mut TestAppContext,
    ) {
        let limit = |amount: &str| dollars(amount).cost.micros();
        let bar = of_25("5", "0", "0").part(Part::Expected, limit("5"));
        let at = painted_at(bar, cx);
        let spent = at("meter-part-spent").expect("what was spent");
        let expected = at("meter-part-expected").expect("what is expected");
        assert_eq!(expected.left(), spent.right());
        assert_eq!(width(Some(expected)), 40.);

        let at = painted_at(of_25("5", "0", "0").raised_from(Some(limit("12.5"))), cx);
        let bar = at("meter-bar").expect("a bar");
        let was = at("meter-was").expect("a mark");
        assert_eq!(f32::from(was.center().x - bar.left()), WIDE / 2.);
    }

    #[test]
    fn nothing_is_no_share_of_nothing() {
        assert_eq!(share(3, 0), 0.);
        assert_eq!(share(1, 4), 0.25);
    }
}
