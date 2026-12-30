//! What the run uses, in its writing box. The meter opens a card that says how much,
//! who used it, what is left of their plans and who pays, and leads to the limit and to the record.
//!
//! The window of the run decides when the card is open, see [`UsageAct`]. The focus goes into the
//! card, where the arrows read it and Tab goes round what it offers, and comes back to the meter
//! when it closes.

use gpui::{
    div, prelude::*, AnyElement, App, Context, Div, FocusHandle, FontWeight, KeyDownEvent,
    MouseDownEvent, Role, ScrollHandle, SharedString, Stateful, Window,
};
use yunta_domain::id::Timestamp;
use yunta_domain::meter::Meter;
use yunta_domain::spend::{Measure, MeterLevel};
use yunta_protocol::usage::ModelUsageView;
use yunta_render::run_window::{
    Action, Audience, UsageAct, UsageCard, OPEN_USAGE, RAISE_THE_LIMIT,
};
use yunta_render::usage::{
    ModelRow, NamedAmount, PartName, PlanWindow, BY_PROVIDER, RESETS, YOUR_PLANS,
};

use super::confirming::walk_text;
use super::{RunWindowView, NARROW_TALK};
use crate::theme::DesktopTheme;
use crate::views::components::{agent_mark, tip};
use crate::views::picker::{beside, entering, focus_ring, panel, text_link, walk_stops, Room};
use crate::views::usage_meter::{
    compact_meter, level_words, part_key, percent_bar, spoken, usage_meter, LimitBar, MeterSize,
    Part,
};
use crate::views::when::when;

/// The meter takes the focus back when the card closes.
const BUTTON: &str = "run-usage-button";

const CARD: &str = "run-usage-card";

/// What the card says, where a person starts to read it.
const BODY: &str = "run-usage-body";

const RAISE: &str = "run-raise-the-limit";
const OPEN: &str = "run-open-usage";

/// The least width of the bar of a plan that tells a half from two thirds.
const PLAN_BAR: f32 = 96.;

/// As wide as `100% used` after its sign, so the bars start at one line with and without one.
const USED_AND_SIGN: f32 = 90.;

impl RunWindowView {
    fn usage_card(&self, cx: &App) -> Option<UsageCard> {
        let now = self.store.read(cx).clock.now();
        self.screen(cx)?.window.usage_card(now)
    }

    pub(super) fn shows_the_usage(&self, cx: &App) -> bool {
        self.usage_card(cx).is_some()
    }

    pub(super) fn leave_the_usage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.act(Action::Usage(UsageAct::Close), cx);
        self.handle(&BUTTON.into(), cx).focus(window, cx);
    }

    fn toggle_the_usage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.shows_the_usage(cx) {
            self.leave_the_usage(window, cx);
            return;
        }
        self.list = None;
        self.usage_scroll = ScrollHandle::new();
        self.act(Action::Usage(UsageAct::Open), cx);
        self.handle(&BODY.into(), cx).focus(window, cx);
    }

    pub(super) fn run_meter(
        &mut self,
        audience: Option<Audience>,
        t: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let meter = self.screen(cx)?.window.run()?.usage.meter.as_ref()?;
        let private = audience == Some(Audience::SideChat);
        let show_run = private && meter.percent.is_some() && self.shares.talk >= NARROW_TALK;
        let used = if private { "Run used" } else { "Used" };
        let label = format!("{used} {}", spoken(meter));
        let hint = SharedString::from(format!("Run usage · {}", meter.reader));
        let content = compact_meter(BUTTON, meter, t);
        let theme = *t;
        let open = self.shows_the_usage(cx);
        let handle = self.handle(&BUTTON.into(), cx);
        let button = div()
            .id(BUTTON)
            .role(Role::Button)
            .aria_label(label)
            .aria_expanded(open)
            .debug_selector(|| BUTTON.to_string())
            .track_focus(&handle)
            .min_w_0()
            .flex()
            .items_center()
            .min_h(t.scaled(32.))
            .px(t.scaled(7.))
            .rounded(t.scaled(8.))
            .when(open, |button| button.bg(t.control_active()))
            .cursor_pointer()
            .hover(|button| button.bg(t.control_highlight()))
            .focus_visible(|button| button.shadow(focus_ring(t)))
            .when(!open, |button| {
                button.tooltip(move |_, cx| tip(hint.clone(), theme, cx))
            })
            .on_click(cx.listener(|view, _, window, cx| view.toggle_the_usage(window, cx)))
            .when(show_run, |button| {
                button
                    .gap(t.scaled(6.))
                    .text_size(t.scaled(12.))
                    .text_color(t.ink_muted())
                    .child("Run")
            })
            .child(content);
        let button = beside(button);
        if !open {
            return Some(button.into_any_element());
        }
        let (view, t) = (cx.entity(), *t);
        let card = button.panel(1, move |room, _, cx| {
            view.update(cx, |view, cx| match view.usage_card(cx) {
                Some(card) => view.card(&card, &room, &t, cx),
                None => gpui::Empty.into_any_element(),
            })
        });
        Some(card.into_any_element())
    }

    fn card(
        &mut self,
        card: &UsageCard,
        room: &Room,
        t: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let now = self.store.read(cx).clock.now();
        let surface = t.surface_overlay();
        let used = self.screen(cx).and_then(|screen| screen.window.run());
        let used = used.map(|run| run.usage.models.clone()).unwrap_or_default();
        let whole = usage_meter(
            "run-usage-meter",
            "Used",
            &card.meter,
            MeterSize::Block,
            surface,
            t,
        );
        let parts = (!card.parts.is_empty()).then(|| legend(&card.meter, &card.parts, t));
        let body = self.handle(&BODY.into(), cx);
        let mut stops = vec![body.clone()];
        let read = div()
            .id(BODY)
            .role(Role::Group)
            .aria_label("Usage")
            .debug_selector(|| BODY.to_string())
            .track_focus(&body)
            .track_scroll(&self.usage_scroll)
            .min_h_0()
            .overflow_y_scroll()
            .rounded_t(t.scaled(9.))
            .focus_visible(|body| body.shadow(focus_ring(t)))
            .child(section(t).child(whole).children(parts))
            .children((!card.models.is_empty()).then(|| {
                by_provider(&card.models, &used, t)
                    .border_t_1()
                    .border_color(t.border_subtle())
            }))
            .children((!card.plans.is_empty()).then(|| {
                plans(&card.plans, now, t)
                    .border_t_1()
                    .border_color(t.border_subtle())
            }));
        let who_pays = card.who_pays.map(|says| {
            div()
                .id("run-who-pays")
                .role(Role::Label)
                .aria_label(says)
                .w_full()
                .text_color(t.ink_muted())
                .child(says)
        });
        let raises = card.raises_the_limit.then(|| {
            let act = |view: &mut Self, _: &mut Window, cx: &mut Context<Self>| {
                view.act(Action::Usage(UsageAct::RaiseTheLimit), cx);
            };
            self.offers(RAISE, RAISE_THE_LIMIT, act, &mut stops, t, cx)
        });
        let act = |view: &mut Self, _: &mut Window, cx: &mut Context<Self>| {
            view.opener = Some(BUTTON.into());
            view.act(Action::Usage(UsageAct::OpenRecord), cx);
        };
        let record = self.offers(OPEN, OPEN_USAGE, act, &mut stops, t, cx);
        let foot = div()
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .justify_between()
            .gap(t.scaled(8.))
            .px(t.scaled(16.))
            .pt(t.scaled(12.))
            .pb(t.scaled(14.))
            .border_t_1()
            .border_color(t.border_subtle())
            .children(who_pays)
            .children(raises)
            .child(record.ml_auto());
        let control = room.control;
        let card = panel(CARD, "Usage", room, t)
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.))
            .child(read)
            .child(foot)
            .capture_key_down(cx.listener(move |view, event, window, cx| {
                view.walk_the_card(event, &stops, window, cx);
            }))
            .on_mouse_down_out(cx.listener(move |view, event: &MouseDownEvent, _, cx| {
                // A press on the meter closes the card by itself.
                if !control.contains(&event.position) {
                    view.act(Action::Usage(UsageAct::Close), cx);
                }
            }));
        entering(card, "run-usage-enters", t)
    }

    fn offers(
        &mut self,
        id: &'static str,
        label: &'static str,
        act: fn(&mut Self, &mut Window, &mut Context<Self>),
        stops: &mut Vec<FocusHandle>,
        t: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let handle = self.handle(&id.into(), cx);
        stops.push(handle.clone());
        text_link(id, label, t)
            .track_focus(&handle)
            .underline()
            .on_click(cx.listener(move |view, _, window, cx| act(view, window, cx)))
    }

    fn walk_the_card(
        &self,
        event: &KeyDownEvent,
        stops: &[FocusHandle],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let stroke = &event.keystroke;
        let held = stroke.modifiers;
        if held.platform || held.control || held.alt {
            return;
        }
        let reads = stops.first().is_some_and(|body| body.is_focused(window));
        let took = if stroke.key == "tab" {
            walk_stops(stops, !held.shift, window, cx).is_some()
        } else {
            reads && walk_text(&self.usage_scroll, &stroke.key)
        };
        if took {
            cx.notify();
            cx.stop_propagation();
        }
    }
}

fn section(t: &DesktopTheme) -> Div {
    div()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(t.scaled(10.))
        .px(t.scaled(16.))
        .py(t.scaled(14.))
}

fn titled(id: &'static str, title: &'static str, t: &DesktopTheme) -> Div {
    let title = div()
        .id(id)
        .role(Role::Heading)
        .aria_level(2)
        .aria_label(title)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(t.ink_primary())
        .child(title);
    section(t).child(title)
}

/// The part of the bar each amount is. The limit is none.
const fn drawn_as(name: PartName) -> Option<Part> {
    match name {
        PartName::Spent => Some(Part::Spent),
        PartName::InProgress => Some(Part::InProgress),
        PartName::Reserved => Some(Part::Reserved),
        PartName::Left | PartName::Limit => None,
    }
}

fn legend(meter: &Meter, parts: &[NamedAmount], t: &DesktopTheme) -> Div {
    let named = parts.iter().map(|NamedAmount { name, says }| {
        let key = drawn_as(*name).filter(|_| meter.bar.is_some());
        let says = SharedString::from(format!("{} {says}", name.words()));
        div()
            .id(name.words())
            .role(Role::Label)
            .aria_label(says.clone())
            .flex()
            .items_center()
            .gap(t.scaled(6.))
            .children(key.map(|part| part_key(part, meter.level, t)))
            .child(says)
    });
    div()
        .flex()
        .flex_wrap()
        .gap_x(t.scaled(14.))
        .gap_y(t.scaled(2.))
        .text_color(t.ink_muted())
        .children(named)
}

/// `rows` says each of `used`, in the same order.
fn by_provider(rows: &[ModelRow], used: &[ModelUsageView], t: &DesktopTheme) -> Div {
    // One of several that has no price has no length beside the dollars of the others.
    let measure = if rows.iter().any(|row| row.cost.is_some()) {
        Measure::Cost
    } else {
        Measure::Tokens
    };
    let several = rows.len() > 1;
    let rows = rows.iter().zip(used).enumerate().map(|(at, (row, used))| {
        let bar = match measure {
            Measure::Cost => row.cost.as_ref(),
            Measure::Tokens => Some(&row.tokens),
        };
        let bar = bar.filter(|_| several).map(|bar| {
            let open = used.in_progress.of(measure);
            let all = used.used.of(measure);
            LimitBar::new(bar.of, MeterLevel::Clear)
                .part(Part::Spent, all.saturating_sub(open))
                .part(Part::InProgress, open)
                .draw(MeterSize::Line, t.surface_overlay(), t)
        });
        let open = row.in_progress.as_ref();
        let open = open.map(|says| format!(", {says}")).unwrap_or_default();
        let model = SharedString::from(format!("{}{open}", row.model_name));
        let heard = format!("{} {model}, {}", row.provider_name, row.used);
        div()
            .id(SharedString::from(format!("run-usage-model-{at}")))
            .role(Role::Label)
            .aria_label(heard)
            .flex()
            .gap(t.scaled(9.))
            .child(beside_a_line(
                agent_mark(row.cli, t, 15., t.ink_primary()),
                t,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(t.scaled(4.))
                    .child(
                        div()
                            .flex()
                            .gap(t.scaled(9.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_wrap()
                                    .gap_x(t.scaled(4.))
                                    .child(
                                        div()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(t.ink_primary())
                                            .child(SharedString::from(row.provider_name.clone())),
                                    )
                                    .child(model),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(t.ink_primary())
                                    .child(SharedString::from(row.used.clone())),
                            ),
                    )
                    .children(bar),
            )
    });
    titled("run-usage-by-provider", BY_PROVIDER, t).children(rows)
}

/// Centers `mark` in the height of the line it stands before.
fn beside_a_line(mark: impl IntoElement, t: &DesktopTheme) -> Div {
    div()
        .flex_shrink_0()
        .h(t.scaled(20.))
        .flex()
        .items_center()
        .child(mark)
}

fn plans(plans: &[PlanWindow], now: Timestamp, t: &DesktopTheme) -> Div {
    let rows = plans.iter().enumerate().map(|(at, plan)| {
        let resets = plan
            .resets_at
            .map(|at| format!("{RESETS} {}", when(at, now)));
        let heard = [Some(plan.used.clone()), resets.clone()];
        let heard = heard.into_iter().flatten().collect::<Vec<_>>().join(". ");
        let name = format!("{}, {}", plan.provider_name, plan.name);
        let bar = percent_bar(
            format!("run-usage-plan-{at}"),
            name,
            heard,
            (plan.percent, plan.level),
            t.surface_overlay(),
            t,
        );
        let mark = agent_mark(plan.cli, t, 15., t.ink_primary());
        div()
            .flex()
            .gap(t.scaled(9.))
            .child(beside_a_line(mark, t))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(SharedString::from(plan.name.clone())),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(t.scaled(9.))
                            .child(bar.w(t.scaled(PLAN_BAR)))
                            .child(
                                level_words(plan.used.clone(), plan.level, t.ink_primary(), t)
                                    .min_w(t.scaled(USED_AND_SIGN))
                                    .justify_end(),
                            ),
                    )
                    .children(resets.map(|resets| {
                        div()
                            .text_size(t.scaled(12.))
                            .line_height(t.scaled(17.))
                            .text_color(t.ink_muted())
                            .child(SharedString::from(resets))
                    })),
            )
    });
    titled("run-usage-plans", YOUR_PLANS, t).children(rows)
}
