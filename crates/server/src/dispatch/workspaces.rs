//! One catalog revision binds project grants, routing rules and published operations.
//! Removing the final workspace keeps the installation managed even when the catalog is empty.
//! The stream sequence advances on every change. Only directory edits advance the
//! access revision, so saving defaults alone cannot turn on workspace restrictions.

use super::*;
use serde::{Deserialize, Deserializer, Serialize};
use yunta_domain::routing::AutomationRule;
use yunta_domain::settings::SharedSettings;
use yunta_domain::workspaces::*;
use yunta_protocol::methods::Role;

#[derive(Default)]
pub(super) struct Catalog {
    pub(super) sequence: i64,
    pub(super) defaults: SharedSettings,
    pub revision: i64,
    pub items: Vec<Workspace>,
    pub organizations: Vec<Organization>,
    pub teams: Vec<Team>,
    pub(super) actor: String,
    pub(super) raw_items: Vec<Workspace>,
}

/// On-disk workspace schema excluding caller-derived response fields.
#[derive(Serialize, Deserialize)]
struct PersistedWorkspace {
    id: String,
    name: String,
    #[serde(default)]
    revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    organization: Option<String>,
    projects: Vec<String>,
    #[serde(default)]
    members: Vec<Member>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    administrators: Vec<String>,
    #[serde(default)]
    knowledge: Vec<String>,
    #[serde(default)]
    operations: Vec<Operation>,
    #[serde(
        default,
        deserialize_with = "readable_rules",
        skip_serializing_if = "Vec::is_empty"
    )]
    automations: Vec<AutomationRule>,
}

/// The rules of a saved workspace, without the ones written in a shape this server does not know.
/// Nobody could open any workspace otherwise, not even to write those rules again.
fn readable_rules<'de, D: Deserializer<'de>>(saved: D) -> Result<Vec<AutomationRule>, D::Error> {
    static TOLD: std::sync::Once = std::sync::Once::new();
    let saved = Vec::<Value>::deserialize(saved)?;
    let count = saved.len();
    let rules = saved.into_iter().map(serde_json::from_value);
    let rules: Vec<AutomationRule> = rules.filter_map(Result::ok).collect();
    let left_out = count - rules.len();
    if left_out > 0 {
        TOLD.call_once(|| {
            tracing::warn!(
                left_out,
                "a workspace has saved rules this server cannot read, so they hold for nothing; write them again"
            );
        });
    }
    Ok(rules)
}

impl From<&Workspace> for PersistedWorkspace {
    fn from(w: &Workspace) -> Self {
        let Workspace {
            id,
            name,
            revision,
            organization,
            projects,
            members,
            administrators,
            knowledge,
            operations,
            automations,
            available_operations: _,
            available_contracts: _,
            can_manage: _,
            can_configure: _,
            project_access: _,
        } = w;
        Self {
            id: id.clone(),
            name: name.clone(),
            revision: *revision,
            organization: organization.clone(),
            projects: projects.clone(),
            members: members.clone(),
            administrators: administrators.clone(),
            knowledge: knowledge.clone(),
            operations: operations.clone(),
            automations: automations.clone(),
        }
    }
}

impl From<PersistedWorkspace> for Workspace {
    fn from(w: PersistedWorkspace) -> Self {
        Self {
            id: w.id,
            name: w.name,
            revision: w.revision,
            organization: w.organization,
            projects: w.projects,
            members: w.members,
            administrators: w.administrators,
            knowledge: w.knowledge,
            operations: w.operations,
            automations: w.automations,
            available_operations: Vec::new(),
            available_contracts: Vec::new(),
            can_manage: None,
            can_configure: None,
            project_access: None,
        }
    }
}

/// On-disk catalog snapshot written to the `catalog` stream.
#[derive(Serialize, Deserialize)]
struct PersistedCatalog {
    revision: i64,
    #[serde(default)]
    defaults: SharedSettings,
    items: Vec<PersistedWorkspace>,
    #[serde(default)]
    organizations: Vec<Organization>,
    #[serde(default)]
    teams: Vec<Team>,
    actor: String,
}

impl From<&Catalog> for PersistedCatalog {
    fn from(catalog: &Catalog) -> Self {
        Self {
            revision: catalog.revision,
            defaults: catalog.defaults.clone(),
            items: catalog
                .raw_workspaces()
                .iter()
                .map(PersistedWorkspace::from)
                .collect(),
            organizations: catalog.organizations.clone(),
            teams: catalog.teams.clone(),
            actor: catalog.actor.clone(),
        }
    }
}

impl Catalog {
    fn from_snapshot(sequence: i64, persisted: PersistedCatalog) -> Self {
        Self {
            sequence,
            defaults: persisted.defaults,
            revision: persisted.revision,
            items: persisted.items.into_iter().map(Workspace::from).collect(),
            organizations: persisted.organizations,
            teams: persisted.teams,
            actor: persisted.actor,
            raw_items: Vec::new(),
        }
    }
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

pub(super) fn role_access_cap(role: Role) -> Option<Access> {
    match role {
        Role::Viewer => Some(Access::Read),
        Role::Runner => Some(Access::Run),
        Role::Approver | Role::Admin => Some(Access::Approve),
        Role::Worker | Role::BridgeRelay | Role::Deployer => None,
    }
}

pub(super) fn effective_access(w: &Workspace, auth: &AuthContext, project: &str) -> Option<Access> {
    if !w.projects.iter().any(|p| p == project)
        || auth.project.as_deref().is_some_and(|s| s != project)
    {
        return None;
    }
    if manager(auth) {
        return Some(Access::Approve);
    }
    let cap = role_access_cap(auth.role)?;
    let grant = w.grant(auth.principal(), project)?;
    Some(grant.min(cap))
}

pub(super) fn permitted(w: &Workspace, auth: &AuthContext, project: &str, level: Access) -> bool {
    w.projects.iter().any(|p| p == project)
        && auth.project.as_deref().is_none_or(|s| s == project)
        && (manager(auth)
            || w.grant(auth.principal(), project)
                .is_some_and(|a| a >= level))
}

impl Catalog {
    pub(super) fn raw_workspaces(&self) -> &[Workspace] {
        if self.raw_items.is_empty() {
            &self.items
        } else {
            &self.raw_items
        }
    }

    pub fn get(&self, id: &str) -> Result<&Workspace, ProtocolError> {
        self.items.iter().find(|w| w.id == id).ok_or_else(denied)
    }

    pub fn operation(
        &self,
        consumer: &str,
        name: &str,
    ) -> Result<(&Workspace, &Operation), ProtocolError> {
        let consumer_ws = self.get(consumer)?;
        self.items
            .iter()
            .filter(|owner| owner.organization == consumer_ws.organization)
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

    pub(super) fn project_workspace(
        &self,
        raw_w: &Workspace,
        effective_w: &Workspace,
        auth: &AuthContext,
    ) -> Option<Workspace> {
        role_access_cap(auth.role)?;
        let ws_configure = self.can_configure_workspace(raw_w, auth);
        let ws_manage = ws_configure || self.is_workspace_admin(raw_w, auth);
        let project_access: BTreeMap<String, Access> = raw_w
            .projects
            .iter()
            .filter_map(|project| {
                effective_access(effective_w, auth, project).map(|access| (project.clone(), access))
            })
            .collect();
        if !ws_manage && project_access.is_empty() {
            return None;
        }
        let mut out = raw_w.clone();
        out.clear_derived();
        if !ws_manage {
            out.projects.retain(|p| project_access.contains_key(p));
            out.members = out
                .projects
                .iter()
                .filter_map(|project| {
                    project_access.get(project).copied().map(|access| Member {
                        subject: auth.actor_id.clone(),
                        project: project.clone(),
                        access,
                    })
                })
                .collect();
            out.administrators.clear();
            out.operations.clear();
            out.automations.clear();
        } else if !ws_configure {
            out.automations.retain(AutomationRule::is_default);
        }
        out.can_manage = Some(ws_manage);
        out.can_configure = Some(ws_configure);
        out.project_access = Some(project_access);
        let raw_list = self.raw_workspaces();
        let mut published: Vec<&Operation> = raw_list
            .iter()
            .filter(|o| o.organization == raw_w.organization)
            .flat_map(|o| &o.operations)
            .filter(|op| op.consumers.contains(&raw_w.id))
            .collect();
        published.sort_by(|a, b| a.name.cmp(&b.name));
        out.available_operations = published.iter().map(|op| op.name.clone()).collect();
        out.available_contracts = published
            .iter()
            .map(|op| OperationContract {
                name: op.name.clone(),
                inputs: op.inputs.clone(),
                outputs: op.outputs.clone(),
            })
            .collect();
        Some(out)
    }

    fn visible(&self, auth: &AuthContext) -> WorkspaceListResult {
        if role_access_cap(auth.role).is_none() {
            return WorkspaceListResult {
                items: Vec::new(),
                can_manage: false,
            };
        }
        let can_manage = manager(auth) || self.owns_any_organization(auth);
        let raw_list = self.raw_workspaces();
        let items = raw_list
            .iter()
            .zip(self.items.iter())
            .filter_map(|(raw_w, effective_w)| self.project_workspace(raw_w, effective_w, auth))
            .collect();
        WorkspaceListResult { items, can_manage }
    }
}

impl Dispatcher {
    pub(super) fn load_persisted_catalog(&self) -> Result<Catalog, ProtocolError> {
        let Some((sequence, body)) = self
            .engine
            .store_arc()
            .workspace_head("catalog")
            .map_err(store_err)?
        else {
            return Ok(Catalog::default());
        };
        let persisted: PersistedCatalog = serde_json::from_str(&body).map_err(storage_error)?;
        persisted
            .defaults
            .validate_directory(&persisted.organizations)
            .map_err(|message| {
                ProtocolError::new(ErrorCode::Internal, Some("settings_directory"), message)
            })?;
        Ok(Catalog::from_snapshot(sequence, persisted))
    }

    pub(super) fn save_catalog(&self, catalog: &Catalog) -> Result<(), ProtocolError> {
        let persisted = PersistedCatalog::from(catalog);
        self.append_record(
            "catalog",
            catalog.sequence.checked_add(1).ok_or_else(conflict)?,
            &persisted,
        )
    }

    pub(super) fn catalog(&self) -> Result<Catalog, ProtocolError> {
        let mut catalog = self.load_persisted_catalog()?;
        catalog.expand_in_memory();
        Ok(catalog)
    }

    /// The catalog, for a request that has no meaning on a server without workspaces.
    pub(super) fn managed_catalog(&self) -> Result<Catalog, ProtocolError> {
        let catalog = self.catalog()?;
        if catalog.revision == 0 {
            return Err(ProtocolError::refused(
                "workspace_unconfigured",
                "No workspace catalog is configured.",
            ));
        }
        Ok(catalog)
    }

    pub(super) fn require_unbound_project(&self, project: &str) -> Result<(), ProtocolError> {
        let catalog = self.load_persisted_catalog()?;
        let in_workspace = catalog
            .items
            .iter()
            .any(|w| w.projects.iter().any(|p| p == project));
        let in_org = catalog
            .organizations
            .iter()
            .any(|o| o.projects.iter().any(|p| p == project));
        let in_team = catalog
            .teams
            .iter()
            .any(|t| t.projects.iter().any(|p| p == project));
        if in_workspace || in_org || in_team {
            return Err(ProtocolError::refused(
                "workspace_project_in_use",
                "Remove all organization, team, and workspace references before changing this project registration.",
            ));
        }
        Ok(())
    }

    pub(super) fn workspace_method(
        &self,
        method: &str,
        params: Value,
        auth: &AuthContext,
    ) -> Result<Answer, ProtocolError> {
        let _guard = self.project_register_lock.lock().map_err(|_| conflict())?;
        match method {
            "workspace.list" => {
                let catalog = self.catalog()?;
                return to_val(catalog.visible(auth));
            }
            "workspace.enabled" => {
                let catalog = self.load_persisted_catalog()?;
                return to_val(catalog.revision > 0);
            }
            _ => {}
        }
        let mut catalog = self.load_persisted_catalog()?;
        let result = if method == "workspace.save" {
            let WorkspaceSaveParams { workspace } = parse_params(params)?;
            let mut workspace = self.prepare_workspace_save(&catalog, workspace, auth)?;
            workspace
                .validate_directory(&catalog.items, &catalog.organizations, &catalog.teams)
                .map_err(|msg| ProtocolError::invalid("workspace", msg))?;
            self.verify_registered_projects(&workspace.projects)?;
            for op in &workspace.operations {
                if !self.workflow_available(&op.project, &op.workflow)? {
                    return Err(ProtocolError::invalid(
                        "operation_workflow",
                        "Choose an installed project workflow.",
                    ));
                }
                self.engine_for_project(&op.project)?
                    .validate_operation_contract_definition(
                        yunta_engine::engine::OperationContractDefinition {
                            operation_name: &op.name,
                            workflow: &op.workflow,
                            allowed_inputs: &op.inputs,
                            declared_outputs: &op.outputs,
                            allow_person: false,
                        },
                    )
                    .map_err(|msg| ProtocolError::invalid("operation_contract", msg))?;
            }
            for rule in &workspace.automations {
                let (Some(project), Some(workflow)) = (&rule.project, &rule.workflow) else {
                    continue;
                };
                if !self.workflow_available(project, workflow)? {
                    return Err(ProtocolError::invalid(
                        "automation_workflow",
                        "Choose an installed project workflow for each automation rule.",
                    ));
                }
            }
            catalog.revision = catalog.revision.checked_add(1).ok_or_else(conflict)?;
            catalog.actor = auth.actor_id.clone();
            workspace.revision = catalog.revision.unsigned_abs();
            catalog.items.retain(|w| w.id != workspace.id);
            catalog.items.push(workspace.clone());
            catalog.items.sort_by(|a, b| a.id.cmp(&b.id));
            self.save_catalog(&catalog)?;
            let mut effective_w = workspace.clone();
            super::organizations::expand_workspace_teams(&mut effective_w, &catalog.teams);
            let projected = catalog
                .project_workspace(&workspace, &effective_w, auth)
                .unwrap_or_else(|| {
                    let mut fallback = workspace;
                    fallback.clear_derived();
                    fallback
                });
            return to_val(projected);
        } else {
            let p: WorkspaceRemoveParams = parse_params(params)?;
            self.authorize_workspace_remove(&catalog, &p.id, p.revision, auth)?;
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
            catalog.revision = catalog.revision.checked_add(1).ok_or_else(conflict)?;
            catalog.actor = auth.actor_id.clone();
            catalog.items.retain(|w| w.id != p.id);
            to_val(AckResult {
                ok: true,
                detail: None,
            })?
        };
        self.save_catalog(&catalog)?;
        Ok(result)
    }

    pub(super) fn workflow_available(
        &self,
        project: &str,
        workflow: &str,
    ) -> Result<bool, ProtocolError> {
        use yunta_engine::workflows::{is_unsafe_implicit_init_root, WorkflowStore};

        let peer;
        let workflows = if let Some(root) = self.peer_project_root(project.trim())? {
            let person = self.engine.person_root();
            if is_unsafe_implicit_init_root(&root, person, &self.engine.host_paths().home) {
                return Err(ProtocolError::refused(
                    "unsafe_project_root",
                    "The project folder cannot be the filesystem root, home or personal configuration directory.",
                ));
            }
            peer = WorkflowStore::new(root, person.to_path_buf());
            &peer
        } else {
            self.engine.workflows()
        };
        Ok(workflows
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
