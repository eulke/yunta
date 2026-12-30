//! A port belongs to one project, owner, program and Git origin. It can outlive
//! an owner change or a revoked grant, so each operation verifies the binding
//! again, including after the program limits its access to one source.
//! Only the short-lived credential crosses the operation pipe.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, Weak};

use yunta_domain::id::{BridgeName, Digest, ProjectId};
use yunta_engine::engine::ProjectForge;
use yunta_forge::port::{ForgeError, ForgePort, UnconfiguredForge};
use yunta_forge::program::{Operation, ProgramForge, Reply, Request};
use yunta_protocol::connectors::exchange::ForgeAccess;

use super::{runtime::capture, Connection, Dispatcher, ProjectRepository, Registry};

/// A connector can return a pull request body and paged review excerpts, within a bounded pipe.
const MAX_REPLY: u64 = 4 * 1024 * 1024;

/// The engine and its project factory exist before the dispatcher. A weak reference
/// lets an installed program follow the host without keeping a stopped daemon alive.
#[derive(Clone, Default)]
pub struct ForgeRegistry(Arc<RwLock<Weak<Dispatcher>>>);

fn refused() -> ForgeError {
    ForgeError::AuthRefused(
        "Check this project's Git remote and repository connection in Settings → Delivery.".into(),
    )
}

fn unavailable() -> ForgeError {
    ForgeError::Transport("The installed connector could not complete the operation.".into())
}

impl ForgeRegistry {
    pub(crate) fn attach(&self, dispatcher: &Arc<Dispatcher>) {
        *self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(dispatcher);
    }

    /// Resolves the link on each call. A changed, ambiguous or missing binding
    /// never falls back to a different credential from the daemon's environment.
    pub fn select_for_project(
        &self,
        project: &str,
        root: &Path,
        config: &ProjectForge,
        origin: (ProjectId, String),
    ) -> Arc<dyn ForgePort> {
        let unconfigured = || {
            Arc::new(UnconfiguredForge::new(
                "Check the pull request provider in Settings → Delivery and the project's connector setting.",
            ))
        };
        let Ok(daemon) = self.0.read().map(|dispatcher| dispatcher.upgrade()) else {
            return unconfigured();
        };
        let (organization, book) = match daemon {
            Some(daemon) => {
                let (Ok(owner), Ok(book)) =
                    (daemon.delivery_owner(project), daemon.connectors.registry())
                else {
                    return unconfigured();
                };
                (owner, book)
            }
            // The default engine starts before the dispatcher. It cannot use
            // any grant until attachment and a fresh check of catalog ownership.
            None => (None, Registry::default()),
        };
        let Some(provider) = book.delivery_provider(organization.as_deref(), config) else {
            return unconfigured();
        };
        let grant_id = book.grant_id(organization.as_deref(), &provider, project);
        let (repository_id, repository) = origin;
        let registry = self.clone();
        // A link can outlive a symlink to the checkout. Bind this port to the
        // folder the factory selected, even if the alias later moves with the project.
        let link = root.canonicalize().ok().map(|root| {
            Arc::new(Link {
                provider: provider.clone(),
                organization: organization.clone(),
                project: project.to_owned(),
                grant_id: grant_id.clone(),
                root,
                repository_id: repository_id.clone(),
                repository: repository.clone(),
            })
        });
        let active = move || -> Result<_, ForgeError> {
            let daemon = registry
                .0
                .read()
                .map_err(|_| unavailable())?
                .upgrade()
                .ok_or_else(unavailable)?;
            Ok((daemon, link.clone().ok_or_else(refused)?))
        };
        let check = active.clone();
        Arc::new(
            ProgramForge::new(
                provider,
                repository,
                move || {
                    let (daemon, link) = check()?;
                    link.resolve(&daemon).map(drop)
                },
                move |operation| {
                    let (daemon, link) = active()?;
                    yunta_blocking::run(|| {
                        let run = || runtime(&daemon, &link, operation);
                        match tokio::runtime::Handle::try_current() {
                            Ok(handle)
                                if handle.runtime_flavor()
                                    == tokio::runtime::RuntimeFlavor::MultiThread =>
                            {
                                handle.block_on(run())
                            }
                            _ => std::thread::scope(|scope| {
                                scope
                                    .spawn(|| {
                                        tokio::runtime::Builder::new_current_thread()
                                            .enable_all()
                                            .build()
                                            .map_err(|_| unavailable())?
                                            .block_on(run())
                                    })
                                    .join()
                                    .map_err(|_| unavailable())?
                            }),
                        }
                    })
                },
            )
            .with_organization(organization)
            .with_grant_id(grant_id)
            .with_repository_id(repository_id),
        )
    }
}

/// The listener identity comes from the private transport, never from webhook fields.
#[derive(Clone)]
pub(crate) struct ForgeListener {
    connection: BridgeName,
    revision: u64,
    source: String,
}

impl ForgeListener {
    pub(crate) fn from_auth(
        auth: &super::AuthContext,
    ) -> Result<Self, yunta_protocol::error::ProtocolError> {
        let super::Transport::Connector {
            revision,
            source: Some(source),
        } = &auth.transport
        else {
            return Err(super::blocked());
        };
        if auth.role != super::Role::BridgeRelay || auth.relayed.is_some() {
            return Err(super::blocked());
        }
        Ok(Self {
            connection: BridgeName::parse(&auth.actor_id).map_err(|_| super::blocked())?,
            revision: *revision,
            source: source.clone(),
        })
    }

    pub(crate) fn authorized(
        &self,
        daemon: &Dispatcher,
        project: &str,
        root: &Path,
        port: &dyn ForgePort,
    ) -> bool {
        let (Some((provider, repository)), Some(id)) = (port.connector(), port.repository_id())
        else {
            return false;
        };
        let Ok(checkout) = root.canonicalize() else {
            return false;
        };
        let link = Link {
            provider: provider.clone(),
            organization: port.organization().map(str::to_owned),
            project: project.into(),
            grant_id: port.grant_id().cloned(),
            root: checkout,
            repository_id: id.clone(),
            repository: repository.into(),
        };
        let Ok(grant) = link.resolve(daemon) else {
            return false;
        };
        grant.entry.id == self.connection
            && grant.entry.revision == self.revision
            && grant.source == self.source
            && grant.entry.bindings.contains_key(&self.source)
    }
}

struct Link {
    provider: BridgeName,
    organization: Option<String>,
    project: String,
    grant_id: Option<Digest>,
    root: PathBuf,
    repository_id: ProjectId,
    repository: String,
}

struct ResolvedLink {
    entry: Connection,
    source: String,
    /// The connector receives its discovered spelling, while the port keeps Git's.
    repository: String,
}

impl Link {
    /// A project can move after the engine creates the port. Check its name and
    /// folder together, even if another registered name still points to the old folder.
    fn check_project(&self, daemon: &Dispatcher) -> Result<(), ForgeError> {
        let current = if self.project == crate::project_names::DEFAULT {
            daemon.engine().project_root().to_owned()
        } else {
            daemon
                .engine()
                .store_arc()
                .get_project(&self.project)
                .map_err(|_| unavailable())?
                .map(PathBuf::from)
                .ok_or_else(refused)?
        };
        if current.canonicalize().map_err(|_| refused())? != self.root {
            return Err(refused());
        }
        Ok(())
    }

    fn resolve(&self, daemon: &Dispatcher) -> Result<ResolvedLink, ForgeError> {
        if daemon.is_shutting_down() || !daemon.is_active_leader() {
            return Err(unavailable());
        }
        self.check_project(daemon)?;
        let owner = daemon
            .delivery_owner(&self.project)
            .map_err(|_| refused())?;
        if self.organization != owner {
            return Err(refused());
        }
        let config = daemon
            .engine()
            .read_project_forge_at(&self.root)
            .map_err(|_| refused())?;
        let (id, name) = config
            .repository_origin(&self.root, &daemon.engine().host_paths().path_var)
            .ok_or_else(refused)?;
        if self.repository_id != id || self.repository != name {
            return Err(refused());
        }
        let registry = daemon.connectors.registry().map_err(|_| unavailable())?;
        if registry
            .delivery_provider(owner.as_deref(), &config)
            .as_ref()
            != Some(&self.provider)
        {
            return Err(refused());
        }
        let grant_id = registry
            .grant_id(owner.as_deref(), &self.provider, &self.project)
            .ok_or_else(refused)?;
        if self.grant_id.as_ref() != Some(&grant_id) {
            return Err(refused());
        }
        let target = ProjectRepository::new(&self.root, (id, name));
        let grant = daemon
            .connectors
            .granted_source(
                &registry,
                owner.as_deref(),
                &self.provider,
                &self.project,
                &target,
            )
            .ok_or_else(refused)?;
        Ok(ResolvedLink {
            entry: grant.entry.clone(),
            source: grant.source.to_owned(),
            repository: grant.repository.to_owned(),
        })
    }
}

fn access(operation: &Operation) -> ForgeAccess {
    match operation {
        Operation::GetPullRequest { .. } | Operation::DefaultBranch => ForgeAccess::Read,
        Operation::ObservePullRequest { needs, .. } => ForgeAccess::Observe {
            ci: needs.ci,
            mergeability: needs.mergeability,
        },
        Operation::ReconcilePullRequest { settings, .. }
            if settings.queued.is_some() || settings.auto_merge.is_some() =>
        {
            ForgeAccess::Merge
        }
        Operation::ReconcilePullRequest { .. }
        | Operation::OpenPullRequest { .. }
        | Operation::UpdatePullRequest { .. }
        | Operation::PostComment { .. } => ForgeAccess::Edit,
        Operation::PublishCommitCheck { .. } => ForgeAccess::PublishCheck,
        Operation::SyncPrBranch { .. } | Operation::MergePullRequestStrict { .. } => {
            ForgeAccess::Merge
        }
    }
}

/// After a confirmed permission gap, try each requested read alone before
/// falling back to the discussion. Providers can grant either one independently.
fn narrower_read(requested: ForgeAccess, operation: &mut Operation) -> bool {
    let Operation::ObservePullRequest { needs, .. } = operation else {
        return false;
    };
    match (needs.ci, needs.mergeability) {
        (true, _) => needs.ci = false,
        (false, true) => {
            needs.mergeability = false;
            needs.ci = matches!(requested, ForgeAccess::Observe { ci: true, .. });
        }
        (false, false) => return false,
    }
    true
}

async fn runtime(
    daemon: &Dispatcher,
    link: &Link,
    mut operation: Operation,
) -> Result<Reply, ForgeError> {
    let ResolvedLink {
        entry,
        source,
        repository,
    } = link.resolve(daemon)?;
    let service = &daemon.connectors;
    let program = service.program(&entry.provider).map_err(|_| refused())?;
    let file = program.verified().await.map_err(|_| refused())?;
    let grant = service
        .read_grant(&entry.secret())
        .await
        .map_err(|_| refused())?;
    let current = || {
        let now = link.resolve(daemon)?;
        if entry.id != now.entry.id
            || entry.revision != now.entry.revision
            || source != now.source
            || repository != now.repository
        {
            return Err(refused());
        }
        Ok(())
    };
    let requested = access(&operation);
    let scoped = loop {
        current()?;
        match program
            .scoped_access(&file, &grant, &source, Some(access(&operation)))
            .await
        {
            Ok(Some(scoped)) => break scoped,
            Err(err)
                if err.rule.as_deref() == Some("connector_permissions")
                    && narrower_read(requested, &mut operation) =>
            {
                continue
            }
            _ => return Err(refused()),
        }
    };
    let response = async {
        current()?;
        let request = Request {
            token: scoped.token.to_string(),
            source: source.clone(),
            repository: repository.clone(),
            operation,
        };
        let reply = capture(program.command(&file, "forge"), &request, MAX_REPLY)
            .await
            .map_err(|_| unavailable())?;
        current()?;
        let mut reply: Reply = serde_json::from_slice(&reply).map_err(|_| unavailable())?;
        if let (Operation::ObservePullRequest { needs, .. }, Reply::Observed { observation }) =
            (&request.operation, &mut reply)
        {
            if !needs.ci {
                observation.facts.ci = None;
            }
            if !needs.mergeability {
                observation.facts.mergeable = None;
                observation.facts.up_to_date = None;
            }
        }
        Ok(reply)
    }
    .await;
    scoped.release().await;
    response
}
