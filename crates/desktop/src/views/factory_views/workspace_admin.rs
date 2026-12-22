//! Native GPUI administration views for organizations, teams, and workspaces
//! inside `FactorySection::Workspaces`.
//!
//! Supports structured forms for everyday setup (projects, members, `group:` and
//! `team:` access grants, delegated administrators, knowledge sources, Slack
//! channels, published operations with I/O, and automations) alongside a
//! toggleable JSON editor with live schema validation for complex payloads.

use std::collections::BTreeSet;
use std::time::Instant;

use gpui::{div, prelude::*, Context, Div, Entity, Focusable, SharedString};
use surco_tokens::{RadiusStep, Space, TypeRole};
use yunta_domain::organizations::{Organization, Team};
use yunta_domain::routing::{
    AutomationConditions, AutomationRule, AutomationSource, WorkspaceWorkflowEntry,
};
use yunta_domain::workspaces::{Access, Channel, Member, Operation, Workspace};

use super::{
    primary_btn, section_label, small_btn, DesktopTheme, FactoryWorkspaceView,
    PendingDestructiveAction,
};
use crate::syntax::{highlight_lines_for_language, LanguageId};
use crate::theme::mono_font_family;
use crate::views::text_input::{TextInput, TextInputEvent};
use crate::workspace::FactorySection;
use crate::workspaces_model::{
    cycle_access, cycle_automation_source, effective_project_access, format_access, parse_csv_list,
    slugify_id, AdminEditorMode, OrganizationEditorDraft, TeamEditorDraft, WorkspaceAdminTab,
    WorkspaceEditorDraft,
};

/// Maximum syntax-highlighted lines displayed in the advanced JSON preview (`160`).
const MAX_JSON_PREVIEW_LINES: usize = 160;

#[derive(Clone)]
enum AdminFieldBinding {
    WsName,
    WsId,
    WsPendingAdmin,
    WsPendingKnowledge,
    WsJson,
    WsMemberSubject(usize),
    WsMemberSlack(usize),
    WsChannelTeam(usize),
    WsChannelId(usize),
    WsOpName(usize),
    WsOpWorkflow(usize),
    WsOpInputs(usize),
    WsOpOutputs(usize),
    WsAutoId(usize),
    WsAutoPattern(usize),
    WsAutoWorkflow(usize),
    OrgName,
    OrgId,
    OrgPendingOwner,
    OrgJson,
    TeamName,
    TeamId,
    TeamPendingMember,
    TeamJson,
}

type AdminInputSpec = (String, String, String, bool, bool, AdminFieldBinding);

impl FactoryWorkspaceView {
    /// Synchronizes dynamic `TextInput` entities for the active workspace, organization,
    /// or team editor draft without dropping cursor position during typing.
    pub(super) fn sync_workspace_admin_inputs(&mut self, cx: &mut Context<Self>) {
        let (theme, saving, specs): (DesktopTheme, bool, Vec<AdminInputSpec>) = {
            let s = self.store.read(cx);
            let admin = &s.workspace_admin;
            let mut out = Vec::new();
            if let Some(ref d) = admin.workspace_draft {
                let p = format!("ws:{}", d.draft_epoch);
                if !d.members_and_channels_only {
                    out.push((
                        format!("{p}:name"),
                        "Workspace name".to_string(),
                        d.record.name.clone(),
                        false,
                        false,
                        AdminFieldBinding::WsName,
                    ));
                    out.push((
                        format!("{p}:id"),
                        "workspace-slug".to_string(),
                        d.record.id.clone(),
                        false,
                        !d.is_new,
                        AdminFieldBinding::WsId,
                    ));
                    out.push((
                        format!("{p}:admin"),
                        "Add administrator subject (user, group:id, or team:id)".to_string(),
                        d.pending_admin.clone(),
                        false,
                        false,
                        AdminFieldBinding::WsPendingAdmin,
                    ));
                    out.push((
                        format!("{p}:knowledge"),
                        "Add knowledge source ID".to_string(),
                        d.pending_knowledge.clone(),
                        false,
                        false,
                        AdminFieldBinding::WsPendingKnowledge,
                    ));
                }
                if d.mode == AdminEditorMode::Json {
                    out.push((
                        format!("{p}:json"),
                        "Workspace JSON configuration...".to_string(),
                        d.json_source.clone(),
                        true,
                        false,
                        AdminFieldBinding::WsJson,
                    ));
                }
                for (idx, m) in d.record.members.iter().enumerate() {
                    out.push((
                        format!("{p}:member:{idx}:subject"),
                        "Subject (alice, group:eng, team:core)".to_string(),
                        m.subject.clone(),
                        false,
                        false,
                        AdminFieldBinding::WsMemberSubject(idx),
                    ));
                    out.push((
                        format!("{p}:member:{idx}:slack"),
                        "Slack user ID (optional, individual only)".to_string(),
                        m.slack_user_id.clone().unwrap_or_default(),
                        false,
                        m.subject.starts_with("group:") || m.subject.starts_with("team:"),
                        AdminFieldBinding::WsMemberSlack(idx),
                    ));
                }
                for (idx, c) in d.record.channels.iter().enumerate() {
                    out.push((
                        format!("{p}:channel:{idx}:team"),
                        "Slack team ID (e.g. T01234)".to_string(),
                        c.team_id.clone(),
                        false,
                        false,
                        AdminFieldBinding::WsChannelTeam(idx),
                    ));
                    out.push((
                        format!("{p}:channel:{idx}:id"),
                        "Channel ID (e.g. C01234)".to_string(),
                        c.channel_id.clone(),
                        false,
                        false,
                        AdminFieldBinding::WsChannelId(idx),
                    ));
                }
                if !d.members_and_channels_only {
                    for (idx, op) in d.record.operations.iter().enumerate() {
                        out.push((
                            format!("{p}:op:{idx}:name"),
                            "Operation slug (e.g. security-audit)".to_string(),
                            op.name.clone(),
                            false,
                            false,
                            AdminFieldBinding::WsOpName(idx),
                        ));
                        out.push((
                            format!("{p}:op:{idx}:workflow"),
                            "Owner workflow name".to_string(),
                            op.workflow.clone(),
                            false,
                            false,
                            AdminFieldBinding::WsOpWorkflow(idx),
                        ));
                        out.push((
                            format!("{p}:op:{idx}:inputs"),
                            "Inputs (comma-separated, optional)".to_string(),
                            op.inputs.join(", "),
                            false,
                            false,
                            AdminFieldBinding::WsOpInputs(idx),
                        ));
                        out.push((
                            format!("{p}:op:{idx}:outputs"),
                            "Outputs (comma-separated, optional)".to_string(),
                            op.outputs.join(", "),
                            false,
                            false,
                            AdminFieldBinding::WsOpOutputs(idx),
                        ));
                    }
                    for (idx, auto) in d.record.automations.iter().enumerate() {
                        out.push((
                            format!("{p}:auto:{idx}:id"),
                            "Automation ID".to_string(),
                            auto.id.clone(),
                            false,
                            false,
                            AdminFieldBinding::WsAutoId(idx),
                        ));
                        out.push((
                            format!("{p}:auto:{idx}:pattern"),
                            "Pattern (e.g. label:bug)".to_string(),
                            auto.pattern.clone(),
                            false,
                            false,
                            AdminFieldBinding::WsAutoPattern(idx),
                        ));
                        out.push((
                            format!("{p}:auto:{idx}:workflow"),
                            "Workflow name".to_string(),
                            auto.workflow.clone(),
                            false,
                            false,
                            AdminFieldBinding::WsAutoWorkflow(idx),
                        ));
                    }
                }
            }
            if let Some(ref d) = admin.org_draft {
                let p = format!("org:{}", d.draft_epoch);
                out.push((
                    format!("{p}:name"),
                    "Organization name".to_string(),
                    d.record.name.clone(),
                    false,
                    false,
                    AdminFieldBinding::OrgName,
                ));
                out.push((
                    format!("{p}:id"),
                    "organization-slug".to_string(),
                    d.record.id.clone(),
                    false,
                    !d.is_new,
                    AdminFieldBinding::OrgId,
                ));
                out.push((
                    format!("{p}:owner"),
                    "Add owner subject".to_string(),
                    d.pending_owner.clone(),
                    false,
                    false,
                    AdminFieldBinding::OrgPendingOwner,
                ));
                if d.mode == AdminEditorMode::Json {
                    out.push((
                        format!("{p}:json"),
                        "Organization JSON configuration...".to_string(),
                        d.json_source.clone(),
                        true,
                        false,
                        AdminFieldBinding::OrgJson,
                    ));
                }
            }
            if let Some(ref d) = admin.team_draft {
                let p = format!("team:{}", d.draft_epoch);
                out.push((
                    format!("{p}:name"),
                    "Team name".to_string(),
                    d.record.name.clone(),
                    false,
                    false,
                    AdminFieldBinding::TeamName,
                ));
                out.push((
                    format!("{p}:id"),
                    "team-slug".to_string(),
                    d.record.id.clone(),
                    false,
                    !d.is_new,
                    AdminFieldBinding::TeamId,
                ));
                out.push((
                    format!("{p}:member"),
                    "Add team member subject".to_string(),
                    d.pending_member.clone(),
                    false,
                    false,
                    AdminFieldBinding::TeamPendingMember,
                ));
                if d.mode == AdminEditorMode::Json {
                    out.push((
                        format!("{p}:json"),
                        "Team JSON configuration...".to_string(),
                        d.json_source.clone(),
                        true,
                        false,
                        AdminFieldBinding::TeamJson,
                    ));
                }
            }
            (s.theme, admin.saving || admin.removing, out)
        };

        let active_keys: BTreeSet<String> = specs.iter().map(|(k, ..)| k.clone()).collect();
        self.ws_admin_inputs.retain(|k, _| active_keys.contains(k));

        for (key, placeholder, value, multiline, field_disabled, binding) in specs {
            let disabled = saving || field_disabled;
            if let Some(entity) = self.ws_admin_inputs.get(&key) {
                entity.update(cx, |ti, cx| {
                    ti.set_theme(theme);
                    ti.set_disabled(disabled, None);
                    ti.set_text(value, cx);
                });
            } else {
                let entity = cx.new(|cx| {
                    TextInput::new(placeholder, multiline, theme, cx).with_submit_on_enter(false)
                });
                entity.update(cx, |ti, cx| {
                    ti.set_disabled(disabled, None);
                    if !value.is_empty() {
                        ti.set_text(value, cx);
                    }
                });
                let store_sub = self.store.clone();
                let bind_sub = binding.clone();
                cx.subscribe(&entity, move |_this, _, event, cx| {
                    if let TextInputEvent::Changed(text) = event {
                        store_sub.update(cx, |s, cx| {
                            apply_admin_field_edit(s, &bind_sub, text.clone());
                            cx.notify();
                        });
                    }
                })
                .detach();
                self.ws_admin_inputs.insert(key, entity);
            }
        }
    }

    fn ws_input(&self, key: &str) -> Option<Entity<TextInput>> {
        self.ws_admin_inputs.get(key).cloned()
    }

    /// Renders the complete `Workspaces` control-plane administration view.
    pub(super) fn render_workspaces_admin(
        &self,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (
            active_tab,
            ws_count,
            org_count,
            team_count,
            role,
            maintenance_reason,
            is_global_admin,
            has_managed_orgs,
            can_create_ws,
            can_create_org,
            can_create_team,
            has_any_manage,
            busy,
            loading,
            global_error,
        ) = {
            let s = self.store.read(cx);
            let in_maint = s.maintenance_reason.is_some();
            (
                s.workspace_admin.active_tab,
                s.workspace_admin.workspaces.len(),
                s.workspace_admin.organizations.len(),
                s.workspace_admin.teams.len(),
                s.connected_role,
                s.maintenance_reason.clone(),
                s.workspace_admin
                    .is_unscoped_global_admin(s.connected_role, in_maint),
                !s.workspace_admin.managed_organization_ids.is_empty(),
                s.workspace_admin
                    .can_create_workspace(s.connected_role, in_maint),
                s.workspace_admin
                    .can_create_organization(s.connected_role, in_maint),
                s.workspace_admin
                    .can_create_team(s.connected_role, in_maint),
                s.workspace_admin
                    .has_any_management_scope(s.connected_role, in_maint),
                s.workspace_admin.saving || s.workspace_admin.removing,
                s.workspace_admin.loading,
                s.workspace_admin.error.clone(),
            )
        };

        let subtab_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(theme.space(Space::Sm))
            .px(theme.space(Space::Lg))
            .py(theme.space(Space::Sm))
            .border_b_1()
            .border_color(theme.border_subtle())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(Space::Sm))
                    .children(WorkspaceAdminTab::ALL.into_iter().map(|tab| {
                        let count = match tab {
                            WorkspaceAdminTab::Workspaces => ws_count,
                            WorkspaceAdminTab::Organizations => org_count,
                            WorkspaceAdminTab::Teams => team_count,
                        };
                        let active = tab == active_tab;
                        div()
                            .id(SharedString::from(format!("ws-admin-tab-{}", tab.slug())))
                            .cursor_pointer()
                            .px(theme.space(Space::Sm))
                            .py(theme.space(Space::Xs))
                            .rounded(theme.radius(RadiusStep::Xs))
                            .bg(if active {
                                theme.control_selected()
                            } else {
                                theme.surface_subtle()
                            })
                            .border_1()
                            .border_color(if active {
                                theme.control_selected_border()
                            } else {
                                theme.border_subtle()
                            })
                            .text_size(theme.scaled(12.0))
                            .text_color(theme.ink_primary())
                            .child(SharedString::from(format!("{} ({count})", tab.label())))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.disarm_destructive();
                                this.store.update(cx, |s, cx| {
                                    s.workspace_admin.active_tab = tab;
                                    s.workspace_admin.error = None;
                                    cx.notify();
                                });
                            }))
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(Space::Sm))
                    .child(scope_pill(
                        if crate::workspace::is_read_only_role(role) {
                            "Read-only role"
                        } else if is_global_admin {
                            "Server admin"
                        } else if has_managed_orgs {
                            "Org owner"
                        } else if has_any_manage {
                            "Workspace admin"
                        } else {
                            "Scoped member"
                        },
                        theme,
                    ))
                    .when(
                        maintenance_reason.is_none()
                            && active_tab == WorkspaceAdminTab::Workspaces
                            && can_create_ws,
                        |row| {
                            row.child(primary_btn(
                                "ws-admin-new-workspace",
                                "+ New workspace",
                                !busy,
                                theme,
                                cx.listener(|this, _, window, cx| {
                                    let (epoch, should_refresh_access) =
                                        this.store.update(cx, |s, cx| {
                                            let in_maint = s.maintenance_reason.is_some();
                                            let default_org =
                                                if s.workspace_admin.is_unscoped_global_admin(
                                                    s.connected_role,
                                                    in_maint,
                                                ) {
                                                    None
                                                } else {
                                                    s.workspace_admin
                                                        .managed_organization_ids
                                                        .first()
                                                        .cloned()
                                                };
                                            let ep = s.workspace_admin.allocate_draft_epoch();
                                            s.workspace_admin.workspace_draft = Some(
                                                WorkspaceEditorDraft::new_draft(default_org, ep),
                                            );
                                            s.workspace_admin.error = None;
                                            cx.notify();
                                            (
                                                ep,
                                                s.workspace_picker.items.is_empty()
                                                    && s.workspace_admin.organizations.is_empty()
                                                    && !s.active_daemon.is_preview,
                                            )
                                        });
                                    this.sync_workspace_admin_inputs(cx);
                                    if should_refresh_access {
                                        this.connection.update(cx, |c, cx| {
                                            c.refresh_workspace_access_state(cx)
                                        });
                                    }
                                    if let Some(inp) = this.ws_input(&format!("ws:{epoch}:name")) {
                                        inp.focus_handle(cx).focus(window, cx);
                                    }
                                }),
                            ))
                        },
                    )
                    .when(
                        maintenance_reason.is_none()
                            && active_tab == WorkspaceAdminTab::Organizations
                            && can_create_org,
                        |row| {
                            row.child(primary_btn(
                                "ws-admin-new-org",
                                "+ New organization",
                                !busy,
                                theme,
                                cx.listener(|this, _, window, cx| {
                                    let (epoch, should_refresh_access) =
                                        this.store.update(cx, |s, cx| {
                                            let ep = s.workspace_admin.allocate_draft_epoch();
                                            s.workspace_admin.org_draft =
                                                Some(OrganizationEditorDraft::new_draft(ep));
                                            s.workspace_admin.error = None;
                                            cx.notify();
                                            (
                                                ep,
                                                s.workspace_picker.items.is_empty()
                                                    && s.workspace_admin.organizations.is_empty()
                                                    && !s.active_daemon.is_preview,
                                            )
                                        });
                                    this.sync_workspace_admin_inputs(cx);
                                    if should_refresh_access {
                                        this.connection.update(cx, |c, cx| {
                                            c.refresh_workspace_access_state(cx)
                                        });
                                    }
                                    if let Some(inp) = this.ws_input(&format!("org:{epoch}:name")) {
                                        inp.focus_handle(cx).focus(window, cx);
                                    }
                                }),
                            ))
                        },
                    )
                    .when(
                        maintenance_reason.is_none()
                            && active_tab == WorkspaceAdminTab::Teams
                            && can_create_team,
                        |row| {
                            row.child(primary_btn(
                                "ws-admin-new-team",
                                "+ New team",
                                !busy,
                                theme,
                                cx.listener(|this, _, window, cx| {
                                    let epoch = this.store.update(cx, |s, cx| {
                                        let ep = s.workspace_admin.allocate_draft_epoch();
                                        let in_maint = s.maintenance_reason.is_some();
                                        let default_org = s
                                            .workspace_admin
                                            .manageable_organizations(s.connected_role, in_maint)
                                            .first()
                                            .map(|o| o.id.clone());
                                        s.workspace_admin.team_draft =
                                            Some(TeamEditorDraft::new_draft(default_org, ep));
                                        s.workspace_admin.error = None;
                                        cx.notify();
                                        ep
                                    });
                                    this.sync_workspace_admin_inputs(cx);
                                    if let Some(inp) = this.ws_input(&format!("team:{epoch}:name"))
                                    {
                                        inp.focus_handle(cx).focus(window, cx);
                                    }
                                }),
                            ))
                        },
                    ),
            );

        if let Some(reason) = maintenance_reason {
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .child(subtab_bar)
                .child(
                    div()
                        .flex_1()
                        .p(theme.space(Space::Lg))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .max_w(theme.scaled(520.0))
                                .p(theme.space(Space::Lg))
                                .rounded(theme.radius(RadiusStep::Sm))
                                .bg(theme.surface_raised())
                                .border_1()
                                .border_color(theme.tone_warning_fg())
                                .flex()
                                .flex_col()
                                .gap(theme.space(Space::Sm))
                                .child(
                                    div()
                                        .text_size(theme.scaled(13.0))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.tone_warning_fg())
                                        .child("Workspace administration paused during Maintenance Mode"),
                                )
                                .child(
                                    div()
                                        .text_size(theme.scaled(12.0))
                                        .text_color(theme.ink_body())
                                        .child(SharedString::from(reason)),
                                )
                                .child(div().flex().flex_row().child(primary_btn(
                                    "ws-admin-open-migrations",
                                    "Open Migrations",
                                    true,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.jump_to_factory_section(
                                            FactorySection::Migrations,
                                            cx,
                                        );
                                    }),
                                ))),
                        ),
                )
                .into_any_element();
        }

        let mut scroll = div()
            .id("ws-admin-scroll")
            .flex_1()
            .overflow_y_scroll()
            .p(theme.space(Space::Lg))
            .flex()
            .flex_col()
            .gap(theme.space(Space::Md));

        if loading {
            scroll = scroll.child(caption(
                "Syncing organizations, teams, and workspaces...",
                theme,
            ));
        }
        if let Some(err) = global_error {
            scroll = scroll.child(error_banner(err, theme));
        }

        let content: gpui::AnyElement = match active_tab {
            WorkspaceAdminTab::Workspaces => self.render_workspaces_tab(theme, cx),
            WorkspaceAdminTab::Organizations => self.render_organizations_tab(theme, cx),
            WorkspaceAdminTab::Teams => self.render_teams_tab(theme, cx),
        };
        scroll = scroll.child(content);

        div()
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(subtab_bar)
            .child(scroll)
            .into_any_element()
    }

    fn render_workspaces_tab(
        &self,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (
            workspaces,
            selected_ws,
            selected_proj,
            draft_opt,
            orgs,
            teams,
            projects,
            knowledge_sources,
            ws_workflows,
            creation_notice,
            is_global_admin,
            managed_orgs,
            role,
            in_maint,
            busy,
            ws_error,
        ) = {
            let s = self.store.read(cx);
            let in_maint = s.maintenance_reason.is_some();
            (
                s.workspace_admin.workspaces.clone(),
                s.workspace_picker.selected.clone(),
                s.workspace_picker.project.clone(),
                s.workspace_admin.workspace_draft.clone(),
                s.workspace_admin.organizations.clone(),
                s.workspace_admin.teams.clone(),
                s.projects.clone(),
                s.knowledge_sources.clone(),
                s.workspace_admin.workspace_workflows.clone(),
                s.catalog_creation_notice(),
                s.workspace_admin
                    .is_unscoped_global_admin(s.connected_role, in_maint),
                s.workspace_admin
                    .manageable_organizations(s.connected_role, in_maint)
                    .into_iter()
                    .cloned()
                    .collect::<Vec<_>>(),
                s.connected_role,
                in_maint,
                s.workspace_admin.saving || s.workspace_admin.removing,
                s.workspace_admin.workspaces_error.clone(),
            )
        };

        let mut col = div().flex().flex_col().gap(theme.space(Space::Md));

        if let Some(err) = ws_error {
            col = col.child(error_banner(err, theme));
        }

        if let Some(draft) = draft_opt {
            col = col.child(self.render_workspace_editor_card(
                &draft,
                &workspaces,
                &orgs,
                &managed_orgs,
                is_global_admin,
                &teams,
                &projects,
                &knowledge_sources,
                &ws_workflows,
                creation_notice,
                busy,
                theme,
                cx,
            ));
        }

        if workspaces.is_empty() {
            col = col.child(
                div()
                    .p(theme.space(Space::Md))
                    .rounded(theme.radius(RadiusStep::Sm))
                    .bg(theme.surface_raised())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .text_size(theme.scaled(12.5))
                    .text_color(theme.ink_muted())
                    .child("No workspaces are configured yet. Create a workspace to group projects, grants, channels, operations, and automations."),
            );
            return col.into_any_element();
        }

        for ws in workspaces {
            let ws_id = ws.id.clone();
            let ws_for_edit = ws.clone();
            let ws_rev = ws.revision;
            let is_selected = selected_ws.as_deref() == Some(ws_id.as_str());
            let (can_manage, can_configure, scope_label) = {
                let s = self.store.read(cx);
                (
                    s.workspace_admin.can_manage_workspace(&ws, role, in_maint),
                    s.workspace_admin
                        .can_configure_workspace(&ws, role, in_maint),
                    s.workspace_admin.workspace_scope_label(&ws, role),
                )
            };
            let remove_action = PendingDestructiveAction::RemoveWorkspace {
                id: ws_id.clone(),
                revision: ws_rev,
            };

            let mut card = div()
                .p(theme.space(Space::Md))
                .rounded(theme.radius(RadiusStep::Sm))
                .bg(theme.surface_raised())
                .border_1()
                .border_color(if is_selected {
                    theme.control_selected_border()
                } else {
                    theme.border_subtle()
                })
                .flex()
                .flex_col()
                .gap(theme.space(Space::Sm));

            let mut header_meta = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(theme.space(Space::Xs))
                .child(
                    div()
                        .text_size(theme.scaled(13.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink_primary())
                        .child(SharedString::from(ws.name.clone())),
                )
                .child(mono_pill(
                    &format!("{} · rev {}", ws.id, ws.revision),
                    theme,
                ))
                .child(scope_pill(&scope_label, theme));

            if let Some(ref org_id) = ws.organization {
                header_meta = header_meta.child(mono_pill(&format!("org:{org_id}"), theme));
            }

            let ws_id_use = ws_id.clone();
            let ws_id_wf = ws_id.clone();
            let mut actions = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(theme.space(Space::Xs))
                .child(small_btn(
                    &format!("ws-card-select-{ws_id}"),
                    if is_selected { "Active" } else { "Select" },
                    !busy,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.connection.update(cx, |c, cx| {
                            c.select_workspace(Some(ws_id_use.clone()), None, cx)
                        });
                    }),
                ));

            if can_manage {
                let edit_label = if can_configure {
                    "Edit"
                } else {
                    "Edit members & channels"
                };
                actions = actions.child(small_btn(
                    &format!("ws-card-edit-{ws_id}"),
                    edit_label,
                    !busy,
                    theme,
                    cx.listener(move |this, _, window, cx| {
                        let epoch = this.store.update(cx, |s, cx| {
                            let ep = s.workspace_admin.allocate_draft_epoch();
                            s.workspace_admin.workspace_draft =
                                Some(WorkspaceEditorDraft::edit_existing(
                                    ws_for_edit.clone(),
                                    can_configure,
                                    ep,
                                ));
                            s.workspace_admin.error = None;
                            cx.notify();
                            ep
                        });
                        this.sync_workspace_admin_inputs(cx);
                        this.connection.update(cx, |c, cx| {
                            c.load_workspace_workflows(ws_id_wf.clone(), cx);
                        });
                        if can_configure {
                            if let Some(inp) = this.ws_input(&format!("ws:{epoch}:name")) {
                                inp.focus_handle(cx).focus(window, cx);
                            }
                        }
                    }),
                ));
            }
            if can_configure {
                actions = self.append_destructive_button(
                    actions,
                    &format!("ws-card-remove-{ws_id}"),
                    "Remove",
                    "Confirm Remove",
                    remove_action,
                    !busy,
                    theme,
                    cx,
                );
            }

            card = card.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(theme.space(Space::Sm))
                    .child(header_meta)
                    .child(actions),
            );

            // Project pills (clickable to target project directly)
            let mut proj_row = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(theme.space(Space::Xs))
                .child(caption("Projects:", theme));
            for proj in &ws.projects {
                let p_active = is_selected && selected_proj.as_deref() == Some(proj.as_str());
                let ws_sel = ws_id.clone();
                let p_sel = proj.clone();
                let access_suffix = effective_project_access(&ws, proj)
                    .map(|a| format!(" ({})", format_access(a).to_ascii_lowercase()))
                    .unwrap_or_default();
                proj_row = proj_row.child(
                    small_btn(
                        &format!("ws-card-proj-{ws_id}-{proj}"),
                        &format!("{proj}{access_suffix}"),
                        !busy,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.connection.update(cx, |c, cx| {
                                c.select_workspace(Some(ws_sel.clone()), Some(p_sel.clone()), cx)
                            });
                        }),
                    )
                    .when(p_active, |el| {
                        el.bg(theme.control_selected())
                            .border_color(theme.control_selected_border())
                    }),
                );
            }
            card = card.child(proj_row);

            // Summary metrics row
            let mut meta_parts = vec![
                format!("{} grants", ws.members.len()),
                format!("{} channels", ws.channels.len()),
                format!("{} knowledge", ws.knowledge.len()),
                format!("{} operations", ws.operations.len()),
                format!("{} automations", ws.automations.len()),
            ];
            if !ws.administrators.is_empty() {
                meta_parts.push(format!("admins: {}", ws.administrators.join(", ")));
            }
            if !ws.available_operations.is_empty() {
                meta_parts.push(format!(
                    "available ops: {}",
                    ws.available_operations.join(", ")
                ));
            }
            card = card.child(caption(meta_parts.join("  ·  "), theme));

            col = col.child(card);
        }

        col.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_workspace_editor_card(
        &self,
        draft: &WorkspaceEditorDraft,
        catalog: &[Workspace],
        orgs: &[Organization],
        managed_orgs: &[Organization],
        is_global_admin: bool,
        teams: &[Team],
        projects: &[crate::workspace::ProjectEntry],
        knowledge_sources: &[yunta_domain::knowledge::KnowledgeSourceSpec],
        ws_workflows: &std::collections::BTreeMap<String, Vec<WorkspaceWorkflowEntry>>,
        creation_notice: crate::workspace::WorkspaceCreationNotice,
        busy: bool,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = format!("ws:{}", draft.draft_epoch);
        let mut card = div()
            .p(theme.space(Space::Md))
            .rounded(theme.radius(RadiusStep::Sm))
            .bg(theme.surface_raised())
            .border_1()
            .border_color(theme.control_selected_border())
            .flex()
            .flex_col()
            .gap(theme.space(Space::Md));

        let title = if draft.is_new {
            "NEW WORKSPACE"
        } else if draft.members_and_channels_only {
            "EDIT WORKSPACE MEMBERS & CHANNELS"
        } else {
            "EDIT WORKSPACE"
        };
        card = card.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(section_label(title, theme))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(theme.space(Space::Xs))
                        .child(
                            small_btn(
                                "ws-editor-mode-form",
                                "Form",
                                !busy,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        let others = s.workspace_admin.workspaces.clone();
                                        let orgs = s.workspace_admin.organizations.clone();
                                        let teams = s.workspace_admin.teams.clone();
                                        let validate_dir =
                                            s.workspace_admin.organizations_supported
                                                && s.workspace_admin.teams_supported;
                                        if let Some(d) = s.workspace_admin.workspace_draft.as_mut()
                                        {
                                            if d.mode == AdminEditorMode::Json {
                                                let dir_check =
                                                    validate_dir && !d.members_and_channels_only;
                                                match d.parse_json_into_record(
                                                    &others, &orgs, &teams, dir_check,
                                                ) {
                                                    Ok(_) => {
                                                        d.mode = AdminEditorMode::Form;
                                                        d.json_error = None;
                                                    }
                                                    Err(err) => {
                                                        d.json_error = Some(err);
                                                    }
                                                }
                                            }
                                            cx.notify();
                                        }
                                    });
                                    this.sync_workspace_admin_inputs(cx);
                                }),
                            )
                            .when(
                                draft.mode == AdminEditorMode::Form,
                                |el| {
                                    el.bg(theme.control_selected())
                                        .border_color(theme.control_selected_border())
                                },
                            ),
                        )
                        .child(
                            small_btn(
                                "ws-editor-mode-json",
                                "Advanced JSON",
                                !busy,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        if let Some(d) = s.workspace_admin.workspace_draft.as_mut()
                                        {
                                            d.sync_json_from_record();
                                            d.mode = AdminEditorMode::Json;
                                            cx.notify();
                                        }
                                    });
                                    this.sync_workspace_admin_inputs(cx);
                                }),
                            )
                            .when(
                                draft.mode == AdminEditorMode::Json,
                                |el| {
                                    el.bg(theme.control_selected())
                                        .border_color(theme.control_selected_border())
                                },
                            ),
                        ),
                ),
        );

        // Preserve first-workspace warning banner!
        if draft.is_new {
            if let Some(warning) = creation_notice.warning_banner() {
                card = card.child(warning_banner(warning, theme));
            }
            card = card.child(caption(creation_notice.creation_hint(), theme));
        }

        if let Some(ref conflict) = draft.conflict_notice {
            card = card.child(
                div()
                    .p(theme.space(Space::Sm))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .bg(theme.tone_warning_bg())
                    .border_1()
                    .border_color(theme.tone_warning_fg())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(theme.space(Space::Sm))
                    .child(
                        div()
                            .text_size(theme.type_px(TypeRole::Caption))
                            .text_color(theme.tone_warning_fg())
                            .child(SharedString::from(conflict.clone())),
                    )
                    .child(small_btn(
                        "ws-editor-reload-conflict",
                        "Reload latest",
                        !busy,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                if let Some(id) = s
                                    .workspace_admin
                                    .workspace_draft
                                    .as_ref()
                                    .filter(|d| !d.is_new)
                                    .map(|d| d.record.id.clone())
                                {
                                    if let Some(latest) = s
                                        .workspace_admin
                                        .workspaces
                                        .iter()
                                        .find(|w| w.id == id)
                                        .cloned()
                                    {
                                        let can_cfg = s.workspace_admin.can_configure_workspace(
                                            &latest,
                                            s.connected_role,
                                            s.maintenance_reason.is_some(),
                                        );
                                        let ep = s.workspace_admin.allocate_draft_epoch();
                                        s.workspace_admin.workspace_draft =
                                            Some(WorkspaceEditorDraft::edit_existing(
                                                latest, can_cfg, ep,
                                            ));
                                    }
                                }
                                cx.notify();
                            });
                            this.sync_workspace_admin_inputs(cx);
                        }),
                    )),
            );
        }

        if draft.mode == AdminEditorMode::Json {
            card = card.child(caption(
                "Edit the complete workspace JSON directly. Validation runs before switching back to Form or saving.",
                theme,
            ));
            if let Some(inp) = self.ws_input(&format!("{p}:json")) {
                card = card.child(inp);
            }
            card = card.child(render_json_preview(&draft.json_source, theme));
            if let Some(ref err) = draft.json_error {
                card = card.child(error_banner(err.clone(), theme));
            }
        } else {
            if draft.members_and_channels_only {
                card = card
                    .child(caption(
                        "Delegated workspace administrator: you can edit project access grants (members) and Slack channels only. You cannot elevate your own project access or change workspace structure.",
                        theme,
                    ))
                    .child(caption(
                        format!(
                            "Workspace: {} ({})  ·  Organization: {}  ·  Projects: {}",
                            draft.record.name,
                            draft.record.id,
                            draft.record.organization.as_deref().unwrap_or("none"),
                            draft.record.projects.join(", ")
                        ),
                        theme,
                    ));
            } else {
                // 1. Identity (Name, ID, Organization)
                let mut id_row = div().flex().flex_row().gap(theme.space(Space::Sm));
                if let Some(inp) = self.ws_input(&format!("{p}:name")) {
                    id_row = id_row.child(labeled_field("Name", inp, theme));
                }
                if let Some(inp) = self.ws_input(&format!("{p}:id")) {
                    id_row = id_row.child(labeled_field("Workspace ID", inp, theme));
                }
                card = card.child(id_row);

                // Organization selector (org owners may only choose among their managed orgs; existing org binding is immutable)
                let selectable_orgs: &[Organization] =
                    if is_global_admin { orgs } else { managed_orgs };
                if !selectable_orgs.is_empty() || draft.record.organization.is_some() {
                    let org_locked = !draft.is_new && draft.record.organization.is_some();
                    let mut org_choices = div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(theme.space(Space::Xs))
                        .child(section_label("ORGANIZATION", theme));
                    if is_global_admin && !org_locked {
                        org_choices = org_choices.child(
                            small_btn(
                                "ws-draft-org-none",
                                "None",
                                !busy,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        if let Some(d) = s.workspace_admin.workspace_draft.as_mut()
                                        {
                                            d.record.organization = None;
                                            cx.notify();
                                        }
                                    });
                                }),
                            )
                            .when(
                                draft.record.organization.is_none(),
                                |el| {
                                    el.bg(theme.control_selected())
                                        .border_color(theme.control_selected_border())
                                },
                            ),
                        );
                    }
                    for org in selectable_orgs {
                        let oid = org.id.clone();
                        let active = draft.record.organization.as_deref() == Some(oid.as_str());
                        org_choices = org_choices.child(
                            small_btn(
                                &format!("ws-draft-org-{oid}"),
                                &org.name,
                                !busy && !org_locked,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        if let Some(d) = s.workspace_admin.workspace_draft.as_mut()
                                        {
                                            d.record.organization = Some(oid.clone());
                                            cx.notify();
                                        }
                                    });
                                }),
                            )
                            .when(active, |el| {
                                el.bg(theme.control_selected())
                                    .border_color(theme.control_selected_border())
                            }),
                        );
                    }
                    card = card.child(org_choices);
                }

                // 2. Projects (when bound to an org, limit choices to that org's projects)
                let mut project_ids: Vec<String> =
                    if let Some(org_id) = draft.record.organization.as_deref() {
                        orgs.iter()
                            .find(|o| o.id == org_id)
                            .map(|o| o.projects.clone())
                            .unwrap_or_else(|| projects.iter().map(|pr| pr.name.clone()).collect())
                    } else {
                        projects.iter().map(|pr| pr.name.clone()).collect()
                    };
                for existing in &draft.record.projects {
                    if !project_ids.contains(existing) {
                        project_ids.push(existing.clone());
                    }
                }
                let mut proj_section =
                    div()
                        .flex()
                        .flex_col()
                        .gap(theme.space(Space::Xs))
                        .child(section_label(
                            &format!("PROJECTS ({} SELECTED)", draft.record.projects.len()),
                            theme,
                        ));
                let mut proj_chips = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(theme.space(Space::Xs));
                if project_ids.is_empty() {
                    proj_chips = proj_chips.child(caption(
                    "Register a project first (drop a folder in the left dock or run yunta project add).",
                    theme,
                ));
                }
                for pid in project_ids {
                    let selected = draft.record.projects.contains(&pid);
                    let label = if selected {
                        format!("✓ {pid}")
                    } else {
                        pid.clone()
                    };
                    let pid_click = pid.clone();
                    proj_chips = proj_chips.child(
                        small_btn(
                            &format!("ws-draft-proj-{pid}"),
                            &label,
                            !busy,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.store.update(cx, |s, cx| {
                                    if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                                        if d.record.projects.contains(&pid_click) {
                                            d.record.projects.retain(|x| x != &pid_click);
                                        } else {
                                            d.record.projects.push(pid_click.clone());
                                        }
                                        cx.notify();
                                    }
                                });
                            }),
                        )
                        .when(selected, |el| {
                            el.bg(theme.control_selected())
                                .border_color(theme.control_selected_border())
                        }),
                    );
                }
                proj_section = proj_section.child(proj_chips);
                card = card.child(proj_section);

                // 3. Delegated Administrators
                let mut admins_section =
                    div()
                        .flex()
                        .flex_col()
                        .gap(theme.space(Space::Xs))
                        .child(section_label(
                            &format!(
                                "DELEGATED ADMINISTRATORS ({})",
                                draft.record.administrators.len()
                            ),
                            theme,
                        ));
                if !draft.record.administrators.is_empty() {
                    let mut chips = div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(theme.space(Space::Xs));
                    for admin_subj in &draft.record.administrators {
                        let s_rm = admin_subj.clone();
                        chips = chips.child(small_btn(
                            &format!("ws-draft-rm-admin-{admin_subj}"),
                            &format!("{admin_subj} ×"),
                            !busy,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.store.update(cx, |s, cx| {
                                    if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                                        d.record.administrators.retain(|a| a != &s_rm);
                                        cx.notify();
                                    }
                                });
                            }),
                        ));
                    }
                    admins_section = admins_section.child(chips);
                }
                let mut add_admin_row = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(Space::Xs));
                if let Some(inp) = self.ws_input(&format!("{p}:admin")) {
                    add_admin_row = add_admin_row.child(div().flex_1().child(inp));
                }
                add_admin_row = add_admin_row.child(small_btn(
                    "ws-draft-add-admin",
                    "+ Add admin",
                    !busy && !draft.pending_admin.trim().is_empty(),
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.store.update(cx, |s, cx| {
                            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                                let next = d.pending_admin.trim().to_string();
                                if !next.is_empty() && !d.record.administrators.contains(&next) {
                                    d.record.administrators.push(next);
                                }
                                d.pending_admin.clear();
                                cx.notify();
                            }
                        });
                    }),
                ));
                admins_section = admins_section.child(add_admin_row);
                card = card.child(admins_section);
            }

            // 4. Members, Groups, and Team Access Grants
            let mut members_section = div()
                .flex()
                .flex_col()
                .gap(theme.space(Space::Xs))
                .child(section_label(
                    &format!("PROJECT ACCESS GRANTS ({})", draft.record.members.len()),
                    theme,
                ))
                .child(caption(
                    "Grant read, run, or approve access to a user ID, group:<id>, or team:<id>.",
                    theme,
                ));

            let org_teams: Vec<&Team> = teams
                .iter()
                .filter(|t| {
                    draft
                        .record
                        .organization
                        .as_deref()
                        .is_some_and(|oid| t.organization == oid)
                })
                .collect();
            if !org_teams.is_empty() {
                let mut team_quick = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(theme.space(Space::Xs))
                    .child(caption("Quick-grant team:", theme));
                for team in org_teams {
                    let subj = format!("team:{}", team.id);
                    let default_proj = team
                        .projects
                        .iter()
                        .find(|tp| draft.record.projects.contains(tp))
                        .or_else(|| draft.record.projects.first())
                        .cloned()
                        .unwrap_or_default();
                    team_quick = team_quick.child(small_btn(
                        &format!("ws-draft-quick-team-{}", team.id),
                        &format!("+ team:{}", team.id),
                        !busy,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                                    d.record.members.push(Member {
                                        subject: subj.clone(),
                                        slack_user_id: None,
                                        project: default_proj.clone(),
                                        access: Access::Run,
                                    });
                                    cx.notify();
                                }
                            });
                            this.sync_workspace_admin_inputs(cx);
                        }),
                    ));
                }
                members_section = members_section.child(team_quick);
            }

            let ws_projects_for_rows = draft.record.projects.clone();
            for (idx, member) in draft.record.members.iter().enumerate() {
                let mut row = div()
                    .p(theme.space(Space::Xs))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .bg(theme.surface_base())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(theme.space(Space::Xs));
                if let Some(inp) = self.ws_input(&format!("{p}:member:{idx}:subject")) {
                    row = row.child(div().flex_1().min_w(theme.scaled(160.0)).child(inp));
                }
                if let Some(inp) = self.ws_input(&format!("{p}:member:{idx}:slack")) {
                    row = row.child(div().w(theme.scaled(140.0)).child(inp));
                }
                let proj_label = if member.project.is_empty() {
                    "Project: choose".to_string()
                } else {
                    format!("Project: {}", member.project)
                };
                let next_proj = next_cycle_option(&ws_projects_for_rows, &member.project, false);
                row = row
                    .child(small_btn(
                        &format!("ws-draft-member-proj-{idx}"),
                        &proj_label,
                        !busy && !ws_projects_for_rows.is_empty(),
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                                    if let Some(m) = d.record.members.get_mut(idx) {
                                        m.project = next_proj.clone();
                                    }
                                    cx.notify();
                                }
                            });
                        }),
                    ))
                    .child(small_btn(
                        &format!("ws-draft-member-access-{idx}"),
                        &format!("Access: {}", format_access(member.access)),
                        !busy,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                                    if let Some(m) = d.record.members.get_mut(idx) {
                                        m.access = cycle_access(m.access);
                                    }
                                    cx.notify();
                                }
                            });
                        }),
                    ))
                    .child(small_btn(
                        &format!("ws-draft-member-rm-{idx}"),
                        "×",
                        !busy,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                                    if idx < d.record.members.len() {
                                        d.record.members.remove(idx);
                                    }
                                    cx.notify();
                                }
                            });
                            this.sync_workspace_admin_inputs(cx);
                        }),
                    ));
                members_section = members_section.child(row);
            }
            let first_proj = draft.record.projects.first().cloned().unwrap_or_default();
            members_section = members_section.child(div().flex().flex_row().child(small_btn(
                "ws-draft-add-member",
                "+ Add grant",
                !busy,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.store.update(cx, |s, cx| {
                        if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                            d.record.members.push(Member {
                                subject: String::new(),
                                slack_user_id: None,
                                project: first_proj.clone(),
                                access: Access::Run,
                            });
                            cx.notify();
                        }
                    });
                    this.sync_workspace_admin_inputs(cx);
                }),
            )));
            card = card.child(members_section);

            // 5. Knowledge Sources (hidden for delegated members/channels-only admins)
            if !draft.members_and_channels_only {
                let mut k_section =
                    div()
                        .flex()
                        .flex_col()
                        .gap(theme.space(Space::Xs))
                        .child(section_label(
                            &format!("KNOWLEDGE SOURCES ({})", draft.record.knowledge.len()),
                            theme,
                        ));
                let mut all_sources: Vec<String> = knowledge_sources
                    .iter()
                    .map(|src| src.source_id.clone())
                    .collect();
                for existing in &draft.record.knowledge {
                    if !all_sources.contains(existing) {
                        all_sources.push(existing.clone());
                    }
                }
                if !all_sources.is_empty() {
                    let mut k_chips = div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(theme.space(Space::Xs));
                    for sid in all_sources {
                        let selected = draft.record.knowledge.contains(&sid);
                        let label = if selected {
                            format!("✓ {sid}")
                        } else {
                            sid.clone()
                        };
                        let sid_click = sid.clone();
                        k_chips = k_chips.child(
                            small_btn(
                                &format!("ws-draft-knowledge-{sid}"),
                                &label,
                                !busy,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        if let Some(d) = s.workspace_admin.workspace_draft.as_mut()
                                        {
                                            if d.record.knowledge.contains(&sid_click) {
                                                d.record.knowledge.retain(|k| k != &sid_click);
                                            } else {
                                                d.record.knowledge.push(sid_click.clone());
                                            }
                                            cx.notify();
                                        }
                                    });
                                }),
                            )
                            .when(selected, |el| {
                                el.bg(theme.control_selected())
                                    .border_color(theme.control_selected_border())
                            }),
                        );
                    }
                    k_section = k_section.child(k_chips);
                }
                let mut add_k_row = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(Space::Xs));
                if let Some(inp) = self.ws_input(&format!("{p}:knowledge")) {
                    add_k_row = add_k_row.child(div().flex_1().child(inp));
                }
                add_k_row = add_k_row.child(small_btn(
                    "ws-draft-add-knowledge",
                    "+ Add source",
                    !busy && !draft.pending_knowledge.trim().is_empty(),
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.store.update(cx, |s, cx| {
                            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                                let next = d.pending_knowledge.trim().to_string();
                                if !next.is_empty() && !d.record.knowledge.contains(&next) {
                                    d.record.knowledge.push(next);
                                }
                                d.pending_knowledge.clear();
                                cx.notify();
                            }
                        });
                    }),
                ));
                k_section = k_section.child(add_k_row);
                card = card.child(k_section);
            }

            // 6. Slack Channels
            let mut ch_section =
                div()
                    .flex()
                    .flex_col()
                    .gap(theme.space(Space::Xs))
                    .child(section_label(
                        &format!("SLACK CHANNELS ({})", draft.record.channels.len()),
                        theme,
                    ));
            for (idx, ch) in draft.record.channels.iter().enumerate() {
                let mut row = div()
                    .p(theme.space(Space::Xs))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .bg(theme.surface_base())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(theme.space(Space::Xs));
                if let Some(inp) = self.ws_input(&format!("{p}:channel:{idx}:team")) {
                    row = row.child(div().w(theme.scaled(140.0)).child(inp));
                }
                if let Some(inp) = self.ws_input(&format!("{p}:channel:{idx}:id")) {
                    row = row.child(div().w(theme.scaled(140.0)).child(inp));
                }
                let cur_p = ch.project.as_deref().unwrap_or("");
                let next_p = next_cycle_option(&ws_projects_for_rows, cur_p, true);
                let proj_lbl = if cur_p.is_empty() {
                    "Project: ask when ambiguous".to_string()
                } else {
                    format!("Project: {cur_p}")
                };
                row = row
                    .child(small_btn(
                        &format!("ws-draft-channel-proj-{idx}"),
                        &proj_lbl,
                        !busy,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                                    if let Some(c) = d.record.channels.get_mut(idx) {
                                        c.project = (!next_p.is_empty()).then_some(next_p.clone());
                                    }
                                    cx.notify();
                                }
                            });
                        }),
                    ))
                    .child(small_btn(
                        &format!("ws-draft-channel-rm-{idx}"),
                        "×",
                        !busy,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                                    if idx < d.record.channels.len() {
                                        d.record.channels.remove(idx);
                                    }
                                    cx.notify();
                                }
                            });
                            this.sync_workspace_admin_inputs(cx);
                        }),
                    ));
                ch_section = ch_section.child(row);
            }
            ch_section = ch_section.child(div().flex().flex_row().child(small_btn(
                "ws-draft-add-channel",
                "+ Add channel",
                !busy,
                theme,
                cx.listener(|this, _, _, cx| {
                    this.store.update(cx, |s, cx| {
                        if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                            d.record.channels.push(Channel {
                                team_id: String::new(),
                                channel_id: String::new(),
                                project: None,
                            });
                            cx.notify();
                        }
                    });
                    this.sync_workspace_admin_inputs(cx);
                }),
            )));
            card = card.child(ch_section);

            // 7. Published Operations (with inputs & outputs; hidden for delegated members/channels-only admins)
            if !draft.members_and_channels_only {
                let consumer_candidates: Vec<String> = catalog
                    .iter()
                    .filter(|w| {
                        w.id != draft.record.id && w.organization == draft.record.organization
                    })
                    .map(|w| w.id.clone())
                    .collect();
                let discovered_wfs = ws_workflows
                    .get(&draft.record.id)
                    .cloned()
                    .unwrap_or_default();
                let mut op_section =
                    div()
                        .flex()
                        .flex_col()
                        .gap(theme.space(Space::Xs))
                        .child(section_label(
                            &format!("PUBLISHED OPERATIONS ({})", draft.record.operations.len()),
                            theme,
                        ));
                for (idx, op) in draft.record.operations.iter().enumerate() {
                    let mut op_box = div()
                        .p(theme.space(Space::Sm))
                        .rounded(theme.radius(RadiusStep::Xs))
                        .bg(theme.surface_base())
                        .border_1()
                        .border_color(theme.border_subtle())
                        .flex()
                        .flex_col()
                        .gap(theme.space(Space::Xs));

                    let mut top = div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(theme.space(Space::Xs));
                    if let Some(inp) = self.ws_input(&format!("{p}:op:{idx}:name")) {
                        top = top.child(div().flex_1().min_w(theme.scaled(140.0)).child(inp));
                    }
                    let next_p = next_cycle_option(&ws_projects_for_rows, &op.project, false);
                    let proj_lbl = if op.project.is_empty() {
                        "Project: choose".to_string()
                    } else {
                        format!("Project: {}", op.project)
                    };
                    top = top.child(small_btn(
                        &format!("ws-draft-op-proj-{idx}"),
                        &proj_lbl,
                        !busy && !ws_projects_for_rows.is_empty(),
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                                    if let Some(o) = d.record.operations.get_mut(idx) {
                                        o.project = next_p.clone();
                                    }
                                    cx.notify();
                                }
                            });
                        }),
                    ));
                    if let Some(inp) = self.ws_input(&format!("{p}:op:{idx}:workflow")) {
                        top = top.child(div().flex_1().min_w(theme.scaled(140.0)).child(inp));
                    }
                    top = top.child(small_btn(
                        &format!("ws-draft-op-rm-{idx}"),
                        "×",
                        !busy,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                                    if idx < d.record.operations.len() {
                                        d.record.operations.remove(idx);
                                    }
                                    cx.notify();
                                }
                            });
                            this.sync_workspace_admin_inputs(cx);
                        }),
                    ));
                    op_box = op_box.child(top);

                    // Quick-pick workflows from `workspace.workflows`
                    let matching_wfs: Vec<_> = discovered_wfs
                        .iter()
                        .filter(|w| op.project.is_empty() || w.project == op.project)
                        .collect();
                    if !matching_wfs.is_empty() {
                        let mut wf_row = div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(theme.space(Space::Xs))
                            .child(caption("Workflows:", theme));
                        for wf in matching_wfs {
                            let wf_name = wf.workflow.clone();
                            wf_row = wf_row.child(small_btn(
                                &format!("ws-draft-op-{idx}-wf-{}-{}", wf.project, wf.workflow),
                                &wf.workflow,
                                !busy,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        if let Some(d) = s.workspace_admin.workspace_draft.as_mut()
                                        {
                                            if let Some(o) = d.record.operations.get_mut(idx) {
                                                o.workflow = wf_name.clone();
                                            }
                                            cx.notify();
                                        }
                                    });
                                }),
                            ));
                        }
                        op_box = op_box.child(wf_row);
                    }

                    // Inputs & outputs
                    let mut io_row = div().flex().flex_row().gap(theme.space(Space::Xs));
                    if let Some(inp) = self.ws_input(&format!("{p}:op:{idx}:inputs")) {
                        io_row = io_row.child(div().flex_1().child(inp));
                    }
                    if let Some(inp) = self.ws_input(&format!("{p}:op:{idx}:outputs")) {
                        io_row = io_row.child(div().flex_1().child(inp));
                    }
                    op_box = op_box.child(io_row);

                    // Consumer workspaces
                    let mut cons_row = div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(theme.space(Space::Xs))
                        .child(caption("Consumers:", theme));
                    for cid in &consumer_candidates {
                        let selected = op.consumers.contains(cid);
                        let cid_click = cid.clone();
                        cons_row = cons_row.child(
                            small_btn(
                                &format!("ws-draft-op-{idx}-cons-{cid}"),
                                &if selected {
                                    format!("✓ {cid}")
                                } else {
                                    cid.clone()
                                },
                                !busy,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        if let Some(d) = s.workspace_admin.workspace_draft.as_mut()
                                        {
                                            if let Some(o) = d.record.operations.get_mut(idx) {
                                                if o.consumers.contains(&cid_click) {
                                                    o.consumers.retain(|c| c != &cid_click);
                                                } else {
                                                    o.consumers.push(cid_click.clone());
                                                }
                                            }
                                            cx.notify();
                                        }
                                    });
                                }),
                            )
                            .when(selected, |el| {
                                el.bg(theme.control_selected())
                                    .border_color(theme.control_selected_border())
                            }),
                        );
                    }
                    op_box = op_box.child(cons_row);
                    op_section = op_section.child(op_box);
                }
                if consumer_candidates.is_empty() {
                    op_section = op_section.child(caption(
                        "Create another workspace to publish operations for it.",
                        theme,
                    ));
                } else {
                    let first_proj_op = draft.record.projects.first().cloned().unwrap_or_default();
                    op_section = op_section.child(div().flex().flex_row().child(small_btn(
                        "ws-draft-add-op",
                        "+ Add operation",
                        !busy,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                                    d.record.operations.push(Operation {
                                        name: String::new(),
                                        project: first_proj_op.clone(),
                                        workflow: String::new(),
                                        consumers: Vec::new(),
                                        inputs: Vec::new(),
                                        outputs: Vec::new(),
                                    });
                                    cx.notify();
                                }
                            });
                            this.sync_workspace_admin_inputs(cx);
                        }),
                    )));
                }
                card = card.child(op_section);

                // 8. Automations
                let mut auto_section =
                    div()
                        .flex()
                        .flex_col()
                        .gap(theme.space(Space::Xs))
                        .child(section_label(
                            &format!("AUTOMATIONS ({})", draft.record.automations.len()),
                            theme,
                        ));
                for (idx, auto) in draft.record.automations.iter().enumerate() {
                    let mut row = div()
                        .p(theme.space(Space::Xs))
                        .rounded(theme.radius(RadiusStep::Xs))
                        .bg(theme.surface_base())
                        .border_1()
                        .border_color(theme.border_subtle())
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(theme.space(Space::Xs));
                    if let Some(inp) = self.ws_input(&format!("{p}:auto:{idx}:id")) {
                        row = row.child(div().w(theme.scaled(120.0)).child(inp));
                    }
                    row = row.child(small_btn(
                        &format!("ws-draft-auto-source-{idx}"),
                        &format!("Source: {}", auto.source.as_str()),
                        !busy,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                                    if let Some(a) = d.record.automations.get_mut(idx) {
                                        a.source = cycle_automation_source(a.source);
                                    }
                                    cx.notify();
                                }
                            });
                        }),
                    ));
                    if let Some(inp) = self.ws_input(&format!("{p}:auto:{idx}:pattern")) {
                        row = row.child(div().flex_1().min_w(theme.scaled(130.0)).child(inp));
                    }
                    let next_p = next_cycle_option(&ws_projects_for_rows, &auto.project, false);
                    let proj_lbl = if auto.project.is_empty() {
                        "Project: choose".to_string()
                    } else {
                        format!("Project: {}", auto.project)
                    };
                    row = row.child(small_btn(
                        &format!("ws-draft-auto-proj-{idx}"),
                        &proj_lbl,
                        !busy && !ws_projects_for_rows.is_empty(),
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                                    if let Some(a) = d.record.automations.get_mut(idx) {
                                        a.project = next_p.clone();
                                    }
                                    cx.notify();
                                }
                            });
                        }),
                    ));
                    if let Some(inp) = self.ws_input(&format!("{p}:auto:{idx}:workflow")) {
                        row = row.child(div().w(theme.scaled(130.0)).child(inp));
                    }
                    row = row
                        .child(
                            small_btn(
                                &format!("ws-draft-auto-enabled-{idx}"),
                                if auto.enabled { "Enabled" } else { "Disabled" },
                                !busy,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        if let Some(d) = s.workspace_admin.workspace_draft.as_mut()
                                        {
                                            if let Some(a) = d.record.automations.get_mut(idx) {
                                                a.enabled = !a.enabled;
                                            }
                                            cx.notify();
                                        }
                                    });
                                }),
                            )
                            .when(auto.enabled, |el| {
                                el.bg(theme.control_selected())
                                    .border_color(theme.control_selected_border())
                            }),
                        )
                        .child(small_btn(
                            &format!("ws-draft-auto-rm-{idx}"),
                            "×",
                            !busy,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.store.update(cx, |s, cx| {
                                    if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                                        if idx < d.record.automations.len() {
                                            d.record.automations.remove(idx);
                                        }
                                        cx.notify();
                                    }
                                });
                                this.sync_workspace_admin_inputs(cx);
                            }),
                        ));
                    auto_section = auto_section.child(row);
                }
                let first_proj_auto = draft.record.projects.first().cloned().unwrap_or_default();
                auto_section = auto_section.child(div().flex().flex_row().child(small_btn(
                    "ws-draft-add-auto",
                    "+ Add automation",
                    !busy,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.store.update(cx, |s, cx| {
                            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                                let idx = d.record.automations.len() + 1;
                                d.record.automations.push(AutomationRule {
                                    id: format!("auto-{idx}"),
                                    source: AutomationSource::Github,
                                    pattern: String::new(),
                                    project: first_proj_auto.clone(),
                                    workflow: String::new(),
                                    enabled: true,
                                    conditions: AutomationConditions::default(),
                                });
                                cx.notify();
                            }
                        });
                        this.sync_workspace_admin_inputs(cx);
                    }),
                )));
                card = card.child(auto_section);
            }
        }

        // Footer actions
        let mut footer = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(theme.space(Space::Sm))
            .child(primary_btn(
                "ws-editor-save",
                if busy {
                    "Saving..."
                } else if draft.is_new {
                    "Create workspace"
                } else {
                    "Save changes"
                },
                !busy,
                theme,
                cx.listener(|this, _, _, cx| {
                    this.connection
                        .update(cx, |c, cx| c.save_workspace_draft(cx));
                }),
            ))
            .child(small_btn(
                "ws-editor-cancel",
                "Cancel",
                !busy,
                theme,
                cx.listener(|this, _, _, cx| {
                    this.disarm_destructive();
                    this.store.update(cx, |s, cx| {
                        s.workspace_admin.workspace_draft = None;
                        s.workspace_admin.error = None;
                        cx.notify();
                    });
                }),
            ));

        if !draft.is_new && !draft.members_and_channels_only {
            footer = self.append_destructive_button(
                footer,
                "ws-editor-remove",
                "Remove workspace",
                "Confirm Remove",
                PendingDestructiveAction::RemoveWorkspace {
                    id: draft.record.id.clone(),
                    revision: draft.record.revision,
                },
                !busy,
                theme,
                cx,
            );
        }

        card.child(footer)
    }

    fn render_organizations_tab(
        &self,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (
            orgs,
            supported,
            org_err,
            draft_opt,
            projects,
            creation_notice,
            can_remove_org,
            can_edit_projects,
            role,
            in_maint,
            busy,
        ) = {
            let s = self.store.read(cx);
            let in_maint = s.maintenance_reason.is_some();
            (
                s.workspace_admin.organizations.clone(),
                s.workspace_admin.organizations_supported,
                s.workspace_admin.organizations_error.clone(),
                s.workspace_admin.org_draft.clone(),
                s.projects.clone(),
                s.catalog_creation_notice(),
                s.workspace_admin
                    .can_remove_organization(s.connected_role, in_maint),
                s.workspace_admin
                    .can_edit_organization_projects(s.connected_role, in_maint),
                s.connected_role,
                in_maint,
                s.workspace_admin.saving || s.workspace_admin.removing,
            )
        };

        let mut col = div().flex().flex_col().gap(theme.space(Space::Md));

        if !supported {
            col = col.child(caption(
                "This daemon does not expose organization.list yet. Connect to a server with organization management enabled.",
                theme,
            ));
        }
        if let Some(err) = org_err {
            col = col.child(error_banner(err, theme));
        }

        if let Some(draft) = draft_opt {
            col = col.child(self.render_org_editor_card(
                &draft,
                &projects,
                creation_notice,
                busy,
                theme,
                cx,
            ));
        }

        if orgs.is_empty() && supported {
            col = col.child(caption("No organizations configured.", theme));
        }

        for org in orgs {
            let oid = org.id.clone();
            let org_edit = org.clone();
            let rev = org.revision;
            let can_manage = self
                .store
                .read(cx)
                .workspace_admin
                .can_manage_organization(&org, role, in_maint);
            let mut row = div()
                .p(theme.space(Space::Md))
                .rounded(theme.radius(RadiusStep::Sm))
                .bg(theme.surface_raised())
                .border_1()
                .border_color(theme.border_subtle())
                .flex()
                .flex_col()
                .gap(theme.space(Space::Xs));

            let mut actions = div().flex().flex_row().gap(theme.space(Space::Xs));
            if can_manage {
                actions = actions.child(small_btn(
                    &format!("org-edit-{oid}"),
                    "Edit",
                    !busy,
                    theme,
                    cx.listener(move |this, _, window, cx| {
                        let epoch = this.store.update(cx, |s, cx| {
                            let ep = s.workspace_admin.allocate_draft_epoch();
                            s.workspace_admin.org_draft =
                                Some(OrganizationEditorDraft::edit_existing(
                                    org_edit.clone(),
                                    can_edit_projects,
                                    ep,
                                ));
                            s.workspace_admin.error = None;
                            cx.notify();
                            ep
                        });
                        this.sync_workspace_admin_inputs(cx);
                        if let Some(inp) = this.ws_input(&format!("org:{epoch}:name")) {
                            inp.focus_handle(cx).focus(window, cx);
                        }
                    }),
                ));
            }
            if can_remove_org {
                actions = self.append_destructive_button(
                    actions,
                    &format!("org-remove-{oid}"),
                    "Remove",
                    "Confirm Remove",
                    PendingDestructiveAction::RemoveOrganization {
                        id: oid.clone(),
                        revision: rev,
                    },
                    !busy,
                    theme,
                    cx,
                );
            }

            row = row
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(theme.space(Space::Xs))
                                .child(
                                    div()
                                        .text_size(theme.scaled(13.0))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.ink_primary())
                                        .child(SharedString::from(org.name)),
                                )
                                .child(mono_pill(
                                    &format!("{} · rev {}", org.id, org.revision),
                                    theme,
                                )),
                        )
                        .child(actions),
                )
                .child(caption(
                    format!(
                        "Owners: {}  ·  Projects: {}",
                        if org.owners.is_empty() {
                            "none".to_string()
                        } else {
                            org.owners.join(", ")
                        },
                        if org.projects.is_empty() {
                            "none".to_string()
                        } else {
                            org.projects.join(", ")
                        }
                    ),
                    theme,
                ));
            col = col.child(row);
        }

        col.into_any_element()
    }

    fn render_org_editor_card(
        &self,
        draft: &OrganizationEditorDraft,
        projects: &[crate::workspace::ProjectEntry],
        creation_notice: crate::workspace::WorkspaceCreationNotice,
        busy: bool,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = format!("org:{}", draft.draft_epoch);
        let mut card = div()
            .p(theme.space(Space::Md))
            .rounded(theme.radius(RadiusStep::Sm))
            .bg(theme.surface_raised())
            .border_1()
            .border_color(theme.control_selected_border())
            .flex()
            .flex_col()
            .gap(theme.space(Space::Sm))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(section_label(
                        if draft.is_new {
                            "NEW ORGANIZATION"
                        } else {
                            "EDIT ORGANIZATION"
                        },
                        theme,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(theme.space(Space::Xs))
                            .child(
                                small_btn(
                                    "org-editor-mode-form",
                                    "Form",
                                    !busy,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.store.update(cx, |s, cx| {
                                            let others = s.workspace_admin.organizations.clone();
                                            let teams = s.workspace_admin.teams.clone();
                                            let workspaces = s.workspace_admin.workspaces.clone();
                                            if let Some(d) = s.workspace_admin.org_draft.as_mut() {
                                                if d.mode == AdminEditorMode::Json {
                                                    match d.build_save_payload(
                                                        &others,
                                                        &teams,
                                                        &workspaces,
                                                    ) {
                                                        Ok(_) => {
                                                            d.mode = AdminEditorMode::Form;
                                                            d.json_error = None;
                                                        }
                                                        Err(err) => d.json_error = Some(err),
                                                    }
                                                }
                                                cx.notify();
                                            }
                                        });
                                        this.sync_workspace_admin_inputs(cx);
                                    }),
                                )
                                .when(
                                    draft.mode == AdminEditorMode::Form,
                                    |el| {
                                        el.bg(theme.control_selected())
                                            .border_color(theme.control_selected_border())
                                    },
                                ),
                            )
                            .child(
                                small_btn(
                                    "org-editor-mode-json",
                                    "Advanced JSON",
                                    !busy,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.store.update(cx, |s, cx| {
                                            if let Some(d) = s.workspace_admin.org_draft.as_mut() {
                                                d.sync_json_from_record();
                                                d.mode = AdminEditorMode::Json;
                                                cx.notify();
                                            }
                                        });
                                        this.sync_workspace_admin_inputs(cx);
                                    }),
                                )
                                .when(
                                    draft.mode == AdminEditorMode::Json,
                                    |el| {
                                        el.bg(theme.control_selected())
                                            .border_color(theme.control_selected_border())
                                    },
                                ),
                            ),
                    ),
            );

        // First-organization warning banner before saving when workspace.enabled is false or unknown!
        if draft.is_new {
            if let Some(warning) = creation_notice.warning_banner() {
                card = card.child(warning_banner(warning, theme));
            }
        } else if draft.projects_locked {
            card = card.child(caption(
                "Organization owner scope: you can edit the organization name and owners. Registered project assignments are managed by a server administrator.",
                theme,
            ));
        }

        if draft.mode == AdminEditorMode::Json {
            if let Some(inp) = self.ws_input(&format!("{p}:json")) {
                card = card.child(inp);
            }
            card = card.child(render_json_preview(&draft.json_source, theme));
            if let Some(ref err) = draft.json_error {
                card = card.child(error_banner(err.clone(), theme));
            }
        } else {
            let mut row = div().flex().flex_row().gap(theme.space(Space::Sm));
            if let Some(inp) = self.ws_input(&format!("{p}:name")) {
                row = row.child(labeled_field("Name", inp, theme));
            }
            if let Some(inp) = self.ws_input(&format!("{p}:id")) {
                row = row.child(labeled_field("Organization ID", inp, theme));
            }
            card = card.child(row);

            // Owners
            let mut owners_chips = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(theme.space(Space::Xs));
            for owner in &draft.record.owners {
                let rm = owner.clone();
                owners_chips = owners_chips.child(small_btn(
                    &format!("org-draft-rm-owner-{owner}"),
                    &format!("{owner} ×"),
                    !busy,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.store.update(cx, |s, cx| {
                            if let Some(d) = s.workspace_admin.org_draft.as_mut() {
                                d.record.owners.retain(|o| o != &rm);
                                cx.notify();
                            }
                        });
                    }),
                ));
            }
            let mut add_owner = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(theme.space(Space::Xs));
            if let Some(inp) = self.ws_input(&format!("{p}:owner")) {
                add_owner = add_owner.child(div().flex_1().child(inp));
            }
            add_owner = add_owner.child(small_btn(
                "org-draft-add-owner",
                "+ Add owner",
                !busy && !draft.pending_owner.trim().is_empty(),
                theme,
                cx.listener(|this, _, _, cx| {
                    this.store.update(cx, |s, cx| {
                        if let Some(d) = s.workspace_admin.org_draft.as_mut() {
                            let next = d.pending_owner.trim().to_string();
                            if !next.is_empty() && !d.record.owners.contains(&next) {
                                d.record.owners.push(next);
                            }
                            d.pending_owner.clear();
                            cx.notify();
                        }
                    });
                }),
            ));
            card = card
                .child(section_label("OWNERS", theme))
                .child(owners_chips)
                .child(add_owner);

            // Projects (read-only for org owners; editable only by unscoped global server admin)
            if draft.projects_locked {
                let mut proj_pills = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(theme.space(Space::Xs));
                if draft.record.projects.is_empty() {
                    proj_pills =
                        proj_pills.child(caption("No registered projects assigned.", theme));
                } else {
                    for pid in &draft.record.projects {
                        proj_pills = proj_pills.child(mono_pill(pid, theme));
                    }
                }
                card = card
                    .child(section_label("PROJECTS (SERVER ADMIN ONLY)", theme))
                    .child(proj_pills);
            } else {
                let mut proj_ids: Vec<String> = projects.iter().map(|pr| pr.name.clone()).collect();
                for existing in &draft.record.projects {
                    if !proj_ids.contains(existing) {
                        proj_ids.push(existing.clone());
                    }
                }
                let mut proj_chips = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(theme.space(Space::Xs));
                for pid in proj_ids {
                    let selected = draft.record.projects.contains(&pid);
                    let pid_click = pid.clone();
                    proj_chips = proj_chips.child(
                        small_btn(
                            &format!("org-draft-proj-{pid}"),
                            &if selected {
                                format!("✓ {pid}")
                            } else {
                                pid.clone()
                            },
                            !busy,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.store.update(cx, |s, cx| {
                                    if let Some(d) = s.workspace_admin.org_draft.as_mut() {
                                        if d.record.projects.contains(&pid_click) {
                                            d.record.projects.retain(|x| x != &pid_click);
                                        } else {
                                            d.record.projects.push(pid_click.clone());
                                        }
                                        cx.notify();
                                    }
                                });
                            }),
                        )
                        .when(selected, |el| {
                            el.bg(theme.control_selected())
                                .border_color(theme.control_selected_border())
                        }),
                    );
                }
                card = card
                    .child(section_label("PROJECTS", theme))
                    .child(proj_chips);
            }
        }

        card.child(
            div()
                .flex()
                .flex_row()
                .gap(theme.space(Space::Sm))
                .child(primary_btn(
                    "org-editor-save",
                    if busy {
                        "Saving..."
                    } else if draft.is_new {
                        "Create organization"
                    } else {
                        "Save organization"
                    },
                    !busy,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.connection
                            .update(cx, |c, cx| c.save_organization_draft(cx));
                    }),
                ))
                .child(small_btn(
                    "org-editor-cancel",
                    "Cancel",
                    !busy,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.store.update(cx, |s, cx| {
                            s.workspace_admin.org_draft = None;
                            s.workspace_admin.error = None;
                            cx.notify();
                        });
                    }),
                )),
        )
    }

    fn render_teams_tab(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (
            teams,
            manageable_orgs,
            supported,
            team_err,
            draft_opt,
            projects,
            role,
            in_maint,
            busy,
        ) = {
            let s = self.store.read(cx);
            let in_maint = s.maintenance_reason.is_some();
            (
                s.workspace_admin.teams.clone(),
                s.workspace_admin
                    .manageable_organizations(s.connected_role, in_maint)
                    .into_iter()
                    .cloned()
                    .collect::<Vec<_>>(),
                s.workspace_admin.teams_supported,
                s.workspace_admin.teams_error.clone(),
                s.workspace_admin.team_draft.clone(),
                s.projects.clone(),
                s.connected_role,
                in_maint,
                s.workspace_admin.saving || s.workspace_admin.removing,
            )
        };

        let mut col = div().flex().flex_col().gap(theme.space(Space::Md));

        if !supported {
            col = col.child(caption(
                "This daemon does not expose team.list yet. Connect to a server with team management enabled.",
                theme,
            ));
        }
        if let Some(err) = team_err {
            col = col.child(error_banner(err, theme));
        }

        if let Some(draft) = draft_opt {
            col = col.child(self.render_team_editor_card(
                &draft,
                &manageable_orgs,
                &projects,
                busy,
                theme,
                cx,
            ));
        }

        if teams.is_empty() && supported {
            col = col.child(caption("No teams configured.", theme));
        }

        for team in teams {
            let tid = team.id.clone();
            let team_edit = team.clone();
            let rev = team.revision;
            let can_manage = self
                .store
                .read(cx)
                .workspace_admin
                .can_manage_team(&team, role, in_maint);

            let mut actions = div().flex().flex_row().gap(theme.space(Space::Xs));
            if can_manage {
                actions = actions.child(small_btn(
                    &format!("team-edit-{tid}"),
                    "Edit",
                    !busy,
                    theme,
                    cx.listener(move |this, _, window, cx| {
                        let epoch = this.store.update(cx, |s, cx| {
                            let ep = s.workspace_admin.allocate_draft_epoch();
                            s.workspace_admin.team_draft =
                                Some(TeamEditorDraft::edit_existing(team_edit.clone(), ep));
                            s.workspace_admin.error = None;
                            cx.notify();
                            ep
                        });
                        this.sync_workspace_admin_inputs(cx);
                        if let Some(inp) = this.ws_input(&format!("team:{epoch}:name")) {
                            inp.focus_handle(cx).focus(window, cx);
                        }
                    }),
                ));
                actions = self.append_destructive_button(
                    actions,
                    &format!("team-remove-{tid}"),
                    "Remove",
                    "Confirm Remove",
                    PendingDestructiveAction::RemoveTeam {
                        id: tid.clone(),
                        revision: rev,
                    },
                    !busy,
                    theme,
                    cx,
                );
            }

            col = col.child(
                div()
                    .p(theme.space(Space::Md))
                    .rounded(theme.radius(RadiusStep::Sm))
                    .bg(theme.surface_raised())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_col()
                    .gap(theme.space(Space::Xs))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(theme.space(Space::Xs))
                                    .child(
                                        div()
                                            .text_size(theme.scaled(13.0))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.ink_primary())
                                            .child(SharedString::from(team.name)),
                                    )
                                    .child(mono_pill(
                                        &format!("team:{} · rev {}", team.id, team.revision),
                                        theme,
                                    ))
                                    .child(mono_pill(&format!("org:{}", team.organization), theme)),
                            )
                            .child(actions),
                    )
                    .child(caption(
                        format!(
                            "Members: {}  ·  Own projects: {}",
                            if team.members.is_empty() {
                                "none".to_string()
                            } else {
                                team.members.join(", ")
                            },
                            if team.projects.is_empty() {
                                "none".to_string()
                            } else {
                                team.projects.join(", ")
                            }
                        ),
                        theme,
                    )),
            );
        }

        col.into_any_element()
    }

    fn render_team_editor_card(
        &self,
        draft: &TeamEditorDraft,
        orgs: &[Organization],
        projects: &[crate::workspace::ProjectEntry],
        busy: bool,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = format!("team:{}", draft.draft_epoch);
        let mut card = div()
            .p(theme.space(Space::Md))
            .rounded(theme.radius(RadiusStep::Sm))
            .bg(theme.surface_raised())
            .border_1()
            .border_color(theme.control_selected_border())
            .flex()
            .flex_col()
            .gap(theme.space(Space::Sm))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(section_label(
                        if draft.is_new {
                            "NEW TEAM"
                        } else {
                            "EDIT TEAM"
                        },
                        theme,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(theme.space(Space::Xs))
                            .child(
                                small_btn(
                                    "team-editor-mode-form",
                                    "Form",
                                    !busy,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.store.update(cx, |s, cx| {
                                            let orgs = s.workspace_admin.organizations.clone();
                                            let others = s.workspace_admin.teams.clone();
                                            if let Some(d) = s.workspace_admin.team_draft.as_mut() {
                                                if d.mode == AdminEditorMode::Json {
                                                    match d.build_save_payload(&orgs, &others) {
                                                        Ok(_) => {
                                                            d.mode = AdminEditorMode::Form;
                                                            d.json_error = None;
                                                        }
                                                        Err(err) => d.json_error = Some(err),
                                                    }
                                                }
                                                cx.notify();
                                            }
                                        });
                                        this.sync_workspace_admin_inputs(cx);
                                    }),
                                )
                                .when(
                                    draft.mode == AdminEditorMode::Form,
                                    |el| {
                                        el.bg(theme.control_selected())
                                            .border_color(theme.control_selected_border())
                                    },
                                ),
                            )
                            .child(
                                small_btn(
                                    "team-editor-mode-json",
                                    "Advanced JSON",
                                    !busy,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.store.update(cx, |s, cx| {
                                            if let Some(d) = s.workspace_admin.team_draft.as_mut() {
                                                d.sync_json_from_record();
                                                d.mode = AdminEditorMode::Json;
                                                cx.notify();
                                            }
                                        });
                                        this.sync_workspace_admin_inputs(cx);
                                    }),
                                )
                                .when(
                                    draft.mode == AdminEditorMode::Json,
                                    |el| {
                                        el.bg(theme.control_selected())
                                            .border_color(theme.control_selected_border())
                                    },
                                ),
                            ),
                    ),
            );

        if draft.mode == AdminEditorMode::Json {
            if let Some(inp) = self.ws_input(&format!("{p}:json")) {
                card = card.child(inp);
            }
            card = card.child(render_json_preview(&draft.json_source, theme));
            if let Some(ref err) = draft.json_error {
                card = card.child(error_banner(err.clone(), theme));
            }
        } else {
            let mut row = div().flex().flex_row().gap(theme.space(Space::Sm));
            if let Some(inp) = self.ws_input(&format!("{p}:name")) {
                row = row.child(labeled_field("Name", inp, theme));
            }
            if let Some(inp) = self.ws_input(&format!("{p}:id")) {
                row = row.child(labeled_field("Team ID", inp, theme));
            }
            card = card.child(row);

            // Organization selector (scoped to manageable organizations; immutable on edit)
            let mut org_chips = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(theme.space(Space::Xs));
            if orgs.is_empty() {
                org_chips = org_chips.child(caption(
                    "Create or manage an organization first before creating a team.",
                    theme,
                ));
            }
            for org in orgs {
                let oid = org.id.clone();
                let active = draft.record.organization == oid;
                org_chips = org_chips.child(
                    small_btn(
                        &format!("team-draft-org-{oid}"),
                        &org.name,
                        !busy && draft.is_new,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                if let Some(d) = s.workspace_admin.team_draft.as_mut() {
                                    d.record.organization = oid.clone();
                                    cx.notify();
                                }
                            });
                        }),
                    )
                    .when(active, |el| {
                        el.bg(theme.control_selected())
                            .border_color(theme.control_selected_border())
                    }),
                );
            }
            card = card
                .child(section_label("ORGANIZATION", theme))
                .child(org_chips);

            // Members
            let mut mem_chips = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(theme.space(Space::Xs));
            for member in &draft.record.members {
                let rm = member.clone();
                mem_chips = mem_chips.child(small_btn(
                    &format!("team-draft-rm-member-{member}"),
                    &format!("{member} ×"),
                    !busy,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.store.update(cx, |s, cx| {
                            if let Some(d) = s.workspace_admin.team_draft.as_mut() {
                                d.record.members.retain(|m| m != &rm);
                                cx.notify();
                            }
                        });
                    }),
                ));
            }
            let mut add_mem = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(theme.space(Space::Xs));
            if let Some(inp) = self.ws_input(&format!("{p}:member")) {
                add_mem = add_mem.child(div().flex_1().child(inp));
            }
            add_mem = add_mem.child(small_btn(
                "team-draft-add-member",
                "+ Add member",
                !busy && !draft.pending_member.trim().is_empty(),
                theme,
                cx.listener(|this, _, _, cx| {
                    this.store.update(cx, |s, cx| {
                        if let Some(d) = s.workspace_admin.team_draft.as_mut() {
                            let next = d.pending_member.trim().to_string();
                            if !next.is_empty() && !d.record.members.contains(&next) {
                                d.record.members.push(next);
                            }
                            d.pending_member.clear();
                            cx.notify();
                        }
                    });
                }),
            ));
            card = card
                .child(section_label("MEMBERS", theme))
                .child(mem_chips)
                .child(add_mem);

            // Team's own projects (scoped to the selected organization's projects)
            let mut proj_ids: Vec<String> = orgs
                .iter()
                .find(|o| o.id == draft.record.organization)
                .map(|o| o.projects.clone())
                .unwrap_or_else(|| projects.iter().map(|pr| pr.name.clone()).collect());
            for existing in &draft.record.projects {
                if !proj_ids.contains(existing) {
                    proj_ids.push(existing.clone());
                }
            }
            let mut proj_chips = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(theme.space(Space::Xs));
            for pid in proj_ids {
                let selected = draft.record.projects.contains(&pid);
                let pid_click = pid.clone();
                proj_chips = proj_chips.child(
                    small_btn(
                        &format!("team-draft-proj-{pid}"),
                        &if selected {
                            format!("✓ {pid}")
                        } else {
                            pid.clone()
                        },
                        !busy,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                if let Some(d) = s.workspace_admin.team_draft.as_mut() {
                                    if d.record.projects.contains(&pid_click) {
                                        d.record.projects.retain(|x| x != &pid_click);
                                    } else {
                                        d.record.projects.push(pid_click.clone());
                                    }
                                    cx.notify();
                                }
                            });
                        }),
                    )
                    .when(selected, |el| {
                        el.bg(theme.control_selected())
                            .border_color(theme.control_selected_border())
                    }),
                );
            }
            card = card
                .child(section_label("TEAM PROJECTS", theme))
                .child(proj_chips);
        }

        card.child(
            div()
                .flex()
                .flex_row()
                .gap(theme.space(Space::Sm))
                .child(primary_btn(
                    "team-editor-save",
                    if busy {
                        "Saving..."
                    } else if draft.is_new {
                        "Create team"
                    } else {
                        "Save team"
                    },
                    !busy,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.connection.update(cx, |c, cx| c.save_team_draft(cx));
                    }),
                ))
                .child(small_btn(
                    "team-editor-cancel",
                    "Cancel",
                    !busy,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.store.update(cx, |s, cx| {
                            s.workspace_admin.team_draft = None;
                            s.workspace_admin.error = None;
                            cx.notify();
                        });
                    }),
                )),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn append_destructive_button(
        &self,
        row: Div,
        id_prefix: &str,
        arm_label: &str,
        confirm_label: &str,
        action: PendingDestructiveAction,
        enabled: bool,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        if let Some(unlocked) = self.armed_state_for(&action) {
            let confirm_action = action;
            row.child(small_btn(
                &format!("{id_prefix}-cancel"),
                "Cancel",
                true,
                theme,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.disarm_destructive();
                    cx.notify();
                }),
            ))
            .child(small_btn(
                &format!("{id_prefix}-confirm"),
                if unlocked {
                    confirm_label
                } else {
                    "Wait 0.4s..."
                },
                enabled && unlocked,
                theme,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.try_confirm_destructive(&confirm_action, Instant::now(), cx);
                }),
            ))
        } else {
            let arm_action = action;
            row.child(small_btn(
                id_prefix,
                arm_label,
                enabled,
                theme,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.arm_destructive(arm_action.clone(), cx);
                }),
            ))
        }
    }
}

fn apply_admin_field_edit(
    s: &mut crate::workspace::DesktopStore,
    binding: &AdminFieldBinding,
    text: String,
) {
    match binding {
        AdminFieldBinding::WsName => {
            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                d.record.name = text;
                if d.is_new && !d.custom_id {
                    d.record.id = slugify_id(&d.record.name);
                }
                s.workspace_admin.error = None;
            }
        }
        AdminFieldBinding::WsId => {
            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                if d.is_new {
                    d.custom_id = true;
                    d.record.id = text;
                    s.workspace_admin.error = None;
                }
            }
        }
        AdminFieldBinding::WsPendingAdmin => {
            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                d.pending_admin = text;
            }
        }
        AdminFieldBinding::WsPendingKnowledge => {
            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                d.pending_knowledge = text;
            }
        }
        AdminFieldBinding::WsJson => {
            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                d.json_source = text;
                d.json_error = None;
                s.workspace_admin.error = None;
            }
        }
        AdminFieldBinding::WsMemberSubject(idx) => {
            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                if let Some(m) = d.record.members.get_mut(*idx) {
                    m.subject = text;
                    if m.subject.starts_with("group:") || m.subject.starts_with("team:") {
                        m.slack_user_id = None;
                    }
                }
            }
        }
        AdminFieldBinding::WsMemberSlack(idx) => {
            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                if let Some(m) = d.record.members.get_mut(*idx) {
                    let trimmed = text.trim().to_string();
                    m.slack_user_id = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
        }
        AdminFieldBinding::WsChannelTeam(idx) => {
            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                if let Some(c) = d.record.channels.get_mut(*idx) {
                    c.team_id = text;
                }
            }
        }
        AdminFieldBinding::WsChannelId(idx) => {
            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                if let Some(c) = d.record.channels.get_mut(*idx) {
                    c.channel_id = text;
                }
            }
        }
        AdminFieldBinding::WsOpName(idx) => {
            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                if let Some(o) = d.record.operations.get_mut(*idx) {
                    o.name = text;
                }
            }
        }
        AdminFieldBinding::WsOpWorkflow(idx) => {
            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                if let Some(o) = d.record.operations.get_mut(*idx) {
                    o.workflow = text;
                }
            }
        }
        AdminFieldBinding::WsOpInputs(idx) => {
            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                if let Some(o) = d.record.operations.get_mut(*idx) {
                    o.inputs = parse_csv_list(&text);
                }
            }
        }
        AdminFieldBinding::WsOpOutputs(idx) => {
            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                if let Some(o) = d.record.operations.get_mut(*idx) {
                    o.outputs = parse_csv_list(&text);
                }
            }
        }
        AdminFieldBinding::WsAutoId(idx) => {
            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                if let Some(a) = d.record.automations.get_mut(*idx) {
                    a.id = text;
                }
            }
        }
        AdminFieldBinding::WsAutoPattern(idx) => {
            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                if let Some(a) = d.record.automations.get_mut(*idx) {
                    a.pattern = text;
                }
            }
        }
        AdminFieldBinding::WsAutoWorkflow(idx) => {
            if let Some(d) = s.workspace_admin.workspace_draft.as_mut() {
                if let Some(a) = d.record.automations.get_mut(*idx) {
                    a.workflow = text;
                }
            }
        }
        AdminFieldBinding::OrgName => {
            if let Some(d) = s.workspace_admin.org_draft.as_mut() {
                d.record.name = text;
                if d.is_new && !d.custom_id {
                    d.record.id = slugify_id(&d.record.name);
                }
                s.workspace_admin.error = None;
            }
        }
        AdminFieldBinding::OrgId => {
            if let Some(d) = s.workspace_admin.org_draft.as_mut() {
                if d.is_new {
                    d.custom_id = true;
                    d.record.id = text;
                    s.workspace_admin.error = None;
                }
            }
        }
        AdminFieldBinding::OrgPendingOwner => {
            if let Some(d) = s.workspace_admin.org_draft.as_mut() {
                d.pending_owner = text;
            }
        }
        AdminFieldBinding::OrgJson => {
            if let Some(d) = s.workspace_admin.org_draft.as_mut() {
                d.json_source = text;
                d.json_error = None;
                s.workspace_admin.error = None;
            }
        }
        AdminFieldBinding::TeamName => {
            if let Some(d) = s.workspace_admin.team_draft.as_mut() {
                d.record.name = text;
                if d.is_new && !d.custom_id {
                    d.record.id = slugify_id(&d.record.name);
                }
                s.workspace_admin.error = None;
            }
        }
        AdminFieldBinding::TeamId => {
            if let Some(d) = s.workspace_admin.team_draft.as_mut() {
                if d.is_new {
                    d.custom_id = true;
                    d.record.id = text;
                    s.workspace_admin.error = None;
                }
            }
        }
        AdminFieldBinding::TeamPendingMember => {
            if let Some(d) = s.workspace_admin.team_draft.as_mut() {
                d.pending_member = text;
            }
        }
        AdminFieldBinding::TeamJson => {
            if let Some(d) = s.workspace_admin.team_draft.as_mut() {
                d.json_source = text;
                d.json_error = None;
                s.workspace_admin.error = None;
            }
        }
    }
}

fn next_cycle_option(options: &[String], current: &str, allow_empty: bool) -> String {
    if options.is_empty() {
        return String::new();
    }
    if current.is_empty() {
        return options.first().cloned().unwrap_or_default();
    }
    let Some(pos) = options.iter().position(|o| o == current) else {
        return options.first().cloned().unwrap_or_default();
    };
    if let Some(next) = options.get(pos + 1) {
        next.clone()
    } else if allow_empty {
        String::new()
    } else {
        options.first().cloned().unwrap_or_default()
    }
}

fn labeled_field(label: &str, input: Entity<TextInput>, theme: &DesktopTheme) -> Div {
    div()
        .flex_1()
        .flex()
        .flex_col()
        .gap(theme.space(Space::Xxs))
        .child(caption(label, theme))
        .child(input)
}

fn caption(text: impl Into<SharedString>, theme: &DesktopTheme) -> Div {
    div()
        .text_size(theme.type_px(TypeRole::Caption))
        .text_color(theme.ink_muted())
        .child(text.into())
}

fn mono_pill(text: &str, theme: &DesktopTheme) -> Div {
    div()
        .px(theme.space(Space::Xs))
        .py(theme.space(Space::Xxs))
        .rounded(theme.radius(RadiusStep::Xs))
        .bg(theme.surface_base())
        .border_1()
        .border_color(theme.border_subtle())
        .font_family(mono_font_family())
        .text_size(theme.type_px(TypeRole::Caption))
        .text_color(theme.ink_muted())
        .child(SharedString::from(text.to_string()))
}

fn scope_pill(text: &str, theme: &DesktopTheme) -> Div {
    div()
        .px(theme.space(Space::Xs))
        .py(theme.space(Space::Xxs))
        .rounded(theme.radius(RadiusStep::Xs))
        .bg(theme.tone_info_bg())
        .border_1()
        .border_color(theme.border_subtle())
        .text_size(theme.type_px(TypeRole::Caption))
        .text_color(theme.tone_info_fg())
        .child(SharedString::from(text.to_string()))
}

fn warning_banner(text: impl Into<SharedString>, theme: &DesktopTheme) -> Div {
    div()
        .w_full()
        .p(theme.space(Space::Sm))
        .rounded(theme.radius(RadiusStep::Sm))
        .bg(theme.tone_warning_bg())
        .border_1()
        .border_color(theme.tone_warning_fg())
        .text_size(theme.type_px(TypeRole::Label))
        .text_color(theme.tone_warning_fg())
        .child(text.into())
}

fn error_banner(text: impl Into<SharedString>, theme: &DesktopTheme) -> Div {
    div()
        .w_full()
        .p(theme.space(Space::Sm))
        .rounded(theme.radius(RadiusStep::Sm))
        .bg(theme.tone_danger_bg())
        .border_1()
        .border_color(theme.tone_danger_fg())
        .text_size(theme.type_px(TypeRole::Caption))
        .text_color(theme.tone_danger_fg())
        .child(text.into())
}

fn render_json_preview(source: &str, theme: &DesktopTheme) -> Div {
    let highlighted = highlight_lines_for_language(LanguageId::Json, source);
    let mut box_div = div()
        .p(theme.space(Space::Sm))
        .rounded(theme.radius(RadiusStep::Xs))
        .bg(theme.surface_base())
        .border_1()
        .border_color(theme.border_subtle())
        .font_family(mono_font_family())
        .text_size(theme.type_px(TypeRole::Caption))
        .flex()
        .flex_col();
    for spans in highlighted.into_iter().take(MAX_JSON_PREVIEW_LINES) {
        let mut line = div().flex().flex_row();
        for sp in spans {
            let col = sp
                .role
                .map(|r| theme.syntax_color(r))
                .unwrap_or_else(|| theme.ink_body());
            line = line.child(div().text_color(col).child(SharedString::from(sp.text)));
        }
        box_div = box_div.child(line);
    }
    box_div
}
