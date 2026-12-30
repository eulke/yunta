//! The registered project fixes the owner of a run. Only an administrator of
//! that owner can read or change its source. A directory entry discloses only
//! projects the caller already sees, even for owners with no workspaces.
//!
//! Directory writes and owner edits share one append stream. Its sequence
//! catches concurrent removal, reassignment and reuse of an organization ID.
//! The directory revision changes only when the access rules themselves change.

use std::collections::BTreeMap;

use super::workspaces::{conflict, denied, role_access_cap, storage_error, Catalog};
use super::*;
use yunta_domain::settings::{validate_shared, SettingsOwner};
use yunta_domain::workspaces::Access;
use yunta_protocol::methods::EmptyParams;
use yunta_protocol::settings::*;

impl Dispatcher {
    pub(super) fn check_settings_owner(
        &self,
        catalog: &Catalog,
        auth: &AuthContext,
        owner: &SettingsOwner,
    ) -> Result<(), ProtocolError> {
        let valid = owner.organization().is_some()
            || *owner == SettingsOwner::standalone(self.is_remote_mode());
        if valid && auth.relayed.is_none() && catalog.connector_owner(auth, owner.organization()) {
            Ok(())
        } else {
            Err(denied())
        }
    }

    fn settings_directory(
        &self,
        catalog: &Catalog,
        auth: &AuthContext,
    ) -> Result<SettingsDirectory, ProtocolError> {
        if role_access_cap(auth.role).is_none() || auth.relayed.is_some() {
            return Err(denied());
        }
        let remote = self.is_remote_mode();
        let standalone = SettingsOwner::standalone(remote);
        let label = if remote { "Server" } else { "Personal" };
        let mut groups = BTreeMap::from([(
            None,
            SettingsGroup {
                owner: standalone,
                label: label.into(),
                can_manage: Catalog::manages_settings(auth, None),
                projects: Vec::new(),
            },
        )]);
        for org in &catalog.organizations {
            groups.insert(
                Some(org.id.as_str()),
                SettingsGroup {
                    owner: SettingsOwner::Organization { id: org.id.clone() },
                    label: org.name.clone(),
                    can_manage: Catalog::manages_settings(auth, Some(org)),
                    projects: Vec::new(),
                },
            );
        }
        let owners = catalog.project_owners();
        for (project, _) in self.engine.store_arc().list_projects().map_err(store_err)? {
            if auth.project.as_ref().is_some_and(|only| only != &project)
                || !catalog.accessible(auth, &project, Access::Read)
            {
                continue;
            }
            if let Some(group) = groups.get_mut(&owners.get(project.as_str()).copied()) {
                group.projects.push(project);
            }
        }
        let mut items: Vec<_> = groups
            .into_values()
            .filter(|group| group.can_manage || !group.projects.is_empty())
            .collect();
        for group in &mut items {
            group.projects.sort();
        }
        Ok(SettingsDirectory { items })
    }

    fn settings_source(
        &self,
        catalog: &Catalog,
        auth: &AuthContext,
        owner: SettingsOwner,
    ) -> Result<SharedSettingsSource, ProtocolError> {
        self.check_settings_owner(catalog, auth, &owner)?;
        // An owner sees the organization's complete membership even without
        // permission to open each project. The directory still filters navigation.
        let (mut projects, membership) = if let Some(id) = owner.organization() {
            let org = catalog
                .organizations
                .iter()
                .find(|org| org.id == id)
                .ok_or_else(denied)?;
            (org.projects.clone(), Some(org.revision))
        } else {
            let owners = catalog.project_owners();
            let projects = self
                .engine
                .store_arc()
                .list_projects()
                .map_err(store_err)?
                .into_iter()
                .map(|(project, _)| project)
                .filter(|project| !owners.contains_key(project.as_str()))
                .collect();
            (projects, None)
        };
        projects.sort();
        let source = catalog.defaults.source(&owner).to_owned();
        let review = (
            &owner,
            &source,
            &projects,
            membership,
            self.policy.active_policy(),
        );
        let revision = Digest::of_bytes(&serde_json::to_vec(&review).map_err(storage_error)?);
        Ok(SharedSettingsSource {
            owner,
            source,
            revision,
            projects,
        })
    }

    pub(super) fn settings_request(
        &self,
        auth: &AuthContext,
        method: &str,
        params: Value,
    ) -> Result<Answer, ProtocolError> {
        match method {
            "settings.list" => {
                let _: EmptyParams = parse_params(params)?;
                to_val(self.settings_directory(&self.catalog()?, auth)?)
            }
            "settings.get" => {
                let SettingsParams { owner } = parse_params(params)?;
                to_val(self.settings_source(&self.catalog()?, auth, owner)?)
            }
            "settings.edit" => {
                let EditSettingsParams {
                    owner,
                    source,
                    edits,
                } = parse_params(params)?;
                self.check_settings_owner(&self.catalog()?, auth, &owner)?;
                let form = self
                    .engine
                    .preview_shared_defaults(&source, &edits)
                    .map_err(|e| ProtocolError::invalid("settings_edit", e))?;
                to_val(form)
            }
            "settings.save" => {
                let SaveSettingsParams {
                    owner,
                    expected,
                    source,
                } = parse_params(params)?;
                let _guard = self.project_register_lock.lock().map_err(|_| conflict())?;
                let mut catalog = self.catalog()?;
                let current = self.settings_source(&catalog, auth, owner.clone())?;
                if expected != current.revision {
                    return Err(ProtocolError::new(
                        ErrorCode::Conflict, Some("settings_changed"),
                        "The settings or the projects they apply to changed. Review them again before saving.",
                    ));
                }
                let base = self
                    .engine
                    .shared_base()
                    .map_err(|e| ProtocolError::invalid("settings_base", e))?;
                validate_shared(&source, base, self.policy.active_policy().as_ref())
                    .map_err(|e| ProtocolError::invalid("settings_invalid", e))?;
                if source != current.source {
                    catalog.actor.clone_from(&auth.actor_id);
                    catalog.defaults.set(owner, source);
                    self.save_catalog(&catalog)?;
                }
                to_val(AckResult {
                    ok: true,
                    detail: None,
                })
            }
            _ => Err(denied()),
        }
    }
}
