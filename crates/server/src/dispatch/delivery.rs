//! The project identifies the owner of publishing and follow-up. Both methods
//! derive it from the live directory. The confirmation covers the same owner,
//! links and projects the manager sees, even when a project moves between reads.
//! Resolve Git and inspect open runs before taking the directory writer lock.

use super::workspaces::{denied, storage_error};
use super::*;
use crate::connectors::{DeliveryLink, DeliverySelection, Registry};
use yunta_domain::id::ProjectId;
use yunta_domain::workspaces::Access;
use yunta_engine::engine::ProjectForge;
use yunta_protocol::connectors::*;
use yunta_store::traits::EventStore;

struct Target {
    project: String,
    root: PathBuf,
    config: ProjectForge,
    repository: Option<(ProjectId, String)>,
    catalog_revision: i64,
    open_runs: Vec<DeliveryRun>,
}

fn connection(link: DeliveryLink, can_manage: bool) -> DeliveryConnection {
    match link {
        DeliveryLink::NoRepository => DeliveryConnection::NoRepository,
        DeliveryLink::Unlinked => DeliveryConnection::Unlinked,
        DeliveryLink::Ambiguous => DeliveryConnection::Ambiguous,
        DeliveryLink::Connected { account } => DeliveryConnection::Connected {
            account: can_manage.then_some(account),
        },
    }
}

fn changed() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Conflict,
        Some("delivery_changed"),
        "Pull request settings changed. Review the current provider and projects before saving.",
    )
}

impl Dispatcher {
    pub(crate) fn delivery_owner(&self, project: &str) -> Result<Option<String>, ProtocolError> {
        Ok(self
            .catalog()?
            .owning_organization(project)
            .map(|org| org.id.clone()))
    }

    pub(super) fn delivery_root(&self, project: &str) -> Result<PathBuf, ProtocolError> {
        Ok(self
            .peer_project_root(project)?
            .unwrap_or_else(|| self.engine.project_root().to_owned()))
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
        let owner = catalog
            .owning_organization(&project)
            .map(|org| org.id.as_str());
        let can_manage = self.connectors.enabled() && catalog.connector_owner(auth, owner);
        if write && !can_manage {
            return Err(denied());
        }
        let root = self.delivery_root(&project)?;
        let config = self.engine.read_project_forge_at(&root).map_err(|_| {
            ProtocolError::invalid(
                "forge_config",
                "Check the project and host configuration before choosing a provider.",
            )
        })?;
        let repository = config.repository_origin(&root, &self.engine.host_paths().path_var);
        let mut open_runs = Vec::new();
        if can_manage {
            for summary in self.engine.store_arc().list_runs().map_err(store_err)? {
                if summary.status.is_final() || !self.run_visible(&catalog, auth, &summary.run) {
                    continue;
                }
                let Some(run_project) = self.project_of_run(&summary.run)? else {
                    continue;
                };
                if catalog
                    .owning_organization(&run_project)
                    .map(|org| org.id.as_str())
                    != owner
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
                        project: run_project,
                        number,
                    });
                }
            }
        }
        Ok(Target {
            project,
            root,
            config,
            repository,
            catalog_revision: catalog.revision,
            open_runs,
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
            || self.delivery_root(project)? != target.root
        {
            return Err(changed());
        }
        let org = catalog.owning_organization(project);
        let owner = match org {
            Some(org) => DeliveryOwner::Organization {
                name: org.name.clone(),
            },
            None if self.is_remote_mode() => DeliveryOwner::Server,
            None => DeliveryOwner::Personal,
        };
        let organization = org.map(|org| org.id.as_str());
        let can_manage = self.connectors.enabled() && catalog.connector_owner(auth, organization);
        let DeliverySelection {
            provider,
            source,
            choices,
            link,
        } = self.delivery_selection(
            book,
            project,
            organization,
            &target.config,
            target
                .repository
                .as_ref()
                .map(|(id, name)| (id, name.as_str())),
        )?;
        let provider = provider.map(|name| self.connectors.connector_program(name));
        let mut view = PullRequestDelivery {
            project: project.clone(),
            owner,
            source,
            provider,
            repository: target.repository.as_ref().map(|(_, name)| name.clone()),
            connection: connection(link, can_manage),
            editor: None,
        };
        if can_manage {
            let projects: Vec<_> = self
                .connector_projects(&catalog, organization)?
                .into_iter()
                .filter(|p| catalog.accessible(auth, p, Access::Read))
                .collect();
            let choices: Vec<_> = choices
                .into_iter()
                .map(|(name, link)| DeliveryCandidate {
                    provider: self.connectors.connector_program(name),
                    connection: connection(link, true),
                })
                .collect();
            let review = (
                &view,
                organization,
                &target.repository,
                catalog.revision,
                book.revision(),
                &projects,
                &choices,
                &target.open_runs,
            );
            let revision = Digest::of_bytes(&serde_json::to_vec(&review).map_err(storage_error)?);
            view.editor = Some(DeliveryEditor {
                revision,
                organization: organization.map(str::to_owned),
                choices,
                projects,
                open_runs: target.open_runs.clone(),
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

    pub(super) fn set_delivery(
        &self,
        auth: &AuthContext,
        params: SetDeliveryParams,
    ) -> Result<Answer, ProtocolError> {
        let target = self.delivery_target(auth, params.project, true)?;
        self.write_connectors(|book| {
            let view = self.delivery_view(auth, book, &target)?;
            let editor = view.editor.ok_or_else(denied)?;
            if editor.revision != params.expected {
                return Err(changed());
            }
            if matches!(
                view.source,
                DeliverySource::Trusted
                    | DeliverySource::TrustedDisabled
                    | DeliverySource::ProjectDisabled
            ) {
                return Err(ProtocolError::refused(
                    "delivery_config",
                    "A configuration file controls pull requests for this project.",
                ));
            }
            let provider = match params.choice {
                DeliveryChoice::Disable => None,
                DeliveryChoice::Use { provider }
                    if editor.choices.iter().any(|p| p.provider.name == provider) =>
                {
                    Some(provider)
                }
                DeliveryChoice::Use { .. } => {
                    return Err(ProtocolError::refused(
                        "delivery_provider",
                        "Choose a provider with a repository linked in Project settings.",
                    ))
                }
            };
            book.set_delivery(editor.organization.as_deref(), provider);
            Ok(())
        })?;
        to_val(AckResult {
            ok: true,
            detail: None,
        })
    }
}
