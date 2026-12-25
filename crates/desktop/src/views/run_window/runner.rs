//! Asks which runner goes on with a stopped run. What follows from it is confirmed in the box.

use gpui::{
    div, prelude::*, AnyElement, App, Context, Entity, FocusHandle, Focusable, FontWeight,
    KeyDownEvent, MouseButton, Role, SharedString, Subscription, Window,
};
use yunta_domain::id::RunnerName;
use yunta_render::run_window::Action;

use super::RunWindowView;
use crate::theme::DesktopTheme;
use crate::views::picker::focus_ring;
use crate::views::text_input::{TextInput, TextInputEvent};
use crate::views::writing_box::{side_button, walk_controls};

/// Room for the longest name of a runner with its provider.
const WIDTH: f32 = 420.;

const TITLE: &str = "Switch runner";

/// The question while it is open.
pub(super) struct Picking {
    name: Entity<TextInput>,
    /// Where the person was before it opened.
    from: Option<FocusHandle>,
    _events: Subscription,
}

impl RunWindowView {
    /// The question over the window, while it is open.
    pub(super) fn runner_picker(
        &mut self,
        t: &DesktopTheme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.screen(cx).is_some_and(|screen| screen.picks_runner) {
            self.runner = None;
            return None;
        }
        if self.runner.is_none() {
            self.runner = Some(self.asks_for_a_runner(t, window, cx));
        }
        let name = self.runner.as_ref()?.name.clone();
        name.update(cx, |name, _| name.set_theme(*t));
        let typed = name.read(cx).text().trim().to_string();
        let providers = self.store.read(cx).providers.iter();
        let ids: Vec<String> = providers.map(|provider| provider.id.to_string()).collect();
        let mut offers = div().flex().flex_wrap().gap(t.scaled(6.));
        for id in ids {
            let here = id == typed;
            let label = SharedString::from(id.clone());
            let key = SharedString::from(format!("run-runner-{id}"));
            let handle = self.handle(&key, cx);
            let into = name.clone();
            offers = offers.child(
                side_button(key, label, false, t)
                    .aria_selected(here)
                    .track_focus(&handle)
                    .when(here, |chip| chip.border_color(t.border_focus()))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        into.update(cx, |name, cx| name.reset_text(id.clone(), cx));
                        cx.notify();
                    })),
            );
        }
        let cancel = self.handle(&"run-runner-cancel".into(), cx);
        let go_on = self.handle(&"run-runner-continue".into(), cx);
        let nothing = typed.is_empty();
        let dialog = div()
            .id("run-runner")
            .role(Role::Dialog)
            .aria_label(TITLE)
            .debug_selector(|| "run-runner".to_string())
            .occlude()
            .tab_group()
            .w(t.scaled(WIDTH))
            .max_w_full()
            .flex()
            .flex_col()
            .gap(t.scaled(12.))
            .p(t.scaled(18.))
            .rounded(t.scaled(12.))
            .border_1()
            .border_color(t.border_default())
            .bg(t.surface_overlay())
            .shadow(t.shadow(t.tokens.shadows.lg))
            .text_size(t.scaled(13.))
            .child(
                div()
                    .id("run-runner-title")
                    .role(Role::Heading)
                    .aria_level(2)
                    .aria_label(TITLE)
                    .text_size(t.scaled(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.ink_primary())
                    .child(TITLE),
            )
            .child(div().text_color(t.ink_muted()).child("Runner / provider"))
            .child(
                div()
                    .debug_selector(|| "run-runner-name".to_string())
                    .child(name),
            )
            .child(offers)
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(t.scaled(8.))
                    .child(
                        side_button("run-runner-cancel", "Cancel", false, t)
                            .track_focus(&cancel)
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.close_runner_picker(window, cx);
                            })),
                    )
                    .child(
                        side_button("run-runner-continue", "Continue", true, t)
                            .track_focus(&go_on)
                            .focus_visible(|button| button.shadow(focus_ring(t)))
                            .when(nothing, |button| {
                                button.opacity(0.5).aria_description("Write a runner first")
                            })
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.resume_with_the_runner(window, cx);
                            })),
                    ),
            );
        let over = div()
            .id("run-runner-over")
            .occlude()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p(t.scaled(20.))
            .bg(t.surface_scrim())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, _, window, cx| view.close_runner_picker(window, cx)),
            )
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                view.keep_the_focus_in_the_picker(event, window, cx);
            }))
            .child(dialog.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()));
        Some(over.into_any_element())
    }

    fn asks_for_a_runner(
        &self,
        t: &DesktopTheme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Picking {
        let first = self.store.read(cx).providers.first();
        let first = first.map(|provider| provider.id.to_string());
        let name = cx.new(|cx| {
            let mut name =
                TextInput::new("claude", false, *t, cx).into_form_field("Runner / provider");
            name.reset_text(first.unwrap_or_default(), cx);
            name
        });
        let events = cx.subscribe_in(&name, window, |view, _, event, window, cx| match event {
            TextInputEvent::Submitted(_) => view.resume_with_the_runner(window, cx),
            _ => cx.notify(),
        });
        let from = window.focused(cx);
        let into = name.focus_handle(cx);
        window.defer(cx, move |window, cx| into.focus(window, cx));
        Picking {
            name,
            from,
            _events: events,
        }
    }

    /// Tab stays inside the question: nothing behind it answers while it is open.
    fn keep_the_focus_in_the_picker(
        &self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key != "tab" {
            return;
        }
        walk_controls(event, window, cx);
        let inside = |cx: &App, window: &Window| {
            let held = |id: &str| {
                let handle = self.handles.get(id);
                handle.is_some_and(|handle| handle.is_focused(window))
            };
            let name = self
                .runner
                .as_ref()
                .map(|runner| runner.name.focus_handle(cx));
            name.is_some_and(|name| name.is_focused(window))
                || held("run-runner-cancel")
                || held("run-runner-continue")
                || (self.store.read(cx).providers.iter())
                    .any(|provider| held(&format!("run-runner-{}", provider.id)))
        };
        if !inside(cx, window) {
            let goes_to = if event.keystroke.modifiers.shift {
                self.handles.get("run-runner-continue").cloned()
            } else {
                self.runner
                    .as_ref()
                    .map(|runner| runner.name.focus_handle(cx))
            };
            if let Some(goes_to) = goes_to {
                goes_to.focus(window, cx);
            }
        }
        cx.stop_propagation();
    }

    pub(super) fn close_runner_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let place = self.store.read(cx).run_place(&self.run);
        self.store.update(cx, |s, cx| {
            if let Some(screen) = s.run_screen_at(&place) {
                screen.picks_runner = false;
            }
            cx.notify();
        });
        if let Some(from) = self.runner.take().and_then(|runner| runner.from) {
            from.focus(window, cx);
        }
    }

    fn resume_with_the_runner(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self
            .runner
            .as_ref()
            .map(|runner| runner.name.read(cx).text().trim());
        let Some(runner) = name.and_then(|name| RunnerName::parse(name).ok()) else {
            return;
        };
        self.close_runner_picker(window, cx);
        self.act(Action::ResumeWith(runner), cx);
    }
}
