//! One catalog revision binds project grants, channel ownership and published operations.
//! Removing the final workspace keeps the installation managed even when the catalog is empty.

use super::*;
use serde::{Deserialize, Serialize};
use yunta_domain::workspaces::*;
use yunta_protocol::methods::Role;

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Catalog {
    pub revision: i64,
    pub items: Vec<Workspace>,
    actor: String,
}

pub(super) fn denied() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Forbidden,
        Some("workspace_access"),
        "No authorized destination. Check the workspace, project and your membership.",
    )
}

pub(super) fn conflict() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Conflict,
        Some("workspace_revision"),
        "The record changed. Refresh it and try again.",
    )
}

pub(super) fn storage_error(_: serde_json::Error) -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Internal,
        Some("workspace_data"),
        "Cannot read or write the workspace history.",
    )
}

pub(super) fn manager(auth: &AuthContext) -> bool {
    auth.role == Role::Admin && auth.project.is_none()
}

pub(super) fn permitted(w: &Workspace, auth: &AuthContext, project: &str, level: Access) -> bool {
    w.projects.iter().any(|p| p == project)
        && auth.project.as_deref().is_none_or(|s| s == project)
        && (manager(auth)
            || w.grant(&auth.actor_id, &auth.groups, project)
                .is_some_and(|a| a >= level))
}

impl Catalog {
    pub fn get(&self, id: &str) -> Result<&Workspace, ProtocolError> {
        self.items.iter().find(|w| w.id == id).ok_or_else(denied)
    }

    pub fn operation(
        &self,
        consumer: &str,
        name: &str,
    ) -> Result<(&Workspace, &Operation), ProtocolError> {
        self.items
            .iter()
            .find_map(|owner| {
                owner
                    .operations
                    .iter()
                    .find(|op| op.name == name && op.consumers.iter().any(|c| c == consumer))
                    .map(|op| (owner, op))
            })
            .ok_or_else(denied)
    }

    pub fn accessible(&self, auth: &AuthContext, project: &str, level: Access) -> bool {
        self.revision == 0
            || manager(auth)
            || self
                .items
                .iter()
                .any(|w| permitted(w, auth, project, level))
    }

    fn visible(&self, auth: &AuthContext) -> WorkspaceListResult {
        let can_manage = manager(auth);
        let items = self
            .items
            .iter()
            .filter_map(|w| {
                let mut out = w.clone();
                if !can_manage {
                    out.projects.retain(|p| permitted(w, auth, p, Access::Read));
                    if out.projects.is_empty() {
                        return None;
                    }
                    out.members = w
                        .projects
                        .iter()
                        .filter(|p| out.projects.contains(p))
                        .filter_map(|project| {
                            let grant = w.grant(&auth.actor_id, &auth.groups, project)?;
                            let cap = match auth.role {
                                Role::Viewer => Access::Read,
                                Role::Runner => Access::Run,
                                _ => Access::Approve,
                            };
                            Some(Member {
                                subject: auth.actor_id.clone(),
                                slack_user_id: None,
                                project: project.clone(),
                                access: grant.min(cap),
                            })
                        })
                        .collect();
                    out.operations.clear();
                    out.channels.clear();
                }
                out.available_operations = self
                    .items
                    .iter()
                    .flat_map(|o| &o.operations)
                    .filter(|op| op.consumers.contains(&w.id))
                    .map(|op| op.name.clone())
                    .collect();
                Some(out)
            })
            .collect();
        WorkspaceListResult { items, can_manage }
    }
}

impl Dispatcher {
    pub(super) fn catalog(&self) -> Result<Catalog, ProtocolError> {
        let Some((_, body)) = self
            .engine
            .store_arc()
            .workspace_head("catalog")
            .map_err(store_err)?
        else {
            return Ok(Catalog::default());
        };
        serde_json::from_str(&body).map_err(storage_error)
    }

    pub(super) fn require_unbound_project(&self, project: &str) -> Result<(), ProtocolError> {
        if self
            .catalog()?
            .items
            .iter()
            .any(|w| w.projects.iter().any(|p| p == project))
        {
            return Err(ProtocolError::refused(
                "workspace_project_in_use",
                "Remove all workspace references before changing this project registration.",
            ));
        }
        Ok(())
    }

    pub(super) fn workspace_method(
        &self,
        method: &str,
        params: Value,
        auth: &AuthContext,
    ) -> Result<Value, ProtocolError> {
        let _guard = self.project_register_lock.lock().map_err(|_| conflict())?;
        let mut catalog = self.catalog()?;
        match method {
            "workspace.list" => return to_val(catalog.visible(auth)),
            "workspace.enabled" => return to_val(catalog.revision > 0),
            _ if !manager(auth) => return Err(denied()),
            _ => {}
        }
        catalog.revision = catalog.revision.checked_add(1).ok_or_else(conflict)?;
        catalog.actor = auth.actor_id.clone();
        let result = if method == "workspace.save" {
            let WorkspaceSaveParams { mut workspace } = parse_params(params)?;
            let expected = catalog
                .items
                .iter()
                .find(|w| w.id == workspace.id)
                .map_or(0, |w| w.revision);
            if workspace.revision != expected {
                return Err(conflict());
            }
            workspace.available_operations.clear();
            workspace
                .validate(&catalog.items)
                .map_err(|msg| ProtocolError::invalid("workspace", msg))?;
            for project in &workspace.projects {
                if self
                    .engine
                    .store_arc()
                    .get_project(project)
                    .map_err(store_err)?
                    .is_none()
                {
                    return Err(ProtocolError::not_found("project", project));
                }
            }
            for op in &workspace.operations {
                if !self.workflow_available(&op.project, &op.workflow)? {
                    return Err(ProtocolError::invalid(
                        "operation_workflow",
                        "Choose an installed project workflow.",
                    ));
                }
            }
            workspace.revision = catalog.revision.unsigned_abs();
            catalog.items.retain(|w| w.id != workspace.id);
            catalog.items.push(workspace.clone());
            catalog.items.sort_by(|a, b| a.id.cmp(&b.id));
            to_val(workspace)?
        } else {
            let p: WorkspaceRemoveParams = parse_params(params)?;
            if catalog.get(&p.id)?.revision != p.revision {
                return Err(conflict());
            }
            if catalog
                .items
                .iter()
                .flat_map(|w| &w.operations)
                .any(|op| op.consumers.contains(&p.id))
            {
                return Err(ProtocolError::refused(
                    "workspace_in_use",
                    "Remove published operation references first.",
                ));
            }
            catalog.items.retain(|w| w.id != p.id);
            to_val(AckResult {
                ok: true,
                detail: None,
            })?
        };
        self.append_record("catalog", catalog.revision, &catalog)?;
        Ok(result)
    }

    pub(super) fn workflow_available(
        &self,
        project: &str,
        workflow: &str,
    ) -> Result<bool, ProtocolError> {
        Ok(self
            .engine_for_project(project)?
            .workflows()
            .list_scoped(false)?
            .iter()
            .any(|w| w.name == workflow))
    }

    pub(super) fn append_record(
        &self,
        stream: &str,
        revision: i64,
        value: &impl Serialize,
    ) -> Result<(), ProtocolError> {
        let body = serde_json::to_string(value).map_err(storage_error)?;
        if !self
            .engine
            .store_arc()
            .append_workspace_event(stream, revision, &body)
            .map_err(store_err)?
        {
            return Err(conflict());
        }
        Ok(())
    }
}
