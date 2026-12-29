//! The box a person writes to a run in: a run begins in it, and while the run is live it is how
//! they talk to its agents. The New run screen and the run's own view share these pieces, so the
//! box reads as the same one when the run takes the screen's place.

use std::time::Duration;

use gpui::{
    div, percentage, prelude::*, px, Animation, AnimationExt, AnyElement, BoxShadow, Div,
    FontWeight, Hsla, MouseButton, Pixels, Role, SharedString, Stateful, Transformation, Window,
};

use super::components::Icon;
use super::picker::focus_ring;
use crate::theme::{rgba_to_hsla, DesktopTheme};

/// The column of both screens: a line of it reads in one look.
pub(crate) const COLUMN_WIDTH: f32 = 696.;

/// Below this width the box and the thread give the words more room at their edges.
pub(crate) const NARROW_TALK: f32 = 520.;

/// The letters of what a person writes.
pub(crate) const LETTER: f32 = 16.;

/// The rows of what a person writes.
pub(crate) const LINE: f32 = 24.;

/// Room for two rows and the start of a third before the box grows.
pub(crate) const LEAST_HEIGHT: f32 = 50.;

/// Eight rows. Past it the text scrolls inside, so what is under the box stays in sight.
pub(crate) const MOST_HEIGHT: f32 = 192.;

/// One turn of the spinner: fast enough to read as work, slow enough to follow.
const SPIN: Duration = Duration::from_millis(800);

/// The keys of the box's one action, as its button shows them.
#[cfg(target_os = "macos")]
pub(crate) const SEND_KEYS: &str = "⌘↵";

/// The keys of the box's one action, as its button shows them.
#[cfg(not(target_os = "macos"))]
pub(crate) const SEND_KEYS: &str = "Ctrl ↵";

pub(crate) fn box_corner(narrow: bool, t: &DesktopTheme) -> Pixels {
    t.scaled(if narrow { 17. } else { 21. })
}

/// Keeps the box on the same column when a request becomes a conversation.
pub(crate) fn writing_column(content: Div, narrow: bool, t: &DesktopTheme) -> Div {
    div()
        .w_full()
        .flex()
        .justify_center()
        .px(t.scaled(if narrow { 10. } else { 20. }))
        .child(
            content
                .w_full()
                .min_w_0()
                .min_h_0()
                .max_w(t.scaled(COLUMN_WIDTH))
                .flex()
                .flex_col(),
        )
}

pub(crate) fn writing_area(t: &DesktopTheme) -> Div {
    div().px(t.scaled(19.)).pt(t.scaled(16.)).pb(t.scaled(2.))
}

pub(crate) fn delivery_bar(narrow: bool, t: &DesktopTheme) -> Div {
    div()
        .flex_shrink_0()
        .flex()
        .flex_wrap()
        .items_center()
        .min_h(t.scaled(52.))
        .gap(t.scaled(if narrow { 3. } else { 7. }))
        .px(t.scaled(if narrow { 6. } else { 9. }))
        .pb(t.scaled(7.))
}

/// The frame, in the color of the focus while the person writes in it.
pub(crate) fn writing_box(
    id: &'static str,
    label: impl Into<SharedString>,
    writing: bool,
    narrow: bool,
    t: &DesktopTheme,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Group)
        .aria_label(label)
        .debug_selector(move || id.to_string())
        .w_full()
        .flex()
        .flex_col()
        .bg(t.surface_raised())
        .border_1()
        .border_color(if writing {
            t.border_focus()
        } else {
            t.border_default()
        })
        .rounded(box_corner(narrow, t))
        .shadow(soft_shadow(t))
}

/// Lifts the box off the page without the weight of a panel that floats over it.
fn soft_shadow(t: &DesktopTheme) -> Vec<BoxShadow> {
    let [far, near] = t
        .tokens
        .shadows
        .lg
        .layers
        .map(|layer| rgba_to_hsla(layer.color));
    // The framework spreads a blur twice as far as the design's.
    vec![
        BoxShadow::new(px(0.), px(8.), far)
            .blur_radius(px(12.))
            .spread_radius(px(-12.)),
        BoxShadow::new(px(0.), px(1.), near).blur_radius(px(1.)),
    ]
}

/// What stands in the box's one button.
pub(crate) enum SendFace {
    /// The words, and the keys that do the same.
    Keys(SharedString),
    /// The words while the answer is on its way.
    Busy(SharedString),
}

/// The box's one action. A press leaves the focus in the text, so a person can go on writing.
pub(crate) fn send_button(
    id: &'static str,
    face: SendFace,
    off: bool,
    t: &DesktopTheme,
) -> Stateful<Div> {
    let ink = if off {
        t.ink_disabled()
    } else {
        t.control_primary_ink()
    };
    let words = match &face {
        SendFace::Keys(words) | SendFace::Busy(words) => words.clone(),
    };
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(words.clone())
        .aria_keyshortcuts(SEND_KEYS)
        .when(off, |button| button.aria_description("Unavailable"))
        .debug_selector(move || id.to_string())
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .gap(t.scaled(8.))
        .h(t.scaled(38.))
        .px(t.scaled(13.))
        .rounded_full()
        .bg(if off {
            t.surface_subtle()
        } else {
            t.control_primary_bg()
        })
        .text_size(t.scaled(14.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(ink)
        .map(|button| {
            if off {
                button.cursor_not_allowed()
            } else {
                button
                    .cursor_pointer()
                    .hover(|button| button.bg(t.control_primary_highlight()))
                    .active(|button| button.bg(t.control_primary_active()))
            }
        })
        .focus_visible(|button| button.shadow(focus_ring(t)))
        .on_mouse_down(MouseButton::Left, |_, window: &mut Window, _| {
            window.prevent_default();
        })
        .map(|button| match face {
            SendFace::Keys(words) => button.child(words).child(
                div()
                    .text_size(t.scaled(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .opacity(0.84)
                    .child(SEND_KEYS),
            ),
            SendFace::Busy(words) => button
                .child(turning(Icon::Spinner, 16., ink, t))
                .child(words),
        })
}

/// `icon`, turning while something is on its way.
pub(crate) fn turning(icon: Icon, size: f32, ink: Hsla, t: &DesktopTheme) -> AnyElement {
    let turn = Animation::new(SPIN).repeat();
    icon.draw(t, size, ink)
        .with_animation("turning", turn, |icon, turned| {
            icon.with_transformation(Transformation::rotate(percentage(turned)))
        })
        .into_any_element()
}

/// A button beside words, for a way out of what they say.
pub(crate) fn side_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    main: bool,
    t: &DesktopTheme,
) -> Stateful<Div> {
    let (id, label) = (id.into(), label.into());
    let selector = id.to_string();
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label.clone())
        .debug_selector(move || selector.clone())
        .flex_shrink_0()
        .flex()
        .items_center()
        .h(t.scaled(32.))
        .px(t.scaled(12.))
        .rounded(t.scaled(6.))
        .border_1()
        .text_size(t.scaled(13.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .map(|button| {
            if main {
                button
                    .bg(t.control_primary_bg())
                    .border_color(t.control_primary_bg())
                    .text_color(t.control_primary_ink())
                    .hover(|button| button.bg(t.control_primary_highlight()))
            } else {
                button
                    .bg(t.surface_overlay())
                    .border_color(t.border_default())
                    .text_color(t.ink_primary())
                    .hover(|button| button.bg(t.control_highlight()))
            }
        })
        .focus_visible(|button| button.shadow(focus_ring(t)))
        .child(label)
}
