//! Owner and project menus share the section picker's keyboard behavior. The
//! project menu chooses an exception without changing New run or its correction.

use super::*;
use sections::{Choices, Menu};
use yunta_protocol::settings::SettingsGroup;

pub(super) fn label(group: &SettingsGroup) -> String {
    match group.owner.organization() {
        Some(id) if id != group.label => format!("{} · {id}", group.label),
        Some(id) => format!("Organization · {id}"),
        None => group.label.clone(),
    }
}

impl FactoryWorkspaceView {
    pub(super) fn choose_settings_owner(&mut self, name: &str, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let Some(group) = store
            .owners
            .groups
            .iter()
            .find(|group| label(group) == name)
        else {
            return;
        };
        let owner = group.owner.clone();
        let scope = store.active_settings_scope;
        self.store.update(cx, |s, cx| {
            s.select_owner(owner);
            cx.notify();
        });
        self.select_settings_scope(scope, cx);
    }

    pub(super) fn choose_settings_project(&mut self, name: &str, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let Some(group) = store.owners.current() else {
            return;
        };
        if !group.projects.iter().any(|project| project == name) || store.init_submitting {
            return;
        }
        self.store.update(cx, |s, cx| {
            if s.config_project_name() != Some(name) {
                s.set_config_project(Some(name.to_owned()));
            }
            cx.notify();
        });
        self.select_settings_scope(ConfigScope::Project, cx);
    }

    pub(in crate::views::factory_views) fn settings_owner_bar(
        &self,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Option<gpui::Div> {
        let store = self.store.read(cx);
        let scope = store.active_settings_scope;
        if !matches!(scope, ConfigScope::Shared | ConfigScope::Project) {
            return None;
        }
        let group = store.owners.current()?;
        let mut controls = row(t).child(hint("Settings for", t));
        if store.owners.groups.len() > 1 {
            let shown = label(group);
            let names: Vec<_> = store.owners.groups.iter().map(label).collect();
            let selected = names.iter().position(|name| name == &shown);
            controls = controls.child(self.settings_selector(
                Choices {
                    menu: Menu::Owner,
                    names,
                    selected,
                    shown,
                    pending: Vec::new(),
                },
                t,
                cx,
            ));
        } else {
            controls = controls.child(label(group));
        }
        if scope == ConfigScope::Project
            && !group.projects.is_empty()
            && !store.active_daemon.is_preview
        {
            let selected = group
                .projects
                .iter()
                .position(|project| Some(project.as_str()) == store.config_project_name());
            let shown = selected
                .and_then(|i| group.projects.get(i))
                .cloned()
                .unwrap_or_else(|| "Choose a project".into());
            controls = controls
                .child(hint("Project exceptions", t))
                .child(self.settings_selector(
                    Choices {
                        menu: Menu::Project,
                        names: group.projects.clone(),
                        selected,
                        shown,
                        pending: Vec::new(),
                    },
                    t,
                    cx,
                ));
        }
        let mut bar = col(t)
            .px(t.space(Space::Lg))
            .py(t.space(Space::Sm))
            .child(controls);
        if scope == ConfigScope::Shared {
            if let Some(editor) = store.config_editors.get(&scope) {
                let projects = &editor.affected_projects;
                let impact = if projects.is_empty() {
                    format!("{} defaults apply when a project is added.", group.label)
                } else {
                    format!(
                        "{} defaults apply to {}. Project exceptions take precedence.",
                        group.label,
                        projects.join(", ")
                    )
                };
                bar = bar.child(
                    div()
                        .id("settings-shared-impact")
                        .role(gpui::Role::Group)
                        .aria_label(impact.clone())
                        .max_h(t.scaled(64.))
                        .overflow_y_scroll()
                        .child(hint(impact, t)),
                );
            }
            if let Some(error) = store
                .owners
                .error
                .as_ref()
                .filter(|_| store.config_editors.contains_key(&scope))
            {
                bar = bar.child(
                    row(t)
                        .child(hint(error.clone(), t).text_color(t.tone_warning_fg()))
                        .child(small_btn(
                            "settings-refresh-owners",
                            "Reload access",
                            !store.owners.loading,
                            t,
                            cx.listener(|view, _, _, cx| {
                                view.connection
                                    .update(cx, |conn, cx| conn.read_settings_directory(false, cx));
                            }),
                        )),
                );
            }
        }
        Some(bar.children(self.delivery_controls(t, cx)))
    }

    pub(in crate::views::factory_views) fn waiting_for_settings(
        &self,
        cx: &Context<Self>,
    ) -> String {
        let store = self.store.read(cx);
        let scope = store.active_settings_scope;
        if scope == ConfigScope::Shared {
            if let Some(error) = &store.owners.error {
                return error.clone();
            }
            if !store.owners.loading {
                match store.owners.current() {
                    Some(group) if !group.can_manage => {
                        return format!(
                            "Only managers of {} can view and change these defaults.",
                            group.label
                        )
                    }
                    None => return "No shared settings are available for this account.".into(),
                    _ => {}
                }
            }
        }
        if scope == ConfigScope::Project && !store.config_project_available() {
            return match store.owners.current() {
                Some(group) if group.projects.is_empty() => {
                    "No projects are available for this owner.".into()
                }
                _ => "Choose a project to view its exceptions.".into(),
            };
        }
        format!("Waiting for {} settings", scope.label())
    }
}
