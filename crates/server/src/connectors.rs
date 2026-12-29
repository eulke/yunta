//! Programs installed by the host serving Settings. The catalog is part of the build. An
//! external registration, the name of a file or a request parameter never supplies a command.
//!
//! Each program has an independent writer and an immutable snapshot. The snapshot is also
//! the authority for inbound requests, so a program can register while its writer is starting
//! it. Publishing a new revision revokes every old listener before any replacement starts.
//! An uninstall reserves the name until an administrator forgets the linked accounts.

mod delivery;
mod runtime;
mod storage;

#[cfg(all(test, unix))]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;
use yunta_domain::id::BridgeName;
use yunta_protocol::connectors::*;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{Method, Role};

use crate::auth::{AuthContext, Transport};
use crate::dispatch::Dispatcher;
use runtime::Children;
use storage::{Installation, Owner, Saved, Setup};

/// Installs a release program under a private data directory. Only the launcher knows the
/// distribution format, trusted roots, target platform and release mirror.
pub type Installer = fn(PathBuf, BridgeName) -> BoxFuture<'static, Result<(), String>>;

#[derive(Deserialize)]
struct Manifest {
    #[serde(flatten)]
    description: ConnectorDescription,
    api_env: String,
    per_source: bool,
    headers: Vec<String>,
}

struct Program {
    manifest: Manifest,
    root: PathBuf,
    saved: RwLock<Option<Arc<Saved>>>,
    children: Mutex<Children>,
}

struct Host {
    install: Installer,
    delivery: Result<reqwest::Client, ProtocolError>,
}

pub(crate) struct Connectors {
    host: OnceLock<Host>,
    programs: BTreeMap<BridgeName, Program>,
    #[cfg(test)]
    fixtures: RwLock<BTreeMap<BridgeName, ConnectorPolicy>>,
}

fn storage_error() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Unavailable,
        Some("connector_storage"),
        "Yunta cannot read or write the connector's private files. Check the data directory.",
    )
}

fn blocked() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Forbidden,
        Some("connector_owner"),
        "This connector belongs to another installation. Open Connectors to check its status.",
    )
}

fn invalid(message: &str) -> ProtocolError {
    ProtocolError::invalid("connector_settings", message)
}

impl Connectors {
    pub(crate) fn open(data: &Path) -> Result<Self, ProtocolError> {
        let manifests: Vec<Manifest> =
            serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/connectors.json")))
                .map_err(|_| ProtocolError::internal("Invalid bundled connector description."))?;
        let mut programs = BTreeMap::new();
        for manifest in manifests {
            let name = manifest.description.name.clone();
            let root = data.join("connectors").join(name.as_str());
            let saved = Saved::read(&root)
                .inspect_err(
                    |_| tracing::warn!(connector = %name, "Connector settings are unreadable"),
                )
                .ok()
                .map(Arc::new);
            let program = Program {
                manifest,
                root,
                saved: RwLock::new(saved),
                children: Mutex::default(),
            };
            if programs.insert(name, program).is_some() {
                return Err(ProtocolError::internal("Duplicate bundled connector name."));
            }
        }
        Ok(Self {
            host: OnceLock::new(),
            programs,
            #[cfg(test)]
            fixtures: RwLock::default(),
        })
    }

    pub(crate) fn enable(
        &self,
        install: Installer,
        trust: &yunta_engine::trust::DaemonCaBundle,
    ) -> Result<(), ProtocolError> {
        self.host
            .set(Host {
                install,
                delivery: delivery::client(trust),
            })
            .map_err(|_| ProtocolError::internal("Connector installer is already active."))
    }

    pub(crate) fn enabled(&self) -> bool {
        self.host.get().is_some()
    }

    pub(crate) fn active(&self) -> bool {
        self.enabled()
            && self
                .programs
                .values()
                .any(|program| program.snapshot().is_ok_and(|s| s.active().is_some()))
    }

    /// Release a reserved name only after the administrator removes its account links.
    pub(crate) fn forget(
        &self,
        name: &BridgeName,
        clear: impl FnOnce(bool) -> Result<(), ProtocolError>,
    ) -> Result<(), ProtocolError> {
        let Some(program) = self.programs.get(name) else {
            return clear(false);
        };
        let _writer = program.children.try_lock().map_err(|_| {
            ProtocolError::refused("connector_busy", "Wait for setup to finish and try again.")
        })?;
        let saved = program.snapshot()?;
        if saved.installation().is_some() {
            return Err(ProtocolError::refused(
                "connector_installed",
                "Uninstall this connector in Settings before forgetting its accounts.",
            ));
        }
        if matches!(saved.owner, Owner::Reserved) {
            program.remove_files()?;
        }
        clear(saved.managed())?;
        if saved.managed() {
            program.commit(saved.next(Owner::Available)?)?;
        }
        Ok(())
    }

    fn program(&self, name: &BridgeName) -> Result<&Program, ProtocolError> {
        self.programs
            .get(name)
            .ok_or_else(|| ProtocolError::not_found("connector", name.as_str()))
    }

    #[cfg(test)]
    pub(crate) fn seed(&self, name: BridgeName, policy: ConnectorPolicy) {
        self.fixtures
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name, policy);
    }

    pub(crate) fn managed(&self, name: &BridgeName) -> Result<bool, ProtocolError> {
        Ok(self.read_policy(name, |_| Ok(()))?.is_some())
    }

    pub(crate) fn read_policy<T>(
        &self,
        name: &BridgeName,
        read: impl FnOnce(&ConnectorPolicy) -> Result<T, ProtocolError>,
    ) -> Result<Option<T>, ProtocolError> {
        #[cfg(test)]
        if let Some(policy) = self.fixtures.read().map_err(|_| storage_error())?.get(name) {
            return read(policy).map(Some);
        }
        let Some(program) = self.programs.get(name) else {
            return Ok(None);
        };
        let saved = program.snapshot()?;
        match saved.active() {
            Some(setup) => read(&setup.policy).map(Some),
            None if saved.managed() => read(&ConnectorPolicy::default()).map(Some),
            None => Ok(None),
        }
    }

    /// Check the original relay before the caller is replaced with the linked person.
    pub(crate) fn admit(
        &self,
        auth: &AuthContext,
        method: Method,
        params: &Value,
    ) -> Result<(), ProtocolError> {
        if matches!(
            method,
            Method::ConnectorInstall
                | Method::ConnectorCheck
                | Method::ConnectorSave
                | Method::ConnectorRemove
                | Method::ConnectorPreview
        ) && auth.transport != Transport::Protected
        {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("connector_transport"),
                "Open Yunta locally or over HTTPS to manage connectors.",
            ));
        }
        if auth.role != Role::BridgeRelay {
            return Ok(());
        }
        let Some((_, program)) = self
            .programs
            .iter()
            .find(|(name, _)| name.as_str() == auth.actor_id)
        else {
            return Ok(());
        };
        let saved = program.snapshot()?;
        let Transport::Connector { revision, source } = &auth.transport else {
            return if !saved.managed() {
                Ok(())
            } else {
                Err(blocked())
            };
        };
        let setup = saved
            .active()
            .filter(|_| saved.revision == *revision)
            .ok_or_else(blocked)?;
        let Some(id) = source else {
            return if program.manifest.per_source {
                Err(blocked())
            } else {
                Ok(())
            };
        };
        if !setup.bindings.contains_key(id) {
            return Err(blocked());
        }
        let facts = match method {
            Method::IngestionSubmit => params.pointer("/envelope/payload/facts"),
            Method::WorkSubmit
            | Method::ConnectorChoices
            | Method::WorkspaceWorkflows
            | Method::WorkDiagnose => params.get("facts"),
            _ => return Ok(()),
        }
        .ok_or_else(blocked)?;
        let expected = setup
            .policy
            .sources
            .iter()
            .find(|s| &s.id == id)
            .ok_or_else(blocked)?;
        if !expected
            .facts
            .iter()
            .all(|(key, value)| facts.get(key).and_then(Value::as_str) == Some(value))
        {
            return Err(blocked());
        }
        Ok(())
    }

    pub(crate) async fn list(
        &self,
        can_manage: bool,
        external: &BTreeSet<BridgeName>,
    ) -> Result<Vec<ConnectorView>, ProtocolError> {
        let mut items = Vec::new();
        for (name, program) in &self.programs {
            let mut children = program.children.lock().await;
            let Ok(saved) = program.snapshot() else {
                items.push(ConnectorView {
                    description: program.manifest.description.clone(),
                    state: ConnectorState::Unavailable,
                    settings: None,
                });
                continue;
            };
            let listeners = program.listeners(&saved, &mut children);
            let state = match saved.installation() {
                None if !saved.managed() && external.contains(name) => ConnectorState::External,
                None => ConnectorState::Available,
                Some(i) if !program.compatible(i) => ConnectorState::NeedsUpdate,
                Some(i) if i.setup.is_none() => ConnectorState::Installed,
                Some(_) if listeners.is_empty() => ConnectorState::Paused,
                Some(_) if listeners.iter().all(|l| l.running) => ConnectorState::Running,
                Some(_) => ConnectorState::Stopped,
            };
            let settings = (can_manage && !matches!(state, ConnectorState::External)).then(|| {
                ConnectorSettings {
                    revision: saved.revision,
                    account: saved
                        .setup()
                        .map(|s| s.account_label.as_ref().unwrap_or(&s.account).clone()),
                    policy: saved.setup().map(|s| s.policy.clone()).unwrap_or_default(),
                    listeners,
                }
            });
            items.push(ConnectorView {
                description: program.manifest.description.clone(),
                state,
                settings,
            });
        }
        Ok(items)
    }

    pub(crate) async fn install(
        &self,
        change: ConnectorChange,
        external: bool,
    ) -> Result<(), ProtocolError> {
        let program = self.program(&change.name)?;
        let mut children = program.children.lock().await;
        let old = program.at(change.revision)?;
        if !old.managed() && external {
            return Err(blocked());
        }
        if old.installation().is_some_and(|i| program.compatible(i)) {
            return Ok(());
        }
        let install = self.host.get().ok_or_else(blocked)?.install;
        storage::private_dir(&program.root)?;
        if matches!(old.owner, Owner::Reserved) {
            program.remove_files()?;
        }
        install(program.root.clone(), change.name).await.map_err(|_| {
            ProtocolError::new(ErrorCode::Unavailable, Some("connector_download"),
                "Yunta could not download and verify this connector. Check the connection and release, then try again.")
        })?;
        let installation = Installation {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            setup: old.setup().cloned(),
        };
        program.commit(old.next(Owner::Installed(installation))?)?;
        children.stop().await;
        Ok(())
    }

    pub(crate) async fn check(
        &self,
        params: ConnectorCheckParams,
    ) -> Result<ConnectorDiscovery, ProtocolError> {
        let program = self.program(&params.name)?;
        let saved = program.at(params.revision)?;
        let credentials = program.credentials(&saved, params.credentials)?;
        let found = program.discover(&credentials).await?;
        program.at(params.revision)?;
        Ok(found)
    }

    pub(crate) async fn save(
        &self,
        daemon: &Arc<Dispatcher>,
        params: ConnectorSaveParams,
    ) -> Result<(), ProtocolError> {
        let program = self.program(&params.name)?;
        let old = program.at(params.revision)?;
        let credentials = program.credentials(&old, params.credentials)?;
        let found = program.discover(&credentials).await?;
        let catalog = daemon.connector_catalog()?;
        for (id, scope) in &params.routes {
            if !found.sources.iter().any(|source| source.id == *id) {
                return Err(invalid(
                    "A source is no longer available. Check the connection and choose again.",
                ));
            }
            if program.manifest.description.mode == ConnectorMode::Links
                && !matches!(scope, ConnectorScope::Projects(_))
            {
                return Err(invalid("Choose the projects for this source."));
            }
            if crate::dispatch::connector_routes::resolve_scope(&catalog, scope)?.is_empty() {
                return Err(invalid(
                    "Choose at least one project for each source or remove the source.",
                ));
            }
        }

        let mut children = program.children.lock().await;
        let old = program.at(params.revision)?;
        let policy = ConnectorPolicy {
            sources: found.sources,
            routes: params.routes,
        };
        let bindings = program.bindings(&old, &policy, &credentials)?;
        let setup = Setup {
            account: found.account,
            account_label: found.account_label,
            credentials,
            policy,
            bindings,
        };
        let installation = Installation {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            setup: Some(setup),
        };
        let new = program.commit(old.next(Owner::Installed(installation))?)?;
        children.stop().await;
        program.reconcile(daemon, &new, &mut children).await;
        Ok(())
    }

    pub(crate) async fn remove(&self, change: ConnectorChange) -> Result<(), ProtocolError> {
        let program = self.program(&change.name)?;
        let mut children = program.children.lock().await;
        let old = program.at(change.revision)?;
        if !old.managed() {
            return Err(blocked());
        }
        if old.installation().is_some() {
            program.commit(old.next(Owner::Reserved)?)?;
        }
        children.stop().await;
        program.remove_files()
    }
}

impl Program {
    fn snapshot(&self) -> Result<Arc<Saved>, ProtocolError> {
        self.saved
            .read()
            .map_err(|_| storage_error())?
            .clone()
            .ok_or_else(storage_error)
    }

    fn at(&self, revision: u64) -> Result<Arc<Saved>, ProtocolError> {
        let saved = self.snapshot()?;
        if saved.revision != revision {
            return Err(ProtocolError::conflict(
                "connector_revision",
                serde_json::json!({"revision": saved.revision}),
                "Someone changed this connector. Reload its settings before trying again.",
            ));
        }
        Ok(saved)
    }

    fn credentials(
        &self,
        old: &Saved,
        changes: BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, ProtocolError> {
        if !old.installation().is_some_and(|i| self.compatible(i)) {
            return Err(invalid("Install the matching connector release first."));
        }
        let fields = &self.manifest.description.fields;
        if !changes
            .keys()
            .all(|key| fields.iter().any(|f| f.key == *key))
        {
            return Err(invalid("Check the account fields and try again."));
        }
        let mut combined = old
            .setup()
            .map(|s| s.credentials.clone())
            .unwrap_or_default();
        if fields.iter().any(|f| {
            f.kind == ConnectorFieldKind::Url
                && changes
                    .get(&f.key)
                    .is_some_and(|url| Some(url) != combined.get(&f.key))
        }) {
            combined.clear();
        }
        combined.extend(changes);
        for field in fields {
            if combined
                .get(&field.key)
                .is_none_or(|value| value.trim().is_empty() || value.contains(char::is_control))
            {
                return Err(invalid(&format!(
                    "Enter a valid {}.",
                    field.label.to_lowercase()
                )));
            }
        }
        Ok(combined)
    }
}

/// The event stream usually keeps a program busy. A quiet connector must also recover if its
/// process exits. A busy writer owns recovery until it releases the program.
pub(crate) fn supervise(daemon: &Arc<Dispatcher>) -> tokio::task::JoinHandle<()> {
    let mut stop = daemon.subscribe_shutdown();
    let weak = Arc::downgrade(daemon);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = stop.recv() => break,
                _ = tick.tick() => {}
            }
            let Some(daemon) = weak.upgrade() else { return };
            for program in daemon.connectors.programs.values() {
                if let Ok(mut children) = program.children.try_lock() {
                    if let Ok(saved) = program.snapshot() {
                        program.reconcile(&daemon, &saved, &mut children).await;
                    }
                }
            }
        }
        if let Some(daemon) = weak.upgrade() {
            for program in daemon.connectors.programs.values() {
                program.children.lock().await.stop().await;
            }
        }
    })
}
