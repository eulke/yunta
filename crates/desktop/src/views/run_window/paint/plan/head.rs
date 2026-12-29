//! The header of the card: what it is, how it stands, and the names of its parts, with the one a
//! person is reading marked.
//!
//! It is painted in its row of the column and, once that row went up out of sight, over the
//! column, so the names stay in reach while any of the card is on the screen.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{
    canvas, div, linear_color_stop, linear_gradient, point, prelude::*, px, quad, AnyElement, App,
    Bounds, Context, Corners, Div, Edges, FontWeight, Pixels, Role, ScrollHandle, SharedString,
    Stateful, Window,
};

use super::super::super::piece::Stands;
use super::super::super::plan::{Head, TITLE};
use super::super::{chevron, round_as_its_card, COLUMN_WIDTH};
use super::marks::letters;
use super::{side_air, Fold, Piece, PlanSays, Row, RunWindowView, Sheet, Side};
use crate::theme::DesktopTheme;
use crate::views::signs::STEPS;

/// How far from the end of the names one stays whole, since there they fade out.
const FADES: f32 = 22.;

/// The names of the parts of a card, on one line that scrolls when they do not fit.
#[derive(Clone, Default)]
pub(in crate::views::run_window) struct Names {
    scroll: ScrollHandle,
    /// The one they were last brought in sight for.
    showed: Rc<RefCell<Option<SharedString>>>,
}

impl Names {
    /// Brings the `nth` name in sight once it is another one than before: the one the keyboard is
    /// at, else the one that is read. Whoever scrolls the names
    /// keeps the place they chose.
    fn shows(&self, name: &SharedString, nth: usize, air: Pixels) -> bool {
        if self.showed.borrow().as_ref() == Some(name) {
            return false;
        }
        let Some(held) = self.scroll.bounds_for_item(nth) else {
            return false;
        };
        *self.showed.borrow_mut() = Some(name.clone());
        let row = self.scroll.bounds();
        let from = self.scroll.offset().x;
        // They fade out at the start too, once they moved.
        let start = row.left() + air.min(-from);
        let whole = held.left() + from >= start && held.right() + from <= row.right() - air;
        if whole {
            return false;
        }
        let most = self.scroll.max_offset().x;
        let to = (row.left() + air - held.left()).min(px(0.)).max(-most);
        self.scroll.set_offset(point(to, px(0.)));
        to != from
    }
}

/// The key of the header of `row` while it is over the column, where its own row may be too.
fn over(row: &str) -> SharedString {
    format!("over/{row}").into()
}

impl RunWindowView {
    /// The header of the card whose first row is `row`, over the column. Tab goes through the names
    /// in their row, so it does not stop at these.
    pub(in crate::views::run_window) fn plan_header_over(
        &mut self,
        row: &Row<Piece>,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let Piece::Plan(plan) = &*row.piece else {
            return None;
        };
        let PlanSays::Head(head) = &plan.says else {
            return None;
        };
        let key = over(&row.key);
        for id in plan.controls(&key) {
            let handle = self.handle(&id, cx).tab_stop(false);
            self.handles.insert(id, handle);
        }
        let width = self.column_width(Side::Thread);
        let sheet = Sheet {
            key: &key,
            row: plan,
            frame: row.frame,
            fold: Fold::of(width),
            width,
            t,
        };
        let header = self.plan_header(&sheet, head, cx);
        Some(
            div()
                .w_full()
                .max_w(t.scaled(COLUMN_WIDTH))
                .block_mouse_except_scroll()
                .border_l_1()
                .border_r_1()
                .border_color(t.border_subtle())
                .child(header),
        )
    }

    pub(super) fn plan_head(
        &mut self,
        sheet: &Sheet<'_>,
        head: &Head,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        if head.folds == Some(false) {
            let line = self.replaced_plan(sheet, head, false, cx).map(|line| {
                line.min_h(t.scaled(28.))
                    .text_size(t.scaled(13.))
                    .text_color(t.ink_primary())
            });
            return div().flex().children(line).into_any_element();
        }
        round_as_its_card(self.plan_header(sheet, head, cx), sheet.frame, t).into_any_element()
    }

    fn plan_header(&mut self, sheet: &Sheet<'_>, head: &Head, cx: &Context<Self>) -> Div {
        let t = sheet.t;
        let narrow = sheet.fold.is_narrow();
        let folds = head.folds.is_some();
        let title = if folds {
            let line = self.replaced_plan(sheet, head, true, cx);
            line.map(|line| line.min_h(t.scaled(43.)).into_any_element())
        } else {
            let title = div()
                .id(sheet.id(TITLE))
                .role(Role::Heading)
                .aria_level(2)
                .aria_label(head.title.clone())
                .child(head.title.clone());
            Some(title.into_any_element())
        };
        let title = letters(14., 21., t.ink_primary(), t)
            .flex_none()
            .max_w_full()
            .font_weight(FontWeight::SEMIBOLD)
            .children(title);
        // The one that folds says it in what a person presses.
        let says = head.says.as_ref().filter(|_| !folds).map(|says| {
            letters(13., 20., t.ink_muted(), t)
                .id(sheet.id("says"))
                .role(Role::Label)
                .aria_label(says.clone())
                .min_w_0()
                .child(says.clone())
                .into_any_element()
        });
        let built = head.built.clone().map(|of| {
            let stands = Stands::Filled { of, things: STEPS };
            self.stands(&sheet.id(TITLE), &stands, t, cx)
        });
        let beside = built.or(says);
        // A title that says how the plan goes takes a row, and the names have the next one whole.
        let in_two_rows = narrow && beside.is_some() && !head.index.is_empty();
        let names = (!head.index.is_empty()).then(|| self.names(sheet, head, in_two_rows, cx));
        letters(14., 21., t.ink_body(), t)
            .relative()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(t.scaled(12.))
            .min_h(t.scaled(44.))
            .pl(t.scaled(side_air(sheet.fold)))
            .border_b_1()
            .border_color(t.border_subtle())
            .bg(t.surface_base())
            .when(in_two_rows, |header| header.pt(t.scaled(10.)))
            .child(title)
            .children(beside)
            .children(names)
            .child(self.measures_the_header())
    }

    /// What a round that another one replaced is, in a line that opens and closes it.
    fn replaced_plan(
        &mut self,
        sheet: &Sheet<'_>,
        head: &Head,
        is_open: bool,
        cx: &Context<Self>,
    ) -> Option<Stateful<Div>> {
        let t = sheet.t;
        let says = head.says.as_ref().map(|says| {
            div()
                .min_w_0()
                .font_weight(FontWeight::NORMAL)
                .text_color(t.ink_muted())
                .child(format!("· {says}"))
        });
        let line = self.press(sheet, "fold", cx)?;
        Some(
            line.aria_expanded(is_open)
                .min_w_0()
                .flex()
                .items_center()
                .gap(t.scaled(6.))
                .rounded(t.scaled(4.))
                .font_weight(FontWeight::SEMIBOLD)
                .hover(|line| line.underline().text_decoration_color(t.border_strong()))
                .child(chevron(is_open, t))
                .child(div().flex_none().max_w_full().child(head.title.clone()))
                .children(says),
        )
    }

    fn names(
        &mut self,
        sheet: &Sheet<'_>,
        head: &Head,
        in_two_rows: bool,
        cx: &Context<Self>,
    ) -> Div {
        let t = sheet.t;
        let entry = &sheet.row.on.entry;
        let read = self.cards.block_read(entry).cloned();
        let first = head.index.first().map(|(block, _)| block.clone());
        let read = read.or(first);
        let held = self
            .cards
            .names
            .entry(sheet.key.clone())
            .or_default()
            .clone();
        let strip = sheet.id("names");
        let selector = strip.to_string();
        let mut row = div()
            .id(strip)
            .debug_selector(move || selector)
            .role(Role::Navigation)
            .aria_label(head.title.clone())
            .w_full()
            .flex()
            .gap(t.scaled(2.))
            .pr(t.scaled(9.))
            .overflow_x_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&held.scroll);
        let (mut marked, mut at) = (None, None);
        for (nth, (block, name)) in head.index.iter().enumerate() {
            let here = read.as_ref() == Some(block);
            if here {
                marked = Some((block.clone(), nth));
            }
            let id = format!("index:{block}");
            if self.pointing.is_the_keyboard_at(&sheet.id(&id)) {
                at = Some((block.clone(), nth));
            }
            let Some(press) = self.press(sheet, &id, cx) else {
                continue;
            };
            let press = press
                .aria_selected(here)
                .relative()
                .flex_none()
                .flex()
                .items_center()
                .min_h(t.scaled(if in_two_rows { 36. } else { 43. }))
                .px(t.scaled(7.))
                .rounded(t.scaled(4.))
                .text_size(t.scaled(12.5))
                .font_weight(FontWeight::MEDIUM)
                .whitespace_nowrap()
                .text_color(if here { t.ink_primary() } else { t.ink_muted() })
                .hover(|press| press.text_color(t.ink_primary()))
                .when(nth == 0, |press| {
                    if in_two_rows {
                        press.ml(t.scaled(-7.))
                    } else {
                        press.ml_auto()
                    }
                })
                .child(name.clone())
                .when(here, |press| {
                    let line = div()
                        .absolute()
                        .bottom_0()
                        .left(t.scaled(7.))
                        .right(t.scaled(7.))
                        .h(px(2.))
                        .bg(t.tone_accent_fg());
                    press.child(line)
                });
            row = row.child(press);
        }
        let place = div()
            .relative()
            .min_w_0()
            .child(row)
            .child(ends(held, at.or(marked), t));
        if in_two_rows {
            place.w_full()
        } else {
            place.flex_1().flex_basis(t.scaled(160.))
        }
    }
}

/// Names that do not fit fade out, which tells that the row goes on. It is painted after them,
/// when what they take is known.
fn ends(names: Names, shown: Option<(SharedString, usize)>, t: &DesktopTheme) -> impl IntoElement {
    let (wide, ground) = (t.scaled(FADES), t.surface_base());
    let brings = names.clone();
    let looks = move |_: Bounds<Pixels>, window: &mut Window, _: &mut App| {
        let moved = shown.is_some_and(|(name, nth)| brings.shows(&name, nth, wide));
        if moved {
            window.request_animation_frame();
        }
    };
    let paints = move |bounds: Bounds<Pixels>, (): (), window: &mut Window, _: &mut App| {
        let (from, most) = (names.scroll.offset().x, names.scroll.max_offset().x);
        let mut fade = |bounds: Bounds<Pixels>, angle: f32| {
            let (whole, none) = (ground, ground.opacity(0.));
            let ground = linear_gradient(
                angle,
                linear_color_stop(whole, 0.),
                linear_color_stop(none, 1.),
            );
            window.paint_quad(quad(
                bounds,
                Corners::default(),
                ground,
                Edges::default(),
                gpui::transparent_black(),
                gpui::BorderStyle::Solid,
            ));
        };
        if from < px(0.) {
            let end = point(bounds.left() + wide, bounds.bottom());
            fade(Bounds::from_corners(bounds.origin, end), 90.);
        }
        if -from < most - px(1.) {
            let start = point(bounds.right() - wide, bounds.top());
            fade(Bounds::from_corners(start, bounds.bottom_right()), 270.);
        }
    };
    canvas(looks, paints)
        .absolute()
        .size_full()
        .top_0()
        .left_0()
}
