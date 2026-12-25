//! Where a [`Beside`] puts its panel in a window, whatever corner the control stands in.

use gpui::{
    div, point, prelude::*, px, size, Bounds, Context, Pixels, Point, TestAppContext, Window,
};

#[cfg(target_os = "macos")]
use super::WINDOW_BUTTONS;
use super::{beside, ENOUGH_ROOM, GAP, MARGIN};

/// A control of 80 by 30 at `at`, with a panel of 300 by `rows` pixels open, of no use under
/// `least` when it says one.
struct Page {
    at: Point<Pixels>,
    rows: f32,
    least: Option<f32>,
}

impl Render for Page {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let rows = self.rows;
        div().size_full().child(
            div().absolute().left(self.at.x).top(self.at.y).child(
                beside(
                    div()
                        .debug_selector(|| "control".to_string())
                        .w(px(80.))
                        .h(px(30.)),
                )
                .panel(1, move |room, _, _| {
                    div()
                        .debug_selector(|| "panel".to_string())
                        .w(px(300.))
                        .max_h(room.most)
                        .h(px(rows))
                        .into_any_element()
                })
                .when_some(self.least, |control, least| control.at_least(px(least))),
            ),
        )
    }
}

fn panel(at: (f32, f32), rows: f32, cx: &mut TestAppContext) -> Bounds<Pixels> {
    panel_of_at_least(None, at, rows, cx)
}

fn panel_of_at_least(
    least: Option<f32>,
    at: (f32, f32),
    rows: f32,
    cx: &mut TestAppContext,
) -> Bounds<Pixels> {
    let (_, cx) = cx.add_window_view(|_, _| Page {
        at: point(px(at.0), px(at.1)),
        rows,
        least,
    });
    cx.simulate_resize(size(px(800.), px(600.)));
    cx.run_until_parked();
    let (Some(control), Some(panel)) = (cx.debug_bounds("control"), cx.debug_bounds("panel"))
    else {
        unreachable!("the page paints a control and its panel");
    };
    assert_eq!(control.origin, point(px(at.0), px(at.1)));
    panel
}

#[gpui::test]
fn a_panel_opens_under_its_control_while_there_is_room(cx: &mut TestAppContext) {
    let panel = panel((100., 100.), 200., cx);
    assert_eq!(panel.origin, point(px(100.), px(130.) + GAP));
    assert_eq!(panel.size, size(px(300.), px(200.)));
}

#[gpui::test]
fn a_panel_opens_over_a_control_at_the_foot_of_the_window(cx: &mut TestAppContext) {
    let panel = panel((100., 500.), 200., cx);
    assert_eq!(panel.bottom(), px(500.) - GAP);
    assert_eq!(panel.size.height, px(200.));
}

#[gpui::test]
fn a_panel_past_the_room_it_has_is_cut_to_it(cx: &mut TestAppContext) {
    let under = panel((100., 100.), 900., cx);
    assert_eq!(under.bottom(), px(600.) - MARGIN);
    let over = panel((100., 600. - ENOUGH_ROOM), 900., cx);
    assert_eq!(over.top(), MARGIN);
}

#[gpui::test]
fn a_panel_with_too_little_room_on_both_sides_covers_its_control(cx: &mut TestAppContext) {
    let over = panel_of_at_least(Some(400.), (100., 370.), 900., cx);
    assert_eq!((over.top(), over.size.height), (MARGIN, px(400.)));
    let under = panel_of_at_least(Some(400.), (100., 260.), 900., cx);
    assert_eq!(under.bottom(), px(600.) - MARGIN);
    assert_eq!(under.size.height, px(400.));
    let tallest = panel_of_at_least(Some(900.), (100., 260.), 900., cx);
    assert_eq!(
        (tallest.top(), tallest.bottom()),
        (MARGIN, px(600.) - MARGIN)
    );
}

#[gpui::test]
fn a_panel_with_too_little_room_under_its_control_stays_over_it(cx: &mut TestAppContext) {
    let top = 330.;
    let over = panel_of_at_least(Some(300.), (100., top), 900., cx);
    assert_eq!((over.top(), over.bottom()), (MARGIN, px(top) - GAP));
    let searched = panel_of_at_least(Some(300.), (100., top), 100., cx);
    assert_eq!(searched.bottom(), px(top) - GAP);
}

/// The buttons of the window are over the page on macOS alone.
#[cfg(target_os = "macos")]
#[gpui::test]
fn a_panel_stays_under_the_buttons_of_the_window(cx: &mut TestAppContext) {
    let panel = panel((20., 500.), 900., cx);
    assert_eq!(panel.top(), WINDOW_BUTTONS.y);
}

#[gpui::test]
fn a_panel_never_leaves_by_the_side_of_the_window(cx: &mut TestAppContext) {
    let panel = panel((700., 100.), 200., cx);
    assert_eq!(panel.right(), px(800.) - MARGIN);
}
