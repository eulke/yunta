//! An inline identity editor for one agent profile in each layer. Done, moving to another agent profile and
//! Save apply both fields together. Escape cancels them without overriding an inherited agent profile.

use yunta_domain::config::{AgentProfileIcon, AgentProfilePersonality};

use super::*;
use crate::views::components::tip;
use crate::views::ways::bring_into_sight;

const HELP: &str = "Guides this agent on each new task. Sent to the provider and saved in the run record. Keep secrets out.";

#[derive(Clone)]
pub(super) struct Identity {
    agent_profile: AgentProfileRef,
    icon: Option<AgentProfileIcon>,
    personality: Entity<TextInput>,
    initial_icon: Option<AgentProfileIcon>,
    initial_personality: Option<String>,
    problem: Option<String>,
    reveal: bool,
}

fn button_id(agent_profile: &AgentProfileRef) -> SharedString {
    match agent_profile {
        AgentProfileRef::Named(name) => format!("agent-profile-identity-{name}").into(),
        AgentProfileRef::New => "new-agent-profile-identity".into(),
    }
}

fn icon_id(icon: Option<AgentProfileIcon>) -> SharedString {
    format!(
        "agent-profile-icon-{}",
        icon.map_or("default", AgentProfileIcon::as_str)
    )
    .into()
}

impl Identity {
    fn new(row: AgentProfileRow, theme: DesktopTheme, cx: &mut Context<AgentProfilesView>) -> Self {
        let personality = cx.new(|cx| {
            let mut input = TextInput::new("How should this agent work?", true, theme, cx)
                .into_form_field("Personality")
                .with_submit_on_enter(false);
            input.set_growing(54., 126.);
            input.reset_text(row.personality.clone().unwrap_or_default(), cx);
            input
        });
        cx.subscribe(&personality, |view, input, event, cx| {
            let TextInputEvent::Changed(text) = event else {
                return;
            };
            let Some(edit) = view
                .identity_mut(cx)
                .filter(|edit| edit.personality == input)
            else {
                return;
            };
            edit.problem = if text.trim().is_empty() {
                None
            } else {
                text.parse::<AgentProfilePersonality>().err()
            };
            edit.reveal = true;
            cx.notify();
        })
        .detach();
        Self {
            agent_profile: row.agent_profile,
            icon: row.icon,
            personality,
            initial_icon: row.icon,
            initial_personality: row.personality,
            problem: None,
            reveal: true,
        }
    }

    /// Another pane can change the same draft. Follow it in each field still untouched here.
    pub(super) fn sync(
        &mut self,
        settings: &AgentProfileSettings,
        cx: &mut Context<AgentProfilesView>,
    ) {
        let rows = settings.agent_profiles();
        let Some(row) = rows
            .into_iter()
            .find(|row| row.agent_profile == self.agent_profile)
        else {
            return;
        };
        if self.icon == self.initial_icon {
            self.icon = row.icon;
        }
        if row.personality != self.initial_personality && !self.text_changed(cx) {
            self.personality.update(cx, |input, cx| {
                input.reset_text(row.personality.clone().unwrap_or_default(), cx);
            });
        }
        self.initial_icon = row.icon;
        self.initial_personality = row.personality;
    }

    fn text_changed(&self, cx: &App) -> bool {
        self.personality.read(cx).text().trim()
            != self.initial_personality.as_deref().unwrap_or_default()
    }

    pub(super) fn action(&self, cx: &App) -> AgentProfilesAction {
        AgentProfilesAction::SetIdentity {
            agent_profile: self.agent_profile.clone(),
            icon: self.icon,
            personality: self.personality.read(cx).text().to_owned(),
        }
    }
}

impl Held {
    pub(super) fn can_save(&self) -> bool {
        self.settings.can_save() && self.identity.as_ref().is_none_or(|it| it.problem.is_none())
    }

    /// A new agent profile does not enter the draft until Save creates it.
    pub(super) fn identity_changed(&self, cx: &App) -> bool {
        self.identity.as_ref().is_some_and(|edit| {
            edit.agent_profile != AgentProfileRef::New
                && (edit.icon != edit.initial_icon || edit.text_changed(cx))
        })
    }
}

impl AgentProfilesView {
    fn identity_mut(&mut self, cx: &App) -> Option<&mut Identity> {
        self.layers
            .get_mut(&layer(self.store.read(cx)))?
            .identity
            .as_mut()
    }

    pub(super) fn discard_identity(&mut self, agent_profile: &AgentProfileRef, cx: &App) {
        if let Some(held) = self.layers.get_mut(&layer(self.store.read(cx))) {
            held.identity
                .take_if(|it| &it.agent_profile == agent_profile);
        }
    }

    pub(in crate::views::factory_views) fn has_identity_edit(&self, cx: &App) -> bool {
        self.held(cx).is_some_and(|held| held.identity_changed(cx))
    }

    pub(in crate::views::factory_views) fn apply_identity(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(held) = self.layers.get_mut(&layer(self.store.read(cx))) else {
            return true;
        };
        let Some(edit) = held.identity.as_ref() else {
            return true;
        };
        if edit.problem.is_some() {
            edit.personality.focus_handle(cx).focus(window, cx);
            return false;
        }
        let edits = held.settings.act(edit.action(cx)).edits;
        let retry_identity = held.identity.take();
        if !edits.is_empty() {
            cx.emit(AgentProfileEdits {
                edits,
                retry_identity,
            });
        }
        cx.notify();
        true
    }

    fn finish_identity(&mut self, apply: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = self.identity_mut(cx) else {
            return;
        };
        let agent_profile = edit.agent_profile.clone();
        if apply && !self.apply_identity(window, cx) {
            return;
        }
        self.discard_identity(&agent_profile, cx);
        self.handle(&button_id(&agent_profile), cx)
            .focus(window, cx);
        cx.notify();
    }

    fn toggle_identity(
        &mut self,
        agent_profile: &AgentProfileRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .identity_mut(cx)
            .is_some_and(|edit| &edit.agent_profile == agent_profile)
        {
            self.finish_identity(true, window, cx);
            return;
        }
        if !self.apply_identity(window, cx) {
            return;
        }
        self.close(cx);
        self.removing = None;
        let store = self.store.read(cx);
        let Some(held) = self.layers.get_mut(&layer(store)) else {
            return;
        };
        let rows = held.settings.agent_profiles();
        let Some(row) = rows
            .into_iter()
            .find(|row| &row.agent_profile == agent_profile)
        else {
            return;
        };
        let selected = icon_id(row.icon);
        held.identity = Some(Identity::new(row, store.theme, cx));
        self.handle(&selected, cx).focus(window, cx);
        cx.notify();
    }

    pub(super) fn identity_button(
        &mut self,
        row: &AgentProfileRow,
        editable: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let edit = self
            .identity_mut(cx)
            .filter(|it| it.agent_profile == row.agent_profile);
        let open = edit.is_some();
        let icon = edit.map_or(row.icon, |it| it.icon);
        let face = agent_profile_face(icon, t, 22.);
        if !editable {
            return div()
                .w(t.scaled(32.))
                .flex()
                .justify_center()
                .child(face)
                .into_any_element();
        }
        let agent_profile = row.agent_profile.clone();
        let id = button_id(&agent_profile);
        let name = match &agent_profile {
            AgentProfileRef::Named(name) => name,
            AgentProfileRef::New => "new agent profile",
        };
        let label: SharedString = format!("Edit identity for {name}").into();
        let handle = self.handle(&id, cx);
        let theme = *t;
        icon_place(id, label.clone(), t)
            .track_focus(&handle)
            .aria_expanded(open)
            .aria_description(icon.map_or("Default icon", AgentProfileIcon::label))
            .size(t.scaled(32.))
            .border_1()
            .border_color(t.border_subtle())
            .when(open, |button| {
                button
                    .bg(t.control_selected())
                    .border_color(t.control_selected_border())
            })
            .child(face)
            .tooltip(move |_, cx| tip(label.clone(), theme, cx))
            .on_click(cx.listener(move |view, _, window, cx| {
                view.toggle_identity(&agent_profile, window, cx)
            }))
            .into_any_element()
    }

    fn choose_icon(
        &mut self,
        icon: Option<AgentProfileIcon>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle(&icon_id(icon), cx).focus(window, cx);
        if let Some(edit) = self.identity_mut(cx) {
            edit.icon = icon;
            cx.notify();
        }
    }

    fn icons(
        &mut self,
        selected: Option<AgentProfileIcon>,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let icons: Vec<_> = std::iter::once(None)
            .chain(AgentProfileIcon::ALL.iter().copied().map(Some))
            .collect();
        let mut group = div()
            .id("agent-profile-icons")
            .role(Role::RadioGroup)
            .aria_label("Icon")
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(t.scaled(5.));
        for &icon in &icons {
            let picked = selected == icon;
            let label = icon.map_or("Default", AgentProfileIcon::label);
            let id = icon_id(icon);
            let selector = id.to_string();
            let handle = self.handle(&id, cx).tab_stop(picked);
            let theme = *t;
            let option = div()
                .id(id)
                .debug_selector(move || selector.clone())
                .role(Role::RadioButton)
                .aria_label(label)
                .aria_toggled(picked.into())
                .track_focus(&handle)
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .h(t.scaled(36.))
                .rounded(t.scaled(7.))
                .border_1()
                .border_color(if icon.is_none() {
                    t.border_default()
                } else {
                    gpui::transparent_black()
                })
                .when(picked, |option| {
                    option
                        .bg(t.control_selected())
                        .border_color(t.control_selected_border())
                })
                .cursor_pointer()
                .hover(|option| option.bg(t.control_active()))
                .focus_visible(|option| option.shadow(focus_ring(t)))
                .map(|option| match icon {
                    None => option.px(t.scaled(10.)).child(label),
                    Some(_) => option
                        .w(t.scaled(38.))
                        .child(agent_profile_face(icon, t, 22.))
                        .tooltip(move |_, cx| tip(label.into(), theme, cx)),
                })
                .on_click(
                    cx.listener(move |view, _, window, cx| view.choose_icon(icon, window, cx)),
                );
            group = group.child(option);
        }
        group.capture_key_down(cx.listener(move |view, event: &KeyDownEvent, window, cx| {
            let key = &event.keystroke;
            if key.modifiers.modified() {
                return;
            }
            let at = icons.iter().position(|icon| *icon == selected);
            let next = match key.key.as_str() {
                "right" | "down" => picker::neighbor(icons.len(), at, true),
                "left" | "up" => picker::neighbor(icons.len(), at, false),
                "home" => Some(0),
                "end" => icons.len().checked_sub(1),
                _ => return,
            };
            if let Some(&icon) = next.and_then(|at| icons.get(at)) {
                view.choose_icon(icon, window, cx);
            }
            cx.stop_propagation();
        }))
    }

    pub(super) fn identity_editor(
        &mut self,
        row: &AgentProfileRow,
        narrow: bool,
        editable: bool,
        t: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        let edit = self
            .identity_mut(cx)
            .filter(|it| editable && it.agent_profile == row.agent_profile)?;
        let problem = edit.problem.clone();
        let input = edit.personality.clone();
        let icon = edit.icon;
        let reveal = std::mem::take(&mut edit.reveal);
        input.update(cx, |field, _| {
            field.set_theme(*t);
            field.set_said(
                Some(problem.as_deref().unwrap_or(HELP).to_owned()),
                problem.is_some(),
            );
        });
        let label = |words: &'static str| div().font_weight(FontWeight::MEDIUM).child(words);
        let choice = || icon.map(|icon| div().text_color(t.ink_muted()).child(icon.label()));
        let icons = self.icons(icon, t, cx);
        let page = self.page.clone();
        let view = cx.entity();
        let scroll = move |bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App| {
            bring_into_sight(bounds.dilate(px(6.)), &page, view, window, cx);
        };
        let actions = div()
            .flex()
            .gap(t.scaled(8.))
            .child(small_btn(
                "agent-profile-identity-cancel",
                "Cancel",
                true,
                t,
                cx.listener(|view, _, window, cx| view.finish_identity(false, window, cx)),
            ))
            .child(small_btn(
                "agent-profile-identity-done",
                "Done",
                problem.is_none(),
                t,
                cx.listener(|view, _, window, cx| view.finish_identity(true, window, cx)),
            ));
        Some(
            div()
                .relative()
                .flex()
                .flex_col()
                .gap(t.scaled(6.))
                .pt(t.scaled(8.))
                .pb(t.scaled(14.))
                .text_size(t.scaled(13.))
                .line_height(t.scaled(18.))
                .text_color(t.ink_primary())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(t.scaled(10.))
                        .when(narrow, |line| {
                            line.flex_col().items_start().gap(t.scaled(4.))
                        })
                        .child(
                            div()
                                .flex()
                                .gap(t.scaled(8.))
                                .child(label("Icon"))
                                .when(narrow, |head| head.children(choice())),
                        )
                        .child(icons)
                        .when(!narrow, |line| line.children(choice())),
                )
                .child(label("Personality").mt(t.scaled(5.)))
                .child(
                    div()
                        .debug_selector(|| "agent-profile-personality".into())
                        .child(input),
                )
                .children(problem.map(|why| div().text_color(t.tone_danger_fg()).child(why)))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(t.scaled(12.))
                        .when(narrow, |line| line.flex_col().items_end().gap(t.scaled(6.)))
                        .child(
                            div()
                                .when(!narrow, |help| help.flex_1())
                                .when(narrow, |help| help.w_full())
                                .min_w_0()
                                .flex()
                                .flex_wrap()
                                .gap_x(t.scaled(3.))
                                .text_size(t.scaled(12.))
                                .text_color(t.ink_muted())
                                .children(
                                    HELP.split_inclusive(". ")
                                        .map(|line| div().min_w_0().child(line.trim_end())),
                                ),
                        )
                        .child(actions),
                )
                .on_action(cx.listener(|view, _: &DismissOverlay, window, cx| {
                    view.finish_identity(false, window, cx)
                }))
                .when(reveal, |editor| {
                    editor.child(canvas(scroll, |_, (), _, _| {}).absolute().inset_0())
                }),
        )
    }
}
