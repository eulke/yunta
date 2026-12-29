//! What a person does with a part of the card: takes it to the box, or asks about it.
//!
//! The two of them stand over the end of the part while a person points at it, or their keyboard
//! is there, or they selected some of its words. The rest of the time they are there for Tab and
//! for who hears the window, and take no room.

use gpui::{div, prelude::*, px, AnyElement, Context, Div, Role, SharedString, Stateful};

use super::{RunWindowView, Sheet};
use crate::views::components::{tip, Icon};
use crate::views::run_window::piece::{Does, ASKS};
use crate::views::run_window::plan::AtPlace;
use crate::views::run_window::text::Words;

/// One of the two.
struct Act {
    name: &'static str,
    label: SharedString,
    sign: Icon,
}

impl RunWindowView {
    pub(super) fn with_its_acts(
        &mut self,
        sheet: &Sheet<'_>,
        says: impl IntoElement,
        cx: &Context<Self>,
    ) -> AnyElement {
        self.pointing.paints(sheet.key);
        let Some(at) = &sheet.row.place else {
            return says.into_any_element();
        };
        let shows =
            self.pointing.shows_the_acts_of(sheet.key) || self.selected_in(sheet.key).is_some();
        let acts = self.acts(sheet, at, shows, cx);
        let row = sheet.key.clone();
        div()
            .id(sheet.id("place"))
            .relative()
            .w_full()
            .on_hover(cx.listener(move |view, over: &bool, _, cx| {
                view.points_at_place(&row, *over, cx);
            }))
            .child(says)
            .child(acts)
            .into_any_element()
    }

    fn acts(
        &mut self,
        sheet: &Sheet<'_>,
        at: &AtPlace,
        shows: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let quote = at.quotes.clone().map(|quotes| Act {
            name: AtPlace::QUOTE,
            label: quotes,
            sign: Icon::Quote,
        });
        let ask = Act {
            name: AtPlace::ASK,
            label: ASKS.into(),
            sign: Icon::Ask,
        };
        let mut buttons = div().flex();
        for act in quote.into_iter().chain([ask]) {
            buttons = buttons.child(self.act_on(sheet, at, act, cx));
        }
        let row = sheet.key.clone();
        div()
            .id(sheet.id("acts"))
            .role(Role::Toolbar)
            .aria_label(Words::coded(&at.place.words).plain)
            .absolute()
            .map(|acts| {
                if shows {
                    acts.top(t.scaled(-24.))
                        .right(t.scaled(-6.))
                        .occlude()
                        .on_hover(cx.listener(move |view, over: &bool, _, cx| {
                            view.points_at_acts(&row, *over, cx);
                        }))
                        .border_1()
                        .border_color(t.border_default())
                        .rounded(t.scaled(8.))
                        .bg(t.surface_raised())
                        .shadow(t.shadow(t.tokens.shadows.sm))
                } else {
                    // Out of the way of the pointer.
                    acts.top_0()
                        .right_0()
                        .size(px(1.))
                        .overflow_hidden()
                        .opacity(0.)
                }
            })
            .child(buttons)
            .into_any_element()
    }

    fn act_on(
        &mut self,
        sheet: &Sheet<'_>,
        at: &AtPlace,
        act: Act,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let t = sheet.t;
        let does = Does::Place {
            of: sheet.key.clone(),
            place: at.place.clone(),
            asks: act.name == AtPlace::ASK,
        };
        let id = sheet.id(act.name);
        let handle = self.handle(&id, cx).tab_stop(act.name == at.stop());
        self.handles.insert(id.clone(), handle);
        let sign = act.sign.draw(t, 14., t.ink_muted());
        let ink = t.ink_primary();
        let (says, theme) = (act.label.clone(), *t);
        self.control(&id, does.role(), act.label, &does, t, cx)
            .flex()
            .items_center()
            .justify_center()
            .w(t.scaled(32.))
            .h(t.scaled(28.))
            .rounded(t.scaled(7.))
            .group(id.clone())
            .hover(|act| act.bg(t.control_highlight()))
            .tooltip(move |_, cx| tip(says.clone(), theme, cx))
            .child(sign.group_hover(id, move |sign| sign.text_color(ink)))
    }
}
