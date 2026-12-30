//! The pill that says which model the run goes on with, and the picker of models it opens.
//!
//! The window of the run decides when the picker is open: a press, another addressee, a
//! confirmation or a link that drops closes it, and this view paints none. The panel is the one of
//! New run and Settings, see [`model_picker`], with its keys.

use std::rc::Rc;

use gpui::{div, prelude::*, App, Context, Div, FocusHandle, Role, Text, Window};
use yunta_render::model_picker::{ModelRef, ModelsView};
use yunta_render::next_model::ModelPill;
use yunta_render::run_window::{Action, ModelAct};

use super::RunWindowView;
use crate::theme::DesktopTheme;
use crate::views::components::{agent_mark, AgentProfileMark, Icon};
use crate::views::model_picker::{
    self, least_height, model_panel, HoldsModelPicker, ModelPanel, Shown,
};
use crate::views::picker::{beside, focus_ring, pill_outline};

pub(super) const PILL: &str = "run-model-pill";

const PANEL: &str = "run-model";

impl RunWindowView {
    fn models_on_show(&self, cx: &App) -> Option<ModelsView> {
        let now = self.store.read(cx).clock.now();
        self.screen(cx)?.window.models(now)
    }

    pub(super) fn is_picking_a_model(&self, cx: &App) -> bool {
        self.models_on_show(cx).is_some()
    }

    fn pill_focus(&mut self, cx: &Context<Self>) -> FocusHandle {
        self.handle(&PILL.into(), cx)
    }

    pub(super) fn leave_the_models(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.act(Action::Model(ModelAct::Close), cx);
        self.pill_focus(cx).focus(window, cx);
    }

    fn toggle_the_models(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_picking_a_model(cx) {
            self.leave_the_models(window, cx);
            return;
        }
        self.list = None;
        self.models.open();
        self.models_left.set(None);
        self.act(Action::Model(ModelAct::Open), cx);
    }

    /// `button`, which goes on with the model of `pill`, after the pill. `off` says why neither
    /// does anything.
    pub(super) fn with_its_model(
        &mut self,
        pill: &ModelPill,
        button: impl IntoElement,
        off: Option<&str>,
        narrow: bool,
        t: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let agent_profile = AgentProfileMark::for_role(pill.role.as_str(), pill.icon);
        div()
            .min_w_0()
            .max_w_full()
            .flex()
            .items_center()
            .gap(t.scaled(6.))
            .when(narrow, Styled::w_full)
            .children(agent_profile.map(|agent_profile| agent_profile.draw(PILL, t, 20.)))
            .child(self.model_pill(pill, off, t, cx))
            .child(button)
    }

    fn model_pill(
        &mut self,
        pill: &ModelPill,
        off: Option<&str>,
        t: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let open = self.is_picking_a_model(cx);
        let handle = self.pill_focus(cx);
        let mark = pill.provider.is_some();
        let control = pill_outline(PILL, t)
            .role(Role::Button)
            .aria_label(pill.spoken.clone())
            .aria_expanded(open)
            .track_focus(&handle)
            .min_w_0()
            .h(t.scaled(36.))
            .border_color(t.border_default())
            .bg(t.surface_raised())
            .text_color(t.ink_primary())
            .focus_visible(|pill| pill.shadow(focus_ring(t)))
            .children(mark.then(|| agent_mark(pill.cli, t, 16., t.ink_primary())))
            .child(div().min_w_0().truncate().child(Text::new(
                "run-model-reads".into(),
                pill.label.clone().into(),
            )))
            .child(Icon::Down.draw(t, 14., t.ink_muted()));
        let control = match off {
            Some(off) => control
                .aria_description(off.to_string())
                .opacity(0.5)
                .cursor_default(),
            None => control
                .cursor_pointer()
                .hover(|pill| pill.bg(t.control_highlight()))
                .when(open, |pill| pill.bg(t.control_active()))
                .on_click(cx.listener(|view, _, window, cx| view.toggle_the_models(window, cx))),
        };
        let control = beside(control);
        if !open {
            return control;
        }
        let (view, t) = (cx.entity(), *t);
        control
            .at_least(least_height(&t))
            .stays_at(Rc::clone(&self.models_left))
            .panel(1, move |room, window, cx| {
                view.update(cx, |view, cx| match view.models_on_show(cx) {
                    Some(models) => {
                        let shown = Shown::models(PANEL, models);
                        model_panel(view, shown, &room, &t, window, cx)
                    }
                    None => gpui::Empty.into_any_element(),
                })
            })
    }
}

impl HoldsModelPicker for RunWindowView {
    type Pick = ModelRef;

    fn model_panel(&mut self) -> &mut ModelPanel {
        &mut self.models
    }

    fn take(
        &mut self,
        does: model_picker::Does<ModelRef>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use model_picker::Does;
        match does {
            Does::Picks(step) => self.act(Action::Model(ModelAct::Step(step)), cx),
            Does::Finishes | Does::Escapes => self.leave_the_models(window, cx),
            // The models of a run have no steps, tabs or rules around them.
            Does::GoesBack | Does::ChoosesByStep | Does::ShowsTab(_) | Does::FollowsLatest => {}
        }
        cx.notify();
    }
}
