//! Where a [`Beside`] puts its panel in a window, whatever corner the control stands in.

use gpui::{
    div, point, prelude::*, px, size, Bounds, Context, Pixels, Point, TestAppContext, Window,
};

use super::{beside, ENOUGH_ROOM, GAP, MARGIN};

/// A control of 80 by 30 at `at`, with a panel of 300 by `rows` pixels open.
struct Page {
    at: Point<Pixels>,
    rows: f32,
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
                }),
            ),
        )
    }
}

fn panel(at: (f32, f32), rows: f32, cx: &mut TestAppContext) -> Bounds<Pixels> {
    let (_, cx) = cx.add_window_view(|_, _| Page {
        at: point(px(at.0), px(at.1)),
        rows,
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
    let panel = panel((40., 100.), 200., cx);
    assert_eq!(panel.origin, point(px(40.), px(130.) + GAP));
    assert_eq!(panel.size, size(px(300.), px(200.)));
}

#[gpui::test]
fn a_panel_opens_over_a_control_at_the_foot_of_the_window(cx: &mut TestAppContext) {
    let panel = panel((40., 500.), 200., cx);
    assert_eq!(panel.bottom(), px(500.) - GAP);
    assert_eq!(panel.size.height, px(200.));
}

#[gpui::test]
fn a_panel_past_the_room_it_has_is_cut_to_it(cx: &mut TestAppContext) {
    let under = panel((40., 100.), 900., cx);
    assert_eq!(under.bottom(), px(600.) - MARGIN);
    let over = panel((40., 600. - ENOUGH_ROOM), 900., cx);
    assert_eq!(over.top(), MARGIN);
}

#[gpui::test]
fn a_panel_never_leaves_by_the_side_of_the_window(cx: &mut TestAppContext) {
    let panel = panel((700., 100.), 200., cx);
    assert_eq!(panel.right(), px(800.) - MARGIN);
}
