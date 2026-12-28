//! Where a model comes in that is not the one a person picked: the relay with its node, the dashed
//! line along what that model does, and its name at the end of what it wrote.
//!
//! The node stands in the gutter of its row, under the mark of the step, and the line leaves it
//! from there. No element spans the line: the column paints the rows on show alone, so each row
//! paints its own stretch, see [`Line`]. The dashes of a stretch repeat a whole number of times,
//! so two of them read as one.

use std::f32::consts::FRAC_PI_2;
use std::time::Duration;

use gpui::{
    canvas, div, fill, point, prelude::*, px, radians, size, AnyElement, AnyView, App, Bounds,
    Context, Div, FontWeight, Pixels, Render, Role, SharedString, Stateful, Transformation, Window,
};
use surco_tokens::CubicBezier;
use yunta_domain::relay::{Figure, Joint};
use yunta_render::relay::{Relay, CHOOSE_WHO_TAKES_OVER};

use super::super::piece::{Does, Piece, Who};
use super::super::roll::{Goes, Line, Row};
use super::super::RunWindowView;
use super::{chevron, LONGEST_LINE};
use crate::theme::{eased, DesktopTheme};
use crate::views::arrival::time_gone;
use crate::views::components::{figure_parts, Icon};

/// The middle of the gutter, which is the middle of the mark of a step.
const AXIS: f32 = 8.;

/// The circle of a relay, as tall as the line of its words.
const NODE: f32 = 20.;

/// The circle and the line are this thick: enough to see the gaps, less than any text.
const STROKE: f32 = 1.5;

/// A dash and the gap after it: three of them fit beside a line of text.
const DASH: f32 = 7.;

/// How much of that the dash takes, so the line reads as one and not as dots.
const INKED: f32 = 0.58;

/// How much of the line fades where more is to come: a line of text.
const FADE: f32 = 26.;

/// Under a relay whose model said nothing yet, so there is a line to see fade.
const ROOM_TO_FADE: f32 = 28.;

/// The widest that what a sign says goes, about forty letters: two names and their joint fit.
const TIP_WIDTH: f32 = 280.;

/// Between two words of the sentence of a relay: what its letters have, less what each word gains
/// as it takes whole pixels.
const WORD_GAP: f32 = 3.2;

/// Before the name of who wrote an answer: enough to tell it from the last word.
const BEFORE_A_NAME: &str = "    ";

/// How long a relay takes to come in, from its node to the end of its line.
pub(in crate::views::run_window) const COMES_IN: Duration = Duration::from_millis(560);

/// `builder · Opus 5.6 → Opus 4.8` as somebody hears it.
pub(in crate::views::run_window) fn spoken(words: &str) -> SharedString {
    let signs = [Joint::Then, Joint::And].into_iter();
    let said = signs.fold(words.to_string(), |words, joint| {
        words.replace(joint.sign(), joint.spoken())
    });
    said.into()
}

/// The models of `figure` and why the last of them came in, as somebody hears them.
pub(in crate::views::run_window) fn heard(figure: &Figure) -> String {
    match figure.label() {
        Some(label) => format!("{}, {label}", figure.spoken()),
        None => figure.spoken(),
    }
}

/// How far each part of a relay is on its way in.
struct Entry {
    node: f32,
    words: f32,
    line: f32,
}

impl Entry {
    /// `gone` of [`COMES_IN`] behind, or `None` once it is in its place.
    fn at(gone: Option<f32>) -> Self {
        let passed = COMES_IN.mul_f32(gone.unwrap_or(1.)).as_secs_f32() * 1000.;
        let part = |starts: f32, takes: f32, curve: CubicBezier| {
            eased(curve, ((passed - starts) / takes).clamp(0., 1.))
        };
        Self {
            // It goes a little past its size and comes back.
            node: part(0., 340., CubicBezier(200, 900, 250, 1150)),
            words: part(60., 300., CubicBezier(200, 800, 200, 1000)),
            line: part(140., 420., CubicBezier(300, 700, 300, 1000)),
        }
    }
}

/// `size` to a part of a pixel, which [`DesktopTheme::scaled`] rounds.
fn thin(size: f32, t: &DesktopTheme) -> Pixels {
    px(size * t.zoom)
}

impl RunWindowView {
    fn coming_in(&self, key: &SharedString, cx: &App) -> Entry {
        Entry::at(time_gone(self.relays.came(key), COMES_IN, cx))
    }

    /// The stretches of the line in the gutter of `row`. The row is as tall as what holds them,
    /// with its air over it.
    pub(super) fn line_beside(&self, row: &Row<Piece>, t: &DesktopTheme, cx: &App) -> Vec<Div> {
        let Line { comes, goes } = row.line;
        let is_a_relay = matches!(&*row.piece, Piece::Relay { .. });
        let above = t.scaled(row.above);
        let mut stretches = Vec::new();
        if is_a_relay && comes {
            let over = dashes(format!("line-over:{}", row.key), false, 1., t);
            stretches.push(over.top(-above).h(above));
        }
        if goes != Goes::Nowhere {
            let fades = goes == Goes::Fades;
            let name = if fades { "line-fades" } else { "line" };
            let drawn = self.coming_in(&row.key, cx).line;
            let from = match (is_a_relay, comes) {
                (true, _) => t.scaled(NODE),
                (false, true) => -above,
                (false, false) => px(0.),
            };
            let line = dashes(format!("{name}:{}", row.key), fades, drawn, t);
            stretches.push(line.top(from).bottom_0());
        }
        stretches
    }

    pub(super) fn relay(
        &mut self,
        row: &Row<Piece>,
        relay: &Relay,
        open: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let key = &row.key;
        let entry = self.coming_in(key, cx);
        let turn = Does::Turn {
            row: key.clone(),
            open: !open,
        };
        let label = div()
            .flex()
            .items_center()
            .gap(t.scaled(5.))
            .group_hover(key.clone(), |label| label.text_color(t.ink_primary()))
            .children(relay.figure.label().map(ToOwned::to_owned))
            .child(chevron(open, t));
        let words = div()
            .relative()
            .left(thin(-6. * (1. - entry.words), t))
            .opacity(entry.words)
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(t.scaled(10.))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .gap_x(t.scaled(6.))
                    .children(figure_parts(&relay.figure, NODE, t)),
            )
            .child(label);
        let button = self
            .control(key, Role::Button, heard(&relay.figure), &turn, t, cx)
            .aria_expanded(open)
            .group(key.clone())
            .min_w_0()
            .ml(t.scaled(AXIS - NODE / 2.))
            .flex()
            .gap(t.scaled(6.))
            .rounded(t.scaled(NODE / 2.))
            .text_size(t.scaled(13.))
            .line_height(t.scaled(NODE))
            .text_color(t.ink_muted())
            .child(node(key, &entry, t))
            .child(words);
        let nothing_yet = row.line.goes == Goes::Fades;
        div()
            .w_full()
            .when(nothing_yet, |row| row.pb(t.scaled(ROOM_TO_FADE)))
            .child(div().flex().child(button))
            .children(open.then(|| self.why(key, relay, t, cx)))
            .into_any_element()
    }

    /// What happened, with the way to who takes over the next time.
    fn why(
        &mut self,
        key: &SharedString,
        relay: &Relay,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        // The link follows the last word wherever the sentence wraps, so each word is a piece of
        // the line, and so is each part of a long name. Whoever hears it gets the sentence whole.
        let words = relay.sentence.split(' ').map(|word| {
            let parts = word.split_inclusive(['-', '/', ':']);
            let parts =
                parts.map(|part| div().min_w_0().child(SharedString::from(part.to_owned())));
            let mut parts: Vec<_> = parts.collect();
            let last = parts.pop().map(|last| last.mr(thin(WORD_GAP, t)));
            parts.into_iter().chain(last)
        });
        let words: Vec<_> = words.flatten().collect();
        let link = relay.list_of.clone().map(|runner| {
            let id: SharedString = format!("{key}/choose").into();
            let from = id.clone();
            let does = Does::ChooseWhoTakesOver { runner, from };
            self.control(&id, Role::Link, CHOOSE_WHO_TAKES_OVER, &does, t, cx)
                .rounded(t.scaled(4.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.tone_accent_fg())
                .hover(|link| link.underline())
                .child(CHOOSE_WHO_TAKES_OVER)
        });
        let id = SharedString::from(format!("{key}/why"));
        let selector = id.to_string();
        div()
            .id(id)
            .debug_selector(move || selector)
            .role(Role::Group)
            .aria_label(relay.sentence.clone())
            .ml(t.scaled(AXIS + NODE / 2. + 6.))
            .pt(t.scaled(4.))
            .max_w(t.scaled(LONGEST_LINE))
            .flex()
            .flex_wrap()
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.))
            .text_color(t.ink_muted())
            .children(words)
            .children(link)
    }
}

/// A stretch of the line on the axis of the gutter, `drawn` of it from its top.
fn dashes(selector: String, fades: bool, drawn: f32, t: &DesktopTheme) -> Div {
    let ink = t.border_strong();
    let (dash, fade) = (thin(DASH, t), thin(FADE, t));
    let paints = move |of: Bounds<Pixels>, (): (), window: &mut Window, _: &mut App| {
        let count = (of.size.height / dash).round().max(1.);
        let each = of.size.height / count;
        let end = of.top() + of.size.height * drawn;
        let mut top = of.top();
        while top < end && top < of.bottom() - each * 0.5 {
            let bottom = (top + each * INKED).min(end);
            let left = (of.bottom() - (top + bottom) * 0.5) / fade;
            let strength = if fades { left.clamp(0., 1.) } else { 1. };
            let place = Bounds::new(point(of.left(), top), size(of.size.width, bottom - top));
            window.paint_quad(fill(place, ink.opacity(strength)));
            top += each;
        }
    };
    div()
        .debug_selector(move || selector)
        .absolute()
        .left(thin(AXIS - STROKE / 2., t))
        .w(thin(STROKE, t))
        .child(canvas(|_, _, _| {}, paints).size_full())
}

/// Where the line leaves the conversation.
fn node(key: &SharedString, entry: &Entry, t: &DesktopTheme) -> Div {
    let selector = format!("{key}/node");
    div()
        .flex_shrink_0()
        .size(t.scaled(NODE))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .debug_selector(move || selector)
                .flex_shrink_0()
                .size(thin(NODE * (entry.node + 1.) / 2., t))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .border(thin(STROKE, t))
                .border_dashed()
                .border_color(t.border_strong())
                .opacity(entry.node.min(1.))
                .child(
                    Icon::Swap
                        .draw(t, 11., t.ink_primary())
                        // A quarter of a turn, from the left.
                        .with_transformation(Transformation::rotate(radians(
                            FRAC_PI_2 * (entry.node - 1.),
                        ))),
                ),
        )
}

/// The model that wrote the words of the row `key`, after the last of them. They keep its room, see
/// [`room_for`].
pub(super) fn who_wrote(key: &SharedString, by: &SharedString, t: &DesktopTheme) -> Stateful<Div> {
    let id = SharedString::from(format!("{key}/by"));
    let selector = id.to_string();
    div()
        .id(id)
        .role(Role::Label)
        .aria_label(by.clone())
        .debug_selector(move || selector)
        .absolute()
        .right_0()
        .bottom_0()
        .max_w_full()
        .text_right()
        .text_size(t.scaled(12.))
        .text_color(t.ink_muted())
        .child(by.clone())
}

/// What stands for the name `by` at the end of the words it is painted over. It is in the letters
/// of the words, which are larger, and breaks where they do: the name fits wherever it does.
pub(in crate::views::run_window) fn room_for(by: &str) -> String {
    /// A space no line breaks at, so a name of several words stays in one piece.
    const JOINS: &str = "\u{a0}";
    format!("{BEFORE_A_NAME}{}", by.replace(' ', JOINS))
}

/// In a row at rest that says what came of it, the sign that its model changed.
pub(super) fn changed(key: &SharedString, who: SharedString, t: &DesktopTheme) -> Stateful<Div> {
    let id = SharedString::from(format!("{key}/changed"));
    let selector = id.to_string();
    div()
        .id(id)
        .debug_selector(move || selector)
        .flex_shrink_0()
        .child(Icon::Swap.draw(t, 13., t.ink_muted()))
        .tooltip(tip(who, t))
}

/// Says `words` beside a sign that has none, to whoever stops over it.
pub(super) fn tip(
    words: SharedString,
    t: &DesktopTheme,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let theme = *t;
    move |_, cx| {
        let words = words.clone();
        cx.new(|_| Tip { words, theme }).into()
    }
}

/// What a sign with no words of its own says to whoever stops over it.
struct Tip {
    words: SharedString,
    theme: DesktopTheme,
}

impl Render for Tip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let t = &self.theme;
        div()
            .id("tip")
            .role(Role::Tooltip)
            .aria_label(self.words.clone())
            .debug_selector(|| "tip".to_string())
            .max_w(t.scaled(TIP_WIDTH))
            .px(t.scaled(8.))
            .py(t.scaled(4.))
            .rounded(t.scaled(6.))
            .border_1()
            .border_color(t.border_default())
            .bg(t.surface_overlay())
            .shadow(t.shadow(t.tokens.shadows.md))
            .text_size(t.scaled(12.))
            .line_height(t.scaled(18.))
            .text_color(t.ink_body())
            .child(self.words.clone())
    }
}

/// The models of a figure in a line of the record.
pub(super) fn who(key: &SharedString, who: &Who, t: &DesktopTheme) -> Stateful<Div> {
    let some = |words: &SharedString| (!words.is_empty()).then(|| words.clone());
    let before = some(&who.before).map(|before| {
        div()
            .min_w_0()
            .when(who.titles, |title| {
                title
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.ink_primary())
            })
            .child(before)
    });
    let selector = key.to_string();
    div()
        .id(key.clone())
        .debug_selector(move || selector)
        .role(Role::Label)
        .aria_label(who.heard.clone())
        .flex()
        .flex_wrap()
        .gap_x(t.scaled(8.))
        .text_size(t.scaled(13.))
        .line_height(t.scaled(20.))
        .text_color(t.ink_muted())
        .children(before)
        .child(
            div()
                .min_w_0()
                .flex()
                .flex_wrap()
                .gap_x(t.scaled(6.))
                .children(figure_parts(&who.figure, 20., t)),
        )
        .children(some(&who.after).map(|after| div().min_w_0().child(after)))
}

/// The model that answered in the side chat in the place of its own.
pub(super) fn by(key: &SharedString, words: &SharedString, t: &DesktopTheme) -> Stateful<Div> {
    div()
        .id(key.clone())
        .role(Role::Label)
        .aria_label(spoken(words))
        .flex()
        .gap(t.scaled(6.))
        .text_size(t.scaled(12.))
        .line_height(t.scaled(18.))
        .text_color(t.ink_muted())
        .child(
            div()
                .flex_shrink_0()
                .h(t.scaled(18.))
                .flex()
                .items_center()
                .child(Icon::Swap.draw(t, 13., t.ink_muted())),
        )
        .child(div().min_w_0().child(words.clone()))
}
