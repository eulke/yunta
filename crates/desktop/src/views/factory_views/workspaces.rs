//! Project and workspace selectors for the desktop Start Run form.

use gpui::{div, prelude::*, Context, Div, Focusable, SharedString};
use surco_tokens::{RadiusStep, Space, TypeRole};
use yunta_domain::workspaces::{Access, Workspace};
use yunta_protocol::views::RunTargetView;

use super::{primary_btn, section_label, small_btn, DesktopTheme, FactoryWorkspaceView};
use crate::workspaces_model::effective_project_access;

pub(super) fn destination(target: &RunTargetView) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(workspace) = &target.workspace {
        parts.push(workspace.clone());
    }
    parts.push(target.project_id.clone());
    match &target.repository {
        Some(repository) if repository != &target.project_id => parts.push(repository.clone()),
        Some(_) => {}
        None => {
            let raw = target.repository_id.as_str();
            let hex = raw.strip_prefix("sha256:").unwrap_or(raw);
            let short = hex.chars().take(12).collect::<String>();
            parts.push(format!("local:{short}"));
        }
    }
    if let Some(item) = &target.work_item {
        parts.push(item.clone());
    }
    parts.join("  /  ")
}

pub(super) fn target_scope(target: &RunTargetView, theme: &DesktopTheme) -> Div {
    let mut scope = target.writable_paths.clone();
    if target.dynamic_scope {
        scope.push("paths selected at runtime".into());
    }
    let label = if scope.is_empty() {
        "read only".into()
    } else {
        scope.join(", ")
    };
    hint(format!("Write scope: {label}"), theme)
}

fn hint(text: impl Into<SharedString>, theme: &DesktopTheme) -> Div {
    div()
        .w_full()
        .min_w_0()
        .text_size(theme.type_px(TypeRole::Caption))
        .text_color(theme.ink_muted())
        .child(text.into())
}

fn warning_banner(text: impl Into<SharedString>, theme: &DesktopTheme) -> Div {
    div()
        .w_full()
        .min_w_0()
        .p(theme.space(Space::Sm))
        .rounded(theme.radius(RadiusStep::Sm))
        .bg(theme.tone_warning_bg())
        .border_1()
        .border_color(theme.tone_warning_fg())
        .text_size(theme.type_px(TypeRole::Label))
        .text_color(theme.tone_warning_fg())
        .child(text.into())
}

impl FactoryWorkspaceView {
    pub(super) fn workspace_picker(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> Div {
        let s = self.store.read(cx);
        let picker = s.workspace_picker.clone();
        let can_manage = s
            .workspace_admin
            .can_create_unbound_workspace(s.connected_role, s.maintenance_reason.is_some());
        let creation_notice = s.catalog_creation_notice();
        let enabled = !s.start_in_flight() && !s.init_submitting && !picker.saving;
        let projects = s.projects.clone();
        let mut card = div()
            .flex()
            .flex_col()
            .flex_none()
            .p(theme.space(Space::Md))
            .gap(theme.space(Space::Sm))
            .rounded(theme.radius(RadiusStep::Sm))
            .bg(theme.surface_raised())
            .border_1()
            .border_color(theme.border_subtle());

        if let Some(draft) = picker.draft.as_ref().filter(|_| can_manage) {
            let notice = creation_notice;
            card = card.child(section_label("NEW WORKSPACE", theme));
            if let Some(warning) = notice.warning_banner() {
                card = card.child(warning_banner(warning, theme));
            }
            card = card
                .child(self.workspace_name_input.clone())
                .child(hint(notice.creation_hint(), theme));
            let mut choices = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(theme.space(Space::Xs));
            if projects.is_empty() {
                choices = choices.child(hint(
                    "Register a project first. Drop a repository folder in the Sessions dock.",
                    theme,
                ));
            }
            for project in projects {
                let id = project.name;
                let selected = draft.projects.contains(&id);
                let label = if selected {
                    format!("✓ {id}")
                } else {
                    id.clone()
                };
                choices = choices.child(small_btn(
                    &format!("workspace-include-{id}"),
                    &label,
                    enabled,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.store.update(cx, |s, cx| {
                            if let Some(draft) = &mut s.workspace_picker.draft {
                                if draft.projects.contains(&id) {
                                    draft.projects.retain(|p| p != &id);
                                } else {
                                    draft.projects.push(id.clone());
                                }
                                s.workspace_picker.error = None;
                                cx.notify();
                            }
                        })
                    }),
                ));
            }
            card = card.child(choices);
            if let Some(message) = picker.error {
                card = card.child(hint(message, theme).text_color(theme.tone_warning_fg()));
            }
            return card.child(
                div()
                    .flex()
                    .flex_row()
                    .gap(theme.space(Space::Sm))
                    .child(primary_btn(
                        "workspace-save",
                        if picker.saving {
                            "Creating..."
                        } else {
                            "Create workspace"
                        },
                        enabled && !draft.name.trim().is_empty() && !draft.projects.is_empty(),
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.connection.update(cx, |c, cx| c.create_workspace(cx))
                        }),
                    ))
                    .child(small_btn(
                        "workspace-cancel",
                        "Cancel",
                        enabled,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.workspace_picker.draft = None;
                                s.workspace_picker.error = None;
                                cx.notify();
                            })
                        }),
                    )),
            );
        }

        let heading = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(section_label("WORKSPACE", theme))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(Space::Xs))
                    .child(small_btn(
                        "workspace-open-admin",
                        "Manage",
                        enabled,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.jump_to_factory_section(
                                crate::workspace::FactorySection::Workspaces,
                                cx,
                            );
                        }),
                    ))
                    .when(can_manage, |row| {
                        row.child(small_btn(
                            "workspace-new",
                            "+ New workspace",
                            enabled,
                            theme,
                            cx.listener(|this, _, window, cx| {
                                let should_refresh_access = this.store.update(cx, |s, cx| {
                                    s.workspace_picker.draft = Some(Workspace::default());
                                    s.workspace_picker.error = None;
                                    cx.notify();
                                    s.workspace_picker.items.is_empty()
                                        && s.workspace_admin.organizations.is_empty()
                                        && !s.active_daemon.is_preview
                                });
                                if should_refresh_access {
                                    this.connection
                                        .update(cx, |c, cx| c.refresh_workspace_access_state(cx));
                                }
                                this.workspace_name_input.focus_handle(cx).focus(window, cx);
                            }),
                        ))
                    }),
            );
        let mut choices = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(theme.space(Space::Xs))
            .child(
                small_btn(
                    "workspace-current",
                    "Current project",
                    enabled,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.connection
                            .update(cx, |c, cx| c.select_workspace(None, None, cx))
                    }),
                )
                .when(picker.selected.is_none(), |el| {
                    el.bg(theme.control_selected())
                        .border_color(theme.control_selected_border())
                }),
            );
        for workspace in &picker.items {
            let id = workspace.id.clone();
            let selected = picker.selected.as_ref() == Some(&id);
            choices = choices.child(
                small_btn(
                    &format!("workspace-choose-{id}"),
                    &workspace.name,
                    enabled,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.connection
                            .update(cx, |c, cx| c.select_workspace(Some(id.clone()), None, cx))
                    }),
                )
                .when(selected, |el| {
                    el.bg(theme.control_selected())
                        .border_color(theme.control_selected_border())
                }),
            );
        }
        card = card.child(heading).child(choices);
        if let Some(active) = picker.active() {
            let mut projects = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(theme.space(Space::Xs));
            for project in &active.projects {
                let selected = picker.project.as_ref() == Some(project);
                let workspace = active.id.clone();
                let id = project.clone();
                projects = projects.child(
                    small_btn(
                        &format!("workspace-target-{id}"),
                        project,
                        enabled,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.connection.update(cx, |c, cx| {
                                c.select_workspace(Some(workspace.clone()), Some(id.clone()), cx)
                            })
                        }),
                    )
                    .when(selected, |el| {
                        el.bg(theme.control_selected())
                            .border_color(theme.control_selected_border())
                    }),
                );
            }
            card = card
                .child(section_label("TARGET PROJECT", theme))
                .child(projects);
            if !picker.allows_run() {
                card = card.child(hint(
                    if let Some(proj) = picker.project.as_deref() {
                        match effective_project_access(active, proj) {
                            Some(Access::Read) => "You have read access to this project.",
                            _ => "You do not have run access to this project.",
                        }
                    } else {
                        "Select one project to load its workflows."
                    },
                    theme,
                ));
            }
        } else if picker.selected.is_some() {
            card = card.child(hint(
                "This workspace is unavailable. Choose a different destination.",
                theme,
            ));
        } else if !s.start_target_allows_run() && s.can_open_start_form() {
            card = card.child(hint(
                "Choose a workspace and a project to load its workflows.",
                theme,
            ));
        }
        if let Some(target) = self
            .store
            .read(cx)
            .start_preflight
            .as_ref()
            .and_then(|p| p.target.as_ref())
        {
            card = card
                .child(hint(destination(target), theme))
                .child(target_scope(target, theme));
        }
        card
    }
}
