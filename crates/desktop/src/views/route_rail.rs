//! The stops of a run in the order it reaches them, before it starts and while it goes on.
//!
//! Not `components::stages`, which places one decision in the life of a run from its nodes.

use gpui::{div, prelude::*, px, Div, FontWeight, Hsla, Role, SharedString, Stateful};
use yunta_domain::outline::{RouteStop, RouteStopKind, RouteStopMark};

use super::components::Icon;
use crate::theme::DesktopTheme;

/// What a mark says to a reader who does not see its color or its sign.
const fn mark_words(mark: RouteStopMark) -> Option<&'static str> {
    match mark {
        RouteStopMark::Ahead => None,
        RouteStopMark::Asks => Some("asks you"),
        RouteStopMark::Answered => Some("decided"),
        RouteStopMark::Running => Some("running"),
        RouteStopMark::Waiting => Some("waits for an answer"),
        RouteStopMark::Done => Some("done"),
        RouteStopMark::Failed => Some("failed"),
        RouteStopMark::Stopped => Some("stopped"),
    }
}

fn sign(stop: &RouteStop) -> Option<Icon> {
    match (stop.mark, stop.kind) {
        (RouteStopMark::Done | RouteStopMark::Answered, _) => Some(Icon::Check),
        (RouteStopMark::Failed, _) => Some(Icon::Close),
        (RouteStopMark::Stopped, _) => Some(Icon::Minus),
        (_, RouteStopKind::Undecided) => None,
        (_, RouteStopKind::Agent) => Some(Icon::Agent),
        (_, RouteStopKind::Command) => Some(Icon::Command),
        (_, RouteStopKind::Gate) => Some(Icon::Waiting),
        (_, RouteStopKind::PullRequest) => Some(Icon::PullRequest),
        (_, RouteStopKind::Call) => Some(Icon::Workflow),
    }
}

/// The stops, wrapped under one another where they do not fit. `id` prefixes the id of each.
pub(crate) fn route_rail(id: &str, stops: &[RouteStop], t: &DesktopTheme) -> Stateful<Div> {
    rail(id, stops, |item, _| item, t).flex_wrap()
}

/// The same in one row as wide as its stops, where `press` can make a stop a way to somewhere.
pub(crate) fn pressable_rail(
    id: &str,
    stops: &[RouteStop],
    mut press: impl FnMut(Stateful<Div>, &RouteStop) -> Stateful<Div>,
    t: &DesktopTheme,
) -> Stateful<Div> {
    let press =
        |item: Stateful<Div>, stop: &_| press(item.flex_shrink_0().whitespace_nowrap(), stop);
    rail(id, stops, press, t)
}

fn rail(
    id: &str,
    stops: &[RouteStop],
    mut press: impl FnMut(Stateful<Div>, &RouteStop) -> Stateful<Div>,
    t: &DesktopTheme,
) -> Stateful<Div> {
    let last = stops.len().saturating_sub(1);
    let items = stops.iter().enumerate().map(|(at, stop)| {
        let (ink, strong): (Hsla, bool) = match stop.mark {
            RouteStopMark::Ahead => (t.ink_muted(), false),
            RouteStopMark::Asks => (t.ink_primary(), true),
            RouteStopMark::Answered | RouteStopMark::Running => (t.tone_accent_fg(), true),
            RouteStopMark::Waiting => (t.tone_warning_fg(), true),
            RouteStopMark::Done => (t.tone_success_fg(), false),
            RouteStopMark::Failed => (t.tone_danger_fg(), true),
            RouteStopMark::Stopped => (t.ink_muted(), true),
        };
        let undecided = stop.kind == RouteStopKind::Undecided;
        let id = SharedString::from(format!("{id}-stop-{at}"));
        let selector = id.to_string();
        let item = div()
            .id(id)
            .role(Role::ListItem)
            .aria_label(stop.label.clone())
            .when_some(mark_words(stop.mark), |item, words| {
                item.aria_description(words)
            })
            .debug_selector(move || selector.clone())
            .flex()
            .items_center()
            .gap(t.scaled(6.))
            .text_color(ink)
            .when(strong, |item| item.font_weight(FontWeight::SEMIBOLD))
            .children(sign(stop).map(|sign| sign.draw(t, 14., ink)))
            .child(
                div()
                    .when(undecided, |label| {
                        label
                            .border_1()
                            .border_dashed()
                            .border_color(t.border_strong())
                            .rounded(t.scaled(6.))
                            .px(t.scaled(8.))
                            .line_height(t.scaled(20.))
                    })
                    .child(SharedString::from(stop.label.clone())),
            )
            .when(at < last, |item| {
                item.child(
                    div()
                        .flex_shrink_0()
                        .w(t.scaled(14.))
                        .h(px(1.))
                        .ml(t.scaled(2.))
                        .bg(t.border_default()),
                )
            });
        press(item, stop)
    });
    let steps = SharedString::from(format!("{id}-steps"));
    div()
        .id(steps.clone())
        .debug_selector(move || steps.to_string())
        .role(Role::List)
        .aria_label("Steps")
        .flex()
        .items_center()
        .gap_x(t.scaled(8.))
        .gap_y(t.scaled(4.))
        .text_size(t.scaled(13.))
        .line_height(t.scaled(22.))
        .children(items)
}
