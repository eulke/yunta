//! What opens over the page: a panel for each pill and each pick of the title, and the list of a
//! select.
//!
//! A picker keeps the keyboard while it is open: Tab and the arrows walk its [`Stop`]s, in the
//! order they are painted, and come back to the first after the last. The page under it is one
//! Escape or one press away.

use std::rc::Rc;

use gpui::{
    div, prelude::*, AnyElement, Bounds, Context, Div, FocusHandle, Focusable, FontWeight,
    KeyDownEvent, MouseDownEvent, Pixels, Role, ScrollHandle, SharedString, Stateful, Text, Window,
};
use yunta_domain::workspaces::Access;
use yunta_render::new_run::{
    projects_to_pick, Action, Control, Field, ListedProject, ModelPicker, ModelsAction, NewRun,
    PillKind, RowModels, StepRow, WorkflowGroup, BACK_TO_DEFAULTS, DECIDE_EARLY,
    INCLUDE_UNCOMMITTED, NO_WORKFLOW_MATCHES,
};

use super::page::words;
use super::{control_of, NewRunView, OpenList, Picker, StartsAt, Stop};
use crate::actions::DismissOverlay;
use crate::theme::DesktopTheme;
use crate::views::components::{agent_mark, AgentProfileMark, Icon};
use crate::views::model_picker::{
    least_height, model_panel, reach, text_link, Head, HoldsModelPicker, Shown,
};
use crate::views::picker::{
    self, beside, checkbox_row, focus_ring, group_heading, neighbor, panel_body, panel_heading,
    search_row, select_list, select_option, separator, setting_row, Beside, OptionRow, Room,
    Select,
};
use crate::workspace::{DesktopStore, FactorySection};
use crate::workspaces_model::effective_project_access;

pub(super) const FIND_A_PROJECT: &str = "Find a project";
pub(super) const FIND_A_WORKFLOW: &str = "Find a workflow";

const PANEL: &str = "new-run-picker";

struct ProjectChoice {
    row: OptionRow,
    workspace: Option<String>,
    project: Option<String>,
    heading: Option<String>,
}

/// Searching and pressing Enter use the same authorized destinations as a click.
fn project_choices(store: &DesktopStore, query: &str) -> Vec<ProjectChoice> {
    let picker = &store.workspace_picker;
    let search = query.trim().to_lowercase();
    let matches = |name: &str| search.is_empty() || name.to_lowercase().contains(&search);
    let folder = store.launch_folder();
    let listed = store
        .standalone_projects()
        .map(|entry| ListedProject {
            name: entry.name.clone(),
            path: (!entry.path.is_empty()).then(|| entry.path.clone()),
        })
        .collect();
    let listed = projects_to_pick(listed, folder.unwrap_or_default());
    let mut choices = Vec::new();
    for entry in &listed {
        let label = entry.picker_label(&listed);
        let detail = entry.path.as_deref().unwrap_or_default();
        if !matches(label) && !matches(&entry.name) && !matches(detail) {
            continue;
        }
        let current = folder == Some(entry.name.as_str());
        let id = if current {
            "new-run-project-current".into()
        } else {
            format!("new-run-project-registered-{}", entry.name)
        };
        let project = (!current).then(|| entry.name.clone());
        let picked = picker.selected.is_none()
            && picker.project.as_deref().or(folder) == Some(entry.name.as_str());
        choices.push(ProjectChoice {
            row: OptionRow {
                picked,
                detail: detail.to_owned().into(),
                ..OptionRow::new(id, label.to_owned())
            },
            workspace: None,
            project,
            heading: None,
        });
    }
    for workspace in &picker.items {
        let mut heading = Some(workspace.name.clone());
        for project in &workspace.projects {
            let Some(grant) = effective_project_access(workspace, project) else {
                continue;
            };
            if !matches(&workspace.name) && !matches(&workspace.id) && !matches(project) {
                continue;
            }
            let picked = picker.selected.as_ref() == Some(&workspace.id)
                && picker.project.as_ref() == Some(project);
            choices.push(ProjectChoice {
                row: OptionRow {
                    picked,
                    detail: if grant >= Access::Run {
                        SharedString::default()
                    } else {
                        "You have read access to this project.".into()
                    },
                    ..OptionRow::new(
                        format!("new-run-project-{}-{project}", workspace.id),
                        project.clone(),
                    )
                },
                heading: heading.take(),
                workspace: Some(workspace.id.clone()),
                project: Some(project.clone()),
            });
        }
    }
    choices
}

impl Picker {
    /// What the picker is, for someone who does not see it.
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Project => "Project",
            Self::StartFrom => "Start from",
            Self::Pill(PillKind::Workflow) => "Choose a workflow",
            Self::Pill(PillKind::Model) => "Models",
            Self::Pill(PillKind::Decisions) => "Decisions",
            Self::Pill(PillKind::Limit) => "Limit for this run",
            Self::Pill(PillKind::Options) => "Options",
        }
    }
}

/// A select, and what each of its values does. What it shows comes from the value picked.
pub(super) struct Choosing {
    pub(super) select: Select,
    pub(super) values: Vec<Value>,
}

/// One value of a select.
#[derive(Clone)]
pub(super) struct Value {
    label: SharedString,
    picked: bool,
    pick: Action,
}

impl Value {
    pub(super) fn new(label: &str, picked: bool, pick: Action) -> Self {
        Self {
            label: SharedString::from(label.to_string()),
            picked,
            pick,
        }
    }
}

/// The model picker as the screen has it open.
enum Models {
    /// The models of some steps, which paint and walk on their own.
    Painted(AnyElement),
    /// The heading and the rows of the list of steps.
    Steps(&'static str, Rows),
}

/// The rows of a panel, and what a person can walk to in them.
#[derive(Default)]
pub(super) struct Rows {
    painted: Vec<AnyElement>,
    /// What stays in sight under the rows that scroll.
    under: Vec<AnyElement>,
    stops: Vec<Stop>,
    /// What the rows are together, for someone who does not see them.
    group: Option<(Role, &'static str)>,
}

impl Rows {
    pub(super) fn push(&mut self, row: impl IntoElement) {
        self.painted.push(row.into_any_element());
    }

    /// Puts `row`, the last one made, under the rows that scroll.
    fn push_under(&mut self, row: impl IntoElement, t: &DesktopTheme) {
        if let Some(stop) = self.stops.last_mut() {
            stop.row = None;
        }
        self.under.push(
            div()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .px(t.scaled(6.))
                .pb(t.scaled(6.))
                .child(separator(t).mt_0())
                .child(row)
                .into_any_element(),
        );
    }

    /// Lets a person walk to the control `id`, which the next row pushed holds.
    pub(super) fn stop(&mut self, id: &SharedString, handle: &FocusHandle, picked: bool) {
        self.stops.push(Stop {
            id: id.clone(),
            handle: handle.clone(),
            row: Some(self.painted.len()),
            picked,
        });
    }
}

impl NewRunView {
    /// `control`, with the panel of `picker` beside it while it is open.
    pub(super) fn with_picker(
        &self,
        control: Beside,
        picker: Picker,
        cx: &Context<Self>,
    ) -> AnyElement {
        if !self.is_open(picker) {
            return control.into_any_element();
        }
        let view = cx.entity();
        let t = &self.store.read(cx).theme;
        control
            .when(picker == Picker::Pill(PillKind::Model), |control| {
                control.at_least(least_height(t))
            })
            .panel(1, move |room, window, cx| {
                view.update(cx, |view, cx| view.panel(picker, &room, window, cx))
            })
            .into_any_element()
    }

    fn panel(
        &mut self,
        picker: Picker,
        room: &Room,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let store = self.store.clone();
        let store = store.read(cx);
        let t = store.theme;
        let (Some(run), Some(scroll)) = (
            store.new_run(),
            self.picker.as_ref().map(|open| open.scroll.clone()),
        ) else {
            return div().into_any_element();
        };
        let mut rows = Rows::default();
        let mut label = picker.label();
        match picker {
            Picker::Project => self.projects(store, &mut rows, &t, cx),
            Picker::StartFrom => self.branches(run, &mut rows, &t, cx),
            Picker::Pill(PillKind::Workflow) => self.workflows(run, &mut rows, &t, cx),
            Picker::Pill(PillKind::Model) => {
                let Some(models) = run.model_picker(store.clock.now()) else {
                    return div().into_any_element();
                };
                match self.models(models, room, &t, window, cx) {
                    Models::Painted(panel) => return panel,
                    Models::Steps(title, steps) => (label, rows) = (title, steps),
                }
            }
            Picker::Pill(PillKind::Decisions) => self.decisions(run, &mut rows, &t, cx),
            Picker::Pill(PillKind::Limit) => self.limit(run, &mut rows, &t, cx),
            Picker::Pill(PillKind::Options) => self.options(run, &mut rows, &t, cx),
        }
        let searches = matches!(picker, Picker::Project | Picker::Pill(PillKind::Workflow));
        let body = panel_body(&scroll, rows.painted, &t)
            .id("new-run-picker-rows")
            .when_some(rows.group, |body, (role, label)| {
                body.role(role).aria_label(label)
            });
        let control = room.control;
        let panel = picker::panel(PANEL, label, room, &t)
            .child(if searches {
                self.search_row(&t, window, cx)
            } else {
                panel_heading(label, &t)
            })
            .child(body)
            .children(rows.under)
            .on_mouse_down_out(cx.listener(move |view, event, window, cx| {
                view.press_outside(event, control, window, cx);
            }))
            .on_key_down(cx.listener(Self::walk_picker))
            .on_action(cx.listener(|view, _: &DismissOverlay, window, cx| {
                view.close_picker(window, cx);
            }));
        self.settle_picker(rows.stops, window, cx);
        picker::entering(panel, "new-run-picker-entry", &t)
    }

    /// Keeps what a person can walk to, and puts the focus in a picker that just opened.
    fn settle_picker(&mut self, stops: Vec<Stop>, window: &Window, cx: &mut Context<Self>) {
        let search = self.search.clone();
        let Some(open) = &mut self.picker else {
            return;
        };
        open.stops = stops;
        let first = match open.starts_at.take() {
            None => return,
            Some(StartsAt::Usual)
                if matches!(
                    open.picker,
                    Picker::Project | Picker::Pill(PillKind::Workflow)
                ) =>
            {
                let search = search.focus_handle(cx);
                window.defer(cx, move |window, cx| search.focus(window, cx));
                return;
            }
            Some(StartsAt::Usual) => (open.stops.iter())
                .find(|stop| stop.picked)
                .or(open.stops.first()),
            Some(StartsAt::Control(id)) => open.stops.iter().find(|stop| stop.id == id),
        };
        if let Some(stop) = first {
            let handle = stop.handle.clone();
            open.show(stop);
            window.defer(cx, move |window, cx| handle.focus(window, cx));
        }
    }

    /// A press that lands outside the picker closes it, except on the control that opened it,
    /// which closes it itself. What was pressed takes the press as if the picker were not there.
    fn press_outside(
        &mut self,
        event: &MouseDownEvent,
        control: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A list open over the picker closes first, on its own.
        let at = event.position;
        if self.list.is_none() && !control.contains(&at) && !self.stays_for(at) {
            self.close_picker(window, cx);
        }
    }

    fn walk_picker(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let stroke = &event.keystroke;
        if stroke.modifiers.platform || stroke.modifiers.control || stroke.modifiers.alt {
            return;
        }
        let forth = match stroke.key.as_str() {
            "tab" => !stroke.modifiers.shift,
            "down" => true,
            "up" => false,
            _ => return,
        };
        cx.stop_propagation();
        if self.is_open(Picker::Pill(PillKind::Workflow)) {
            // The search keeps the focus, and the arrows move what Enter picks.
            if stroke.key != "tab" {
                self.walk_workflows(forth, cx);
            }
            return;
        }
        let Some(open) = &self.picker else {
            return;
        };
        let at = (open.stops.iter()).position(|stop| stop.handle.contains_focused(window, cx));
        if open.picker == Picker::Project
            && at.is_some_and(|index| {
                (!forth && index == 0) || (forth && index + 1 == open.stops.len())
            })
        {
            self.search.focus_handle(cx).focus(window, cx);
            return;
        }
        let Some(next) = neighbor(open.stops.len(), at, forth) else {
            return;
        };
        if let Some(stop) = open.stops.get(next) {
            open.show(stop);
            stop.handle.focus(window, cx);
        }
    }

    // The search of workflows.

    fn search_row(&self, t: &DesktopTheme, window: &Window, cx: &Context<Self>) -> Div {
        let writing = self.search.focus_handle(cx).is_focused(window);
        search_row(self.search.clone(), "new-run-search", writing, t)
    }

    fn found(&self, run: &NewRun, cx: &Context<Self>) -> Vec<WorkflowGroup> {
        run.workflow_picker(self.search.read(cx).text())
    }

    /// The row Enter picks: the one the arrows are on, else the workflow on screen while nothing
    /// is searched, else the first.
    fn active_workflow(&self, groups: &[WorkflowGroup], cx: &Context<Self>) -> usize {
        let on_screen = || {
            let mut rows = groups.iter().flat_map(|group| &group.rows);
            let searching = !self.search.read(cx).text().is_empty();
            (!searching).then(|| rows.position(|row| row.picked))?
        };
        self.picker
            .as_ref()
            .and_then(|open| open.walked)
            .or_else(on_screen)
            .unwrap_or_default()
    }

    /// The child of the scrolled list that row `at` is, headings counted.
    fn painted_row(groups: &[WorkflowGroup], at: usize) -> usize {
        let mut before = 0;
        for (headings, group) in groups.iter().enumerate() {
            before += group.rows.len();
            if at < before {
                return at + headings + 1;
            }
        }
        0
    }

    fn walk_workflows(&mut self, forth: bool, cx: &mut Context<Self>) {
        let Some(groups) = (self.store.read(cx).new_run()).map(|run| self.found(run, cx)) else {
            return;
        };
        let rows = groups.iter().map(|group| group.rows.len()).sum();
        let at = self.active_workflow(&groups, cx);
        if let (Some(next), Some(open)) = (neighbor(rows, Some(at), forth), &mut self.picker) {
            open.walked = Some(next);
            open.scroll.scroll_to_item(Self::painted_row(&groups, next));
            cx.notify();
        }
    }

    pub(super) fn pick_active_workflow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(groups) = (self.store.read(cx).new_run()).map(|run| self.found(run, cx)) else {
            return;
        };
        let at = self.active_workflow(&groups, cx);
        let row = groups.into_iter().flat_map(|group| group.rows).nth(at);
        if let Some(row) = row {
            self.pick_workflow(row.name, window, cx);
        }
    }

    fn pick_workflow(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        // A workflow with nothing to write asks for no focus, so the pill keeps it.
        self.close_picker(window, cx);
        self.act(Action::PickWorkflow(name), cx);
    }

    /// `/` on an empty text opens the workflows.
    pub(super) fn open_on_slash(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let stroke = &event.keystroke;
        let slash = stroke.key_char.as_deref() == Some("/")
            && !stroke.modifiers.platform
            && !stroke.modifiers.control
            && !stroke.modifiers.alt;
        let opens = (self.store.read(cx).new_run()).is_some_and(|run| {
            let mut pills = run.pills().into_iter();
            pills.any(|pill| pill.kind == PillKind::Workflow && pill.opens)
        });
        if slash && opens {
            self.toggle(Picker::Pill(PillKind::Workflow), window, cx);
            cx.stop_propagation();
        }
    }

    fn workflows(&self, run: &NewRun, rows: &mut Rows, t: &DesktopTheme, cx: &Context<Self>) {
        rows.group = Some((Role::ListBox, "Workflows"));
        let groups = self.found(run, cx);
        if groups.is_empty() {
            rows.push(
                div()
                    .px(t.scaled(8.))
                    .py(t.scaled(14.))
                    .text_color(t.ink_muted())
                    .child(Text::new("no-match".into(), NO_WORKFLOW_MATCHES.into())),
            );
        }
        let active = self.active_workflow(&groups, cx);
        let mut at = 0;
        for group in groups {
            rows.push(group_heading(group.heading, t));
            for row in group.rows {
                let name = row.name.clone();
                rows.push(
                    OptionRow {
                        role: Role::ListBoxOption,
                        aside: row.shape.into(),
                        detail: row.description.into(),
                        picked: row.picked,
                        active: at == active,
                        ..OptionRow::new(format!("new-run-workflow-{}", row.name), row.name)
                    }
                    .draw(t)
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.pick_workflow(name.clone(), window, cx);
                    })),
                );
                at += 1;
            }
        }
    }

    // The other pickers.

    /// A row a person can walk to. The caller puts it in `rows`.
    fn radio(
        &mut self,
        row: OptionRow,
        rows: &mut Rows,
        t: &DesktopTheme,
        cx: &Context<Self>,
        pick: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let handle = self.handle(&row.id, cx);
        rows.stop(&row.id, &handle, row.picked);
        row.draw(t)
            .track_focus(&handle)
            .on_click(cx.listener(move |view, _, window, cx| pick(view, window, cx)))
            .into_any_element()
    }

    pub(super) fn pick_found_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let choices = project_choices(self.store.read(cx), self.search.read(cx).text());
        let exact = choices.iter().find(|choice| choice.row.picked);
        if let Some(choice) = exact.or_else(|| choices.first()) {
            self.pick_project(choice.workspace.clone(), choice.project.clone(), window, cx);
        }
    }

    fn projects(
        &mut self,
        store: &DesktopStore,
        rows: &mut Rows,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) {
        rows.group = Some((Role::RadioGroup, "Project"));
        let query = self.search.read(cx).text().to_owned();
        for choice in project_choices(store, &query) {
            if let Some(heading) = choice.heading {
                rows.push(group_heading(heading, t));
            }
            let row = self.radio(choice.row, rows, t, cx, move |view, window, cx| {
                view.pick_project(choice.workspace.clone(), choice.project.clone(), window, cx);
            });
            rows.push(row);
        }
        if rows.stops.is_empty() {
            let empty = if query.is_empty() {
                "No projects available"
            } else {
                "No matching projects"
            };
            rows.push(group_heading(empty, t));
        }
        if !store.active_daemon.is_preview {
            let refresh = OptionRow {
                role: Role::Button,
                ..OptionRow::new("new-run-refresh-projects", "Refresh projects")
            };
            let refresh = self.radio(refresh, rows, t, cx, |view, _, cx| {
                view.connection
                    .update(cx, |connection, cx| connection.refresh_all(cx));
            });
            rows.push_under(refresh, t);
            if store.is_admin()
                && !store.active_daemon.is_remote
                && store.main_window_shows_new_run()
            {
                let connect = OptionRow {
                    role: Role::Button,
                    ..OptionRow::new("new-run-connect-project", "Connect repository")
                };
                let connect = self.radio(connect, rows, t, cx, |view, window, cx| {
                    view.close_picker(window, cx);
                    view.store.update(cx, |s, cx| {
                        s.needs_project_picker = true;
                        cx.notify();
                    });
                });
                rows.push_under(connect, t);
            }
        }
        let manage = OptionRow {
            role: Role::Button,
            ..OptionRow::new("new-run-manage-workspaces", "Manage workspaces")
        };
        let manage = self.radio(manage, rows, t, cx, |view, window, cx| {
            view.close_picker(window, cx);
            view.open_section(FactorySection::Workspaces, cx);
        });
        rows.push_under(manage, t);
    }

    fn pick_project(
        &mut self,
        workspace: Option<String>,
        project: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_picker(window, cx);
        let selected = &self.store.read(cx).workspace_picker;
        if selected.selected == workspace && selected.project == project {
            return;
        }
        self.connection.update(cx, |connection, cx| {
            connection.select_workspace(workspace, project, cx);
        });
    }

    fn branches(&mut self, run: &NewRun, rows: &mut Rows, t: &DesktopTheme, cx: &Context<Self>) {
        let Some(from) = run.start_from_picker() else {
            return;
        };
        rows.group = Some((Role::RadioGroup, "Branch"));
        for branch in from.branches {
            let row = OptionRow {
                aside: branch.note.unwrap_or_default().into(),
                picked: branch.picked,
                ..OptionRow::new(
                    format!("new-run-branch-{}", branch.branch),
                    branch.branch.clone(),
                )
            };
            let row = self.radio(row, rows, t, cx, move |view, window, cx| {
                view.close_picker(window, cx);
                view.act(Action::StartFrom(branch.branch.clone()), cx);
            });
            rows.push(row);
        }
        let Some(uncommitted) = from.uncommitted else {
            return;
        };
        let id = SharedString::from("new-run-uncommitted");
        let (included, detail) = (uncommitted.included, uncommitted.detail.into());
        let row = checkbox_row(
            id.clone(),
            INCLUDE_UNCOMMITTED.into(),
            Some(detail),
            included,
            t,
        );
        let row = self.checkbox(&id, row, Action::IncludeUncommitted(!included), rows, cx);
        rows.push_under(row, t);
    }

    /// `row`, which a press turns with `press`. The caller puts it in `rows`.
    fn checkbox(
        &mut self,
        id: &SharedString,
        row: Stateful<Div>,
        press: Action,
        rows: &mut Rows,
        cx: &Context<Self>,
    ) -> AnyElement {
        let handle = self.handle(id, cx);
        rows.stop(id, &handle, false);
        row.track_focus(&handle)
            .on_click(cx.listener(move |view, _, _, cx| view.act(press.clone(), cx)))
            .into_any_element()
    }

    /// The models of some steps, or the list of steps.
    fn models(
        &mut self,
        models: ModelPicker,
        room: &Room,
        t: &DesktopTheme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Models {
        let (title, steps) = match models {
            ModelPicker::Models(models) => {
                let RowModels {
                    title,
                    role,
                    icon,
                    goes_back,
                    by_step,
                    models,
                } = *models;
                let agent_profile =
                    role.and_then(|name| AgentProfileMark::for_role(name.as_str(), icon));
                let shown = Shown {
                    head: (goes_back || by_step || agent_profile.is_some()).then_some(
                        Head::Steps {
                            title,
                            agent_profile,
                            goes_back,
                            by_step,
                        },
                    ),
                    ..Shown::models(PANEL, models)
                };
                return Models::Painted(model_panel(self, shown, room, t, window, cx));
            }
            ModelPicker::Steps(steps) => ("Models", *steps),
        };
        let mut rows = Rows::default();
        if let Some(all) = &steps.all {
            let row = self.step_row("new-run-step-all".into(), all, &mut rows, t, cx);
            rows.push(row);
            if let Some(keep) = &steps.keep {
                rows.push(
                    div()
                        .px(t.scaled(8.))
                        .pb(t.scaled(4.))
                        .text_size(t.scaled(12.))
                        .line_height(t.scaled(18.))
                        .text_color(t.ink_muted())
                        .child(Text::new("new-run-keep".into(), keep.clone().into())),
                );
            }
            rows.push(separator(t));
        }
        for (at, step) in steps.rows.iter().enumerate() {
            let id = format!("new-run-step-{at}");
            let row = self.step_row(id.into(), step, &mut rows, t, cx);
            rows.push(row);
        }
        self.models.forget_links();
        let back = steps.back_to_defaults.then(|| {
            let back = ModelsAction::BackToDefaults;
            text_link(self, "new-run-defaults", BACK_TO_DEFAULTS, t, cx)
                .mr(t.scaled(6.))
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.act(Action::Models(back.clone()), cx);
                    // The link goes away with what it undoes.
                    view.land_at(StartsAt::Usual);
                }))
                .into_any_element()
        });
        let foot = reach(self, steps.footer, back, t, cx);
        rows.under.push(foot.into_any_element());
        for handle in self.models.links() {
            rows.stops.push(Stop {
                id: SharedString::default(),
                handle,
                row: None,
                picked: false,
            });
        }
        Models::Steps(title, rows)
    }

    /// The model of some steps, which opens their models.
    fn step_row(
        &mut self,
        id: SharedString,
        row: &StepRow,
        rows: &mut Rows,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let handle = self.handle(&id, cx);
        rows.stop(&id, &handle, false);
        let selector = id.to_string();
        let sessions = row.sessions.clone();
        let entered = id.clone();
        let agent_profile = row
            .role
            .as_ref()
            .and_then(|name| AgentProfileMark::for_role(name.as_str(), row.icon));
        let said = [row.changed.then(|| "Changed".to_string()), row.stop.clone()];
        let said = said.into_iter().flatten().collect::<Vec<_>>().join(". ");
        let ink = match (&row.model, row.changed) {
            (None, _) => t.ink_muted(),
            (_, true) => t.tone_accent_fg(),
            _ => t.ink_primary(),
        };
        div()
            .id(id)
            .role(Role::Button)
            .aria_label(row.label.clone())
            .aria_value(row.reads.clone())
            .when(!said.is_empty(), |line| line.aria_description(said))
            .debug_selector(move || selector.clone())
            .track_focus(&handle)
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(t.scaled(10.))
            .min_h(t.scaled(40.))
            .px(t.scaled(8.))
            .py(t.scaled(6.))
            .rounded(t.scaled(7.))
            .text_size(t.scaled(13.))
            .line_height(t.scaled(18.))
            .cursor_pointer()
            .hover(|line| line.bg(t.control_active()))
            .focus_visible(|line| line.shadow(focus_ring(t)))
            .children(agent_profile.map(|agent_profile| agent_profile.draw(&entered, t, 18.)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_color(t.ink_body())
                    .child(SharedString::from(row.label.clone()))
                    .children(row.stop.clone().map(|stop| {
                        div()
                            .text_size(t.scaled(12.))
                            .text_color(t.tone_warning_fg())
                            .child(SharedString::from(stop))
                    })),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(t.scaled(7.))
                    .text_color(ink)
                    .when(row.model.is_some(), |model| {
                        model.font_weight(FontWeight::MEDIUM)
                    })
                    .children((row.model.as_ref()).map(|model| agent_mark(model.cli, t, 16., ink)))
                    .child(SharedString::from(row.reads.clone())),
            )
            .child(Icon::Next.draw(t, 14., t.ink_muted()))
            .on_click(cx.listener(move |view, _, _, cx| {
                if let Some(open) = &mut view.picker {
                    open.entered = Some(entered.clone());
                }
                view.models.open();
                view.act(Action::Models(ModelsAction::Enter(sessions.clone())), cx);
            }))
            .into_any_element()
    }

    /// `choosing` beside its `label`, with `words` under both.
    fn setting(
        &mut self,
        label: &str,
        words: &str,
        choosing: Choosing,
        rows: &mut Rows,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) {
        let id = choosing.select.id.clone();
        let (select, handle) = self.select(choosing, t, cx);
        if let Some(handle) = handle {
            rows.stop(&id, &handle, false);
        }
        rows.push(setting_row(label, select, words, t));
    }

    fn decisions(&mut self, run: &NewRun, rows: &mut Rows, t: &DesktopTheme, cx: &Context<Self>) {
        let decisions = run.decision_picker();
        let mut asking = div()
            .id("new-run-when-to-ask")
            .role(Role::RadioGroup)
            .aria_label("When to ask")
            .flex()
            .flex_col();
        for when in decisions.when_to_ask {
            let id = if when.at_every_gate {
                "new-run-ask-always"
            } else {
                "new-run-ask-when-needed"
            };
            let row = OptionRow {
                detail: when.detail.into(),
                picked: when.picked,
                ..OptionRow::new(id, when.label)
            };
            asking = asking.child(self.radio(row, rows, t, cx, move |view, _, cx| {
                view.act(Action::AskAtEveryGate(when.at_every_gate), cx);
            }));
        }
        rows.push(asking);
        if decisions.early.is_empty() {
            return;
        }
        rows.push(separator(t));
        rows.push(group_heading(DECIDE_EARLY, t));
        for early in decisions.early {
            let decide = |answer: Option<&String>| Action::Decide {
                gate: early.gate.clone(),
                answer: answer.cloned(),
            };
            let none = Value::new(early.unanswered, early.answer.is_none(), decide(None));
            let values = std::iter::once(none)
                .chain(early.answers.iter().map(|answer| {
                    let picked = early.answer.as_ref() == Some(&answer.id);
                    Value::new(&answer.label, picked, decide(Some(&answer.id)))
                }))
                .collect();
            let id = format!("new-run-decide-{}", early.gate);
            let select = select_of(
                id,
                early.question.clone(),
                early.answer.is_some(),
                early.off,
            );
            let choosing = Choosing { select, values };
            self.setting(&early.question, "", choosing, rows, t, cx);
        }
    }

    fn options(&mut self, run: &NewRun, rows: &mut Rows, t: &DesktopTheme, cx: &Context<Self>) {
        for option in run.options() {
            let field = Field::Input(option.input.clone());
            let id = control_of(&field);
            match &option.control {
                Control::Checkbox => {
                    let checked = option.text == "true";
                    let press = Action::Choose {
                        input: option.input.clone(),
                        value: (!checked).to_string(),
                    };
                    let row =
                        checkbox_row(id.clone(), option.label.clone().into(), None, checked, t);
                    let row = self.checkbox(&id, row, press, rows, cx);
                    rows.push(row);
                }
                Control::Choice(_) => {
                    let handle = self.handle(&id, cx);
                    rows.stop(&id, &handle, false);
                    let select = self.choice(run, &option, t, cx);
                    let words = option.description.as_deref().unwrap_or_default();
                    rows.push(setting_row(&option.label, select, words, t));
                }
                Control::ShortText | Control::LongText => {
                    let Some(input) = self.text_of(&field).cloned() else {
                        continue;
                    };
                    let handle = input.focus_handle(cx);
                    rows.stop(&id, &handle, false);
                    let selector = id.to_string();
                    rows.push(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .gap(t.scaled(4.))
                            .px(t.scaled(8.))
                            .py(t.scaled(5.))
                            .text_size(t.scaled(13.))
                            .line_height(t.scaled(19.))
                            .text_color(t.ink_primary())
                            .child(SharedString::from(option.label.clone()))
                            .child(div().debug_selector(move || selector.clone()).child(input)),
                    );
                }
            }
            if let Some(said) = &option.words {
                let id = format!("new-run-words-{}", option.input);
                rows.push(
                    words(id, "", said)
                        .px(t.scaled(8.))
                        .pb(t.scaled(4.))
                        .text_size(t.scaled(13.))
                        .line_height(t.scaled(19.))
                        .text_color(t.tone_danger_fg()),
                );
            }
        }
    }

    // A select and its list.

    /// The select, and its focus while it takes one.
    pub(super) fn select(
        &mut self,
        choosing: Choosing,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> (AnyElement, Option<FocusHandle>) {
        let Choosing { mut select, values } = choosing;
        let id = select.id.clone();
        let label = select.label.clone();
        let open = self.list.as_ref().is_some_and(|list| list.id == id);
        select.open = open;
        if let Some(picked) = values.iter().find(|value| value.picked) {
            select.shown = picked.label.clone();
        }
        select.values = values.iter().map(|value| value.label.clone()).collect();
        if select.off {
            return (select.draw(t).into_any_element(), None);
        }
        let handle = self.handle(&id, cx);
        let values: Rc<[Value]> = values.into();
        let control = select
            .draw(t)
            .track_focus(&handle)
            .on_click(cx.listener({
                let (id, values) = (id.clone(), Rc::clone(&values));
                move |view, _, _, cx| view.toggle_list(&id, &values, cx)
            }))
            // Before the select takes Enter for a press of its own.
            .capture_key_down(cx.listener({
                let (id, values) = (id.clone(), Rc::clone(&values));
                move |view, event, _, cx| view.walk_list(event, &id, &values, cx)
            }))
            .when(open, |control| {
                control.on_action(cx.listener(|view, _: &DismissOverlay, _, cx| {
                    view.list = None;
                    cx.notify();
                }))
            });
        let control = beside(control);
        if !open {
            return (control.into_any_element(), Some(handle));
        }
        let view = cx.entity();
        let list = control.panel(2, move |room, _, cx| {
            view.update(cx, |view, cx| view.list(&label, &values, &room, cx))
        });
        (list.into_any_element(), Some(handle))
    }

    fn list(
        &mut self,
        label: &str,
        values: &[Value],
        room: &Room,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.store.read(cx).theme;
        let Some(open) = &self.list else {
            return div().into_any_element();
        };
        let control = room.control;
        select_list("new-run-list", label, &open.scroll, room, &t)
            .children(values.iter().enumerate().map(|(at, value)| {
                let id = format!("{}-value-{at}", open.id);
                let row = select_option(
                    id.into(),
                    value.label.clone(),
                    None,
                    value.picked,
                    at == open.active,
                    &t,
                );
                let pick = value.pick.clone();
                row.on_click(cx.listener(move |view, _, _, cx| {
                    view.pick_value(pick.clone(), cx);
                }))
            }))
            .on_mouse_down_out(cx.listener(move |view, event: &MouseDownEvent, _, cx| {
                if !control.contains(&event.position) {
                    view.list = None;
                    cx.notify();
                }
            }))
            .into_any_element()
    }

    fn pick_value(&mut self, action: Action, cx: &mut Context<Self>) {
        self.list = None;
        self.act(action, cx);
        cx.notify();
    }

    fn toggle_list(&mut self, id: &SharedString, values: &[Value], cx: &mut Context<Self>) {
        let open = self.list.as_ref().is_some_and(|list| list.id == *id);
        self.list = (!open).then(|| {
            let picked = values.iter().position(|value| value.picked);
            let active = picked.unwrap_or_default();
            let scroll = ScrollHandle::new();
            scroll.scroll_to_item(active);
            OpenList {
                id: id.clone(),
                active,
                scroll,
            }
        });
        cx.notify();
    }

    fn walk_list(
        &mut self,
        event: &KeyDownEvent,
        id: &SharedString,
        values: &[Value],
        cx: &mut Context<Self>,
    ) {
        let stroke = &event.keystroke;
        if stroke.modifiers.platform || stroke.modifiers.control || stroke.modifiers.alt {
            return;
        }
        let Some(list) = self.list.as_mut().filter(|list| list.id == *id) else {
            if matches!(stroke.key.as_str(), "down" | "up") {
                self.toggle_list(id, values, cx);
                cx.stop_propagation();
            }
            return;
        };
        match stroke.key.as_str() {
            "down" | "up" => {
                let next = neighbor(values.len(), Some(list.active), stroke.key == "down");
                if let Some(active) = next {
                    list.active = active;
                    list.scroll.scroll_to_item(active);
                    cx.notify();
                }
            }
            "enter" | "space" => {
                let picked = values.get(list.active).map(|value| value.pick.clone());
                match picked {
                    Some(action) => self.pick_value(action, cx),
                    None => self.list = None,
                }
            }
            // Leaves the select, and its list with it.
            "tab" => {
                self.list = None;
                cx.notify();
                return;
            }
            _ => return,
        }
        cx.stop_propagation();
    }
}

fn select_of(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    changed: bool,
    off: bool,
) -> Select {
    Select {
        id: id.into(),
        label: label.into(),
        shown: SharedString::default(),
        values: Vec::new(),
        changed,
        wrong: false,
        off,
        open: false,
    }
}
