//! The stops of a run in the order it reaches them, before it starts and while it goes on.
//!
//! A stop shows the sign of how the run stands with it once it began, and the icon of its kind
//! before: what is ahead is told by what it is. After its name goes the count of its visits.
//!
//! Not `components::stages`, which places one decision in the life of a run from its nodes.

use gpui::{
    div, prelude::*, px, AnyElement, Div, FocusHandle, FontWeight, Role, SharedString, Stateful,
};
use yunta_domain::mark::{Mark, Marked};
use yunta_domain::outline::{RouteStop, RouteStopKind, StepStanding};
use yunta_protocol::views::RunView;
use yunta_render::mark::step_word;

use super::components::Icon;
use super::signs::{ink_of, name_with_visits, sign, visits, visits_drawn, Card, WithCard, SIGN};
use crate::theme::DesktopTheme;

/// The icon of what a stop is. One that stands for several undecided ones has a dashed frame.
const fn icon_of(kind: RouteStopKind) -> Option<Icon> {
    match kind {
        RouteStopKind::Undecided => None,
        RouteStopKind::Agent => Some(Icon::Agent),
        RouteStopKind::Command => Some(Icon::Command),
        RouteStopKind::Gate => Some(Icon::Waiting),
        RouteStopKind::PullRequest => Some(Icon::PullRequest),
        RouteStopKind::Call => Some(Icon::Workflow),
    }
}

/// Whether the run got to `stop`. One it ended without reaching keeps the icon of its kind.
const fn began(stop: &RouteStop) -> bool {
    !matches!(
        stop.standing,
        StepStanding::Ahead | StepStanding::Asks | StepStanding::LeftOut
    )
}

/// What a stop says to somebody who sees neither its sign nor its count: `check, done. Visited 4
/// times: failed 3 times, then done`. One ahead has nothing to add to its name, except that a gate
/// will ask.
fn name(stop: &RouteStop, run: Option<&RunView>) -> SharedString {
    let word = match (run, &stop.node) {
        (Some(run), Some(node)) => step_word(run, node, stop.standing),
        _ => stop.standing.word(),
    };
    // by hand: a gate ahead says what it will do, as its icon does to who sees it
    let says = match stop.standing {
        StepStanding::Ahead => stop.label.clone(),
        StepStanding::Asks => format!("{}, asks you", stop.label),
        _ => format!("{}, {word}", stop.label),
    };
    name_with_visits(&says, stop.sign.as_ref())
}

/// The stops, wrapped under one another where they do not fit. `id` prefixes the id of each.
pub(crate) fn route_rail(id: &str, stops: &[RouteStop], t: &DesktopTheme) -> Stateful<Div> {
    rail(id, stops, None, |item, _| (item, None), t).flex_wrap()
}

/// The stops of `run` in one row as wide as them. `press` makes a stop a way to somewhere, and
/// gives the focus of the one it made.
pub(crate) fn pressable_rail(
    id: &str,
    run: &RunView,
    mut press: impl FnMut(Stateful<Div>, &RouteStop) -> (Stateful<Div>, Option<FocusHandle>),
    t: &DesktopTheme,
) -> Stateful<Div> {
    let press =
        |item: Stateful<Div>, stop: &_| press(item.flex_shrink_0().whitespace_nowrap(), stop);
    rail(id, &run.route.rail(), Some(run), press, t)
}

fn rail(
    id: &str,
    stops: &[RouteStop],
    run: Option<&RunView>,
    mut press: impl FnMut(Stateful<Div>, &RouteStop) -> (Stateful<Div>, Option<FocusHandle>),
    t: &DesktopTheme,
) -> Stateful<Div> {
    let last = stops.len().saturating_sub(1);
    let items = stops.iter().enumerate().map(|(at, stop)| -> AnyElement {
        let mark = stop.standing.mark();
        // Before a run starts, what will ask stands out from the rest of what is ahead.
        let asks = stop.standing == StepStanding::Asks;
        let ink = if asks {
            t.ink_primary()
        } else {
            ink_of(mark, t)
        };
        let is_quiet = matches!(mark, Mark::Done | Mark::NotStarted | Mark::NotNeeded);
        let undecided = stop.kind == RouteStopKind::Undecided;
        let id = SharedString::from(format!("{id}-stop-{at}"));
        let selector = id.to_string();
        let drawn = if began(stop) {
            Some(sign(mark, SIGN, t))
        } else {
            icon_of(stop.kind).map(|icon| icon.draw(t, SIGN, ink).into_any_element())
        };
        let item = div()
            .id(id.clone())
            .role(Role::ListItem)
            .aria_label(name(stop, run))
            .debug_selector(move || selector.clone())
            .flex()
            .items_center()
            .min_h(t.scaled(24.))
            .gap(t.scaled(6.))
            .text_color(ink)
            .when(asks || !is_quiet, |item| {
                item.font_weight(FontWeight::SEMIBOLD)
            })
            .children(drawn)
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
            );
        let (item, focus) = press(item, stop);
        let count = SharedString::from(format!("{id}/visits"));
        let item = item
            .children(stop.sign.as_ref().map(|sign| match &focus {
                Some(_) => visits_drawn(&count, sign, t).into_any_element(),
                None => visits(count.clone(), sign, None, t).into_any_element(),
            }))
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
        match stop.sign.as_ref().zip(focus) {
            Some((sign, focus)) => {
                WithCard::in_control(count, item, Card::of_visits(sign), Some(focus), t)
                    .into_any_element()
            }
            None => item.into_any_element(),
        }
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
