//! Epoch- and sequence-fenced RPC handlers on [`DaemonConnection`] for
//! organizations, teams, full workspace administration, workspace workflow
//! discovery, read-only target diagnosis, the Work Items inbox, and
//! multi-repository initiative authoring/launching.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use gpui::{App, Context};
use serde_json::json;
use yunta_domain::id::{ProjectId, RunId};
use yunta_domain::initiative::{
    check_initiative_spec, initial_initiative_view, InitiativeStageStatus, InitiativeState,
    InitiativeView,
};
use yunta_domain::organizations::{
    Organization, OrganizationListResult, OrganizationRemoveParams, OrganizationSaveParams, Team,
    TeamListParams, TeamListResult, TeamRemoveParams, TeamSaveParams,
};
use yunta_domain::routing::{
    WorkDiagnoseParams, WorkDiagnoseResult, WorkDiagnosisSuggestion, WorkspaceWorkflowEntry,
    WorkspaceWorkflowsParams, WorkspaceWorkflowsResult,
};
use yunta_domain::workspaces::{
    Access, WorkAction, WorkHistoryEntry, WorkItem, WorkListParams, WorkRespondParams, WorkStatus,
    WorkSubmitParams, Workspace, WorkspaceListResult, WorkspaceRemoveParams, WorkspaceSaveParams,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    InitiativeCheckResult, InitiativeDefineParams, InitiativeStartParams, KnowledgeSourcesResult,
    Method, PreflightMode, RunIdParams, RunPreflightParams, RunRequest,
};
use yunta_protocol::views::{Page, PreflightReport, RunView};

use super::DaemonConnection;
use crate::workspace::StatusNotice;
use crate::workspaces_model::{
    runnable_projects, PlaceChoice, PlacePick, SubmitRefusal, WorkInboxState,
};

fn is_method_unsupported(err: &ProtocolError) -> bool {
    matches!(
        err.rule.as_deref(),
        Some("method_unsupported" | "method_not_found" | "unknown_method")
    ) || (err.code == ErrorCode::NotFound
        && err.to_string().to_ascii_lowercase().contains("method"))
}

fn preview_diagnose_suggestions(
    workspaces: &[Workspace],
    workspace_workflows: &BTreeMap<String, Vec<WorkspaceWorkflowEntry>>,
    workspace_id: &str,
    request: &str,
    workflow_hint: Option<&str>,
    project_hint: Option<&str>,
) -> Vec<WorkDiagnosisSuggestion> {
    let lower_req = request.to_ascii_lowercase();
    let Some(ws) = workspaces.iter().find(|w| w.id == workspace_id) else {
        return Vec::new();
    };
    let workflows = workspace_workflows
        .get(workspace_id)
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for project in &ws.projects {
        if let Some(hint) = project_hint {
            if !hint.is_empty() && hint != project {
                continue;
            }
        }
        let matching_wf = workflows
            .iter()
            .find(|wf| {
                &wf.project == project
                    && workflow_hint.is_none_or(|h| h.is_empty() || h == wf.workflow)
            })
            .map(|wf| wf.workflow.clone())
            .or_else(|| workflow_hint.filter(|h| !h.is_empty()).map(str::to_string))
            .unwrap_or_else(|| "fragua".to_string());
        let mentioned = lower_req.contains(&project.to_ascii_lowercase());
        let reason = if mentioned {
            format!("Request mentions `{project}` directly; matched workflow `{matching_wf}`.")
        } else {
            format!(
                "Eligible project `{project}` in `{}` with workflow `{matching_wf}`.",
                ws.name
            )
        };
        if mentioned {
            out.insert(
                0,
                WorkDiagnosisSuggestion {
                    project: project.clone(),
                    workflow: matching_wf,
                    reason,
                    score: 85,
                    matched_rule: None,
                },
            );
        } else {
            out.push(WorkDiagnosisSuggestion {
                project: project.clone(),
                workflow: matching_wf,
                reason,
                score: 30,
                matched_rule: None,
            });
        }
    }
    out
}

impl DaemonConnection {
    /// Loads workspaces, `workspace.enabled`, organizations, teams, and knowledge sources
    /// for `FactorySection::Workspaces`, discarding stale replies across switches or newer loads.
    pub fn load_workspace_admin_data(&self, cx: &mut Context<Self>) {
        if self.store.read(cx).active_daemon.is_preview
            || self.store.read(cx).active_daemon.is_unconfigured()
            || self.store.read(cx).maintenance_reason.is_some()
        {
            return;
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let seq_ref = Arc::clone(&self.workspace_admin_seq);
        let req_seq = seq_ref.fetch_add(1, Ordering::AcqRel) + 1;
        let expected_gen = transport.current_generation();
        let store = self.store.clone();
        self.store.update(cx, |s, cx| {
            s.workspace_admin.loading = true;
            s.workspace_admin.error = None;
            cx.notify();
        });

        cx.spawn(async move |entity, cx| {
            let fetched = runtime
                .spawn(async move {
                    let role = transport.connected_role();
                    let ws_res = transport
                        .invoke_for_generation(expected_gen, Method::WorkspaceList, json!({}))
                        .await
                        .and_then(|v| {
                            serde_json::from_value::<WorkspaceListResult>(v).map_err(|e| {
                                ProtocolError::new(
                                    ErrorCode::Internal,
                                    Some("decode"),
                                    e.to_string(),
                                )
                            })
                        });
                    let orgs_res = transport
                        .invoke_for_generation(expected_gen, Method::OrganizationList, json!({}))
                        .await
                        .and_then(|v| {
                            serde_json::from_value::<OrganizationListResult>(v).map_err(|e| {
                                ProtocolError::new(
                                    ErrorCode::Internal,
                                    Some("decode"),
                                    e.to_string(),
                                )
                            })
                        });
                    let has_ws = ws_res.as_ref().is_ok_and(|cat| !cat.items.is_empty());
                    let has_orgs = orgs_res.as_ref().is_ok_and(|list| !list.items.is_empty());
                    let can_probe_enabled = ws_res.as_ref().is_ok_and(|cat| cat.can_manage)
                        || orgs_res
                            .as_ref()
                            .is_ok_and(|list| list.can_create || list.can_manage);
                    let enabled = if has_ws || has_orgs {
                        Some(true)
                    } else if can_probe_enabled {
                        transport
                            .invoke_for_generation(
                                expected_gen,
                                Method::WorkspaceEnabled,
                                json!({}),
                            )
                            .await
                            .ok()
                            .and_then(|v| serde_json::from_value::<bool>(v).ok())
                    } else {
                        None
                    };
                    let teams_res = transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::TeamList,
                            json!(TeamListParams::default()),
                        )
                        .await
                        .and_then(|v| {
                            serde_json::from_value::<TeamListResult>(v).map_err(|e| {
                                ProtocolError::new(
                                    ErrorCode::Internal,
                                    Some("decode"),
                                    e.to_string(),
                                )
                            })
                        });
                    let knowledge_res = transport
                        .invoke_for_generation(expected_gen, Method::KnowledgeSources, json!({}))
                        .await
                        .ok()
                        .and_then(|v| serde_json::from_value::<KnowledgeSourcesResult>(v).ok());
                    let final_role = transport.connected_role().or(role);
                    (
                        ws_res,
                        enabled,
                        orgs_res,
                        teams_res,
                        knowledge_res,
                        final_role,
                    )
                })
                .await;

            if epoch_ref.load(Ordering::Acquire) != req_epoch
                || seq_ref.load(Ordering::Acquire) != req_seq
            {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    s.workspace_admin.loading = false;
                    let Ok((ws_res, enabled, orgs_res, teams_res, knowledge_res, final_role)) =
                        fetched
                    else {
                        cx.notify();
                        return;
                    };
                    if let Some(role) = final_role {
                        s.connected_role = Some(role);
                    }
                    match orgs_res {
                        Ok(list) => {
                            s.workspace_admin.organizations = list.items;
                            s.workspace_admin.can_manage_organizations = list.can_manage;
                            s.workspace_admin.can_create_organizations = list.can_create;
                            s.workspace_admin.managed_organization_ids = list.managed_ids;
                            s.workspace_admin.organizations_loaded = true;
                            s.workspace_admin.organizations_supported = true;
                            s.workspace_admin.organizations_error = None;
                        }
                        Err(err) if is_method_unsupported(&err) => {
                            s.workspace_admin.organizations_loaded = true;
                            s.workspace_admin.organizations_supported = false;
                            s.workspace_admin.organizations_error = None;
                        }
                        Err(err) => {
                            s.workspace_admin.organizations_supported = true;
                            s.workspace_admin.organizations_error = Some(err.to_string());
                        }
                    }
                    match teams_res {
                        Ok(list) => {
                            s.workspace_admin.teams = list.items;
                            s.workspace_admin.can_manage_teams = list.can_manage;
                            s.workspace_admin.teams_supported = true;
                            s.workspace_admin.teams_error = None;
                        }
                        Err(err) if is_method_unsupported(&err) => {
                            s.workspace_admin.teams_supported = false;
                            s.workspace_admin.teams_error = None;
                        }
                        Err(err) => {
                            s.workspace_admin.teams_supported = true;
                            s.workspace_admin.teams_error = Some(err.to_string());
                        }
                    }
                    match ws_res {
                        Ok(catalog) => s.apply_workspace_catalog(catalog, enabled),
                        Err(err) => {
                            s.workspace_admin.workspaces_error = Some(err.to_string());
                        }
                    }
                    if let Some(knowledge) = knowledge_res {
                        s.knowledge_sources = knowledge.sources;
                    }
                    s.revalidate_workspace_and_work_permissions();
                    cx.notify();
                });
            });
            // The organizations just read say whether this person administers the whole server.
            // best-effort: the connection lives as long as the app.
            let _ = entity.update(cx, |conn, cx| conn.load_account_links(cx));
        })
        .detach();
    }

    /// Discovers installed workflows across all projects of `workspace_id` via `workspace.workflows`.
    pub fn load_workspace_workflows(&self, workspace_id: String, cx: &mut Context<Self>) {
        let trimmed = workspace_id.trim().to_string();
        if trimmed.is_empty()
            || self.store.read(cx).active_daemon.is_preview
            || self.store.read(cx).active_daemon.is_unconfigured()
            || self.store.read(cx).maintenance_reason.is_some()
        {
            return;
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let seq_ref = Arc::clone(&self.workspace_workflows_seq);
        let req_seq = seq_ref.fetch_add(1, Ordering::AcqRel) + 1;
        let expected_gen = transport.current_generation();
        let store = self.store.clone();
        self.store.update(cx, |s, cx| {
            s.workspace_admin.workspace_workflows_loading = true;
            s.workspace_admin.workspace_workflows_error = None;
            cx.notify();
        });
        let ws_for_rpc = trimmed.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::WorkspaceWorkflows,
                            json!(WorkspaceWorkflowsParams {
                                workspace: Some(ws_for_rpc),
                                ..WorkspaceWorkflowsParams::default()
                            }),
                        )
                        .await?;
                    serde_json::from_value::<WorkspaceWorkflowsResult>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch
                || seq_ref.load(Ordering::Acquire) != req_seq
            {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    s.workspace_admin.workspace_workflows_loading = false;
                    match res {
                        Ok(Ok(found)) => {
                            s.workspace_admin
                                .workspace_workflows
                                .insert(trimmed, found.items);
                            s.workspace_admin.workspace_workflows_error = None;
                        }
                        Ok(Err(err)) if is_method_unsupported(&err) => {
                            s.workspace_admin.workspace_workflows_error = None;
                        }
                        Ok(Err(err)) => {
                            s.workspace_admin.workspace_workflows_error = Some(err.to_string());
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Saves the active `workspace_admin.workspace_draft` (create or edit) with server projection
    /// revalidation, delegated-admin boundary checks, and CAS revision conflict detection.
    pub fn save_workspace_draft(&self, cx: &mut Context<Self>) {
        let prepared = self.store.update(cx, |s, cx| {
            s.revalidate_workspace_and_work_permissions();
            if s.workspace_admin.saving || s.workspace_admin.removing {
                return None;
            }
            let role = s.connected_role;
            let in_maint = s.maintenance_reason.is_some();
            let existing = s.workspace_admin.workspaces.clone();
            let orgs = s.workspace_admin.organizations.clone();
            let teams = s.workspace_admin.teams.clone();
            let validate_dir =
                s.workspace_admin.organizations_supported && s.workspace_admin.teams_supported;
            let can_edit_existing = s
                .workspace_admin
                .workspace_draft
                .as_ref()
                .and_then(|d| {
                    if d.is_new {
                        let target_org = d
                            .record
                            .organization
                            .as_deref()
                            .map(str::trim)
                            .filter(|o| !o.is_empty());
                        Some(
                            s.workspace_admin
                                .can_create_workspace_in_org(target_org, role, in_maint),
                        )
                    } else {
                        existing
                            .iter()
                            .find(|w| w.id == d.record.id)
                            .map(|w| s.workspace_admin.can_manage_workspace(w, role, in_maint))
                    }
                })
                .unwrap_or(false);
            if !can_edit_existing {
                s.workspace_admin.error = Some(
                    "Your current role or scope cannot save changes to this workspace.".to_string(),
                );
                cx.notify();
                return None;
            }
            let draft = s.workspace_admin.workspace_draft.as_mut()?;
            let dir_check = validate_dir && !draft.members_and_defaults_only;
            match draft.build_save_payload(&existing, &orgs, &teams, dir_check) {
                Ok(payload) => {
                    s.workspace_admin.saving = true;
                    s.workspace_admin.error = None;
                    draft.json_error = None;
                    draft.conflict_notice = None;
                    cx.notify();
                    Some((payload, s.active_daemon.is_preview))
                }
                Err(msg) => {
                    draft.json_error = Some(msg.clone());
                    s.workspace_admin.error = Some(msg);
                    cx.notify();
                    None
                }
            }
        });
        let Some((payload, preview)) = prepared else {
            return;
        };
        if preview {
            self.store.update(cx, |s, cx| {
                s.workspace_admin.saving = false;
                let mut saved = payload;
                saved.revision = saved.revision.saturating_add(1);
                saved.can_manage = Some(true);
                saved.can_configure = Some(true);
                saved.project_access = Some(
                    saved
                        .projects
                        .iter()
                        .map(|p| (p.clone(), Access::Approve))
                        .collect(),
                );
                let saved_id = saved.id.clone();
                let mut next = s.workspace_admin.workspaces.clone();
                next.retain(|w| w.id != saved_id);
                next.push(saved);
                next.sort_by(|a, b| a.id.cmp(&b.id));
                let can_manage = s.workspace_admin.can_manage_workspaces;
                s.apply_workspace_catalog(
                    WorkspaceListResult {
                        items: next,
                        can_manage,
                    },
                    Some(true),
                );
                s.workspace_admin.workspace_draft = None;
                s.status_notice = Some(StatusNotice {
                    message: format!("Saved workspace `{saved_id}`"),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let expected_gen = transport.current_generation();
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::WorkspaceSave,
                            json!(WorkspaceSaveParams { workspace: payload }),
                        )
                        .await?;
                    serde_json::from_value::<Workspace>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            // best-effort: desktop window may close while save is in flight.
            let _ = entity.update(cx, |conn, cx| {
                let mut saved_ok = false;
                let mut had_conflict = false;
                conn.store.update(cx, |s, cx| {
                    s.workspace_admin.saving = false;
                    match res {
                        Ok(Ok(saved)) => {
                            let id = saved.id.clone();
                            let mut next = s.workspace_admin.workspaces.clone();
                            next.retain(|w| w.id != id);
                            next.push(saved);
                            next.sort_by(|a, b| a.id.cmp(&b.id));
                            let can_manage = s.workspace_admin.can_manage_workspaces;
                            s.apply_workspace_catalog(
                                WorkspaceListResult {
                                    items: next,
                                    can_manage,
                                },
                                Some(true),
                            );
                            s.workspace_admin.workspace_draft = None;
                            s.workspace_admin.error = None;
                            s.status_notice = Some(StatusNotice {
                                message: format!("Saved workspace `{id}`"),
                                is_error: false,
                            });
                            saved_ok = true;
                        }
                        Ok(Err(err)) => {
                            let msg = err.to_string();
                            if err.code == ErrorCode::Conflict {
                                had_conflict = true;
                                if let Some(draft) = s.workspace_admin.workspace_draft.as_mut() {
                                    draft.conflict_notice = Some(msg.clone());
                                }
                            }
                            s.workspace_admin.error = Some(msg.clone());
                            s.status_notice = Some(StatusNotice {
                                message: msg,
                                is_error: true,
                            });
                        }
                        Err(err) => {
                            s.workspace_admin.error = Some(format!("workspace.save failed: {err}"));
                        }
                    }
                    cx.notify();
                });
                if saved_ok || had_conflict {
                    conn.load_workspace_admin_data(cx);
                }
            });
        })
        .detach();
    }

    /// Removes a workspace via `workspace.remove` after verifying full `can_configure` permission.
    pub fn remove_workspace(&self, id: String, revision: u64, cx: &mut Context<Self>) {
        let allowed = self.store.update(cx, |s, cx| {
            s.revalidate_workspace_and_work_permissions();
            if s.workspace_admin.saving || s.workspace_admin.removing {
                return None;
            }
            let role = s.connected_role;
            let in_maint = s.maintenance_reason.is_some();
            let permitted = s
                .workspace_admin
                .workspaces
                .iter()
                .find(|w| w.id == id)
                .is_some_and(|w| s.workspace_admin.can_remove_workspace(w, role, in_maint));
            if !permitted {
                s.workspace_admin.error =
                    Some("Your current role or scope cannot remove this workspace.".to_string());
                cx.notify();
                return None;
            }
            s.workspace_admin.removing = true;
            s.workspace_admin.error = None;
            cx.notify();
            Some(s.active_daemon.is_preview)
        });
        let Some(preview) = allowed else {
            return;
        };
        if preview {
            self.store.update(cx, |s, cx| {
                s.workspace_admin.removing = false;
                let mut next = s.workspace_admin.workspaces.clone();
                next.retain(|w| w.id != id);
                let can_manage = s.workspace_admin.can_manage_workspaces;
                if s.workspace_picker.selected.as_deref() == Some(id.as_str()) {
                    s.workspace_picker.selected = None;
                    s.workspace_picker.project = None;
                }
                if s.workspace_admin
                    .workspace_draft
                    .as_ref()
                    .is_some_and(|d| !d.is_new && d.record.id == id)
                {
                    s.workspace_admin.workspace_draft = None;
                }
                s.apply_workspace_catalog(
                    WorkspaceListResult {
                        items: next,
                        can_manage,
                    },
                    Some(true),
                );
                s.status_notice = Some(StatusNotice {
                    message: format!("Removed workspace `{id}`"),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let expected_gen = transport.current_generation();
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let id_for_rpc = id.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::WorkspaceRemove,
                            json!(WorkspaceRemoveParams {
                                id: id_for_rpc,
                                revision,
                            }),
                        )
                        .await
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            // best-effort: desktop window may close while remove is in flight.
            let _ = entity.update(cx, |conn, cx| {
                let mut removed_active = false;
                let mut ok = false;
                conn.store.update(cx, |s, cx| {
                    s.workspace_admin.removing = false;
                    match res {
                        Ok(Ok(_)) => {
                            ok = true;
                            if s.workspace_picker.selected.as_deref() == Some(id.as_str()) {
                                removed_active = true;
                            }
                            let mut next = s.workspace_admin.workspaces.clone();
                            next.retain(|w| w.id != id);
                            let can_manage = s.workspace_admin.can_manage_workspaces;
                            if s.workspace_admin
                                .workspace_draft
                                .as_ref()
                                .is_some_and(|d| !d.is_new && d.record.id == id)
                            {
                                s.workspace_admin.workspace_draft = None;
                            }
                            s.apply_workspace_catalog(
                                WorkspaceListResult {
                                    items: next,
                                    can_manage,
                                },
                                Some(true),
                            );
                            s.status_notice = Some(StatusNotice {
                                message: format!("Removed workspace `{id}`"),
                                is_error: false,
                            });
                        }
                        Ok(Err(err)) => {
                            let msg = err.to_string();
                            s.workspace_admin.error = Some(msg.clone());
                            s.status_notice = Some(StatusNotice {
                                message: msg,
                                is_error: true,
                            });
                        }
                        Err(err) => {
                            s.workspace_admin.error =
                                Some(format!("workspace.remove failed: {err}"));
                        }
                    }
                    cx.notify();
                });
                if removed_active {
                    conn.select_workspace(None, None, cx);
                } else if ok {
                    conn.load_workspace_admin_data(cx);
                }
            });
        })
        .detach();
    }

    /// Saves the active `workspace_admin.org_draft` via `organization.save`.
    pub fn save_organization_draft(&self, cx: &mut Context<Self>) {
        let prepared = self.store.update(cx, |s, cx| {
            s.revalidate_workspace_and_work_permissions();
            if s.workspace_admin.saving || s.workspace_admin.removing {
                return None;
            }
            let role = s.connected_role;
            let in_maint = s.maintenance_reason.is_some();
            let existing = s.workspace_admin.organizations.clone();
            let teams = s.workspace_admin.teams.clone();
            let workspaces = s.workspace_admin.workspaces.clone();
            let permitted = s
                .workspace_admin
                .org_draft
                .as_ref()
                .map(|d| {
                    if d.is_new {
                        s.workspace_admin.can_create_organization(role, in_maint)
                    } else {
                        existing
                            .iter()
                            .find(|o| o.id == d.record.id)
                            .is_some_and(|o| {
                                s.workspace_admin.can_manage_organization(o, role, in_maint)
                            })
                    }
                })
                .unwrap_or(false);
            if !permitted {
                s.workspace_admin.error =
                    Some("Your current role or scope cannot save this organization.".to_string());
                cx.notify();
                return None;
            }
            let draft = s.workspace_admin.org_draft.as_mut()?;
            match draft.build_save_payload(&existing, &teams, &workspaces) {
                Ok(payload) => {
                    s.workspace_admin.saving = true;
                    s.workspace_admin.error = None;
                    draft.json_error = None;
                    draft.conflict_notice = None;
                    cx.notify();
                    Some((payload, s.active_daemon.is_preview))
                }
                Err(msg) => {
                    draft.json_error = Some(msg.clone());
                    s.workspace_admin.error = Some(msg);
                    cx.notify();
                    None
                }
            }
        });
        let Some((payload, preview)) = prepared else {
            return;
        };
        if preview {
            self.store.update(cx, |s, cx| {
                s.workspace_admin.saving = false;
                let mut saved = payload;
                saved.revision = saved.revision.saturating_add(1);
                let id = saved.id.clone();
                s.workspace_admin.organizations.retain(|o| o.id != id);
                s.workspace_admin.organizations.push(saved);
                s.workspace_admin
                    .organizations
                    .sort_by(|a, b| a.id.cmp(&b.id));
                if !s
                    .workspace_admin
                    .managed_organization_ids
                    .iter()
                    .any(|m| m == &id)
                {
                    s.workspace_admin.managed_organization_ids.push(id.clone());
                    s.workspace_admin.managed_organization_ids.sort();
                }
                s.workspace_picker.access_checks_enabled = Some(true);
                s.workspace_admin.org_draft = None;
                s.status_notice = Some(StatusNotice {
                    message: format!("Saved organization `{id}`"),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let expected_gen = transport.current_generation();
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::OrganizationSave,
                            json!(OrganizationSaveParams {
                                organization: payload,
                            }),
                        )
                        .await?;
                    serde_json::from_value::<Organization>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            // best-effort: desktop window may close while organization.save is in flight.
            let _ = entity.update(cx, |conn, cx| {
                let mut reload = false;
                conn.store.update(cx, |s, cx| {
                    s.workspace_admin.saving = false;
                    match res {
                        Ok(Ok(saved)) => {
                            let id = saved.id.clone();
                            s.workspace_admin.organizations.retain(|o| o.id != id);
                            s.workspace_admin.organizations.push(saved);
                            s.workspace_admin
                                .organizations
                                .sort_by(|a, b| a.id.cmp(&b.id));
                            s.workspace_picker.access_checks_enabled = Some(true);
                            s.workspace_admin.org_draft = None;
                            s.workspace_admin.error = None;
                            s.status_notice = Some(StatusNotice {
                                message: format!("Saved organization `{id}`"),
                                is_error: false,
                            });
                            reload = true;
                        }
                        Ok(Err(err)) => {
                            let msg = err.to_string();
                            if err.code == ErrorCode::Conflict {
                                reload = true;
                                if let Some(draft) = s.workspace_admin.org_draft.as_mut() {
                                    draft.conflict_notice = Some(msg.clone());
                                }
                            }
                            s.workspace_admin.error = Some(msg.clone());
                            s.status_notice = Some(StatusNotice {
                                message: msg,
                                is_error: true,
                            });
                        }
                        Err(err) => {
                            s.workspace_admin.error =
                                Some(format!("organization.save failed: {err}"));
                        }
                    }
                    cx.notify();
                });
                if reload {
                    conn.load_workspace_admin_data(cx);
                }
            });
        })
        .detach();
    }

    /// Removes an organization via `organization.remove` (unscoped global administrators only).
    pub fn remove_organization(&self, id: String, revision: u64, cx: &mut Context<Self>) {
        let allowed = self.store.update(cx, |s, cx| {
            s.revalidate_workspace_and_work_permissions();
            if s.workspace_admin.saving || s.workspace_admin.removing {
                return None;
            }
            let role = s.connected_role;
            let in_maint = s.maintenance_reason.is_some();
            if !s.workspace_admin.can_remove_organization(role, in_maint) {
                s.workspace_admin.error =
                    Some("Your current role or scope cannot remove this organization.".to_string());
                cx.notify();
                return None;
            }
            s.workspace_admin.removing = true;
            s.workspace_admin.error = None;
            cx.notify();
            Some(s.active_daemon.is_preview)
        });
        let Some(preview) = allowed else {
            return;
        };
        if preview {
            self.store.update(cx, |s, cx| {
                s.workspace_admin.removing = false;
                s.workspace_admin.organizations.retain(|o| o.id != id);
                s.workspace_admin
                    .managed_organization_ids
                    .retain(|m| m != &id);
                if s.workspace_admin
                    .org_draft
                    .as_ref()
                    .is_some_and(|d| !d.is_new && d.record.id == id)
                {
                    s.workspace_admin.org_draft = None;
                }
                s.status_notice = Some(StatusNotice {
                    message: format!("Removed organization `{id}`"),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let expected_gen = transport.current_generation();
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let id_for_rpc = id.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::OrganizationRemove,
                            json!(OrganizationRemoveParams {
                                id: id_for_rpc,
                                revision,
                            }),
                        )
                        .await
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            // best-effort: desktop window may close while organization.remove is in flight.
            let _ = entity.update(cx, |conn, cx| {
                let mut ok = false;
                conn.store.update(cx, |s, cx| {
                    s.workspace_admin.removing = false;
                    match res {
                        Ok(Ok(_)) => {
                            ok = true;
                            s.workspace_admin.organizations.retain(|o| o.id != id);
                            s.workspace_admin
                                .managed_organization_ids
                                .retain(|m| m != &id);
                            if s.workspace_admin
                                .org_draft
                                .as_ref()
                                .is_some_and(|d| !d.is_new && d.record.id == id)
                            {
                                s.workspace_admin.org_draft = None;
                            }
                            s.status_notice = Some(StatusNotice {
                                message: format!("Removed organization `{id}`"),
                                is_error: false,
                            });
                        }
                        Ok(Err(err)) => {
                            let msg = err.to_string();
                            s.workspace_admin.error = Some(msg.clone());
                            s.status_notice = Some(StatusNotice {
                                message: msg,
                                is_error: true,
                            });
                        }
                        Err(err) => {
                            s.workspace_admin.error =
                                Some(format!("organization.remove failed: {err}"));
                        }
                    }
                    cx.notify();
                });
                if ok {
                    conn.load_workspace_admin_data(cx);
                }
            });
        })
        .detach();
    }

    /// Saves the active `workspace_admin.team_draft` via `team.save`.
    pub fn save_team_draft(&self, cx: &mut Context<Self>) {
        let prepared = self.store.update(cx, |s, cx| {
            s.revalidate_workspace_and_work_permissions();
            if s.workspace_admin.saving || s.workspace_admin.removing {
                return None;
            }
            let role = s.connected_role;
            let in_maint = s.maintenance_reason.is_some();
            let orgs = s.workspace_admin.organizations.clone();
            let existing = s.workspace_admin.teams.clone();
            let permitted = s
                .workspace_admin
                .team_draft
                .as_ref()
                .map(|d| {
                    if d.is_new {
                        s.workspace_admin.can_manage_team_in_org(
                            d.record.organization.trim(),
                            role,
                            in_maint,
                        )
                    } else {
                        existing
                            .iter()
                            .find(|t| t.id == d.record.id)
                            .is_some_and(|t| s.workspace_admin.can_manage_team(t, role, in_maint))
                    }
                })
                .unwrap_or(false);
            if !permitted {
                s.workspace_admin.error =
                    Some("Your current role or scope cannot save this team.".to_string());
                cx.notify();
                return None;
            }
            let draft = s.workspace_admin.team_draft.as_mut()?;
            match draft.build_save_payload(&orgs, &existing) {
                Ok(payload) => {
                    s.workspace_admin.saving = true;
                    s.workspace_admin.error = None;
                    draft.json_error = None;
                    draft.conflict_notice = None;
                    cx.notify();
                    Some((payload, s.active_daemon.is_preview))
                }
                Err(msg) => {
                    draft.json_error = Some(msg.clone());
                    s.workspace_admin.error = Some(msg);
                    cx.notify();
                    None
                }
            }
        });
        let Some((payload, preview)) = prepared else {
            return;
        };
        if preview {
            self.store.update(cx, |s, cx| {
                s.workspace_admin.saving = false;
                let mut saved = payload;
                saved.revision = saved.revision.saturating_add(1);
                let id = saved.id.clone();
                s.workspace_admin.teams.retain(|t| t.id != id);
                s.workspace_admin.teams.push(saved);
                s.workspace_admin.teams.sort_by(|a, b| a.id.cmp(&b.id));
                s.workspace_admin.team_draft = None;
                s.status_notice = Some(StatusNotice {
                    message: format!("Saved team `{id}`"),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let expected_gen = transport.current_generation();
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::TeamSave,
                            json!(TeamSaveParams { team: payload }),
                        )
                        .await?;
                    serde_json::from_value::<Team>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            // best-effort: desktop window may close while team.save is in flight.
            let _ = entity.update(cx, |conn, cx| {
                let mut reload = false;
                conn.store.update(cx, |s, cx| {
                    s.workspace_admin.saving = false;
                    match res {
                        Ok(Ok(saved)) => {
                            let id = saved.id.clone();
                            s.workspace_admin.teams.retain(|t| t.id != id);
                            s.workspace_admin.teams.push(saved);
                            s.workspace_admin.teams.sort_by(|a, b| a.id.cmp(&b.id));
                            s.workspace_admin.team_draft = None;
                            s.workspace_admin.error = None;
                            s.status_notice = Some(StatusNotice {
                                message: format!("Saved team `{id}`"),
                                is_error: false,
                            });
                            reload = true;
                        }
                        Ok(Err(err)) => {
                            let msg = err.to_string();
                            if err.code == ErrorCode::Conflict {
                                reload = true;
                                if let Some(draft) = s.workspace_admin.team_draft.as_mut() {
                                    draft.conflict_notice = Some(msg.clone());
                                }
                            }
                            s.workspace_admin.error = Some(msg.clone());
                            s.status_notice = Some(StatusNotice {
                                message: msg,
                                is_error: true,
                            });
                        }
                        Err(err) => {
                            s.workspace_admin.error = Some(format!("team.save failed: {err}"));
                        }
                    }
                    cx.notify();
                });
                if reload {
                    conn.load_workspace_admin_data(cx);
                }
            });
        })
        .detach();
    }

    /// Removes a team via `team.remove`.
    pub fn remove_team(&self, id: String, revision: u64, cx: &mut Context<Self>) {
        let allowed = self.store.update(cx, |s, cx| {
            s.revalidate_workspace_and_work_permissions();
            if s.workspace_admin.saving || s.workspace_admin.removing {
                return None;
            }
            let role = s.connected_role;
            let in_maint = s.maintenance_reason.is_some();
            let permitted = s
                .workspace_admin
                .teams
                .iter()
                .find(|t| t.id == id)
                .is_some_and(|t| s.workspace_admin.can_manage_team(t, role, in_maint));
            if !permitted {
                s.workspace_admin.error =
                    Some("Your current role or scope cannot remove this team.".to_string());
                cx.notify();
                return None;
            }
            s.workspace_admin.removing = true;
            s.workspace_admin.error = None;
            cx.notify();
            Some(s.active_daemon.is_preview)
        });
        let Some(preview) = allowed else {
            return;
        };
        if preview {
            self.store.update(cx, |s, cx| {
                s.workspace_admin.removing = false;
                s.workspace_admin.teams.retain(|t| t.id != id);
                if s.workspace_admin
                    .team_draft
                    .as_ref()
                    .is_some_and(|d| !d.is_new && d.record.id == id)
                {
                    s.workspace_admin.team_draft = None;
                }
                s.status_notice = Some(StatusNotice {
                    message: format!("Removed team `{id}`"),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let expected_gen = transport.current_generation();
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let id_for_rpc = id.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::TeamRemove,
                            json!(TeamRemoveParams {
                                id: id_for_rpc,
                                revision,
                            }),
                        )
                        .await
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            // best-effort: desktop window may close while team.remove is in flight.
            let _ = entity.update(cx, |conn, cx| {
                let mut ok = false;
                conn.store.update(cx, |s, cx| {
                    s.workspace_admin.removing = false;
                    match res {
                        Ok(Ok(_)) => {
                            ok = true;
                            s.workspace_admin.teams.retain(|t| t.id != id);
                            if s.workspace_admin
                                .team_draft
                                .as_ref()
                                .is_some_and(|d| !d.is_new && d.record.id == id)
                            {
                                s.workspace_admin.team_draft = None;
                            }
                            s.status_notice = Some(StatusNotice {
                                message: format!("Removed team `{id}`"),
                                is_error: false,
                            });
                        }
                        Ok(Err(err)) => {
                            let msg = err.to_string();
                            s.workspace_admin.error = Some(msg.clone());
                            s.status_notice = Some(StatusNotice {
                                message: msg,
                                is_error: true,
                            });
                        }
                        Err(err) => {
                            s.workspace_admin.error = Some(format!("team.remove failed: {err}"));
                        }
                    }
                    cx.notify();
                });
                if ok {
                    conn.load_workspace_admin_data(cx);
                }
            });
        })
        .detach();
    }

    /// Loads Work Items via `work.list` with strict epoch + sequence fencing.
    pub fn load_work_items(
        &self,
        workspace_filter: Option<Option<String>>,
        cx: &mut Context<Self>,
    ) {
        let (workspace, can_fetch) = self.store.update(cx, |s, cx| {
            if let Some(explicit) = workspace_filter {
                if s.work_inbox.workspace_filter != explicit {
                    s.work_inbox.workspace_filter = explicit;
                    let filter_mismatch = s.work_inbox.active_item().is_some_and(|it| {
                        s.work_inbox
                            .workspace_filter
                            .as_deref()
                            .is_some_and(|f| it.workspace != f)
                    });
                    if filter_mismatch {
                        s.work_inbox.selected_id = None;
                        s.work_inbox.selected_detail = None;
                        s.work_inbox.close_review();
                    }
                }
            }
            let f = s.work_inbox.workspace_filter.clone();
            let can_fetch = !s.active_daemon.is_preview
                && !s.active_daemon.is_unconfigured()
                && s.maintenance_reason.is_none();
            s.work_inbox.loading = can_fetch;
            if can_fetch {
                s.work_inbox.error = None;
            }
            cx.notify();
            (f, can_fetch)
        });
        if !can_fetch {
            return;
        }
        let transport = Arc::clone(&self.transport);
        let expected_gen = transport.current_generation();
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let seq_ref = Arc::clone(&self.work_list_seq);
        let req_seq = seq_ref.fetch_add(1, Ordering::AcqRel) + 1;
        let detail_seq_ref = Arc::clone(&self.work_detail_seq);
        let store = self.store.clone();

        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::WorkList,
                            json!(WorkListParams {
                                workspace,
                                ..WorkListParams::default()
                            }),
                        )
                        .await?;
                    let role = transport.connected_role();
                    let page = serde_json::from_value::<Page<WorkItem>>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })?;
                    Ok::<_, ProtocolError>((page, role))
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch
                || seq_ref.load(Ordering::Acquire) != req_seq
            {
                return;
            }
            cx.update(|cx: &mut App| {
                let mut detail_to_refresh: Option<String> = None;
                let mut clear_inflight_detail = false;
                store.update(cx, |s, cx| {
                    s.work_inbox.loading = false;
                    match res {
                        Ok(Ok((page, role))) => {
                            if let Some(r) = role {
                                s.connected_role = Some(r);
                            }
                            s.work_inbox.items = page.items;
                            s.work_inbox.error = None;
                            if let Some(ref sel) = s.work_inbox.selected_id {
                                if let Some(fresh) =
                                    s.work_inbox.items.iter().find(|i| &i.id == sel)
                                {
                                    let stale_detail =
                                        s.work_inbox.selected_detail.as_ref().is_some_and(|d| {
                                            d.id != fresh.id
                                                || d.status != fresh.status
                                                || d.can_respond != fresh.can_respond
                                                || d.project != fresh.project
                                                || d.run_id != fresh.run_id
                                                || d.initiative_id != fresh.initiative_id
                                                || d.operation_inputs != fresh.operation_inputs
                                                || d.outputs != fresh.outputs
                                        });
                                    if stale_detail {
                                        s.work_inbox.selected_detail = None;
                                    }
                                    detail_to_refresh = Some(sel.clone());
                                } else {
                                    s.work_inbox.selected_id =
                                        s.work_inbox.items.first().map(|i| i.id.clone());
                                    s.work_inbox.selected_detail = None;
                                    s.work_inbox.detail_loading = false;
                                    s.work_inbox.detail_error = None;
                                    detail_to_refresh = s.work_inbox.selected_id.clone();
                                    clear_inflight_detail = detail_to_refresh.is_none();
                                }
                            } else if let Some(first) = s.work_inbox.items.first() {
                                s.work_inbox.selected_id = Some(first.id.clone());
                                s.work_inbox.selected_detail = None;
                                detail_to_refresh = Some(first.id.clone());
                            } else {
                                s.work_inbox.selected_detail = None;
                                s.work_inbox.detail_loading = false;
                                clear_inflight_detail = true;
                            }
                            s.revalidate_workspace_and_work_permissions();
                        }
                        Ok(Err(err)) => {
                            s.work_inbox.error = Some(err.to_string());
                        }
                        Err(err) => {
                            s.work_inbox.error = Some(format!("work.list failed: {err}"));
                        }
                    }
                    cx.notify();
                });
                if clear_inflight_detail {
                    detail_seq_ref.fetch_add(1, Ordering::AcqRel);
                }
                if let Some(id) = detail_to_refresh {
                    // best-effort: desktop window may close before detail hydration triggers.
                    let _ = entity.update(cx, |conn, cx| conn.load_work_item_detail(id, cx));
                }
            });
        })
        .detach();
    }

    /// Loads detailed history and deliveries/runs for one Work Item via `work.list { target }`.
    pub fn load_work_item_detail(&self, id: String, cx: &mut Context<Self>) {
        let seq_ref = Arc::clone(&self.work_detail_seq);
        let req_seq = seq_ref.fetch_add(1, Ordering::AcqRel) + 1;
        let can_fetch = self.store.update(cx, |s, cx| {
            let selection_changed = s.work_inbox.selected_id.as_deref() != Some(id.as_str());
            s.work_inbox.selected_id = Some(id.clone());
            s.work_inbox.detail_error = None;
            if selection_changed && s.work_inbox.review_item_id.as_deref() != Some(id.as_str()) {
                s.work_inbox.close_review();
            }
            let can_fetch = !s.active_daemon.is_preview
                && !s.active_daemon.is_unconfigured()
                && s.maintenance_reason.is_none();
            if s.active_daemon.is_preview {
                s.work_inbox.detail_loading = false;
                s.work_inbox.selected_detail =
                    s.work_inbox.items.iter().find(|i| i.id == id).cloned();
            } else {
                s.work_inbox.detail_loading = can_fetch;
                if selection_changed
                    || !can_fetch
                    || s.work_inbox
                        .selected_detail
                        .as_ref()
                        .is_some_and(|d| d.id != id)
                {
                    s.work_inbox.selected_detail = None;
                }
            }
            cx.notify();
            can_fetch
        });
        if !can_fetch {
            return;
        }
        let transport = Arc::clone(&self.transport);
        let expected_gen = transport.current_generation();
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        let target_id = id.clone();

        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::WorkList,
                            json!(WorkListParams {
                                target: Some(target_id.clone()),
                                ..WorkListParams::default()
                            }),
                        )
                        .await?;
                    let role = transport.connected_role();
                    let page = serde_json::from_value::<Page<WorkItem>>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })?;
                    let found = page.items.into_iter().find(|item| item.id == target_id);
                    Ok::<_, ProtocolError>((found, role))
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch
                || seq_ref.load(Ordering::Acquire) != req_seq
            {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    if s.work_inbox.selected_id.as_deref() != Some(id.as_str()) {
                        return;
                    }
                    s.work_inbox.detail_loading = false;
                    match res {
                        Ok(Ok((Some(detail), role))) => {
                            if let Some(r) = role {
                                s.connected_role = Some(r);
                            }
                            s.work_inbox.detail_error = None;
                            s.work_inbox.apply_detail(detail);
                            s.revalidate_workspace_and_work_permissions();
                        }
                        Ok(Ok((None, role))) => {
                            if let Some(r) = role {
                                s.connected_role = Some(r);
                            }
                            s.work_inbox.clear_unavailable_detail(
                                &id,
                                format!(
                                    "Work item `{id}` is unavailable or you no longer have access to it."
                                ),
                            );
                            s.revalidate_workspace_and_work_permissions();
                        }
                        Ok(Err(err)) => {
                            if matches!(
                                err.code,
                                ErrorCode::Forbidden
                                    | ErrorCode::Unauthenticated
                                    | ErrorCode::NotFound
                            ) {
                                s.work_inbox.clear_unavailable_detail(&id, err.to_string());
                            } else {
                                s.work_inbox.selected_detail = None;
                                s.work_inbox.detail_error = Some(err.to_string());
                            }
                            s.revalidate_workspace_and_work_permissions();
                        }
                        Err(err) => {
                            s.work_inbox.selected_detail = None;
                            s.work_inbox.detail_error =
                                Some(format!("work.list detail failed: {err}"));
                            s.revalidate_workspace_and_work_permissions();
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Runs read-only `work.diagnose` to suggest matching `(project, workflow)` targets
    /// without starting any run or mutating backend state.
    pub fn diagnose_work_target(
        &self,
        workspace: String,
        request: String,
        workflow: Option<String>,
        project: Option<String>,
        for_item: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let ws_trimmed = workspace.trim().to_string();
        let req_trimmed = request.trim().to_string();
        if ws_trimmed.is_empty() || req_trimmed.is_empty() {
            self.store.update(cx, |s, cx| {
                s.work_inbox.diagnose_error =
                    Some("Select a workspace and enter a request to diagnose targets.".to_string());
                cx.notify();
            });
            return;
        }
        let context_key = (ws_trimmed.clone(), req_trimmed.clone());
        let can_fetch = self.store.update(cx, |s, cx| {
            let can_fetch = !s.active_daemon.is_preview
                && !s.active_daemon.is_unconfigured()
                && s.maintenance_reason.is_none();
            s.work_inbox.diagnose_loading = can_fetch;
            s.work_inbox.diagnose_error = None;
            s.work_inbox.diagnose_suggestions.clear();
            s.work_inbox.diagnose_for_item = for_item.clone();
            s.work_inbox.diagnose_context = Some(context_key.clone());
            if s.active_daemon.is_preview {
                s.work_inbox.diagnose_suggestions = preview_diagnose_suggestions(
                    &s.workspace_admin.workspaces,
                    &s.workspace_admin.workspace_workflows,
                    &ws_trimmed,
                    &req_trimmed,
                    workflow.as_deref(),
                    project.as_deref(),
                );
            }
            cx.notify();
            can_fetch
        });
        if !can_fetch {
            return;
        }
        let transport = Arc::clone(&self.transport);
        let expected_gen = transport.current_generation();
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let seq_ref = Arc::clone(&self.work_diagnose_seq);
        let req_seq = seq_ref.fetch_add(1, Ordering::AcqRel) + 1;
        let store = self.store.clone();
        let params = WorkDiagnoseParams {
            workspace: Some(ws_trimmed),
            request: req_trimmed,
            workflow: workflow.filter(|v| !v.trim().is_empty()),
            project: project.filter(|v| !v.trim().is_empty()),
            ..WorkDiagnoseParams::default()
        };

        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(expected_gen, Method::WorkDiagnose, json!(params))
                        .await?;
                    serde_json::from_value::<WorkDiagnoseResult>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch
                || seq_ref.load(Ordering::Acquire) != req_seq
            {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    if s.work_inbox.diagnose_context.as_ref() != Some(&context_key)
                        || s.work_inbox.diagnose_for_item != for_item
                    {
                        return;
                    }
                    s.work_inbox.diagnose_loading = false;
                    match res {
                        Ok(Ok(found)) => {
                            s.work_inbox.diagnose_suggestions = found.suggestions;
                            s.work_inbox.diagnose_error = None;
                        }
                        Ok(Err(err)) => {
                            s.work_inbox.diagnose_error = Some(err.to_string());
                        }
                        Err(err) => {
                            s.work_inbox.diagnose_error =
                                Some(format!("work.diagnose failed: {err}"));
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Submits `work_inbox.submit_draft` via `work.submit`, sending typed operation contract
    /// inputs from `available_contracts` on the selected consumer workspace.
    pub fn submit_work_item(&self, cx: &mut Context<Self>) {
        let prepared = self.store.update(cx, |s, cx| {
            s.revalidate_workspace_and_work_permissions();
            if s.work_inbox.submit_draft.submitting {
                return None;
            }
            if !WorkInboxState::role_can_mutate(s.connected_role, s.maintenance_reason.is_some()) {
                let why = "Your current role cannot submit work items.".to_string();
                s.work_inbox.submit_draft.refusal = Some(why.into());
                cx.notify();
                return None;
            }
            let ws_id = s.work_inbox.submit_draft.workspace.clone();
            let named = (s.workspace_admin.workspaces.iter())
                .find(|w| w.id == ws_id)
                .cloned();
            if named.is_none() && !ws_id.is_empty() {
                let why = "Choose an available workspace before submitting.".to_string();
                s.work_inbox.submit_draft.refusal = Some(why.into());
                cx.notify();
                return None;
            }
            let inputs = match s.work_inbox.submit_draft.validate(named.as_ref()) {
                Ok(inputs) => inputs,
                Err(msg) => {
                    s.work_inbox.submit_draft.refusal = Some(msg.into());
                    cx.notify();
                    return None;
                }
            };
            let key = s
                .work_inbox
                .submit_draft
                .idempotency_key_for_current_intent(&inputs);
            let local = s.work_inbox.submit_draft.needs_local_workflow();
            let params = WorkSubmitParams {
                workspace: named.as_ref().map(|ws| ws.id.clone()),
                project: if local {
                    s.work_inbox.submit_draft.project.clone()
                } else {
                    None
                },
                workflow: if local {
                    s.work_inbox.submit_draft.workflow.trim().to_string()
                } else {
                    String::new()
                },
                request: s.work_inbox.submit_draft.request.trim().to_string(),
                idempotency_key: key,
                operation: s.work_inbox.submit_draft.operation.clone(),
                inputs,
                ..WorkSubmitParams::default()
            };
            s.work_inbox.submit_draft.submitting = true;
            s.work_inbox.submit_draft.refusal = None;
            cx.notify();
            Some((params, named, s.active_daemon.is_preview))
        });
        let Some((params, named, preview)) = prepared else {
            return;
        };
        if preview {
            self.store.update(cx, |s, cx| {
                s.work_inbox.submit_draft.submitting = false;
                let Some(ws) = named else {
                    let open = s.workspace_admin.workspaces.iter();
                    let open = open.filter(|w| !runnable_projects(w).is_empty());
                    let which = PlaceChoice::Workspaces(open.map(|w| w.id.clone()).collect());
                    s.work_inbox.submit_draft.refusal = Some(SubmitRefusal::WhichPlace(which));
                    cx.notify();
                    return;
                };
                let runnable = runnable_projects(&ws);
                let next_id = format!("wi-preview-{}", s.work_inbox.items.len() + 105);
                let (status, project, choices) = if params.operation.is_some() {
                    (WorkStatus::Requested, params.project.clone(), Vec::new())
                } else if let Some(proj) = params.project.clone() {
                    (WorkStatus::Ready, Some(proj), Vec::new())
                } else if runnable.len() == 1 {
                    (WorkStatus::Ready, runnable.first().cloned(), runnable)
                } else {
                    (WorkStatus::NeedsSelection, None, runnable)
                };
                let item = WorkItem {
                    id: next_id.clone(),
                    suggested_project: choices.first().cloned(),
                    preview: None,
                    initiative_id: None,
                    source: None,
                    external_ref: None,
                    workspace: ws.id.clone(),
                    request: params.request.clone(),
                    workflow: params.workflow.clone(),
                    project: project.clone(),
                    operation: params.operation.clone(),
                    choices,
                    actor: "preview".to_string(),
                    status,
                    run_id: None,
                    can_respond: params.operation.is_none(),
                    operation_inputs: BTreeMap::new(),
                    outputs: BTreeMap::new(),
                    history: vec![WorkHistoryEntry {
                        revision: 1,
                        status,
                        kind: "submitted".to_string(),
                        at_ms: None,
                        actor: Some("preview".to_string()),
                        project,
                        workflow: (!params.workflow.is_empty()).then(|| params.workflow.clone()),
                        operation: params.operation.clone(),
                        stage_id: None,
                        run_id: None,
                        initiative_id: None,
                        catalog_revision: Some(ws.revision),
                        summary: Some("Submitted from Desktop preview.".to_string()),
                    }],
                    runs: Vec::new(),
                    explanation: None,
                };
                s.work_inbox.upsert_item(item.clone());
                s.work_inbox.selected_id = Some(next_id.clone());
                s.work_inbox.selected_detail = Some(item);
                s.work_inbox.submit_open = false;
                s.work_inbox.submit_draft.request.clear();
                s.work_inbox.submit_draft.clear_inputs();
                s.work_inbox.invalidate_diagnose();
                s.status_notice = Some(StatusNotice {
                    message: format!("Submitted work item `{next_id}`"),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let expected_gen = transport.current_generation();
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(expected_gen, Method::WorkSubmit, json!(params))
                        .await?;
                    serde_json::from_value::<WorkItem>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            // best-effort: desktop window may close while work.submit is in flight.
            let _ = entity.update(cx, |conn, cx| {
                let mut created_id: Option<String> = None;
                conn.store.update(cx, |s, cx| {
                    s.work_inbox.submit_draft.submitting = false;
                    match res {
                        Ok(Ok(item)) => {
                            let id = item.id.clone();
                            created_id = Some(id.clone());
                            s.work_inbox.selected_id = Some(id.clone());
                            s.work_inbox.upsert_item(item);
                            s.work_inbox.submit_open = false;
                            s.work_inbox.submit_draft.request.clear();
                            s.work_inbox.submit_draft.clear_inputs();
                            s.work_inbox.submit_draft.refusal = None;
                            s.work_inbox.invalidate_diagnose();
                            s.status_notice = Some(StatusNotice {
                                message: format!("Submitted work item `{id}`"),
                                is_error: false,
                            });
                        }
                        Ok(Err(err)) => {
                            let refusal = SubmitRefusal::from(&err);
                            // A question is for whoever has the form in front of them.
                            if matches!(refusal, SubmitRefusal::Said(_)) {
                                s.status_notice = Some(StatusNotice {
                                    message: err.to_string(),
                                    is_error: true,
                                });
                            }
                            s.work_inbox.submit_draft.refusal = Some(refusal);
                        }
                        Err(err) => {
                            let why = format!("work.submit failed: {err}");
                            s.work_inbox.submit_draft.refusal = Some(why.into());
                        }
                    }
                    cx.notify();
                });
                if let Some(id) = created_id {
                    conn.load_work_items(None, cx);
                    conn.load_work_item_detail(id, cx);
                }
            });
        })
        .detach();
    }

    /// Sends the request of the form to the place the person chose of those the server named.
    pub fn submit_work_item_to(&self, place: PlacePick, cx: &mut Context<Self>) {
        self.store.update(cx, |s, _| {
            let draft = &mut s.work_inbox.submit_draft;
            match place {
                PlacePick::Workspace(id) => draft.set_workspace(id),
                PlacePick::Project(id) => draft.project = Some(id),
            }
        });
        self.submit_work_item(cx);
    }

    /// Opens the preflight confirmation panel for a `Ready` or `Requested` Work Item and
    /// checks target readiness via `run.preflight` with sequence + epoch fencing.
    pub fn begin_review_work_item(&self, id: String, cx: &mut Context<Self>) {
        let prepared = self.store.update(cx, |s, cx| {
            s.revalidate_workspace_and_work_permissions();
            if !WorkInboxState::role_can_mutate(s.connected_role, s.maintenance_reason.is_some()) {
                return None;
            }
            let item = s.work_inbox.items.iter().find(|i| i.id == id)?.clone();
            if !item.can_respond
                || !matches!(item.status, WorkStatus::Ready | WorkStatus::Requested)
            {
                return None;
            }
            s.work_inbox.selected_id = Some(id.clone());
            if s.work_inbox
                .selected_detail
                .as_ref()
                .is_some_and(|d| d.id != id)
            {
                s.work_inbox.selected_detail = None;
            }
            s.work_inbox.review_item_id = Some(id.clone());
            s.work_inbox.review_preflight = None;
            s.work_inbox.review_preflight_error = None;
            s.work_inbox.respond_error = None;
            if s.active_daemon.is_preview {
                s.work_inbox.selected_detail = Some(item.clone());
                s.work_inbox.review_preflight_loading = false;
                let issues = if item.project.is_some() {
                    Vec::new()
                } else {
                    vec![yunta_protocol::views::PreflightIssue {
                        kind: yunta_protocol::views::PreflightIssueKind::WorkflowInvalid {
                            rule: "project_required".to_string(),
                        },
                        message: "Work item has no target project selected.".to_string(),
                        fix: "Assign a target project before starting.".to_string(),
                        remediation: None,
                    }]
                };
                s.work_inbox.review_preflight = Some(PreflightReport {
                    outline: Default::default(),
                    execution: Default::default(),
                    mode: PreflightMode::Readiness,
                    target: item.project.as_ref().map(|proj| {
                        yunta_protocol::views::RunTargetView {
                            workspace: Some(item.workspace.clone()),
                            project_id: proj.clone(),
                            repository_id: ProjectId::example(),
                            repository: Some(proj.clone()),
                            work_item: Some(item.id.clone()),
                            read_mode: None,
                            read_paths: Vec::new(),
                            knowledge_sources: Vec::new(),
                            writable_paths: vec!["src/".to_string()],
                            changed_paths: Vec::new(),
                            dynamic_scope: false,
                            protected_paths: Vec::new(),
                            delivery_conditions: Vec::new(),
                            rejected_paths: Vec::new(),
                        }
                    }),
                    workflow: item.workflow.clone(),
                    base_sha: Some("4a91c8e".to_string()),
                    follows: None,
                    warnings: Vec::new(),
                    issues,
                    project_initialized: true,
                    inputs: Vec::new(),
                });
                cx.notify();
                return None;
            }
            s.work_inbox.review_preflight_loading = item.project.is_some();
            cx.notify();
            Some(item)
        });
        let Some(item) = prepared else {
            return;
        };
        let Some(project) = item.project.clone() else {
            return;
        };
        let transport = Arc::clone(&self.transport);
        let expected_gen = transport.current_generation();
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let seq_ref = Arc::clone(&self.work_review_preflight_seq);
        let req_seq = seq_ref.fetch_add(1, Ordering::AcqRel) + 1;
        let store = self.store.clone();
        let workspace = item.workspace.clone();
        let workflow = item.workflow.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::RunPreflight,
                            json!(RunPreflightParams {
                                follows: None,
                                run: RunRequest {
                                    workflow,
                                    project: Some(project),
                                    workspace: Some(workspace),
                                    ..RunRequest::default()
                                },
                                mode: PreflightMode::Readiness,
                            }),
                        )
                        .await?;
                    serde_json::from_value::<PreflightReport>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch
                || seq_ref.load(Ordering::Acquire) != req_seq
            {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    if s.work_inbox.review_item_id.as_deref() != Some(id.as_str()) {
                        return;
                    }
                    s.work_inbox.review_preflight_loading = false;
                    match res {
                        Ok(Ok(report)) => {
                            s.work_inbox.review_preflight = Some(report);
                            s.work_inbox.review_preflight_error = None;
                        }
                        Ok(Err(err)) => {
                            s.work_inbox.review_preflight_error = Some(err.to_string());
                        }
                        Err(err) => {
                            s.work_inbox.review_preflight_error =
                                Some(format!("run.preflight failed: {err}"));
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Responds to a Work Item (`select`, `start`, `accept`, or `decline`) via `work.respond`,
    /// revalidating role and item eligibility before dispatching.
    pub fn respond_work_item(
        &self,
        id: String,
        action: WorkAction,
        project: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let prepared = self.store.update(cx, |s, cx| {
            s.revalidate_workspace_and_work_permissions();
            if !WorkInboxState::role_can_mutate(s.connected_role, s.maintenance_reason.is_some())
                || s.work_inbox.responding_id.is_some()
            {
                return None;
            }
            let item = s.work_inbox.items.iter().find(|i| i.id == id).cloned()?;
            if !item.can_respond {
                s.work_inbox.respond_error =
                    Some("You are not authorized to respond to this work item.".to_string());
                cx.notify();
                return None;
            }
            s.work_inbox.responding_id = Some(id.clone());
            s.work_inbox.respond_error = None;
            cx.notify();
            Some((item, s.active_daemon.is_preview))
        });
        let Some((item, preview)) = prepared else {
            return;
        };
        if preview {
            self.store.update(cx, |s, cx| {
                s.work_inbox.responding_id = None;
                let mut updated = item;
                match action {
                    WorkAction::Select => {
                        updated.project = project.clone();
                        updated.status = WorkStatus::Ready;
                        updated.suggested_project = None;
                        updated.history.push(WorkHistoryEntry {
                            revision: updated.history.len() as u64 + 1,
                            status: WorkStatus::Ready,
                            kind: "project_selected".to_string(),
                            at_ms: None,
                            actor: Some("preview".to_string()),
                            project: project.clone(),
                            workflow: (!updated.workflow.is_empty())
                                .then(|| updated.workflow.clone()),
                            operation: updated.operation.clone(),
                            stage_id: None,
                            run_id: None,
                            initiative_id: updated.initiative_id.clone(),
                            catalog_revision: None,
                            summary: Some("Selected project in preview.".to_string()),
                        });
                    }
                    WorkAction::Start | WorkAction::Accept => {
                        updated.status = WorkStatus::Running;
                        updated.can_respond = false;
                        if let Some(first_run) = s.runs.first() {
                            updated.run_id = Some(first_run.id.clone());
                        }
                        updated.history.push(WorkHistoryEntry {
                            revision: updated.history.len() as u64 + 1,
                            status: WorkStatus::Running,
                            kind: if action == WorkAction::Accept {
                                "operation_accepted"
                            } else {
                                "run_started"
                            }
                            .to_string(),
                            at_ms: None,
                            actor: Some("preview".to_string()),
                            project: updated.project.clone(),
                            workflow: (!updated.workflow.is_empty())
                                .then(|| updated.workflow.clone()),
                            operation: updated.operation.clone(),
                            stage_id: None,
                            run_id: updated.run_id.clone(),
                            initiative_id: updated.initiative_id.clone(),
                            catalog_revision: None,
                            summary: Some("Started run in preview.".to_string()),
                        });
                    }
                    WorkAction::Decline => {
                        updated.status = WorkStatus::Declined;
                        updated.can_respond = false;
                        updated.history.push(WorkHistoryEntry {
                            revision: updated.history.len() as u64 + 1,
                            status: WorkStatus::Declined,
                            kind: "operation_declined".to_string(),
                            at_ms: None,
                            actor: Some("preview".to_string()),
                            project: updated.project.clone(),
                            workflow: (!updated.workflow.is_empty())
                                .then(|| updated.workflow.clone()),
                            operation: updated.operation.clone(),
                            stage_id: None,
                            run_id: None,
                            initiative_id: updated.initiative_id.clone(),
                            catalog_revision: None,
                            summary: Some("Declined team operation in preview.".to_string()),
                        });
                    }
                }
                s.work_inbox.upsert_item(updated);
                s.work_inbox.close_review();
                s.work_inbox.invalidate_diagnose();
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let expected_gen = transport.current_generation();
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let params = WorkRespondParams {
            id: id.clone(),
            action,
            project,
        };
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(expected_gen, Method::WorkRespond, json!(params))
                        .await?;
                    serde_json::from_value::<WorkItem>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            // best-effort: desktop window may close while work.respond is in flight.
            let _ = entity.update(cx, |conn, cx| {
                let mut refreshed_id: Option<String> = None;
                let mut started_run = false;
                conn.store.update(cx, |s, cx| {
                    s.work_inbox.responding_id = None;
                    match res {
                        Ok(Ok(updated)) => {
                            started_run = updated.run_id.is_some();
                            refreshed_id = Some(updated.id.clone());
                            s.work_inbox.upsert_item(updated);
                            s.work_inbox.close_review();
                            s.work_inbox.invalidate_diagnose();
                            s.work_inbox.respond_error = None;
                        }
                        Ok(Err(err)) => {
                            let msg = err.to_string();
                            s.work_inbox.respond_error = Some(msg.clone());
                            s.status_notice = Some(StatusNotice {
                                message: msg,
                                is_error: true,
                            });
                        }
                        Err(err) => {
                            s.work_inbox.respond_error =
                                Some(format!("work.respond failed: {err}"));
                        }
                    }
                    cx.notify();
                });
                if let Some(target_id) = refreshed_id {
                    conn.load_work_items(None, cx);
                    conn.load_work_item_detail(target_id, cx);
                    conn.load_initiatives(cx);
                    if started_run {
                        conn.refresh_all(cx);
                    }
                }
            });
        })
        .detach();
    }

    /// Validates the active `initiative_panel.draft` via `initiative.check` (including operation
    /// contract and public output reference checks) with epoch + sequence fencing.
    pub fn check_initiative_draft(&self, cx: &mut Context<Self>) {
        let prepared = self.store.update(cx, |s, cx| {
            s.revalidate_workspace_and_work_permissions();
            if !WorkInboxState::role_can_mutate(s.connected_role, s.maintenance_reason.is_some()) {
                return None;
            }
            let draft = s.initiative_panel.draft.as_mut()?;
            if draft.checking || draft.defining {
                return None;
            }
            match draft.build_checked_spec() {
                Ok(spec) => {
                    let workspace = draft.workspace.clone();
                    draft.error = None;
                    draft.json_error = None;
                    if s.active_daemon.is_preview {
                        draft.check_result = Some(InitiativeCheckResult {
                            ok: true,
                            errors: Vec::new(),
                        });
                        cx.notify();
                        return None;
                    }
                    draft.checking = true;
                    draft.check_result = None;
                    cx.notify();
                    Some(InitiativeDefineParams { spec, workspace })
                }
                Err(msg) => {
                    draft.json_error = Some(msg.clone());
                    draft.error = Some(msg.clone());
                    draft.check_result = Some(InitiativeCheckResult {
                        ok: false,
                        errors: vec![msg],
                    });
                    cx.notify();
                    None
                }
            }
        });
        let Some(params) = prepared else {
            return;
        };
        let transport = Arc::clone(&self.transport);
        let expected_gen = transport.current_generation();
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let seq_ref = Arc::clone(&self.initiative_check_seq);
        let req_seq = seq_ref.fetch_add(1, Ordering::AcqRel) + 1;
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(expected_gen, Method::InitiativeCheck, json!(params))
                        .await?;
                    serde_json::from_value::<InitiativeCheckResult>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch
                || seq_ref.load(Ordering::Acquire) != req_seq
            {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    if let Some(draft) = s.initiative_panel.draft.as_mut() {
                        draft.checking = false;
                        match res {
                            Ok(Ok(report)) => {
                                draft.error = if report.ok {
                                    None
                                } else {
                                    Some(report.errors.join("; "))
                                };
                                draft.check_result = Some(report);
                            }
                            Ok(Err(err)) => {
                                let msg = err.to_string();
                                draft.error = Some(msg.clone());
                                draft.check_result = Some(InitiativeCheckResult {
                                    ok: false,
                                    errors: vec![msg],
                                });
                            }
                            Err(err) => {
                                draft.error = Some(format!("initiative.check failed: {err}"));
                            }
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Defines the active `initiative_panel.draft` via `initiative.define`.
    pub fn define_initiative_draft(&self, cx: &mut Context<Self>) {
        let prepared = self.store.update(cx, |s, cx| {
            s.revalidate_workspace_and_work_permissions();
            if !WorkInboxState::role_can_mutate(s.connected_role, s.maintenance_reason.is_some()) {
                s.initiative_panel.error =
                    Some("Your current role cannot define initiatives.".to_string());
                cx.notify();
                return None;
            }
            let draft = s.initiative_panel.draft.as_mut()?;
            if draft.defining {
                return None;
            }
            match draft.build_checked_spec() {
                Ok(spec) => {
                    let workspace = draft.workspace.clone();
                    draft.error = None;
                    draft.json_error = None;
                    draft.defining = true;
                    cx.notify();
                    Some((
                        InitiativeDefineParams { spec, workspace },
                        s.active_daemon.is_preview,
                    ))
                }
                Err(msg) => {
                    draft.json_error = Some(msg.clone());
                    draft.error = Some(msg);
                    cx.notify();
                    None
                }
            }
        });
        let Some((params, preview)) = prepared else {
            return;
        };
        if preview {
            self.store.update(cx, |s, cx| {
                let view = initial_initiative_view(&params.spec, 1_734_000_000_000);
                let id = view.id.clone();
                if let Err(errors) = check_initiative_spec(&params.spec) {
                    if let Some(d) = s.initiative_panel.draft.as_mut() {
                        d.defining = false;
                        d.error = Some(errors.join("; "));
                    }
                    cx.notify();
                    return;
                }
                s.initiatives.retain(|it| it.id != id);
                s.initiatives.insert(0, view);
                if let Some(ws) = params.workspace {
                    s.initiative_panel.start_workspace.insert(id.clone(), ws);
                }
                s.work_inbox.highlighted_initiative_id = Some(id.clone());
                s.initiative_panel.draft = None;
                s.initiative_panel.error = None;
                s.status_notice = Some(StatusNotice {
                    message: format!("Defined initiative `{id}`"),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let expected_gen = transport.current_generation();
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let default_ws = params.workspace.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::InitiativeDefine,
                            json!(params),
                        )
                        .await?;
                    serde_json::from_value::<InitiativeView>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            // best-effort: desktop window may close while initiative.define is in flight.
            let _ = entity.update(cx, |conn, cx| {
                let mut ok = false;
                conn.store.update(cx, |s, cx| {
                    if let Some(d) = s.initiative_panel.draft.as_mut() {
                        d.defining = false;
                    }
                    match res {
                        Ok(Ok(view)) => {
                            ok = true;
                            let id = view.id.clone();
                            s.initiatives.retain(|it| it.id != id);
                            s.initiatives.insert(0, view);
                            if let Some(ref ws) = default_ws {
                                s.initiative_panel
                                    .start_workspace
                                    .insert(id.clone(), ws.clone());
                            }
                            s.work_inbox.highlighted_initiative_id = Some(id.clone());
                            s.initiative_panel.draft = None;
                            s.initiative_panel.error = None;
                            s.status_notice = Some(StatusNotice {
                                message: format!("Defined initiative `{id}`"),
                                is_error: false,
                            });
                        }
                        Ok(Err(err)) => {
                            let msg = err.to_string();
                            if let Some(d) = s.initiative_panel.draft.as_mut() {
                                d.error = Some(msg.clone());
                            }
                            s.initiative_panel.error = Some(msg.clone());
                            s.status_notice = Some(StatusNotice {
                                message: msg,
                                is_error: true,
                            });
                        }
                        Err(err) => {
                            let msg = format!("initiative.define failed: {err}");
                            if let Some(d) = s.initiative_panel.draft.as_mut() {
                                d.error = Some(msg.clone());
                            }
                            s.initiative_panel.error = Some(msg);
                        }
                    }
                    cx.notify();
                });
                if ok {
                    conn.load_initiatives(cx);
                }
            });
        })
        .detach();
    }

    /// Starts a defined initiative via `initiative.start { id, workspace, work_item }`,
    /// optionally continuing an existing Work Item into the initiative.
    pub fn start_initiative(
        &self,
        id: String,
        workspace: Option<String>,
        work_item: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let prepared = self.store.update(cx, |s, cx| {
            s.revalidate_workspace_and_work_permissions();
            if !WorkInboxState::role_can_mutate(s.connected_role, s.maintenance_reason.is_some())
                || s.initiative_panel.starting_id.is_some()
            {
                return None;
            }
            let workspace = workspace
                .map(|w| w.trim().to_string())
                .filter(|w| !w.is_empty());
            let work_item = work_item
                .map(|w| w.trim().to_string())
                .filter(|w| !w.is_empty());
            s.initiative_panel.starting_id = Some(id.clone());
            s.initiative_panel.error = None;
            cx.notify();
            Some((
                InitiativeStartParams {
                    id,
                    workspace,
                    work_item,
                },
                s.active_daemon.is_preview,
            ))
        });
        let Some((params, preview)) = prepared else {
            return;
        };
        if preview {
            self.store.update(cx, |s, cx| {
                s.initiative_panel.starting_id = None;
                let init_id = params.id.clone();
                if let Some(view) = s.initiatives.iter_mut().find(|it| it.id == init_id) {
                    view.state = InitiativeState::Running;
                    if let Some(first) = view.stages.first_mut() {
                        first.status = InitiativeStageStatus::Running;
                        if first.operation.is_some() {
                            first.operation_status = Some(WorkStatus::Requested);
                            first.work_item_id = Some(format!("wi-init-{init_id}-{}", first.id));
                        }
                    }
                }
                if let Some(ref wid) = params.work_item {
                    if let Some(mut item) =
                        s.work_inbox.items.iter().find(|i| &i.id == wid).cloned()
                    {
                        item.initiative_id = Some(init_id.clone());
                        item.status = WorkStatus::Running;
                        item.can_respond = false;
                        item.history.push(WorkHistoryEntry {
                            revision: item.history.len() as u64 + 1,
                            status: WorkStatus::Running,
                            kind: "initiative_started".to_string(),
                            at_ms: None,
                            actor: Some("preview".to_string()),
                            project: item.project.clone(),
                            workflow: None,
                            operation: None,
                            stage_id: None,
                            run_id: None,
                            initiative_id: Some(init_id.clone()),
                            catalog_revision: None,
                            summary: Some(format!(
                                "Continued work item into initiative `{init_id}`."
                            )),
                        });
                        s.work_inbox.upsert_item(item);
                    }
                }
                s.work_inbox.highlighted_initiative_id = Some(init_id.clone());
                s.status_notice = Some(StatusNotice {
                    message: format!("Started initiative `{init_id}`"),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let expected_gen = transport.current_generation();
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let linked_work_item = params.work_item.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(expected_gen, Method::InitiativeStart, json!(params))
                        .await?;
                    serde_json::from_value::<InitiativeView>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            // best-effort: desktop window may close while initiative.start is in flight.
            let _ = entity.update(cx, |conn, cx| {
                let mut ok = false;
                conn.store.update(cx, |s, cx| {
                    s.initiative_panel.starting_id = None;
                    match res {
                        Ok(Ok(view)) => {
                            ok = true;
                            let id = view.id.clone();
                            if let Some(existing) = s.initiatives.iter_mut().find(|it| it.id == id)
                            {
                                *existing = view;
                            } else {
                                s.initiatives.insert(0, view);
                            }
                            s.work_inbox.highlighted_initiative_id = Some(id.clone());
                            s.initiative_panel.error = None;
                            s.status_notice = Some(StatusNotice {
                                message: format!("Started initiative `{id}`"),
                                is_error: false,
                            });
                        }
                        Ok(Err(err)) => {
                            let msg = err.to_string();
                            s.initiative_panel.error = Some(msg.clone());
                            s.status_notice = Some(StatusNotice {
                                message: msg,
                                is_error: true,
                            });
                        }
                        Err(err) => {
                            let msg = format!("initiative.start failed: {err}");
                            s.initiative_panel.error = Some(msg);
                        }
                    }
                    cx.notify();
                });
                if ok {
                    conn.load_initiatives(cx);
                    conn.load_work_items(None, cx);
                    if let Some(wid) = linked_work_item {
                        conn.load_work_item_detail(wid, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// Opens a run session by ID, fetching `run.get` if the run is not yet cached locally.
    pub fn open_run_by_id(&self, run_id_raw: String, cx: &mut Context<Self>) {
        let already_loaded = self
            .store
            .read(cx)
            .runs
            .iter()
            .any(|r| r.id.as_str() == run_id_raw);
        if already_loaded || self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                s.switch_session(&run_id_raw);
                cx.notify();
            });
            self.sync_active_session_data(cx);
            return;
        }
        let Ok(parsed_id) = RunId::parse(&run_id_raw) else {
            self.store.update(cx, |s, cx| {
                s.status_notice = Some(StatusNotice {
                    message: format!("Invalid run identifier `{run_id_raw}`"),
                    is_error: true,
                });
                cx.notify();
            });
            return;
        };
        let transport = Arc::clone(&self.transport);
        let expected_gen = transport.current_generation();
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::RunGet,
                            json!(RunIdParams { run_id: parsed_id }),
                        )
                        .await?;
                    serde_json::from_value::<RunView>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            // best-effort: desktop window may close while run.get is in flight.
            let _ = entity.update(cx, |conn, cx| {
                let mut opened = false;
                conn.store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(run)) => {
                            let id = run.id.clone();
                            opened = s.take_awaited_run(run);
                            if opened {
                                s.switch_session(id.as_str());
                            }
                        }
                        Ok(Err(err)) => {
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(err) => {
                            s.status_notice = Some(StatusNotice {
                                message: format!("run.get failed: {err}"),
                                is_error: true,
                            });
                        }
                    }
                    cx.notify();
                });
                if opened {
                    conn.sync_active_session_data(cx);
                }
            });
        })
        .detach();
    }
}
