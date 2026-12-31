//! The owner chooses a provider without a checkout. A project can only grant
//! or withdraw an account for its current owner and Git destination.
//! Resolve Git or inspect open runs before taking the directory writer lock.
//! Under the lock, recheck the directory and the manager's exact review.

use std::collections::BTreeSet;

use super::workspaces::{denied, storage_error};
use super::*;
use crate::connectors::{DeliveryLink, DeliverySelection, ProjectRepository, Registry};
use yunta_domain::id::BridgeName;
use yunta_domain::settings::SettingsOwner;
use yunta_domain::workspaces::Access;
use yunta_engine::engine::ProjectForge;
use yunta_protocol::connectors::*;
use yunta_store::traits::EventStore;

struct Impact {
    owner: SettingsOwner,
    catalog_revision: i64,
    open_runs: Vec<DeliveryRun>,
}

struct Target {
    project: String,
    owner: SettingsOwner,
    root: PathBuf,
    config: ProjectForge,
    repository: Option<ProjectRepository>,
    catalog_revision: i64,
}

fn connection(link: DeliveryLink, can_manage: bool) -> DeliveryConnection {
    match link {
        DeliveryLink::NoRepository => DeliveryConnection::NoRepository,
        DeliveryLink::Unlinked => DeliveryConnection::Unlinked,
        DeliveryLink::Ambiguous => DeliveryConnection::Ambiguous,
        DeliveryLink::Available => DeliveryConnection::Available,
        DeliveryLink::PendingApproval => DeliveryConnection::PendingApproval,
        DeliveryLink::Connected { account } => DeliveryConnection::Connected {
            account: can_manage.then_some(account),
        },
    }
}

fn changed() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Conflict,
        Some("delivery_changed"),
        "Pull request settings changed. Review them again before saving.",
    )
}

fn revision(review: &impl Serialize) -> Result<Digest, ProtocolError> {
    Ok(Digest::of_bytes(
        &serde_json::to_vec(review).map_err(storage_error)?,
    ))
}

impl Dispatcher {
    pub(crate) fn delivery_owner(&self, project: &str) -> Result<SettingsOwner, ProtocolError> {
        Ok(self
            .catalog()?
            .settings_owner(project, self.is_remote_mode()))
    }

    fn delivery_impact(
        &self,
        auth: &AuthContext,
        owner: SettingsOwner,
    ) -> Result<Impact, ProtocolError> {
        let catalog = self.catalog()?;
        self.check_settings_owner(&catalog, auth, &owner)?;
        if !self.connectors.enabled() {
            return Err(denied());
        }
        let owners = catalog.project_owners();
        let mut open_runs = Vec::new();
        for summary in self.engine.store_arc().list_runs().map_err(store_err)? {
            if summary.status.is_final() || !self.run_visible(&catalog, auth, &summary.run) {
                continue;
            }
            let Some(project) = self.project_of_run(&summary.run)? else {
                continue;
            };
            if owners.get(project.as_str()).copied() != owner.organization()
                || !catalog.accessible(auth, &project, Access::Read)
            {
                continue;
            }
            let publication = self
                .engine
                .events_for_run(&summary.run)?
                .iter()
                .rev()
                .find_map(|event| match event.body {
                    EventBody::PullRequestOpened { number, .. } => Some(number),
                    _ => None,
                });
            if let Some(number) = publication {
                open_runs.push(DeliveryRun {
                    run_id: summary.run,
                    project,
                    number,
                });
            }
        }
        Ok(Impact {
            owner,
            catalog_revision: catalog.revision,
            open_runs,
        })
    }

    fn delivery_provider_view(
        &self,
        auth: &AuthContext,
        book: &Registry,
        impact: Impact,
    ) -> Result<DeliveryProviderSettings, ProtocolError> {
        let catalog = self.catalog()?;
        let Impact {
            owner,
            catalog_revision,
            open_runs,
        } = impact;
        self.check_settings_owner(&catalog, auth, &owner)?;
        if catalog_revision != catalog.revision {
            return Err(changed());
        }
        let trusted = if owner.organization().is_none() {
            Some(self.engine.read_trusted_forge().map_err(|_| {
                ProtocolError::invalid(
                    "forge_config",
                    "Check the host configuration before choosing a provider.",
                )
            })?)
        } else {
            None
        };
        let (provider, source) = book.selection(&owner, trusted.as_ref());
        let provider = provider.map(|name| self.connectors.connector_program(name));
        let choices = self.connectors.delivery_choices(book, &owner);
        let owners = catalog.project_owners();
        let projects = self
            .engine
            .store_arc()
            .list_projects()
            .map_err(store_err)?
            .into_iter()
            .map(|(name, _)| name)
            .chain(book.delivery_projects(&owner).map(str::to_owned))
            .chain(open_runs.iter().map(|run| run.project.clone()))
            .filter(|p| {
                owners.get(p.as_str()).copied() == owner.organization()
                    && catalog.accessible(auth, p, Access::Read)
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let revision = revision(&(
            &owner,
            source,
            &provider,
            catalog.revision,
            book.revision(),
            &choices,
            &projects,
            &open_runs,
        ))?;
        Ok(DeliveryProviderSettings {
            owner,
            source,
            provider,
            revision,
            choices,
            projects,
            open_runs,
        })
    }

    pub(super) fn delivery_provider_settings(
        &self,
        auth: &AuthContext,
        params: DeliveryProviderParams,
    ) -> Result<Answer, ProtocolError> {
        let impact = self.delivery_impact(auth, params.owner)?;
        to_val(self.delivery_provider_view(auth, &self.connectors.registry()?, impact)?)
    }

    pub(super) async fn set_delivery_provider(
        &self,
        auth: &AuthContext,
        params: SetDeliveryProviderParams,
    ) -> Result<Answer, ProtocolError> {
        yunta_blocking::run(|| {
            let impact = self.delivery_impact(auth, params.owner)?;
            self.write_connectors(|book| {
                let view = self.delivery_provider_view(auth, book, impact)?;
                if view.revision != params.expected {
                    return Err(changed());
                }
                if matches!(
                    view.source,
                    DeliverySource::Trusted | DeliverySource::TrustedDisabled
                ) {
                    return Err(ProtocolError::refused(
                        "delivery_config",
                        "A configuration file controls the pull request provider.",
                    ));
                }
                let provider = match params.choice {
                    DeliveryProviderChoice::Disable {} => None,
                    DeliveryProviderChoice::Use { provider }
                        if view.choices.iter().any(|p| p.name == provider) =>
                    {
                        Some(provider)
                    }
                    DeliveryProviderChoice::Use { .. } => {
                        return Err(ProtocolError::refused(
                            "delivery_provider",
                            "Choose a provider with an authorized repository account.",
                        ));
                    }
                };
                book.set_delivery(&view.owner, provider);
                Ok(())
            })
        })?;
        to_val(AckResult {
            ok: true,
            detail: None,
        })
    }

    pub(super) fn delivery_root(&self, project: &str) -> Result<PathBuf, ProtocolError> {
        let path = match self.peer_project_root(project) {
            Ok(Some(path)) => path,
            Ok(None) => self.engine.project_root().to_owned(),
            // Project lookup diagnostics can include the host checkout path.
            Err(error) if error.code == ErrorCode::NotFound => {
                return Err(ProtocolError::not_found("project", project))
            }
            Err(error) => return Err(error),
        };
        path.canonicalize()
            .map_err(|_| ProtocolError::not_found("project", project))
    }

    fn delivery_target(
        &self,
        auth: &AuthContext,
        project: String,
        write: bool,
    ) -> Result<Target, ProtocolError> {
        if project.trim().is_empty() || project.trim() != project {
            return Err(ProtocolError::invalid("project", "Choose a project."));
        }
        let catalog = self.catalog()?;
        catalog.check_connector_project(auth, &project)?;
        let owner = catalog.settings_owner(&project, self.is_remote_mode());
        let can_manage =
            self.connectors.enabled() && self.check_settings_owner(&catalog, auth, &owner).is_ok();
        if write && !can_manage {
            return Err(denied());
        }
        let root = self.delivery_root(&project)?;
        let config = self.engine.read_project_forge_at(&root).map_err(|_| {
            ProtocolError::invalid(
                "forge_config",
                "Check the project and host configuration before choosing an account.",
            )
        })?;
        let repository = config
            .repository_origin(&root, &self.engine.host_paths().path_var)
            .map(|origin| ProjectRepository::new(&root, origin));
        Ok(Target {
            project,
            owner,
            root,
            config,
            repository,
            catalog_revision: catalog.revision,
        })
    }

    fn delivery_view(
        &self,
        auth: &AuthContext,
        book: &Registry,
        target: &Target,
    ) -> Result<PullRequestDelivery, ProtocolError> {
        let catalog = self.catalog()?;
        let project = &target.project;
        catalog.check_connector_project(auth, project)?;
        if target.catalog_revision != catalog.revision
            || target.owner != catalog.settings_owner(project, self.is_remote_mode())
            || self.delivery_root(project)? != target.root
        {
            return Err(changed());
        }
        let owner = match catalog.owning_organization(project) {
            Some(org) => DeliveryOwner::Organization {
                name: org.name.clone(),
            },
            None if self.is_remote_mode() => DeliveryOwner::Server,
            None => DeliveryOwner::Personal,
        };
        let organization = target.owner.organization();
        let can_manage = self.connectors.enabled()
            && self
                .check_settings_owner(&catalog, auth, &target.owner)
                .is_ok();
        let DeliverySelection {
            provider,
            source,
            link,
            project: consent,
        } = self.delivery_selection(
            book,
            project,
            &target.owner,
            &target.config,
            target.repository.as_ref(),
        );
        let provider = provider.map(|name| self.connectors.connector_program(name));
        let mut view = PullRequestDelivery {
            project: project.clone(),
            owner,
            source,
            provider,
            repository: target.repository.as_ref().map(|repo| repo.name.clone()),
            connection: connection(link, can_manage),
            editor: None,
        };
        if can_manage {
            let revision = revision(&(
                &view,
                &target.owner,
                &target.repository,
                catalog.revision,
                book.revision(),
                &consent,
            ))?;
            view.editor = Some(DeliveryEditor {
                needs_connection: source == DeliverySource::Unset
                    && self
                        .connectors
                        .delivery_choices(book, &target.owner)
                        .is_empty(),
                revision,
                organization: organization.map(str::to_owned),
                project: consent,
            });
        }
        Ok(view)
    }

    pub(super) fn delivery_settings(
        &self,
        auth: &AuthContext,
        params: ConnectorProjectParams,
    ) -> Result<Answer, ProtocolError> {
        let target = self.delivery_target(auth, params.project, false)?;
        to_val(self.delivery_view(auth, &self.connectors.registry()?, &target)?)
    }

    fn save_delivery(
        &self,
        auth: &AuthContext,
        params: SetDeliveryParams,
    ) -> Result<Vec<BridgeName>, ProtocolError> {
        let target = self.delivery_target(auth, params.project, true)?;
        self.write_connectors(|book| {
            let view = self.delivery_view(auth, book, &target)?;
            let editor = view.editor.ok_or_else(denied)?;
            if editor.revision != params.expected {
                return Err(changed());
            }
            let replacement = match &params.choice {
                DeliveryProjectChoice::DisableProject {} => None,
                DeliveryProjectChoice::EnableProject { connection } => {
                    if !editor
                        .project
                        .accounts
                        .iter()
                        .any(|a| &a.connection == connection)
                    {
                        return Err(denied());
                    }
                    let repository = target.repository.as_ref().ok_or_else(changed)?;
                    let grant = self
                        .connectors
                        .project_grant(book.get(connection)?, repository)
                        .ok_or_else(changed)?;
                    Some((connection, grant))
                }
            };
            self.connectors.set_project_grant(
                book,
                &target.owner,
                &target.project,
                &auth.actor_id,
                replacement,
            )
        })
    }

    pub(super) async fn set_delivery(
        &self,
        auth: &AuthContext,
        params: SetDeliveryParams,
    ) -> Result<Answer, ProtocolError> {
        let listeners = yunta_blocking::run(|| self.save_delivery(auth, params))?;
        self.connectors.refresh_delivery_listeners(listeners).await;
        to_val(AckResult {
            ok: true,
            detail: None,
        })
    }
}
