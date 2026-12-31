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

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    deferred, div, linear_color_stop, linear_gradient, point, prelude::*, px, size, Animation,
    AnimationExt, AnyElement, App, AvailableSpace, Bounds, BoxShadow, Div, Element, ElementId,
    Entity, FocusHandle, FontWeight, GlobalElementId, Hsla, InspectorElementId, LayoutId, Pixels,
    Point, Role, ScrollHandle, SharedString, Stateful, Text, Window,
};
use surco_tokens::Space;
use yunta_domain::config::{AgentProfileIcon, KnownCli};

use super::components::{agent_profile_face, marked, Icon};
use super::text_input::TextInput;
use crate::theme::{eased, DesktopTheme};

/// The width the panel has on the web too. It leaves the box it covers in sight.
pub(crate) const PANEL_WIDTH: f32 = 372.;

/// The gap that parts a panel from its control without breaking the pair.
const GAP: Pixels = px(5.);

/// Between a panel and the edge of the window.
const MARGIN: Pixels = px(12.);

/// Where the buttons end that macOS paints over the corner of the main window: a panel under them
/// starts below.
const WINDOW_BUTTONS: Point<Pixels> = point(px(72.), px(36.));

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
    width: Pixels,
    /// The control it belongs to. A press there is not a press outside the panel.
    pub(crate) control: Bounds<Pixels>,
}

/// Where the left of an open panel stands, see [`Beside::stays_at`].
pub(crate) type PanelLeft = Rc<Cell<Option<Pixels>>>;

/// The whole row a panel opens above or below, when other controls wrap around its own.
pub(crate) type PanelRow = Rc<Cell<Bounds<Pixels>>>;

type PaintPanel = Box<dyn FnOnce(Room, &mut Window, &mut App) -> AnyElement>;

/// A control and the panel it opened: below it while there is room, above it when there is not,
/// over it when the panel needs more than either, and always inside the window.
pub(crate) struct Beside {
    control: AnyElement,
    least: Option<Pixels>,
    left: Option<PanelLeft>,
    row: Option<PanelRow>,
    panel: Option<(usize, PaintPanel)>,
}

pub(crate) fn beside(control: impl IntoElement) -> Beside {
    Beside {
        control: control.into_any_element(),
        least: None,
        left: None,
        row: None,
        panel: None,
    }
}

impl Beside {
    pub(crate) fn in_row(mut self, row: &PanelRow) -> Self {
        self.row = Some(Rc::clone(row));
        self
    }

    /// Opens `paint`'s panel, over the panels of a lower `layer`.
    pub(crate) fn panel(
        mut self,
        layer: usize,
        paint: impl FnOnce(Room, &mut Window, &mut App) -> AnyElement + 'static,
    ) -> Self {
        self.panel = Some((layer, Box::new(paint)));
        self
    }

    /// The panel is of no use under `least`: with less room below its control it opens above it,
    /// and covers it when there is less there too. It keeps its side while its rows change.
    pub(crate) fn at_least(mut self, least: Pixels) -> Self {
        self.least = Some(least);
        self
    }

    /// The panel stays at the `left` it opened at. A control that stands at the right of its row
    /// and says what is picked moves with its words, and what a person picks from does not. The
    /// owner empties `left` when the panel opens.
    pub(crate) fn stays_at(mut self, left: PanelLeft) -> Self {
        self.left = Some(left);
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
        let row = self.row.as_ref().map_or(control, |row| row.get());
        let below = view.height - row.bottom() - GAP - MARGIN;
        let under_buttons = cfg!(target_os = "macos") && control.left() < WINDOW_BUTTONS.x;
        let top = if under_buttons {
            WINDOW_BUTTONS.y
        } else {
            MARGIN
        };
        let above = row.top() - GAP - top;
        let stays_below = below >= self.least.unwrap_or(px(ENOUGH_ROOM)) || below >= above;
        let most = if stays_below { below } else { above };
        let least = self.least.unwrap_or_default();
        let most = most.max(least.min(view.height - MARGIN - top));
        let width = (view.width - MARGIN * 2.).max(px(0.));
        let room = Room {
            most,
            width,
            control,
        };
        let panel = paint(room, window, cx);
        let mut panel = deferred(panel).with_priority(layer).into_any_element();
        let natural = panel.layout_as_root(
            size(AvailableSpace::Definite(width), AvailableSpace::MaxContent),
            window,
            cx,
        );
        let left = self.left.as_ref().map_or(control.left(), |left| {
            let opened = left.get().unwrap_or(control.left());
            left.set(Some(opened));
            opened
        });
        let x = left.min(view.width - natural.width - MARGIN).max(MARGIN);
        let short = self.least.is_none() && natural.height <= below;
        let y = if stays_below || short {
            row.bottom() + GAP
        } else {
            row.top() - GAP - natural.height
        };
        let y = y.min(view.height - MARGIN - natural.height).max(top);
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

/// The outline of the pill that opens a panel, 34 high. Its ink and its words are its owner's.
pub(crate) fn pill_outline(id: &'static str, t: &DesktopTheme) -> Stateful<Div> {
    div()
        .id(id)
        .debug_selector(move || id.to_string())
        .max_w_full()
        .flex()
        .items_center()
        .gap(t.scaled(6.))
        .h(t.scaled(34.))
        .pl(t.scaled(9.))
        .pr(t.scaled(8.))
        .rounded(t.scaled(8.))
        .border_1()
        .text_size(t.scaled(13.))
        .font_weight(FontWeight::MEDIUM)
}

/// The outline of a control as wide as its column that opens a panel, 36 high. A `mild` one shows
/// its border under the pointer.
pub(crate) fn field_outline(
    id: &SharedString,
    open: bool,
    mild: bool,
    t: &DesktopTheme,
) -> Stateful<Div> {
    let selector = id.to_string();
    let control = div()
        .id(id.clone())
        .role(Role::Button)
        .aria_expanded(open)
        .debug_selector(move || selector.clone())
        .w_full()
        .min_w_0()
        .min_h(t.scaled(36.))
        .flex()
        .items_center()
        .gap(t.scaled(9.))
        .pl(t.scaled(11.))
        .pr(t.scaled(9.))
        .rounded(t.scaled(7.))
        .border_1()
        .text_size(t.scaled(13.));
    if mild {
        let border = if open {
            t.border_default()
        } else {
            gpui::transparent_black()
        };
        return control.border_color(border).text_color(t.ink_body());
    }
    let border = if open {
        t.border_focus()
    } else {
        t.border_default()
    };
    control
        .border_color(border)
        .bg(t.surface_raised())
        .font_weight(FontWeight::MEDIUM)
        .text_color(t.ink_primary())
}

/// The panel of a picker, named `label` for someone who does not see it.
pub(crate) fn panel(id: &'static str, label: &str, room: &Room, t: &DesktopTheme) -> Stateful<Div> {
    floating(id, room, t)
        .role(Role::Dialog)
        .aria_label(label.to_string())
        .debug_selector(move || id.to_string())
        .w(t.scaled(PANEL_WIDTH).min(room.width))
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
pub(crate) fn panel_heading(text: impl Into<SharedString>, t: &DesktopTheme) -> Div {
    div()
        .flex_shrink_0()
        .px(t.scaled(14.))
        .pt(t.scaled(12.))
        .pb(t.scaled(4.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(t.ink_primary())
        .child(text.into())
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

pub(crate) fn group_heading(words: impl IntoElement, t: &DesktopTheme) -> Div {
    div()
        .flex_shrink_0()
        .px(t.scaled(8.))
        .pt(t.scaled(8.))
        .pb(t.scaled(4.))
        .text_size(t.scaled(12.))
        .line_height(t.scaled(18.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(t.ink_muted())
        .child(words)
}

/// The field that searches a panel, in place of its heading.
pub(crate) fn search_row(
    search: Entity<TextInput>,
    id: &'static str,
    writing: bool,
    t: &DesktopTheme,
) -> Div {
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(t.scaled(10.))
        .h(t.scaled(42.))
        .px(t.scaled(14.))
        .border_b_1()
        .border_color(if writing {
            t.border_focus()
        } else {
            t.border_default()
        })
        .child(Icon::Search.draw(t, 16., t.ink_muted()))
        .child(
            div()
                .debug_selector(move || id.to_string())
                .flex_1()
                .min_w_0()
                .child(search),
        )
}

/// The place after `at`, or before it, of `count` that come round. From nowhere it is the first
/// or the last.
pub(crate) fn neighbor(count: usize, at: Option<usize>, forth: bool) -> Option<usize> {
    let last = count.checked_sub(1)?;
    Some(match (at, forth) {
        (None, true) => 0,
        (None, false) => last,
        (Some(at), true) if at >= last => 0,
        (Some(at), true) => at + 1,
        (Some(0), false) => last,
        (Some(at), false) => at - 1,
    })
}

/// Focuses the one of `stops` after the one that has the focus, or before it, and says which.
pub(crate) fn walk_stops(
    stops: &[FocusHandle],
    forth: bool,
    window: &mut Window,
    cx: &mut App,
) -> Option<usize> {
    let at = stops.iter().position(|stop| stop.is_focused(window));
    let next = neighbor(stops.len(), at, forth)?;
    stops.get(next)?.focus(window, cx);
    Some(next)
}

/// A control that reads as a part of the line it stands in.
pub(crate) fn text_link(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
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
        .rounded(t.scaled(4.))
        .font_weight(FontWeight::MEDIUM)
        .text_decoration_1()
        .text_color(t.ink_body())
        .cursor_pointer()
        .hover(|link| link.text_color(t.ink_primary()))
        .focus_visible(|link| link.shadow(focus_ring(t)))
        .child(label)
}

/// A button that is an icon, for the caller to draw, in the line of a panel or a table.
pub(crate) fn icon_place(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    t: &DesktopTheme,
) -> Stateful<Div> {
    let id = id.into();
    let selector = id.to_string();
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label.into())
        .debug_selector(move || selector.clone())
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .size(t.scaled(26.))
        .rounded(t.scaled(6.))
        .cursor_pointer()
        .hover(|button| button.bg(t.control_active()))
        .focus_visible(|button| button.shadow(focus_ring(t)))
}

pub(crate) fn separator(t: &DesktopTheme) -> Div {
    div()
        .flex_shrink_0()
        .h(px(1.))
        .mx(t.scaled(8.))
        .my(t.scaled(6.))
        .bg(t.border_default())
}

/// An agent profile and what it runs with, in a list of them. `model` is the CLI that runs it, for its
/// mark, the words of its model, and its provider for who does not see the mark.
pub(crate) fn agent_profile_line(
    id: SharedString,
    name: &str,
    icon: Option<AgentProfileIcon>,
    model: Option<(Option<KnownCli>, &str, &str)>,
    t: &DesktopTheme,
) -> Stateful<Div> {
    let selector = id.to_string();
    let says = model.map(|(_, words, provider)| format!(", {words}, {provider}"));
    div()
        .id(id)
        .aria_label(format!("{name}{}", says.unwrap_or_default()))
        .debug_selector(move || selector.clone())
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(t.scaled(10.))
        .min_h(t.scaled(36.))
        .px(t.scaled(8.))
        .rounded(t.scaled(7.))
        .text_size(t.scaled(13.))
        .cursor_pointer()
        .hover(|line| line.bg(t.control_active()))
        .focus_visible(|line| line.shadow(focus_ring(t)))
        .children(icon.map(|icon| agent_profile_face(Some(icon), t, 20.)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.ink_primary())
                .child(name.to_owned()),
        )
        .children(model.map(|(cli, words, _)| {
            marked(cli, words.to_owned(), 14., t)
                .gap(t.scaled(7.))
                .text_color(t.ink_muted())
        }))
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
    pub(crate) picked: bool,
    /// The row the arrows are on while the focus is elsewhere.
    pub(crate) active: bool,
}

impl OptionRow {
    pub(crate) fn new(id: impl Into<SharedString>, title: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            role: Role::RadioButton,
            title: title.into(),
            aside: SharedString::default(),
            detail: SharedString::default(),
            picked: false,
            active: false,
        }
    }

    pub(crate) fn draw(self, t: &DesktopTheme) -> Stateful<Div> {
        let said = [&self.aside, &self.detail]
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
            .cursor_pointer()
            .hover(|row| row.bg(t.control_active()))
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
                            .text_color(t.ink_primary())
                            .child(self.title),
                    )
                    .when(!self.aside.is_empty(), |line| {
                        line.child(
                            div()
                                .flex_shrink_0()
                                .text_size(t.scaled(12.))
                                .text_color(t.ink_muted())
                                .child(self.aside),
                        )
                    })
                    .child(check),
            )
            .when(!self.detail.is_empty(), |row| {
                row.child(
                    div()
                        .text_size(t.scaled(13.))
                        .line_height(t.scaled(18.))
                        .text_color(t.ink_muted())
                        .child(self.detail),
                )
            })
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
    leading: Option<AnyElement>,
    picked: bool,
    active: bool,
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
        .text_color(t.ink_primary())
        .when(active, |row| row.bg(t.control_active()))
        .cursor_pointer()
        .hover(|row| row.bg(t.control_active()))
        .children(leading)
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
