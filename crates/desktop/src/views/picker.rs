//! The pieces a person picks from: a panel beside the control that opens it, option rows, a
//! select with a list of its own, and a checkbox row.
//!
//! Each piece is paint and an accessible role. What opens, what is picked and where the focus
//! goes belong to the view that shows them, since a pick means something else in each.
//!
//! A row under the pointer or the arrows takes the color of a pressed control: on the surface that
//! floats over the page the one of a hovered control does not show.
//!
//! The panel is placed by [`Beside`] and not by GPUI's `anchored`, which moves a panel to the
//! side it fits better and leaves it at its own height: this one also says how tall it may be,
//! so a long list scrolls inside instead of leaving the window.

use std::time::Duration;

use gpui::{
    deferred, div, linear_color_stop, linear_gradient, point, prelude::*, px, size, Animation,
    AnimationExt, AnyElement, App, AvailableSpace, Bounds, BoxShadow, Div, Element, ElementId,
    FontWeight, GlobalElementId, Hsla, InspectorElementId, LayoutId, Pixels, Role, ScrollHandle,
    SharedString, Stateful, Text, Window,
};
use surco_tokens::Space;

use super::components::Icon;
use crate::theme::{eased, DesktopTheme};

/// Two columns of a model picker fit side by side, and it leaves the box it covers in sight.
pub(crate) const PANEL_WIDTH: f32 = 372.;

/// The gap that parts a panel from its control without breaking the pair.
const GAP: Pixels = px(5.);

/// Between a panel and the edge of the window.
const MARGIN: Pixels = px(12.);

/// Four option rows. With this much room below its control a panel opens there and scrolls,
/// rather than jump above.
const ENOUGH_ROOM: f32 = 216.;

/// Long enough to see where the panel comes from, too short to wait for.
const ENTRY: Duration = Duration::from_millis(140);

/// How far above its place a panel starts.
const ENTRY_RISE: f32 = 4.;

/// The rows under the fade are half read: enough to say that more follow.
const FADE_HEIGHT: f32 = 34.;

/// What a panel is told when it is painted.
pub(crate) struct Room {
    /// The tallest it may be. Past it the panel scrolls inside.
    pub(crate) most: Pixels,
    /// The control it belongs to. A press there is not a press outside the panel.
    pub(crate) control: Bounds<Pixels>,
}

type PaintPanel = Box<dyn FnOnce(Room, &mut Window, &mut App) -> AnyElement>;

/// A control and the panel it opened: below it while there is room, above it when there is not,
/// and always inside the window.
pub(crate) struct Beside {
    control: AnyElement,
    panel: Option<(usize, PaintPanel)>,
}

pub(crate) fn beside(control: impl IntoElement) -> Beside {
    Beside {
        control: control.into_any_element(),
        panel: None,
    }
}

impl Beside {
    /// Opens `paint`'s panel, over the panels of a lower `layer`.
    pub(crate) fn panel(
        mut self,
        layer: usize,
        paint: impl FnOnce(Room, &mut Window, &mut App) -> AnyElement + 'static,
    ) -> Self {
        self.panel = Some((layer, Box::new(paint)));
        self
    }
}

impl Element for Beside {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.control.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        control: Bounds<Pixels>,
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.control.prepaint(window, cx);
        let Some((layer, paint)) = self.panel.take() else {
            return;
        };
        let view = window.viewport_size();
        let below = view.height - control.bottom() - GAP - MARGIN;
        let above = control.top() - GAP - MARGIN;
        let stays_below = below >= px(ENOUGH_ROOM) || below >= above;
        let most = if stays_below { below } else { above };
        let panel = paint(Room { most, control }, window, cx);
        let mut panel = deferred(panel).with_priority(layer).into_any_element();
        let natural = panel.layout_as_root(
            size(
                AvailableSpace::Definite(view.width - MARGIN * 2.),
                AvailableSpace::MaxContent,
            ),
            window,
            cx,
        );
        let x = control
            .left()
            .min(view.width - natural.width - MARGIN)
            .max(MARGIN);
        let y = if stays_below || natural.height <= below {
            control.bottom() + GAP
        } else {
            control.top() - GAP - natural.height
        };
        panel.prepaint_at(point(x, y), window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        (): &mut (),
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.control.paint(window, cx);
    }
}

/// The ring of a control the keyboard is on.
pub(crate) fn focus_ring(t: &DesktopTheme) -> Vec<BoxShadow> {
    vec![BoxShadow::new(px(0.), px(0.), t.border_focus())
        .spread_radius(px(2.))
        .inset()]
}

fn floating(id: impl Into<ElementId>, room: &Room, t: &DesktopTheme) -> Stateful<Div> {
    div()
        .id(id)
        .occlude()
        .flex()
        .flex_col()
        .overflow_hidden()
        .max_h(room.most)
        .bg(t.surface_overlay())
        .border_1()
        .border_color(t.border_default())
        .shadow(t.shadow(t.tokens.shadows.lg))
        .text_color(t.ink_body())
        .text_size(t.scaled(14.))
        .line_height(t.scaled(21.))
}

/// The panel of a picker, named `label` for someone who does not see it.
pub(crate) fn panel(id: &'static str, label: &str, room: &Room, t: &DesktopTheme) -> Stateful<Div> {
    floating(id, room, t)
        .role(Role::Dialog)
        .aria_label(label.to_string())
        .debug_selector(move || id.to_string())
        .w(t.scaled(PANEL_WIDTH))
        .rounded(t.scaled(10.))
}

/// The list a select opens, at least as wide as the select.
pub(crate) fn select_list(
    id: impl Into<ElementId>,
    label: &str,
    scroll: &ScrollHandle,
    room: &Room,
    t: &DesktopTheme,
) -> Stateful<Div> {
    floating(id, room, t)
        .role(Role::ListBox)
        .aria_label(label.to_string())
        .track_scroll(scroll)
        .overflow_y_scroll()
        .min_w(room.control.size.width)
        .max_w(t.scaled(320.))
        .rounded(t.scaled(8.))
        .p(t.scaled(4.))
}

/// Lets `panel` enter from just above its place.
pub(crate) fn entering(panel: Stateful<Div>, id: &'static str, t: &DesktopTheme) -> AnyElement {
    let curve = t.tokens.motion.standard;
    let entry = Animation::new(ENTRY).with_easing(move |progress| eased(curve, progress));
    panel
        .with_animation(id, entry, |panel, progress| {
            panel
                .opacity(progress)
                .mt(px(-ENTRY_RISE * (1. - progress)))
        })
        .into_any_element()
}

/// The heading a picker opens with.
pub(crate) fn panel_heading(text: &'static str, t: &DesktopTheme) -> Div {
    div()
        .flex_shrink_0()
        .px(t.scaled(14.))
        .pt(t.scaled(12.))
        .pb(t.scaled(4.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(t.ink_primary())
        .child(text)
}

/// The part of a panel that scrolls, faded at the bottom while more follows.
pub(crate) fn panel_body(
    scroll: &ScrollHandle,
    rows: impl IntoIterator<Item = AnyElement>,
    t: &DesktopTheme,
) -> Div {
    let left = scroll.max_offset().y + scroll.offset().y;
    let overlay = t.surface_overlay();
    div()
        .relative()
        .flex()
        .flex_col()
        .min_h_0()
        .child(
            div()
                .id("panel-body")
                .track_scroll(scroll)
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .px(t.scaled(6.))
                .pt(t.scaled(4.))
                .pb(t.scaled(6.))
                .children(rows),
        )
        .when(left > px(6.), |body| {
            body.child(
                div()
                    .absolute()
                    .bottom_0()
                    .left_0()
                    .right_0()
                    .h(t.scaled(FADE_HEIGHT))
                    .bg(linear_gradient(
                        180.,
                        linear_color_stop(overlay.opacity(0.), 0.),
                        linear_color_stop(overlay, 1.),
                    )),
            )
        })
}

/// The last line of a panel, under everything that scrolls.
pub(crate) fn panel_footer(text: impl IntoElement, t: &DesktopTheme) -> Div {
    div()
        .flex_shrink_0()
        .px(t.scaled(14.))
        .pt(t.scaled(8.))
        .pb(t.scaled(10.))
        .border_t_1()
        .border_color(t.border_subtle())
        .text_size(t.scaled(12.))
        .line_height(t.scaled(18.))
        .text_color(t.ink_muted())
        .child(text)
}

pub(crate) fn group_heading(text: impl Into<SharedString>, t: &DesktopTheme) -> Div {
    div()
        .flex_shrink_0()
        .px(t.scaled(8.))
        .pt(t.scaled(8.))
        .pb(t.scaled(4.))
        .text_size(t.scaled(12.))
        .line_height(t.scaled(18.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(t.ink_muted())
        .child(text.into())
}

pub(crate) fn separator(t: &DesktopTheme) -> Div {
    div()
        .flex_shrink_0()
        .h(px(1.))
        .mx(t.scaled(8.))
        .my(t.scaled(6.))
        .bg(t.border_subtle())
}

/// One thing to pick, with a check beside the one picked.
pub(crate) struct OptionRow {
    pub(crate) id: SharedString,
    /// [`Role::RadioButton`] where the row holds the focus, [`Role::ListBoxOption`] where the
    /// focus stays in the field or the select beside the list.
    pub(crate) role: Role,
    pub(crate) title: SharedString,
    pub(crate) aside: SharedString,
    pub(crate) detail: SharedString,
    /// What the aside warns of, in full. An aside with none is a plain fact.
    pub(crate) why: SharedString,
    pub(crate) picked: bool,
    /// The row the arrows are on while the focus is elsewhere.
    pub(crate) active: bool,
    pub(crate) off: bool,
}

impl OptionRow {
    pub(crate) fn new(id: impl Into<SharedString>, title: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            role: Role::RadioButton,
            title: title.into(),
            aside: SharedString::default(),
            detail: SharedString::default(),
            why: SharedString::default(),
            picked: false,
            active: false,
            off: false,
        }
    }

    pub(crate) fn draw(self, t: &DesktopTheme) -> Stateful<Div> {
        let said = [&self.aside, &self.detail, &self.why]
            .into_iter()
            .filter(|part| !part.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(". ");
        let selector = self.id.to_string();
        let radio = self.role == Role::RadioButton;
        let check = if self.picked {
            Icon::Check
                .draw(t, 16., t.tone_accent_fg())
                .into_any_element()
        } else {
            div().size(t.scaled(16.)).flex_shrink_0().into_any_element()
        };
        div()
            .id(self.id)
            .role(self.role)
            .aria_label(self.title.clone())
            .when(!said.is_empty(), |row| row.aria_description(said))
            .map(|row| {
                if radio {
                    row.aria_toggled(self.picked.into())
                } else {
                    row.aria_selected(self.picked)
                }
            })
            .debug_selector(move || selector.clone())
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(t.scaled(1.))
            .px(t.scaled(8.))
            .py(t.scaled(7.))
            .rounded(t.scaled(7.))
            .when(self.active, |row| row.bg(t.control_active()))
            .when(self.picked, |row| row.bg(t.control_selected()))
            .when(self.off, |row| row.cursor_not_allowed())
            .when(!self.off, |row| {
                row.cursor_pointer().hover(|row| row.bg(t.control_active()))
            })
            .focus_visible(|row| row.shadow(focus_ring(t)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(t.scaled(10.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if self.off {
                                t.ink_muted()
                            } else {
                                t.ink_primary()
                            })
                            .child(self.title),
                    )
                    .when(!self.aside.is_empty(), |line| {
                        line.child(
                            div()
                                .flex_shrink_0()
                                .text_size(t.scaled(12.))
                                .text_color(if self.why.is_empty() {
                                    t.ink_muted()
                                } else {
                                    t.tone_warning_fg()
                                })
                                .child(self.aside),
                        )
                    })
                    .child(check),
            )
            .children(
                [self.detail, self.why]
                    .into_iter()
                    .filter(|line| !line.is_empty())
                    .map(|line| {
                        div()
                            .text_size(t.scaled(13.))
                            .line_height(t.scaled(18.))
                            .text_color(t.ink_muted())
                            .child(line)
                    }),
            )
    }
}

/// A row that names a setting beside its control, with `words` under both.
pub(crate) fn setting_row(
    label: &str,
    control: impl IntoElement,
    words: &str,
    t: &DesktopTheme,
) -> Div {
    let words = (!words.is_empty()).then(|| {
        let id = SharedString::from(format!("{label}-words"));
        div()
            .text_size(t.scaled(12.))
            .line_height(t.scaled(18.))
            .text_color(t.ink_muted())
            .child(Text::new(id.into(), words.to_string().into()))
    });
    div()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .px(t.scaled(8.))
        .py(t.scaled(5.))
        .text_size(t.scaled(13.))
        .line_height(t.scaled(19.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(t.scaled(12.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(t.ink_primary())
                        .child(SharedString::from(label.to_string())),
                )
                .child(control),
        )
        .children(words)
}

/// A control that shows one of several values and opens the list of them.
pub(crate) struct Select {
    pub(crate) id: SharedString,
    pub(crate) label: SharedString,
    pub(crate) shown: SharedString,
    /// What it can show. It is as wide as the widest, so it stays still while a person picks and
    /// the ones of a panel line up.
    pub(crate) values: Vec<SharedString>,
    /// It shows something else than the default.
    pub(crate) changed: bool,
    pub(crate) wrong: bool,
    pub(crate) off: bool,
    pub(crate) open: bool,
}

impl Select {
    pub(crate) fn draw(self, t: &DesktopTheme) -> Stateful<Div> {
        let selector = self.id.to_string();
        let (ink, fill, border): (Hsla, Hsla, Hsla) = if self.off {
            (t.ink_muted(), gpui::transparent_black(), t.border_subtle())
        } else if self.wrong {
            (t.ink_primary(), t.surface_base(), t.tone_danger_fg())
        } else if self.changed {
            (
                t.tone_accent_fg(),
                t.tone_accent_bg(),
                t.tone_accent_border(),
            )
        } else {
            (t.ink_primary(), t.surface_base(), t.border_default())
        };
        div()
            .id(self.id)
            .role(Role::ComboBox)
            .aria_label(self.label)
            .aria_value(self.shown.clone())
            .aria_expanded(self.open)
            .debug_selector(move || selector.clone())
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(t.scaled(6.))
            .h(t.scaled(32.))
            .max_w(t.scaled(178.))
            .pl(t.scaled(10.))
            .pr(t.scaled(8.))
            .rounded(t.scaled(6.))
            .border_1()
            .border_color(border)
            .bg(fill)
            .text_size(t.scaled(13.))
            .text_color(ink)
            .map(|select| {
                if self.off {
                    select.cursor_not_allowed()
                } else {
                    select
                        .cursor_pointer()
                        .focus_visible(|select| select.shadow(focus_ring(t)))
                }
            })
            .child(
                div()
                    .flex_grow_1()
                    .min_w_0()
                    .child(div().truncate().child(self.shown))
                    .children(self.values.into_iter().map(|value| {
                        div()
                            .h_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(value)
                    })),
            )
            .child(Icon::Down.draw(
                t,
                14.,
                if self.changed && !self.off {
                    ink
                } else {
                    t.ink_muted()
                },
            ))
    }
}

/// A value of the list a select opens.
pub(crate) fn select_option(
    id: SharedString,
    label: SharedString,
    picked: bool,
    active: bool,
    off: bool,
    t: &DesktopTheme,
) -> Stateful<Div> {
    let selector = id.to_string();
    div()
        .id(id)
        .role(Role::ListBoxOption)
        .aria_label(label.clone())
        .aria_selected(picked)
        .debug_selector(move || selector.clone())
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(t.space(Space::Sm))
        .min_h(t.scaled(30.))
        .px(t.scaled(8.))
        .rounded(t.scaled(5.))
        .text_size(t.scaled(13.))
        .text_color(if off { t.ink_muted() } else { t.ink_primary() })
        .when(active, |row| row.bg(t.control_active()))
        .map(|row| {
            if off {
                row.cursor_not_allowed()
            } else {
                row.cursor_pointer().hover(|row| row.bg(t.control_active()))
            }
        })
        .child(div().flex_1().min_w_0().child(label))
        .child(if picked {
            Icon::Check
                .draw(t, 14., t.tone_accent_fg())
                .into_any_element()
        } else {
            div().size(t.scaled(14.)).flex_shrink_0().into_any_element()
        })
}

/// A box to check, with the words of what it turns on.
pub(crate) fn checkbox_row(
    id: SharedString,
    label: SharedString,
    detail: Option<SharedString>,
    checked: bool,
    t: &DesktopTheme,
) -> Stateful<Div> {
    let selector = id.to_string();
    div()
        .id(id)
        .role(Role::CheckBox)
        .aria_label(label.clone())
        .aria_toggled(checked.into())
        .when_some(detail.clone(), |row, detail| row.aria_description(detail))
        .debug_selector(move || selector.clone())
        .flex_shrink_0()
        .flex()
        .gap(t.scaled(10.))
        .px(t.scaled(8.))
        .py(t.scaled(7.))
        .rounded(t.scaled(7.))
        .cursor_pointer()
        .hover(|row| row.bg(t.control_active()))
        .focus_visible(|row| row.shadow(focus_ring(t)))
        .child(
            div()
                .flex_shrink_0()
                .size(t.scaled(16.))
                .mt(t.scaled(3.))
                .rounded(t.scaled(4.))
                .border_1()
                .flex()
                .items_center()
                .justify_center()
                .map(|mark| {
                    if checked {
                        mark.bg(t.control_primary_bg())
                            .border_color(t.control_primary_bg())
                            .child(Icon::Check.draw(t, 12., t.control_primary_ink()))
                    } else {
                        mark.bg(t.surface_base()).border_color(t.border_strong())
                    }
                }),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(t.ink_primary())
                        .child(label),
                )
                .children(detail.map(|detail| {
                    div()
                        .text_size(t.scaled(13.))
                        .line_height(t.scaled(18.))
                        .text_color(t.ink_muted())
                        .child(detail)
                })),
        )
}

#[cfg(test)]
mod tests;
