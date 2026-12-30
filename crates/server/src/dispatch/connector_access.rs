//! One projection supplies Settings and authorizes each change. Recheck the
//! directory after calls to outside services, under the same lock as owner edits.

use std::collections::BTreeSet;

use yunta_domain::id::BridgeName;
use yunta_domain::organizations::{is_valid_workspace_subject, Organization};
use yunta_domain::workspaces::Access;
use yunta_protocol::connectors::{ConnectorAccess, ConnectorPermissions};
use yunta_protocol::error::ProtocolError;

use super::workspaces::{conflict, denied, manager, role_access_cap, Catalog};
use super::{require_project_access, AuthContext, Dispatcher};
use crate::auth::Transport;
use crate::connectors::{Connection, Registry};

impl Catalog {
    pub(super) fn owning_organization(&self, project: &str) -> Option<&Organization> {
        self.organizations
            .iter()
            .find(|org| org.projects.iter().any(|p| p == project))
    }

    pub(super) fn check_connector_project(
        &self,
        auth: &AuthContext,
        project: &str,
    ) -> Result<(), ProtocolError> {
        require_project_access(auth, project, "read connector settings for")?;
        if role_access_cap(auth.role).is_none() || !self.accessible(auth, project, Access::Read) {
            return Err(denied());
        }
        Ok(())
    }

    pub(super) fn connector_owner(&self, auth: &AuthContext, organization: Option<&str>) -> bool {
        if auth.transport != Transport::Protected || auth.project.is_some() {
            return false;
        }
        match organization {
            None => manager(auth),
            Some(id) => {
                self.organizations.iter().any(|org| org.id == id)
                    && (manager(auth) || self.is_org_owner(id, auth))
            }
        }
    }

    pub(super) fn connector_permissions(
        &self,
        auth: &AuthContext,
        entry: &Connection,
    ) -> Option<ConnectorPermissions> {
        if auth.transport != Transport::Protected
            || auth.project.is_some()
            || role_access_cap(auth.role).is_none()
        {
            return None;
        }
        let owner = entry.organization.as_deref();
        if owner.is_some_and(|id| !self.organizations.iter().any(|org| org.id == id)) {
            return None;
        }
        let delegate = self.connector_owner(auth, owner);
        let has = |subjects: &BTreeSet<String>| {
            delegate
                || subjects
                    .iter()
                    .any(|s| self.connector_subject(s, owner) && self.subject_matches_auth(s, auth))
        };
        let edit_routes = has(&entry.access.editors);
        let manage = has(&entry.access.managers);
        let rotate = has(&entry.access.rotators);
        let reviewer = has(&entry.access.approvers);
        let approve = reviewer
            && !entry.removing()
            && entry.requester().is_some_and(|by| by != auth.actor_id);
        (edit_routes || manage || rotate || approve).then_some(ConnectorPermissions {
            edit_routes,
            manage,
            rotate,
            approve,
            delegate,
        })
    }

    pub(super) fn connector_subject(&self, subject: &str, owner: Option<&str>) -> bool {
        is_valid_workspace_subject(subject)
            && subject.strip_prefix("team:").is_none_or(|id| {
                self.teams
                    .iter()
                    .any(|t| t.id == id && Some(t.organization.as_str()) == owner)
            })
    }

    pub(super) fn check_connector_access(
        &self,
        access: &ConnectorAccess,
        owner: Option<&str>,
    ) -> Result<(), ProtocolError> {
        if access
            .editors
            .iter()
            .chain(&access.managers)
            .chain(&access.rotators)
            .chain(&access.approvers)
            .chain(access.users.iter().flatten())
            .all(|s| self.connector_subject(s, owner))
        {
            Ok(())
        } else {
            Err(ProtocolError::invalid(
                "connector_subject",
                "Enter a person, group or team in this organization.",
            ))
        }
    }
}

impl Dispatcher {
    pub(crate) fn check_connector_authorization(
        &self,
        auth: &AuthContext,
        organization: Option<&str>,
        current: Option<&Connection>,
        registration: Option<&BridgeName>,
        registry: &Registry,
    ) -> Result<(), ProtocolError> {
        let catalog = self.catalog()?;
        let permitted = match current {
            Some(entry) => {
                entry.organization.as_deref() == organization
                    && !entry.removing()
                    && entry
                        .requester()
                        .is_none_or(|requester| requester == auth.actor_id)
                    && catalog
                        .connector_permissions(auth, entry)
                        .is_some_and(|p| p.rotate)
            }
            None => catalog.connector_owner(auth, organization),
        };
        if !permitted {
            return Err(denied());
        }
        if let Some(id) = registration {
            let source = registry.get(id)?;
            if !catalog.connector_owner(auth, organization)
                || source.organization.as_deref() != organization
                || source.removing()
            {
                return Err(denied());
            }
        }
        Ok(())
    }

    pub(crate) fn write_connectors<T>(
        &self,
        edit: impl FnOnce(&mut Registry) -> Result<T, ProtocolError>,
    ) -> Result<T, ProtocolError> {
        let _directory = self.project_register_lock.lock().map_err(|_| conflict())?;
        self.connectors.update(edit)
    }
}
