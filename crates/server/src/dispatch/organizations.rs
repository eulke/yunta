//! Organization and team directory persistence, visibility redaction, and
//! delegated workspace administration guards over the single versioned
//! `catalog` stream in `workspace_events`.

use super::workspaces::{conflict, denied, manager, role_access_cap, Catalog};
use super::*;
use yunta_domain::organizations::{
    subject_matches_principal, Organization, OrganizationListResult, OrganizationRemoveParams,
    OrganizationSaveParams, Team, TeamListParams, TeamListResult, TeamRemoveParams, TeamSaveParams,
};
use yunta_domain::routing::AutomationRule;
use yunta_domain::workspaces::{Access, Member, Workspace};
use yunta_protocol::methods::EmptyParams;

impl Catalog {
    fn is_human_unscoped(auth: &AuthContext) -> bool {
        auth.project.is_none() && role_access_cap(auth.role).is_some()
    }

    pub(super) fn is_org_owner(&self, org_id: &str, auth: &AuthContext) -> bool {
        Self::is_human_unscoped(auth)
            && self
                .organizations
                .iter()
                .find(|o| o.id == org_id)
                .is_some_and(|o| o.has_owner(auth.principal()))
    }

    pub(super) fn owns_any_organization(&self, auth: &AuthContext) -> bool {
        Self::is_human_unscoped(auth)
            && self
                .organizations
                .iter()
                .any(|o| o.has_owner(auth.principal()))
    }

    pub(super) fn subject_matches_auth(&self, subject: &str, auth: &AuthContext) -> bool {
        if let Some(team_id) = subject.strip_prefix("team:") {
            return self
                .teams
                .iter()
                .find(|t| t.id == team_id)
                .is_some_and(|t| t.has_member(auth.principal()));
        }
        subject_matches_principal(subject, auth.principal())
    }

    pub(super) fn is_workspace_admin(&self, workspace: &Workspace, auth: &AuthContext) -> bool {
        Self::is_human_unscoped(auth)
            && workspace.administrators.iter().any(|subject| {
                if let Some(team_id) = subject.strip_prefix("team:") {
                    self.teams
                        .iter()
                        .find(|t| t.id == team_id)
                        .is_some_and(|t| {
                            workspace.organization.as_deref() == Some(t.organization.as_str())
                                && t.has_member(auth.principal())
                        })
                } else {
                    subject_matches_principal(subject, auth.principal())
                }
            })
    }

    pub(super) fn can_configure_workspace(
        &self,
        workspace: &Workspace,
        auth: &AuthContext,
    ) -> bool {
        manager(auth)
            || workspace
                .organization
                .as_deref()
                .is_some_and(|oid| self.is_org_owner(oid, auth))
    }

    /// Derives effective in-memory `team:<id>` workspace grants from the loaded directory
    /// without mutating or persisting the raw catalog records.
    pub(super) fn expand_in_memory(&mut self) {
        self.raw_items = self.items.clone();
        for workspace in &mut self.items {
            expand_workspace_teams(workspace, &self.teams);
        }
    }

    pub(super) fn visible_organizations(&self, auth: &AuthContext) -> OrganizationListResult {
        if role_access_cap(auth.role).is_none() {
            return OrganizationListResult::default();
        }
        let is_global = manager(auth);
        let raw_workspaces = self.raw_workspaces();
        let mut managed_ids = Vec::new();
        let items = self
            .organizations
            .iter()
            .filter_map(|org| {
                if is_global || self.is_org_owner(&org.id, auth) {
                    managed_ids.push(org.id.clone());
                    return Some(org.clone());
                }
                let admin_workspaces: Vec<&Workspace> = raw_workspaces
                    .iter()
                    .filter(|w| {
                        w.organization.as_deref() == Some(org.id.as_str())
                            && self.is_workspace_admin(w, auth)
                    })
                    .collect();
                let member_of_org_team = auth.project.is_none()
                    && self
                        .teams
                        .iter()
                        .any(|t| t.organization == org.id && t.has_member(auth.principal()));
                let visible_projects: Vec<String> = org
                    .projects
                    .iter()
                    .filter(|project| {
                        auth.project
                            .as_deref()
                            .is_none_or(|scoped| scoped == project.as_str())
                            && (self.accessible(auth, project, Access::Read)
                                || admin_workspaces
                                    .iter()
                                    .any(|w| w.projects.iter().any(|p| p == *project)))
                    })
                    .cloned()
                    .collect();
                if visible_projects.is_empty() && admin_workspaces.is_empty() && !member_of_org_team
                {
                    return None;
                }
                Some(Organization {
                    id: org.id.clone(),
                    name: org.name.clone(),
                    revision: org.revision,
                    owners: Vec::new(),
                    projects: visible_projects,
                })
            })
            .collect();
        OrganizationListResult {
            items,
            can_manage: is_global || !managed_ids.is_empty(),
            can_create: is_global,
            managed_ids,
        }
    }

    pub(super) fn visible_teams(
        &self,
        auth: &AuthContext,
        organization: Option<&str>,
    ) -> TeamListResult {
        if role_access_cap(auth.role).is_none() {
            return TeamListResult::default();
        }
        let is_global = manager(auth);
        let raw_workspaces = self.raw_workspaces();
        let items = self
            .teams
            .iter()
            .filter(|t| organization.is_none_or(|org_id| t.organization == org_id))
            .filter_map(|team| {
                if is_global || self.is_org_owner(&team.organization, auth) {
                    return Some(team.clone());
                }
                if !team.has_member(auth.principal()) {
                    return None;
                }
                let members = team
                    .members
                    .iter()
                    .filter(|s| subject_matches_principal(s, auth.principal()))
                    .cloned()
                    .collect();
                let projects: Vec<String> = team
                    .projects
                    .iter()
                    .filter(|p| {
                        auth.project
                            .as_deref()
                            .is_none_or(|scoped| scoped == p.as_str())
                            && self.accessible(auth, p, Access::Read)
                    })
                    .cloned()
                    .collect();
                if let Some(scoped) = auth.project.as_deref() {
                    let team_subject = format!("team:{}", team.id);
                    let grants_scoped = raw_workspaces.iter().any(|w| {
                        w.organization.as_deref() == Some(team.organization.as_str())
                            && w.members
                                .iter()
                                .any(|m| m.subject == team_subject && m.project == scoped)
                    }) && self.accessible(auth, scoped, Access::Read);
                    if projects.is_empty() && !grants_scoped {
                        return None;
                    }
                }
                Some(Team {
                    id: team.id.clone(),
                    name: team.name.clone(),
                    revision: team.revision,
                    organization: team.organization.clone(),
                    members,
                    projects,
                })
            })
            .collect();
        let can_manage = if is_global {
            true
        } else if let Some(org_id) = organization {
            self.is_org_owner(org_id, auth)
        } else {
            self.owns_any_organization(auth)
        };
        TeamListResult { items, can_manage }
    }
}

pub(super) fn expand_workspace_teams(workspace: &mut Workspace, teams: &[Team]) {
    let Some(org_id) = workspace.organization.as_deref() else {
        return;
    };
    let mut expanded = Vec::new();
    for grant in &workspace.members {
        let Some(team_id) = grant.subject.strip_prefix("team:") else {
            continue;
        };
        let Some(team) = teams
            .iter()
            .find(|t| t.id == team_id && t.organization == org_id)
        else {
            continue;
        };
        for member in &team.members {
            if member.starts_with("team:") {
                continue;
            }
            expanded.push(Member {
                subject: member.clone(),
                project: grant.project.clone(),
                access: grant.access,
            });
        }
    }
    workspace.members.extend(expanded);
}

fn workspace_admin_scope_err() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Forbidden,
        Some("workspace_admin_scope"),
        "Workspace administrators can only update the members of their workspace and its rules without a workflow.",
    )
}

fn workspace_self_elevation_err() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Forbidden,
        Some("workspace_self_elevation"),
        "Workspace administrators cannot grant or elevate their own project access.",
    )
}

fn organization_admin_scope_err() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Forbidden,
        Some("organization_admin_scope"),
        "Organization owners cannot change registered project assignments.",
    )
}

impl Dispatcher {
    /// Authorizes `workspace.save`, checks optimistic concurrency, and returns the
    /// persisted workspace record. Delegated workspace administrators patch only the members and
    /// the defaults of the rules onto the existing record, which keeps what is hidden from them.
    pub(super) fn prepare_workspace_save(
        &self,
        catalog: &Catalog,
        mut incoming: Workspace,
        auth: &AuthContext,
    ) -> Result<Workspace, ProtocolError> {
        incoming.clear_derived();
        let existing = catalog.items.iter().find(|w| w.id == incoming.id);
        if manager(auth) {
            let expected = existing.map_or(0, |w| w.revision);
            if incoming.revision != expected {
                return Err(conflict());
            }
            return Ok(incoming);
        }
        if let Some(org_id) = incoming.organization.as_deref() {
            if catalog.is_org_owner(org_id, auth) {
                if let Some(old) = existing {
                    if old.organization.as_deref() != Some(org_id) {
                        return Err(denied());
                    }
                    if incoming.revision != old.revision {
                        return Err(conflict());
                    }
                } else if incoming.revision != 0 {
                    return Err(conflict());
                }
                return Ok(incoming);
            }
        }
        let Some(old) = existing else {
            return Err(denied());
        };
        if !catalog.is_workspace_admin(old, auth) {
            return Err(denied());
        }
        if incoming.revision != old.revision {
            return Err(conflict());
        }
        self.apply_delegated_workspace_patch(catalog, old, incoming, auth)
    }

    /// Merges into `old` only what a delegated workspace administrator edits, the members and the
    /// defaults of the rules, and refuses any edit to the rest and any self-elevation. A rule with a
    /// workflow starts work by itself, so it is for whoever configures the workspace.
    fn apply_delegated_workspace_patch(
        &self,
        catalog: &Catalog,
        old: &Workspace,
        incoming: Workspace,
        auth: &AuthContext,
    ) -> Result<Workspace, ProtocolError> {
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
        } = incoming;
        // The rules with a workflow are redacted from delegated admins on read, so one that comes
        // back is an unauthorized hidden-field edit rather than a round-tripped copy.
        if !automations.iter().all(AutomationRule::is_default)
            || id != old.id
            || name != old.name
            || revision != old.revision
            || organization != old.organization
            || projects != old.projects
            || administrators != old.administrators
            || knowledge != old.knowledge
            || operations != old.operations
        {
            return Err(workspace_admin_scope_err());
        }
        let mut merged = old.clone();
        merged.clear_derived();
        merged.members = members;
        merged.automations.retain(|rule| !rule.is_default());
        merged.automations.extend(automations);
        // Prevent any direct, group:, or team: self-elevation.
        for grant in &merged.members {
            if catalog.subject_matches_auth(&grant.subject, auth) {
                let preserved = old.members.iter().any(|prev| {
                    prev.subject == grant.subject
                        && prev.project == grant.project
                        && prev.access >= grant.access
                });
                if !preserved {
                    return Err(workspace_self_elevation_err());
                }
            }
        }
        let mut old_effective = old.clone();
        expand_workspace_teams(&mut old_effective, &catalog.teams);
        let mut new_effective = merged.clone();
        expand_workspace_teams(&mut new_effective, &catalog.teams);
        for project in &merged.projects {
            let before = old_effective.grant(auth.principal(), project);
            let after = new_effective.grant(auth.principal(), project);
            if after > before {
                return Err(workspace_self_elevation_err());
            }
        }
        Ok(merged)
    }

    pub(super) fn authorize_workspace_remove(
        &self,
        catalog: &Catalog,
        id: &str,
        revision: u64,
        auth: &AuthContext,
    ) -> Result<(), ProtocolError> {
        let existing = catalog.get(id)?;
        if !catalog.can_configure_workspace(existing, auth) {
            return Err(denied());
        }
        if existing.revision != revision {
            return Err(conflict());
        }
        Ok(())
    }

    pub(super) fn verify_registered_projects(
        &self,
        projects: &[String],
    ) -> Result<(), ProtocolError> {
        for project in projects {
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
        Ok(())
    }

    pub(super) fn organization_method(
        &self,
        method: &str,
        params: Value,
        auth: &AuthContext,
    ) -> Result<Answer, ProtocolError> {
        let _guard = self.project_register_lock.lock().map_err(|_| conflict())?;
        if method == "organization.list" {
            let _: EmptyParams = parse_params(params)?;
            let catalog = self.catalog()?;
            return to_val(catalog.visible_organizations(auth));
        }
        let mut catalog = self.load_persisted_catalog()?;
        let result = if method == "organization.save" {
            let OrganizationSaveParams { mut organization } = parse_params(params)?;
            let existing = catalog
                .organizations
                .iter()
                .find(|o| o.id == organization.id)
                .cloned();
            if manager(auth) {
                let expected = existing.as_ref().map_or(0, |o| o.revision);
                if organization.revision != expected {
                    return Err(conflict());
                }
            } else if let Some(ref old) = existing {
                if !catalog.is_org_owner(&old.id, auth) {
                    return Err(denied());
                }
                if organization.revision != old.revision {
                    return Err(conflict());
                }
                if organization.projects != old.projects {
                    return Err(organization_admin_scope_err());
                }
            } else {
                return Err(denied());
            }
            organization
                .validate(&catalog.organizations, &catalog.teams, &catalog.items)
                .map_err(|msg| ProtocolError::invalid("organization", msg))?;
            self.verify_registered_projects(&organization.projects)?;
            // A name can return after removal. Clear the old choice before the
            // new owner becomes visible, even if a previous removal stopped early.
            if existing.is_none() {
                self.connectors.forget_delivery(&organization.id)?;
            }
            catalog.revision = catalog.revision.checked_add(1).ok_or_else(conflict)?;
            catalog.actor = auth.actor_id.clone();
            organization.revision = catalog.revision.unsigned_abs();
            if existing.is_none() {
                catalog.defaults.register(&organization);
            }
            catalog.organizations.retain(|o| o.id != organization.id);
            catalog.organizations.push(organization.clone());
            catalog.organizations.sort_by(|a, b| a.id.cmp(&b.id));
            to_val(organization)?
        } else {
            let p: OrganizationRemoveParams = parse_params(params)?;
            if !manager(auth) {
                return Err(denied());
            }
            let existing = catalog
                .organizations
                .iter()
                .find(|o| o.id == p.id)
                .ok_or_else(denied)?;
            if existing.revision != p.revision {
                return Err(conflict());
            }
            let has_teams = catalog.teams.iter().any(|t| t.organization == p.id);
            if self.connectors.registry()?.owns(&p.id) {
                return Err(ProtocolError::refused(
                    "organization_in_use",
                    "Revoke the organization's connections and finish removing its credentials first.",
                ));
            }
            let has_workspaces = catalog
                .items
                .iter()
                .any(|w| w.organization.as_deref() == Some(p.id.as_str()));
            if has_teams || has_workspaces {
                return Err(ProtocolError::refused(
                    "organization_in_use",
                    "Remove all teams and workspaces in this organization first.",
                ));
            }
            catalog.revision = catalog.revision.checked_add(1).ok_or_else(conflict)?;
            catalog.actor = auth.actor_id.clone();
            catalog.organizations.retain(|o| o.id != p.id);
            catalog.defaults.forget(&p.id);
            to_val(AckResult {
                ok: true,
                detail: None,
            })?
        };
        self.save_catalog(&catalog)?;
        Ok(result)
    }

    pub(super) fn team_method(
        &self,
        method: &str,
        params: Value,
        auth: &AuthContext,
    ) -> Result<Answer, ProtocolError> {
        let _guard = self.project_register_lock.lock().map_err(|_| conflict())?;
        if method == "team.list" {
            let p: TeamListParams = parse_params(params)?;
            let catalog = self.catalog()?;
            return to_val(catalog.visible_teams(auth, p.organization.as_deref()));
        }
        let mut catalog = self.load_persisted_catalog()?;
        let result = if method == "team.save" {
            let TeamSaveParams { mut team } = parse_params(params)?;
            let existing = catalog.teams.iter().find(|t| t.id == team.id).cloned();
            let allowed = manager(auth)
                || (catalog.is_org_owner(&team.organization, auth)
                    && existing
                        .as_ref()
                        .is_none_or(|old| old.organization == team.organization));
            if !allowed {
                return Err(denied());
            }
            let expected = existing.as_ref().map_or(0, |t| t.revision);
            if team.revision != expected {
                return Err(conflict());
            }
            team.validate(&catalog.organizations, &catalog.teams)
                .map_err(|msg| ProtocolError::invalid("team", msg))?;
            self.verify_registered_projects(&team.projects)?;
            catalog.revision = catalog.revision.checked_add(1).ok_or_else(conflict)?;
            catalog.actor = auth.actor_id.clone();
            team.revision = catalog.revision.unsigned_abs();
            catalog.teams.retain(|t| t.id != team.id);
            catalog.teams.push(team.clone());
            catalog.teams.sort_by(|a, b| a.id.cmp(&b.id));
            to_val(team)?
        } else {
            let p: TeamRemoveParams = parse_params(params)?;
            let existing = catalog
                .teams
                .iter()
                .find(|t| t.id == p.id)
                .ok_or_else(denied)?;
            let allowed = manager(auth) || catalog.is_org_owner(&existing.organization, auth);
            if !allowed {
                return Err(denied());
            }
            if existing.revision != p.revision {
                return Err(conflict());
            }
            let subject = format!("team:{}", p.id);
            let referenced = catalog.items.iter().any(|w| {
                w.members.iter().any(|m| m.subject == subject)
                    || w.administrators.iter().any(|a| a == &subject)
            });
            if referenced {
                return Err(ProtocolError::refused(
                    "team_in_use",
                    "Remove all workspace grants and administrator references to this team first.",
                ));
            }
            catalog.revision = catalog.revision.checked_add(1).ok_or_else(conflict)?;
            catalog.actor = auth.actor_id.clone();
            catalog.teams.retain(|t| t.id != p.id);
            to_val(AckResult {
                ok: true,
                detail: None,
            })?
        };
        self.save_catalog(&catalog)?;
        Ok(result)
    }
}
