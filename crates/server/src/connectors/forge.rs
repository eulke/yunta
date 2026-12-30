//! Trusted configuration selects a program. Settings authorizes the repository for
//! a project. A port can live longer than either a grant or a link, so each operation
//! checks both again, including after the program limits its access to one source.
//! Only the short-lived credential crosses the operation pipe.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, Weak};

use yunta_domain::id::BridgeName;
use yunta_forge::port::{ForgeError, ForgePort};
use yunta_forge::program::{Operation, ProgramForge, Reply, Request};
use yunta_protocol::connectors::exchange::ForgeAccess;

use super::{runtime::capture, Connection, Dispatcher};
use crate::dispatch::connector_routes::resolve_scope;

/// A connector can return a pull request body and paged review excerpts, within a bounded pipe.
const MAX_REPLY: u64 = 4 * 1024 * 1024;

/// The engine and its project factory exist before the dispatcher. A weak reference
/// lets an installed program follow the host without keeping a stopped daemon alive.
#[derive(Clone, Default)]
pub struct ForgeRegistry(Arc<RwLock<Weak<Dispatcher>>>);

fn refused() -> ForgeError {
    ForgeError::AuthRefused(
        "Select one active repository connection for this project in Settings.".into(),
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
    pub fn for_project(
        &self,
        provider: BridgeName,
        project: String,
        root: &Path,
        repository: String,
    ) -> Arc<dyn ForgePort> {
        let registry = self.clone();
        // A link can outlive a symlink to the checkout. Bind this port to the
        // folder the factory selected, even if the alias later moves with the project.
        let link = root.canonicalize().ok().map(|root| {
            Arc::new(Link {
                provider: provider.clone(),
                project,
                root,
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
        Arc::new(ProgramForge::new(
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
        ))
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
        let Some((provider, repository)) = port.connector() else {
            return false;
        };
        let Ok(checkout) = root.canonicalize() else {
            return false;
        };
        let link = Link {
            provider: provider.clone(),
            project: project.into(),
            root: checkout,
            repository: repository.into(),
        };
        link.resolve(daemon).is_ok_and(|(entry, source)| {
            entry.id == self.connection && entry.revision == self.revision && source == self.source
        })
    }
}

struct Link {
    provider: BridgeName,
    project: String,
    root: PathBuf,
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

    fn resolve(&self, daemon: &Dispatcher) -> Result<(Connection, String), ForgeError> {
        if daemon.is_shutting_down() || !daemon.is_active_leader() {
            return Err(unavailable());
        }
        let service = &daemon.connectors;
        let program = service.program(&self.provider).map_err(|_| refused())?;
        let manifest = &program.manifest;
        let binding = manifest
            .binding
            .as_ref()
            .filter(|_| manifest.forge && manifest.per_source)
            .ok_or_else(refused)?;
        self.check_project(daemon)?;
        let mut selected = None;
        let registry = service.registry().map_err(|_| unavailable())?;
        for entry in registry.entries.into_values().filter(|entry| {
            // A daemon poll has no human identity with which to satisfy an individual grant.
            entry.provider == self.provider
                && entry.access.users.is_none()
                && service.permits(entry)
        }) {
            for source in &entry.policy.sources {
                if source.facts.get(&binding.fact).map(String::as_str)
                    != Some(self.repository.as_str())
                    || !entry.bindings.contains_key(&source.id)
                {
                    continue;
                }
                let Some(scope) = entry.policy.routes.get(&source.id) else {
                    continue;
                };
                let catalog = daemon
                    .connector_catalog(entry.organization.as_deref())
                    .map_err(|_| refused())?;
                let targets = resolve_scope(&catalog, scope).map_err(|_| refused())?;
                if !targets.iter().any(|target| target.project == self.project) {
                    continue;
                }
                if selected.is_some() {
                    return Err(refused());
                }
                selected = Some((entry.clone(), source.id.clone()));
            }
        }
        selected.ok_or_else(refused)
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
    let (entry, source) = link.resolve(daemon)?;
    let service = &daemon.connectors;
    let program = service.program(&entry.provider).map_err(|_| refused())?;
    let file = program.verified().await.map_err(|_| refused())?;
    let grant = service
        .read_grant(&entry.secret())
        .await
        .map_err(|_| refused())?;
    let current = || {
        let (now, id) = link.resolve(daemon)?;
        if entry.id != now.id || entry.revision != now.revision || source != id {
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
            repository: link.repository.to_owned(),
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
