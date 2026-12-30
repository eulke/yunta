//! The ways a step can go on with what its plan does not name, for a person to pick one: for a
//! layer in Settings, and for one plan where it is approved.
//!
//! Every word comes with the options, so nothing is written here. They are one stop of Tab, and
//! the arrows go among them and pick nothing: what a pick opens under an option would come and go
//! with each step. One that nobody can pick is a stop of the arrows too, so that whoever does not
//! see it grey hears why, and whoever is on it reads it.
//!
//! What is picked, and where the focus goes after it, belong to the view that shows them.

use gpui::{
    div, point, prelude::*, px, AnyElement, App, Bounds, ClickEvent, Div, Entity, FocusHandle,
    FontWeight, KeyDownEvent, MouseButton, Pixels, Role, ScrollHandle, SharedString, Stateful,
    Window,
};

use super::components::tip;
use super::picker::{focus_ring, neighbor};
use crate::theme::DesktopTheme;

/// How round an option is.
const CORNER: f32 = 8.;

/// The round mark of an option, and what shows of it inside the one that is picked.
const MARK: f32 = 16.;
const PICKED: f32 = 6.;

/// Where the words of an option start, for what it opens to stand under them.
pub(crate) const WORDS_START: f32 = 38.;

pub(crate) type Picks = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// One way to go on.
pub(crate) struct Way {
    pub(crate) id: SharedString,
    pub(crate) name: SharedString,
    pub(crate) says: SharedString,
    /// Beside its name.
    pub(crate) tag: Option<SharedString>,
    pub(crate) picked: bool,
    /// Why nobody can pick it here.
    pub(crate) blocked: Option<SharedString>,
    pub(crate) focus: FocusHandle,
    /// Absent where a person only reads which one is picked.
    pub(crate) picks: Option<Picks>,
    /// What it opens under it.
    pub(crate) more: Option<AnyElement>,
}

/// `ways` as the group `id`, which is called `label`.
pub(crate) fn ways(
    id: &'static str,
    label: impl Into<SharedString>,
    ways: Vec<Way>,
    t: &DesktopTheme,
    window: &Window,
) -> Stateful<Div> {
    let stops: Vec<FocusHandle> = ways.iter().map(|way| way.focus.clone()).collect();
    let on = stops.iter().position(|stop| stop.is_focused(window));
    let picked = ways.iter().position(|way| way.picked);
    let stop = on.or(picked).unwrap_or_default();
    let ways = ways.into_iter().enumerate();
    div()
        .id(id)
        .role(Role::RadioGroup)
        .aria_label(label)
        .debug_selector(move || id.to_string())
        .min_w_0()
        .flex()
        .flex_col()
        .gap(t.scaled(6.))
        // Before the column around it takes an arrow to scroll.
        .capture_key_down(move |event, window, cx| walk(event, &stops, window, cx))
        .children(ways.map(|(at, way)| way.draw(at == stop, t, window)))
}

/// Goes to the option that a key of `event` takes a person on one of `stops` to.
fn walk(event: &KeyDownEvent, stops: &[FocusHandle], window: &mut Window, cx: &mut App) {
    let stroke = &event.keystroke;
    let on = stops.iter().position(|stop| stop.is_focused(window));
    let Some(on) = on.filter(|_| !stroke.modifiers.modified()) else {
        return;
    };
    let goes_to = match stroke.key.as_str() {
        "down" | "right" => neighbor(stops.len(), Some(on), true),
        "up" | "left" => neighbor(stops.len(), Some(on), false),
        "home" => Some(0),
        "end" => stops.len().checked_sub(1),
        _ => return,
    };
    if let Some(stop) = goes_to.and_then(|at| stops.get(at)) {
        stop.focus(window, cx);
    }
    cx.stop_propagation();
}

/// How far a page that shows `shows` goes down for all of `place`, or for its top when it is taller.
fn out_of_sight(place: Bounds<Pixels>, shows: Bounds<Pixels>) -> Pixels {
    let under = (place.bottom() - shows.bottom()).max(px(0.));
    under.min(place.top() - shows.top())
}

/// Scrolls `page`, which `view` paints, as little as shows `place`.
pub(crate) fn bring_into_sight<V: 'static>(
    place: Bounds<Pixels>,
    page: &ScrollHandle,
    view: Entity<V>,
    window: &Window,
    cx: &mut App,
) {
    let down = out_of_sight(place, page.bounds());
    if down != px(0.) {
        let at = page.offset();
        page.set_offset(point(at.x, at.y - down));
        window.defer(cx, move |_, cx| view.update(cx, |_, cx| cx.notify()));
    }
}

impl Way {
    /// What somebody who does not see it hears after its name: the lines under it, one a line.
    fn heard(&self) -> String {
        let lines = [&self.tag, &Some(self.says.clone()), &self.blocked];
        let lines: Vec<&str> = lines.into_iter().flatten().map(|line| &**line).collect();
        lines.join("\n")
    }

    fn draw(self, is_the_stop: bool, t: &DesktopTheme, window: &Window) -> Div {
        let is_here = self.focus.is_focused(window);
        let off = self.blocked.is_some();
        let (weight, ink) = match (off, self.picked) {
            (true, _) => (FontWeight::NORMAL, t.ink_muted()),
            (false, true) => (FontWeight::SEMIBOLD, t.ink_primary()),
            (false, false) => (FontWeight::MEDIUM, t.ink_primary()),
        };
        let small = |words: SharedString| {
            div()
                .text_size(t.scaled(13.))
                .line_height(t.scaled(18.))
                .child(words)
        };
        let heard = self.heard();
        let selector = self.id.to_string();
        let words = div()
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_baseline()
                    .gap_x(t.scaled(8.))
                    .child(
                        div()
                            .min_w_0()
                            .font_weight(weight)
                            .text_color(ink)
                            .child(self.name.clone()),
                    )
                    .children(self.tag.map(|tag| {
                        div()
                            .text_size(t.scaled(12.5))
                            .text_color(t.ink_muted())
                            .child(tag)
                    })),
            )
            .child(small(self.says).text_color(t.ink_muted()))
            // Whoever is on it reads why. Under each option at once it would say one thing twice.
            .children(
                self.blocked
                    .clone()
                    .filter(|_| is_here)
                    .map(|why| small(why).mt(t.scaled(2.)).text_color(t.tone_warning_fg())),
            );
        let theme = *t;
        let option = div()
            .id(self.id)
            .role(Role::RadioButton)
            .aria_label(self.name)
            .aria_description(heard)
            .aria_toggled(self.picked.into())
            .debug_selector(move || selector.clone())
            .flex()
            .gap(t.scaled(10.))
            .px(t.scaled(12.))
            .pt(t.scaled(9.))
            .pb(t.scaled(10.))
            .text_size(t.scaled(14.))
            .line_height(t.scaled(21.))
            .child(mark(self.picked, off, t))
            .child(words);
        let can_be_picked = !off && self.picks.is_some();
        let option = match self.picks {
            None => option,
            Some(picks) => {
                let here = self.focus.clone();
                option
                    .track_focus(&self.focus.tab_stop(is_the_stop))
                    // The focus comes as the press ends. Coming as it starts, it would take the
                    // reason from under the option a person leaves, and the one they press would
                    // move away before they let go.
                    .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                    .on_click(move |event, window, cx| {
                        here.focus(window, cx);
                        if !off {
                            picks(event, window, cx);
                        }
                    })
            }
        };
        let option = match self.blocked {
            Some(why) => option.cursor_not_allowed().when(!is_here, |option| {
                option.tooltip(move |_, cx| tip(why.clone(), theme, cx))
            }),
            None => option.when(can_be_picked, |option| option.cursor_pointer()),
        };
        div()
            .min_w_0()
            .rounded(t.scaled(CORNER))
            .border_1()
            .map(|way| {
                if self.picked {
                    way.border_color(t.tone_accent_fg()).bg(t.tone_accent_bg())
                } else {
                    way.border_color(t.border_subtle())
                        .when(can_be_picked, |way| {
                            way.hover(|way| way.border_color(t.border_strong()))
                        })
                }
            })
            // What it opens is of the option, so the ring goes around both.
            .when(is_here && window.last_input_was_keyboard(), |way| {
                way.shadow(focus_ring(t))
            })
            .child(option)
            .children(self.more)
    }
}

fn mark(picked: bool, off: bool, t: &DesktopTheme) -> Div {
    let mark = div()
        .flex_shrink_0()
        .size(t.scaled(MARK))
        .mt(t.scaled(2.5))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center();
    if picked {
        let dot = div().size(t.scaled(PICKED)).rounded_full();
        return mark
            .bg(t.control_primary_bg())
            .child(dot.bg(t.control_primary_ink()));
    }
    mark.border_1()
        .border_color(if off {
            t.border_default()
        } else {
            t.border_strong()
        })
        .bg(t.surface_base())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::size;

    fn from(top: f32, tall: f32) -> Bounds<Pixels> {
        Bounds::new(point(px(0.), px(top)), size(px(100.), px(tall)))
    }

    #[test]
    fn a_page_scrolls_as_little_as_shows_a_way_and_never_past_its_top() {
        let shows = from(100., 200.);
        assert_eq!(out_of_sight(from(120., 50.), shows), px(0.));
        assert_eq!(out_of_sight(from(280., 50.), shows), px(30.));
        assert_eq!(out_of_sight(from(60., 50.), shows), px(-40.));
        assert_eq!(out_of_sight(from(150., 400.), shows), px(50.), "a tall one");
    }
}
