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
        root: PathBuf,
        repository: String,
    ) -> Arc<dyn ForgePort> {
        let registry = self.clone();
        Arc::new(ProgramForge::new(move |operation| {
            let daemon = registry
                .0
                .read()
                .map_err(|_| unavailable())?
                .upgrade()
                .ok_or_else(unavailable)?;
            let link = Link {
                provider: &provider,
                root: &root,
                repository: &repository,
            };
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
        }))
    }
}

struct Link<'a> {
    provider: &'a BridgeName,
    root: &'a Path,
    repository: &'a str,
}

impl Link<'_> {
    fn project(&self, daemon: &Dispatcher) -> Result<String, ForgeError> {
        let root = self.root.canonicalize().map_err(|_| refused())?;
        let projects = daemon
            .engine()
            .store_arc()
            .list_projects()
            .map_err(|_| unavailable())?;
        let mut ids = projects.into_iter().filter_map(|(id, path)| {
            (Path::new(&path).canonicalize().ok().as_ref() == Some(&root)).then_some(id)
        });
        match (ids.next(), ids.next()) {
            (Some(id), None) => Ok(id),
            (None, None)
                if daemon.engine().project_root().canonicalize().ok().as_ref() == Some(&root) =>
            {
                Ok("default".into())
            }
            _ => Err(refused()),
        }
    }

    fn resolve(&self, daemon: &Dispatcher) -> Result<(Connection, String), ForgeError> {
        if daemon.is_shutting_down() || !daemon.is_active_leader() {
            return Err(unavailable());
        }
        let service = &daemon.connectors;
        let program = service.program(self.provider).map_err(|_| refused())?;
        let manifest = &program.manifest;
        let binding = manifest
            .binding
            .as_ref()
            .filter(|_| manifest.forge && manifest.per_source)
            .ok_or_else(refused)?;
        let project = self.project(daemon)?;
        let mut selected = None;
        let registry = service.registry().map_err(|_| unavailable())?;
        for entry in registry.entries.into_values().filter(|entry| {
            // A daemon poll has no human identity with which to satisfy an individual grant.
            &entry.provider == self.provider
                && entry.access.users.is_none()
                && service.permits(entry)
        }) {
            for source in &entry.policy.sources {
                if source.facts.get(&binding.fact).map(String::as_str) != Some(self.repository)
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
                if !targets.iter().any(|target| target.project == project) {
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

/// A missing optional read permission must leave the other routes usable.
/// Never change the scope of a write or retry a refused credential.
fn reduce_read(operation: &mut Operation) -> bool {
    let Operation::ObservePullRequest { needs, .. } = operation else {
        return false;
    };
    if needs.ci {
        needs.ci = false;
    } else if needs.mergeability {
        needs.mergeability = false;
    } else {
        return false;
    }
    true
}

async fn runtime(
    daemon: &Dispatcher,
    link: &Link<'_>,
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
    let scoped = loop {
        current()?;
        match program
            .scoped_access(&file, &grant, &source, Some(access(&operation)))
            .await
        {
            Ok(Some(scoped)) => break scoped,
            Err(err)
                if err.rule.as_deref() == Some("connector_permissions")
                    && reduce_read(&mut operation) =>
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
