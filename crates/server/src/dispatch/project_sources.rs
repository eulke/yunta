//! Project settings receive a projection of each editable account, limited to
//! this project's destinations. The account revision guards the entire edit.
//! The daemon reconstructs the routes so a project never supplies another
//! project's choices, settings, credentials or approval.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use yunta_domain::workspaces::Access;
use yunta_protocol::connectors::*;
use yunta_protocol::error::ProtocolError;

use super::workspaces::{denied, permitted, Catalog};
use super::{to_val, Answer, AuthContext, Dispatcher};
use crate::connectors::Connection;

impl Catalog {
    fn sees_target(&self, auth: &AuthContext, target: &ConnectorTarget) -> bool {
        target.workspace.as_deref().is_none_or(|id| {
            self.get(id)
                .is_ok_and(|w| permitted(w, auth, &target.project, Access::Read))
        })
    }
}

impl Dispatcher {
    pub(super) async fn project_sources(
        &self,
        auth: &AuthContext,
        params: ConnectorProjectParams,
    ) -> Result<Answer, ProtocolError> {
        let directory = self.catalog()?;
        let project = params.project;
        directory.check_connector_project(auth, &project)?;
        let owner = directory
            .owning_organization(&project)
            .map(|org| org.id.as_str());
        let service = &self.connectors;
        let can_connect = service.enabled() && directory.connector_owner(auth, owner);
        let targets: Vec<_> = self
            .connector_catalog_for(&directory, owner)?
            .targets
            .into_iter()
            .filter(|target| target.project == project && directory.sees_target(auth, target))
            .collect();
        let registry = service.registry()?;
        let mut accounts = Vec::new();
        let remote = LazyLock::new(|| {
            yunta_blocking::run(|| {
                let root = self.delivery_root(&project).ok()?;
                let config = self.engine.read_project_forge_at(&root).ok()?;
                config.repository_origin(&root, &self.engine.host_paths().path_var)
            })
        });
        for entry in registry
            .entries
            .values()
            .filter(|e| e.organization.as_deref() == owner)
        {
            if !directory
                .connector_permissions(auth, entry)
                .is_some_and(|p| p.edit_routes)
            {
                continue;
            }
            let Some(description) = service.link_description(entry) else {
                continue;
            };
            let (state, _) = service.state_and_listeners(entry).await?;
            let choices = entry
                .policy
                .sources
                .iter()
                .map(|source| {
                    let matches_remote = source.repository_host.is_some()
                        && remote.as_ref().is_some_and(|origin| {
                            service.source_matches_remote(entry, source, origin)
                        });
                    let linked = match entry.policy.routes.get(&source.id) {
                        Some(ConnectorScope::Projects(items)) => targets
                            .iter()
                            .filter(|target| items.contains(*target))
                            .cloned()
                            .collect(),
                        _ => Vec::new(),
                    };
                    ProjectSourceChoice {
                        id: source.id.clone(),
                        title: source.title.clone(),
                        matches_remote,
                        linked,
                    }
                })
                .collect();
            accounts.push(ProjectSourceAccount {
                connection: entry.id.clone(),
                revision: entry.revision,
                provider: service.connector_program(entry.provider.clone()),
                account: entry.display_account().to_owned(),
                source: description.source.clone(),
                sources: description.sources.clone(),
                state,
                choices,
            });
        }
        to_val(ProjectSources {
            organization: owner.map(str::to_owned),
            can_connect,
            requires_approval: service.limits().require_approval,
            targets,
            accounts,
        })
    }

    pub(super) fn set_project_sources(
        &self,
        auth: &AuthContext,
        entry: &mut Connection,
        rights: ConnectorPermissions,
        directory: &Catalog,
        target: ConnectorTarget,
        sources: BTreeSet<String>,
    ) -> Result<(), ProtocolError> {
        directory.check_connector_project(auth, &target.project)?;
        let owner = directory
            .owning_organization(&target.project)
            .map(|org| org.id.as_str());
        if !rights.edit_routes
            || entry.organization.as_deref() != owner
            || entry.requester().is_some()
            || self.connectors.link_description(entry).is_none()
            || !directory.sees_target(auth, &target)
        {
            return Err(denied());
        }
        let catalog = self.connector_catalog_for(directory, owner)?;
        if !catalog.targets.contains(&target) {
            return Err(ProtocolError::invalid(
                "target",
                "Choose a current project and workspace.",
            ));
        }
        let mut routes = entry.policy.routes.clone();
        routes.retain(|_, scope| {
            if let ConnectorScope::Projects(projects) = scope {
                projects.remove(&target);
                return !projects.is_empty();
            }
            true
        });
        for source in sources {
            let scope = routes
                .entry(source)
                .or_insert_with(|| ConnectorScope::Projects(BTreeSet::new()));
            let ConnectorScope::Projects(projects) = scope else {
                return Err(denied());
            };
            projects.insert(target.clone());
        }
        self.connectors
            .configure(entry, &auth.actor_id, Some(routes), None, &catalog)
    }
}
