//! Who runs a step, in the inspector: its role or its reviewers, and the role of the workflow.
//!
//! A step names a role and never a model, so the picker offers the roles of the project the
//! app is on and says what each one runs there today. A name that project lacks stays as it is
//! written, marked: the workflow can be right for another project.
//!
//! One step can change two keys, since `role` and `roles` exclude each other, and both go in
//! one edit so that a single undo takes them back.

use std::collections::BTreeMap;

use gpui::{
    div, prelude::*, AnyElement, App, Context, Div, FocusHandle, FontWeight, KeyDownEvent,
    MouseDownEvent, Role, ScrollHandle, SharedString, Text, Window,
};
use yunta_domain::edit::WorkflowEdit;
use yunta_domain::id::AgentName;
use yunta_domain::workflow::WorkflowDefaults;
use yunta_render::project_agent_profiles::{ProjectAgentProfile, RoleProblem};

use super::{CanvasNode, WorkflowCanvasView, WorkflowGraph};
use crate::actions::DismissOverlay;
use crate::theme::DesktopTheme;
use crate::views::components::{agent_profile_face, marked, Icon};
use crate::views::picker::{
    self, agent_profile_line, beside, entering, field_outline, focus_ring, icon_place, panel_body,
    panel_heading, text_link, walk_stops, Room,
};

const PANEL: &str = "wf-role-panel";
const OPEN_SETTINGS: &str = "wf-open-settings";
const NO_ROLE: &str = "No role";

/// A control of the inspector that names a role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// The role of the steps that name none.
    Default,
    Role,
    Reviewer(usize),
    AddReviewer,
}

impl Slot {
    fn id(self) -> SharedString {
        match self {
            Self::Default => "wf-default-role".into(),
            Self::Role => "wf-role".into(),
            Self::Reviewer(at) => format!("wf-reviewer-{at}").into(),
            Self::AddReviewer => "wf-add-reviewer".into(),
        }
    }

    const fn title(self) -> &'static str {
        match self {
            Self::Default => "Default role",
            Self::Role => "Role",
            Self::Reviewer(_) => "Reviewer",
            Self::AddReviewer => "Add a reviewer",
        }
    }
}

/// The open list of roles.
#[derive(Default)]
pub(super) struct RolePicker {
    open: Option<Slot>,
    scroll: ScrollHandle,
    handles: BTreeMap<SharedString, FocusHandle>,
    /// What the arrows and Tab walk in the open list.
    stops: Vec<FocusHandle>,
    /// The daemon, the project and the workflow the roles were last read for.
    read_for: Option<(String, Option<String>, String)>,
}

impl RolePicker {
    fn handle(&mut self, id: &SharedString, cx: &App) -> FocusHandle {
        let handle = self.handles.entry(id.clone());
        handle
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone()
    }

    pub(super) fn close(&mut self) {
        self.open = None;
    }
}

/// The roles a step names, as its YAML has them.
struct Named<'a> {
    node: &'a CanvasNode,
    default: Option<&'a AgentName>,
}

impl Named<'_> {
    /// Whether another session can read beside the first: reviewers only read.
    fn takes_reviewers(&self) -> bool {
        self.node.kind_label == "agent" && !self.node.writes_tree
    }

    /// The names in force, the default of the workflow included.
    fn names(&self) -> Vec<AgentName> {
        if self.node.roles.is_empty() {
            let role = self.node.role.as_ref().or(self.default);
            return role.cloned().into_iter().collect();
        }
        self.node.roles.clone()
    }

    fn set(&self, key: &str, value: String) -> WorkflowEdit {
        WorkflowEdit::SetKey {
            node: Some(self.node.id.clone()),
            key: key.to_owned(),
            value,
        }
    }

    fn remove(&self, key: &str) -> Option<WorkflowEdit> {
        let written = |(name, value): &(String, Option<String>)| name == key && value.is_some();
        self.node
            .properties
            .iter()
            .any(written)
            .then(|| WorkflowEdit::RemoveKey {
                node: Some(self.node.id.clone()),
                key: key.to_owned(),
            })
    }

    /// The edits that leave the step with `names`: one is its role and more are its reviewers.
    fn write(&self, names: &[AgentName]) -> Vec<WorkflowEdit> {
        if names.len() > 1 {
            let list = names.iter().map(|name| format!("\"{name}\""));
            let list = format!("[{}]", list.collect::<Vec<_>>().join(", "));
            let gone = self.remove("role").into_iter();
            return gone.chain([self.set("roles", list)]).collect();
        }
        let gone = ["independence", "roles"].map(|key| self.remove(key));
        let only = match names.first() {
            Some(name) => Some(self.set("role", name.to_string())),
            None => self.remove("role"),
        };
        gone.into_iter().chain([only]).flatten().collect()
    }

    /// The edits that make `slot` name `role`, or take out what it names.
    fn pick(&self, slot: Slot, role: Option<&AgentName>) -> Vec<WorkflowEdit> {
        let mut names = self.names();
        match (slot, role) {
            (Slot::Role, None) => names.clear(),
            (Slot::Role, Some(role)) => names = vec![role.clone()],
            (Slot::Reviewer(at), None) => {
                if at < names.len() {
                    names.remove(at);
                }
            }
            (Slot::Reviewer(at), Some(role)) => {
                if let Some(name) = names.get_mut(at) {
                    *name = role.clone();
                }
            }
            (Slot::AddReviewer, role) => names.extend(role.cloned()),
            // The inspector shows it only for the workflow, which is no step.
            (Slot::Default, _) => {}
        }
        self.write(&names)
    }
}

impl WorkflowCanvasView {
    fn role_defaults(&self) -> WorkflowDefaults {
        WorkflowDefaults {
            roles: self.cached_graph.role_defaults.clone(),
            ..WorkflowDefaults::default()
        }
    }

    /// Reads the roles of the project when the workflow comes on screen, and again when the app
    /// goes to another project.
    pub(super) fn read_roles(&mut self, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let project = store.new_run_place().project;
        let on = (
            store.active_daemon.id.clone(),
            project,
            self.workflow_name.clone(),
        );
        if self.role_picker.read_for.as_ref() == Some(&on) {
            return;
        }
        self.role_picker.read_for = Some(on);
        self.connection.update(cx, |connection, cx| {
            connection.read_project_agent_profiles(cx);
            connection.read_provider_models(false, cx);
        });
    }

    /// The role of the steps that name none, for the inspector of the workflow.
    pub(super) fn default_role(
        &mut self,
        graph: &WorkflowGraph,
        t: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let role = graph.default_role.as_ref();
        let control = self.role_control(Slot::Default, role, false, t, cx);
        let names = graph.default_role.as_slice();
        self.roles_section(Slot::Default.title(), vec![control], names, t, cx)
    }

    /// Who runs `node`. `None` for a step that opens no session.
    pub(super) fn roles_of(
        &mut self,
        node: &CanvasNode,
        graph: &WorkflowGraph,
        t: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if !matches!(node.kind_label, "agent" | "tasks") {
            return None;
        }
        let named = Named {
            node,
            default: graph.default_role.as_ref(),
        };
        let names = named.names();
        let mut controls = Vec::new();
        if node.roles.is_empty() {
            let by_default = node.role.is_none();
            controls.push(self.role_control(Slot::Role, names.first(), by_default, t, cx));
        }
        for (at, name) in node.roles.iter().enumerate() {
            controls.push(self.reviewer(at, name, t, cx));
        }
        if named.takes_reviewers() && !names.is_empty() && !self.store.read(cx).is_read_only() {
            controls.push(self.add_reviewer(t, cx));
        }
        let title = if names.len() > 1 { "Reviewers" } else { "Role" };
        Some(self.roles_section(title, controls, &names, t, cx))
    }

    fn roles_section(
        &self,
        title: &'static str,
        controls: Vec<AnyElement>,
        names: &[AgentName],
        t: &DesktopTheme,
        cx: &App,
    ) -> Div {
        let store = self.store.read(cx);
        let roles = store.project_agent_profiles.as_ref();
        let hint = roles
            .and_then(|roles| roles.hint(names, &self.role_defaults(), &store.provider_models));
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(t.scaled(6.))
            .child(
                div()
                    .text_size(t.scaled(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.ink_primary())
                    .child(title),
            )
            .children(controls)
            .children(hint.map(|hint| {
                div()
                    .text_size(t.scaled(12.))
                    .line_height(t.scaled(18.))
                    .text_color(t.ink_muted())
                    .child(Text::new("wf-role-hint".into(), hint.into()))
            }))
    }

    fn role_control(
        &mut self,
        slot: Slot,
        name: Option<&AgentName>,
        by_default: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let store = self.store.read(cx);
        let found = name.map(|name| {
            let role = store
                .project_agent_profiles
                .as_ref()
                .map(|profiles| profiles.role(name, &self.role_defaults(), &store.provider_models));
            (name, role)
        });
        let mut says = slot.title().to_owned();
        let (icon, runs) = match &found {
            None => {
                says = format!("{says}: {NO_ROLE}");
                (None, None)
            }
            Some((name, found)) => {
                let default = if by_default {
                    ", the workflow's default"
                } else {
                    ""
                };
                says = format!("{says}: {name}{default}");
                match found.as_ref().map(|role| &role.profile) {
                    Some(Ok(role)) => {
                        let runs = role.runs();
                        says = format!("{says}, {runs}, {}", role.provider);
                        let model = marked(role.cli, runs, 14., t).text_color(t.ink_muted());
                        (role.icon, Some(model))
                    }
                    Some(Err(why)) => {
                        says = format!("{says}. {}", why.reason());
                        (
                            None,
                            Some(div().text_color(t.tone_warning_fg()).child(why.label())),
                        )
                    }
                    None => (None, None),
                }
            }
        };
        let words = name.map_or_else(|| NO_ROLE.into(), |name| name.to_string());
        let is_named = name.is_some() && !by_default;
        self.opening(slot, says, t, cx, |control| {
            control
                .children(icon.map(|icon| agent_profile_face(Some(icon), t, 18.)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .when(!is_named, |words| words.text_color(t.ink_muted()))
                        .child(words),
                )
                .children(runs.map(|runs| {
                    runs.flex_shrink_0()
                        .text_size(t.scaled(12.))
                        .font_weight(FontWeight::NORMAL)
                }))
        })
    }

    fn reviewer(
        &mut self,
        at: usize,
        name: &AgentName,
        t: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let slot = Slot::Reviewer(at);
        let control = self.role_control(slot, Some(name), false, t, cx);
        let remove = (!self.store.read(cx).is_read_only()).then(|| {
            icon_place(
                format!("wf-remove-reviewer-{at}"),
                format!("Remove {name}"),
                t,
            )
            .tab_index(0)
            .child(Icon::Close.draw(t, 14., t.ink_muted()))
            .on_click(cx.listener(move |view, _, window, cx| {
                view.name_role(slot, None, window, cx);
                // The button goes away with its reviewer.
                view.focus.focus(window, cx);
            }))
        });
        div()
            .flex()
            .items_center()
            .gap(t.scaled(4.))
            .child(div().flex_1().min_w_0().child(control))
            .children(remove)
            .into_any_element()
    }

    fn add_reviewer(&mut self, t: &DesktopTheme, cx: &Context<Self>) -> AnyElement {
        let slot = Slot::AddReviewer;
        self.opening(slot, slot.title().to_owned(), t, cx, |control| {
            control
                .child(Icon::Plus.draw(t, 14., t.ink_muted()))
                .child(div().flex_1().child(slot.title()))
        })
    }

    /// The control of `slot` with the list it opens.
    fn opening(
        &mut self,
        slot: Slot,
        says: String,
        t: &DesktopTheme,
        cx: &Context<Self>,
        inside: impl FnOnce(gpui::Stateful<Div>) -> gpui::Stateful<Div>,
    ) -> AnyElement {
        let id = slot.id();
        let open = self.role_picker.open == Some(slot);
        let handle = self.role_picker.handle(&id, cx);
        let adds = slot == Slot::AddReviewer;
        let control = inside(field_outline(&id, open, adds, t).aria_label(says));
        let control = if self.store.read(cx).is_read_only() {
            control
        } else {
            control
                .track_focus(&handle)
                .cursor_pointer()
                .when(!open, |control| {
                    control.hover(|control| control.border_color(t.border_default()))
                })
                .focus_visible(|control| control.shadow(focus_ring(t)))
                .when(!adds, |control| {
                    control.child(Icon::Down.draw(t, 14., t.ink_muted()))
                })
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.toggle_roles(slot, window, cx);
                }))
        };
        let control = beside(control);
        if !open {
            return control.into_any_element();
        }
        let (view, t) = (cx.entity(), *t);
        let panel = control.panel(1, move |room, _, cx| {
            view.update(cx, |view, cx| view.role_panel(slot, &room, &t, cx))
        });
        panel.into_any_element()
    }

    fn toggle_roles(&mut self, slot: Slot, window: &mut Window, cx: &mut Context<Self>) {
        cx.notify();
        if self.role_picker.open == Some(slot) {
            self.close_roles(window, cx);
            return;
        }
        if self.has_pending_form(cx) {
            return;
        }
        self.role_picker.open = Some(slot);
        self.role_picker.scroll = ScrollHandle::new();
        let rows = self.offered(slot, cx);
        let land = rows.iter().position(|row| row.picked).unwrap_or(0);
        self.role_picker.scroll.scroll_to_item(land);
        let id = rows.get(land).map_or(OPEN_SETTINGS.into(), Row::id);
        self.role_picker.handle(&id, cx).focus(window, cx);
    }

    /// Closes the list and goes back to the control that opened it.
    fn close_roles(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.notify();
        if let Some(slot) = self.role_picker.open.take() {
            let control = self.role_picker.handle(&slot.id(), cx);
            control.focus(window, cx);
        }
    }

    /// The step on screen in the inspector.
    fn selected<'a>(&'a self, cx: &App) -> Option<&'a CanvasNode> {
        let store = self.store.read(cx);
        let editor = store.workflow_editors.get(&self.workflow_name)?;
        let id = editor.selected_node.as_deref()?;
        self.cached_graph.nodes.iter().find(|node| node.id == id)
    }

    /// The role `slot` names in the YAML.
    fn named_at(&self, slot: Slot, cx: &App) -> Option<AgentName> {
        let node = || self.selected(cx);
        match slot {
            Slot::Default => self.cached_graph.default_role.clone(),
            Slot::Role => node()?.role.clone(),
            Slot::Reviewer(at) => node()?.roles.get(at).cloned(),
            Slot::AddReviewer => None,
        }
    }

    /// What the list of `slot` offers: the roles of the project, a name of the step it lacks,
    /// and going without one.
    fn offered(&self, slot: Slot, cx: &App) -> Vec<Row> {
        let named = self.named_at(slot, cx);
        let named = named.as_ref();
        let store = self.store.read(cx);
        let roles = store.project_agent_profiles.as_ref();
        let roles = roles.map_or_else(Vec::new, |of| {
            of.roles(&self.role_defaults(), &store.provider_models)
        });
        let without = match slot {
            Slot::Default => Some("No default"),
            Slot::Role => Some("Workflow default"),
            Slot::Reviewer(_) | Slot::AddReviewer => None,
        };
        let without = without.map(|words| Row {
            name: None,
            words: words.to_owned(),
            runs: None,
            picked: named.is_none(),
        });
        let is_here = |name: &AgentName| roles.iter().any(|role| role.name == *name);
        let kept = named.filter(|name| !is_here(name)).map(|name| Row {
            name: Some(name.clone()),
            words: name.to_string(),
            runs: Some(Err(RoleProblem::Absent)),
            picked: true,
        });
        let here = roles.iter().map(|role| Row {
            name: Some(role.name.clone()),
            words: role.label.clone(),
            runs: Some(role.profile.clone()),
            picked: named == Some(&role.name),
        });
        without.into_iter().chain(kept).chain(here).collect()
    }

    fn role_panel(
        &mut self,
        slot: Slot,
        room: &Room,
        t: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rows = self.offered(slot, cx);
        self.role_picker.stops.clear();
        let mut painted = Vec::new();
        for row in rows {
            let handle = self.role_picker.handle(&row.id(), cx);
            self.role_picker.stops.push(handle.clone());
            painted.push(row.draw(slot, &handle, t, cx));
        }
        let settings = self.role_picker.handle(&OPEN_SETTINGS.into(), cx);
        self.role_picker.stops.push(settings.clone());
        let control = room.control;
        let panel = picker::panel(PANEL, slot.title(), room, t)
            .child(panel_heading(slot.title(), t))
            .child(panel_body(&self.role_picker.scroll, painted, t))
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .min_h(t.scaled(38.))
                    .px(t.scaled(14.))
                    .border_t_1()
                    .border_color(t.border_subtle())
                    .text_size(t.scaled(12.))
                    .text_color(t.ink_muted())
                    .child("Each project sets its models.")
                    .child(
                        text_link(OPEN_SETTINGS, "Open Settings", t)
                            .track_focus(&settings)
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.close_roles(window, cx);
                                view.connection.update(cx, |connection, cx| {
                                    connection.open_agent_profiles(
                                        crate::workspace::ConfigScope::Project,
                                        cx,
                                    )
                                });
                            })),
                    ),
            )
            .on_mouse_down_out(
                cx.listener(move |view, event: &MouseDownEvent, window, cx| {
                    if !control.contains(&event.position) {
                        view.close_roles(window, cx);
                    }
                }),
            )
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                let forth = match event.keystroke.key.as_str() {
                    "tab" => !event.keystroke.modifiers.shift,
                    "down" => true,
                    "up" => false,
                    _ => return,
                };
                cx.stop_propagation();
                let picker = &view.role_picker;
                if let Some(at) = walk_stops(&picker.stops, forth, window, cx) {
                    picker.scroll.scroll_to_item(at);
                }
            }))
            .on_action(cx.listener(|view, _: &DismissOverlay, window, cx| {
                view.close_roles(window, cx);
            }));
        entering(panel, "wf-role-entry", t)
    }

    /// Writes `role` in `slot`, or takes out what it names.
    fn name_role(
        &mut self,
        slot: Slot,
        role: Option<&AgentName>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_roles(window, cx);
        if self.has_pending_form(cx) || self.named_at(slot, cx).as_ref() == role {
            return;
        }
        let default = self.cached_graph.default_role.as_ref();
        let edits = match self.selected(cx) {
            Some(node) => Named { node, default }.pick(slot, role),
            None => vec![WorkflowEdit::SetDefaultRole {
                role: role.map(ToString::to_string),
            }],
        };
        if !edits.is_empty() {
            self.commit_edits(&edits, cx);
        }
    }
}

/// A line of the list.
struct Row {
    /// `None` for going without a role here.
    name: Option<AgentName>,
    words: String,
    /// What it runs in this project, which can lack it.
    runs: Option<Result<ProjectAgentProfile, RoleProblem>>,
    picked: bool,
}

impl Row {
    fn id(&self) -> SharedString {
        match &self.name {
            Some(name) => format!("wf-pick-{name}").into(),
            None => "wf-pick-none".into(),
        }
    }

    fn draw(
        self,
        slot: Slot,
        handle: &FocusHandle,
        t: &DesktopTheme,
        cx: &Context<WorkflowCanvasView>,
    ) -> AnyElement {
        let problem = self.runs.as_ref().and_then(|role| role.as_ref().err());
        let runs = self.runs.as_ref().and_then(|role| role.as_ref().ok());
        let icon = runs.and_then(|of| of.icon);
        let runs = runs.map(|of| (of.cli, of.rule.as_str(), of.provider.as_str()));
        let name = self.name.clone();
        agent_profile_line(self.id(), &self.words, icon, runs, t)
            .role(Role::RadioButton)
            .aria_toggled(self.picked.into())
            .track_focus(handle)
            .when_some(problem, |line, problem| {
                line.aria_label(format!("{}. {}", self.words, problem.reason()))
                    .child(div().text_color(t.tone_warning_fg()).child(problem.label()))
            })
            .child(
                div()
                    .size(t.scaled(16.))
                    .flex_shrink_0()
                    .when(self.picked, |place| {
                        place.child(Icon::Check.draw(t, 16., t.tone_accent_fg()))
                    }),
            )
            .on_click(cx.listener(move |view, _, window, cx| {
                view.name_role(slot, name.as_ref(), window, cx);
            }))
            .into_any_element()
    }
}
