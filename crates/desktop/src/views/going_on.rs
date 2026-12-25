//! How a person goes on from a session that stopped: `Retry` with the model it had, or a pill
//! that names another one and opens its picker, and `Continue` with that one.
//!
//! [`crate::next_model`] holds the model, which every window shows the same. This view is on the
//! page of a stopped run, where it is a card, and beside the answers of a decision about a failed
//! session, whose own answers include the retry. Both confirm before anything is sent, and the
//! confirmation names the model.

use std::time::Instant;

use gpui::{div, prelude::*, App, Context, Div, Entity, FocusHandle, Render, Role, Text, Window};
use yunta_protocol::methods::ModelRefresh;
use yunta_protocol::views::RunView;
use yunta_render::model_picker::{ModelRef, CHOOSE_A_MODEL};
use yunta_render::next_model::{same_model_button, NextModel};

use super::components::{agent_mark, heading, Icon};
use super::confirmation::ConfirmationSheet;
use super::factory_views::resume_confirmation;
use super::model_picker::{least_height, model_panel, Does, HoldsModelPicker, ModelPanel, Shown};
use super::picker::{beside, focus_ring, pill_outline};
use super::writing_box::side_button;
use crate::connection::DaemonConnection;
use crate::inbox::stop_summary;
use crate::next_model::StoppedPlace;
use crate::theme::DesktopTheme;
use crate::workspace::{DesktopStore, WindowOrigin};

const PILL: &str = "next-model-pill";

pub struct GoingOnView {
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    /// The window it is in, whose sheet confirms a retry.
    origin: WindowOrigin,
    confirmation: Option<Entity<ConfirmationSheet>>,
    /// What it shows how to go on from.
    stopped: Option<StoppedPlace>,
    models: ModelPanel,
    pill: FocusHandle,
    /// Around the ways on, where Tab goes on from when the one pressed gives way to its question.
    place: FocusHandle,
}

impl GoingOnView {
    pub fn new(
        store: Entity<DesktopStore>,
        connection: Entity<DaemonConnection>,
        confirmation: Option<Entity<ConfirmationSheet>>,
        origin: WindowOrigin,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let theme = store.read(cx).theme;
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        Self {
            models: ModelPanel::new(theme, window, cx),
            pill: cx.focus_handle().tab_stop(true),
            place: cx.focus_handle(),
            stopped: None,
            store,
            connection,
            origin,
            confirmation,
        }
    }

    /// Shows how to go on from the session at `place`.
    pub(crate) fn show(&mut self, place: StoppedPlace, cx: &mut Context<Self>) {
        if self.stopped.as_ref() != Some(&place) {
            self.close(cx);
            self.stopped = Some(place.clone());
        }
        self.connection
            .update(cx, |conn, cx| conn.follow_stopped(&place, cx));
    }

    /// Whether there is another model to go on with at what it shows.
    pub(crate) fn offers(&self, cx: &App) -> bool {
        self.next(cx).is_some()
    }

    pub(crate) fn is_picking(&self, cx: &App) -> bool {
        self.next(cx).is_some_and(NextModel::is_open)
    }

    fn next<'a>(&self, cx: &'a App) -> Option<&'a NextModel> {
        self.store.read(cx).going_on(self.stopped.as_ref()?)
    }

    fn step(
        &self,
        cx: &mut Context<Self>,
        step: impl FnOnce(&mut NextModel) -> Option<ModelRefresh>,
    ) {
        let Some(place) = &self.stopped else {
            return;
        };
        self.connection
            .update(cx, |conn, cx| conn.step_next_model(place, cx, step));
    }

    fn close(&self, cx: &mut Context<Self>) {
        if self.is_picking(cx) {
            self.step(cx, |next| {
                next.close();
                None
            });
        }
    }

    fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_picking(cx) {
            self.take(Does::Finishes, window, cx);
            return;
        }
        self.models.open();
        self.step(cx, NextModel::open);
        cx.notify();
    }

    /// `Continue`: asks to confirm the model on the pill.
    fn go_on(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.close(cx);
        let Some(place) = self.stopped.clone() else {
            return;
        };
        let origin = self.origin;
        let armed = self.store.update(cx, |s, cx| {
            cx.notify();
            match &place {
                StoppedPlace::Decision(decision) => {
                    s.arm_next_model(decision.clone(), origin, Instant::now());
                    let armed = s.armed_confirmation.as_ref();
                    armed.is_some_and(|armed| armed.source_window == origin)
                }
                StoppedPlace::Run(run) => {
                    self.place.focus(window, cx);
                    let with = s.next_pick(&place);
                    if with.is_some() {
                        s.review_resume(run, with);
                    }
                    false
                }
            }
        });
        if let Some(sheet) = self.confirmation.as_ref().filter(|_| armed) {
            sheet.update(cx, |sheet, cx| sheet.focus_dialog(window, cx));
        }
    }

    /// The pill and `Continue`.
    fn another_model(&self, t: &DesktopTheme, cx: &Context<Self>) -> Option<Div> {
        let next = self.next(cx)?;
        let open = next.is_open();
        let choice = next.goes_on_with();
        let ready = next.pick().is_some();
        let (label, spoken) = match &choice {
            Some(choice) => (
                choice.to_string(),
                format!(
                    "Continue with {}",
                    choice.spoken(&next.provider_name(choice))
                ),
            ),
            None => (CHOOSE_A_MODEL.to_owned(), CHOOSE_A_MODEL.to_owned()),
        };
        let mark = choice.map(|choice| agent_mark(choice.cli, t, 16., t.ink_primary()));
        let control = pill_outline(PILL, t)
            .role(Role::Button)
            .aria_label(spoken)
            .aria_expanded(open)
            .track_focus(&self.pill)
            .cursor_pointer()
            .border_color(t.border_default())
            .text_color(t.ink_body())
            .hover(|pill| pill.bg(t.control_active()))
            .when(open, |pill| pill.bg(t.control_active()))
            .focus_visible(|pill| pill.shadow(focus_ring(t)))
            .children(mark)
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .child(Text::new("next-model-reads".into(), label.into())),
            )
            .child(
                div()
                    .ml(t.scaled(-2.))
                    .child(Icon::Down.draw(t, 14., t.ink_muted())),
            )
            .on_click(cx.listener(|view, _, window, cx| view.toggle(window, cx)));
        let mut control = beside(control);
        if open {
            let (view, t) = (cx.entity(), *t);
            control = control
                .at_least(least_height(&t))
                .panel(1, move |room, window, cx| {
                    view.update(cx, |view, cx| {
                        let now = view.store.read(cx).clock.now();
                        let Some(models) = view.next(cx).and_then(|next| next.view(now)) else {
                            return gpui::Empty.into_any_element();
                        };
                        let shown = Shown::models("next-model", models);
                        model_panel(view, shown, &room, &t, window, cx)
                    })
                });
        }
        let go_on = side_button("next-model-continue", "Continue", true, t)
            .tab_index(0)
            .when(!ready, |button| button.opacity(0.5).cursor_not_allowed())
            .when(ready, |button| {
                button.on_click(cx.listener(|view, _, window, cx| view.go_on(window, cx)))
            });
        Some(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(t.scaled(8.))
                .child(control)
                .child(go_on),
        )
    }

    /// The card of a stopped run.
    fn card(&self, run: &RunView, ways: Div, t: &DesktopTheme, cx: &Context<Self>) -> Div {
        let store = self.store.read(cx);
        let id = run.id.clone();
        let retry = side_button("next-model-retry", same_model_button(run), false, t)
            .tab_index(0)
            .on_click(cx.listener(move |view, _, window, cx| {
                view.close(cx);
                view.place.focus(window, cx);
                view.store.update(cx, |s, cx| {
                    s.review_resume(&id, None);
                    cx.notify();
                });
            }));
        let using = run.stopped_on.as_ref().and_then(|stopped| {
            let model = stopped.model.as_ref()?;
            Some(format!(
                "The {} step was using {}.",
                stopped.step, model.name
            ))
        });
        let row = match store.resume_under_review(run) {
            Some(review) => resume_confirmation(review, &self.store, &self.connection, t),
            None => div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(t.scaled(8.))
                .child(retry)
                .child(div().flex_1())
                .child(ways),
        };
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .p(t.scaled(16.))
            .rounded(t.scaled(12.))
            .border_1()
            .border_color(t.border_default())
            .bg(t.surface_raised())
            .child(heading(stop_summary(run.stop_reason.as_ref()), 16., t))
            .children(using.map(|using| {
                div()
                    .mt(t.scaled(4.))
                    .text_color(t.ink_muted())
                    .child(using)
            }))
            .child(div().mt(t.scaled(14.)).child(row))
    }
}

impl HoldsModelPicker for GoingOnView {
    type Pick = ModelRef;

    fn model_panel(&mut self) -> &mut ModelPanel {
        &mut self.models
    }

    fn take(&mut self, does: Does<ModelRef>, window: &mut Window, cx: &mut Context<Self>) {
        match does {
            Does::Picks(action) => self.step(cx, |next| next.act(action)),
            Does::Finishes | Does::Escapes => {
                self.close(cx);
                self.pill.focus(window, cx);
            }
            Does::GoesBack | Does::ChoosesByStep | Does::ShowsTab(_) | Does::FollowsLatest => {}
        }
        cx.notify();
    }
}

impl Render for GoingOnView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);
        let t = store.theme;
        let (Some(stopped), Some(ways)) = (&self.stopped, self.another_model(&t, cx)) else {
            return div();
        };
        let StoppedPlace::Run(id) = stopped else {
            return ways.track_focus(&self.place);
        };
        let run = store.runs.iter().find(|run| run.id == *id);
        let card = run.map_or_else(div, |run| self.card(run, ways, &t, cx));
        card.track_focus(&self.place)
    }
}
