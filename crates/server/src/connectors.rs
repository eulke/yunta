//! The host installs one verified executable per provider. Each authorization gets
//! its own bridge identity, credential generation, owner, routing and readers.
//! A listener presents that identity and its revision on every request. Admission
//! checks both before resolving any linked person.

mod authorization;
mod catalog;
mod consent;
mod delivery;
mod exchange;
mod forge;
mod lifecycle;
mod program;
mod records;
mod runtime;
mod selection;
mod storage;
mod supervision;
mod vault;

#[cfg(all(test, unix))]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock, Weak};

use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::sync::Mutex;
use yunta_domain::id::BridgeName;
use yunta_domain::policy::ConnectorLimits;
use yunta_protocol::connectors::manifest::ConnectorManifest as Manifest;
use yunta_protocol::connectors::*;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{Method, Role};
use yunta_store::backend::ControlStore;

use crate::auth::{AuthContext, Transport};
use crate::dispatch::Dispatcher;
use crate::policy::PolicyManager;
use runtime::Children;
use storage::Saved;

pub(crate) use consent::Completion;
pub(crate) use records::{Connection, Registry, Review, Status};
pub(crate) use selection::{DeliveryLink, DeliverySelection, ProjectRepository};
pub(crate) use supervision::supervise;

pub use catalog::{catalog_from_directories, ApprovedPackage};
pub(crate) use forge::ForgeListener;
pub use forge::ForgeRegistry;

/// Only a package approved at host startup can replace the normal release lookup.
pub type Installer = fn(
    PathBuf,
    BridgeName,
    Option<ApprovedPackage>,
) -> BoxFuture<'static, Result<[u8; 32], String>>;

struct Program {
    package: Option<ApprovedPackage>,
    manifest: Manifest,
    root: PathBuf,
    saved: RwLock<Option<Arc<Saved>>>,
    writer: Mutex<()>,
    children: Mutex<BTreeMap<BridgeName, Children>>,
}

struct Host {
    install: Installer,
    delivery: Result<reqwest::Client, ProtocolError>,
    daemon: Weak<Dispatcher>,
}

pub(crate) struct Connectors {
    host: OnceLock<Host>,
    programs: BTreeMap<BridgeName, Program>,
    store: Arc<ControlStore>,
    policy: Arc<PolicyManager>,
    vault: vault::Vault,
    consent: consent::Consents,
    changes: std::sync::Mutex<()>,
    #[cfg(test)]
    fixtures: RwLock<BTreeMap<BridgeName, Routing>>,
}

#[derive(Clone)]
pub(crate) struct Routing {
    pub provider: BridgeName,
    pub organization: Option<String>,
    pub policy: ConnectorPolicy,
    pub users: Option<BTreeSet<String>>,
}

fn storage_error() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Unavailable,
        Some("connector_storage"),
        "Yunta cannot read or write connector settings. Check the host storage.",
    )
}

fn blocked() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Forbidden,
        Some("connector_owner"),
        "This connection is unavailable to you. Open Connectors to check its status.",
    )
}

fn conflict() -> ProtocolError {
    ProtocolError::conflict(
        "connector_revision",
        serde_json::json!({}),
        "Someone changed this connection. Reload its settings before trying again.",
    )
}

fn invalid(message: &str) -> ProtocolError {
    ProtocolError::invalid("connector_settings", message)
}

fn random_id() -> Result<String, ProtocolError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| storage_error())?;
    Ok(const_hex::encode(bytes))
}

fn now_ms() -> u64 {
    jiff::Timestamp::now().as_millisecond().unsigned_abs()
}

fn reserved(name: &BridgeName) -> bool {
    name.as_str()
        .strip_prefix("yc-")
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|v| v.is_ascii_hexdigit()))
}

impl Connectors {
    pub(crate) fn open(
        data: &Path,
        store: Arc<ControlStore>,
        policy: Arc<PolicyManager>,
    ) -> Result<Self, ProtocolError> {
        let catalog = std::env::var_os("YUNTA_CONNECTOR_CATALOG").map(PathBuf::from);
        let manifests = catalog::load(catalog.as_deref())
            .map_err(|why| ProtocolError::invalid("connector_catalog", why))?;
        let mut programs = BTreeMap::new();
        for (manifest, package) in manifests {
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
                package,
                root,
                saved: RwLock::new(saved),
                writer: Mutex::default(),
                children: Mutex::default(),
            };
            programs.insert(name, program);
        }
        Ok(Self {
            host: OnceLock::new(),
            programs,
            store,
            policy,
            vault: vault::Vault::open(data),
            consent: consent::Consents::default(),
            changes: std::sync::Mutex::default(),
            #[cfg(test)]
            fixtures: RwLock::default(),
        })
    }

    pub(crate) fn enable(
        &self,
        install: Installer,
        trust: &yunta_engine::trust::DaemonCaBundle,
        daemon: &Arc<Dispatcher>,
    ) -> Result<(), ProtocolError> {
        self.host
            .set(Host {
                install,
                delivery: delivery::client(trust),
                daemon: Arc::downgrade(daemon),
            })
            .map_err(|_| ProtocolError::internal("Connector installer is already active."))
    }

    pub(crate) fn enabled(&self) -> bool {
        self.host.get().is_some()
    }

    pub(crate) fn active(&self) -> bool {
        self.enabled()
            && self.registry().is_ok_and(|r| {
                r.entries.values().any(|entry| {
                    (!entry.bindings.is_empty() || !entry.projects.is_empty())
                        && self.permits_account(entry)
                })
            })
    }

    pub(crate) fn require_leader(&self) -> Result<Arc<Dispatcher>, ProtocolError> {
        self.host
            .get()
            .and_then(|h| h.daemon.upgrade())
            .filter(|d| d.is_active_leader() && !d.is_shutting_down())
            .ok_or_else(|| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("connector_leader"),
                    "Open Settings on the active Yunta server and try again.",
                )
            })
    }

    pub(crate) fn connector_program(&self, name: BridgeName) -> ConnectorProgram {
        let program = self.programs.get(&name);
        let description = program.map(|p| &p.manifest.description);
        ConnectorProgram {
            title: description.map_or_else(|| name.as_str().to_owned(), |d| d.title.clone()),
            icon_png: description.and_then(|d| d.icon_png.clone()),
            publisher: program
                .and_then(|p| p.package.as_ref())
                .map(|p| p.publisher.clone()),
            name,
        }
    }

    pub(crate) fn link_description(&self, entry: &Connection) -> Option<&ConnectorDescription> {
        let description = &self.program(&entry.provider).ok()?.manifest.description;
        (description.mode == ConnectorMode::Links
            && !entry.removing()
            && self.allowed(&entry.provider, entry.organization.as_deref()))
        .then_some(description)
    }

    fn program(&self, name: &BridgeName) -> Result<&Program, ProtocolError> {
        self.programs
            .get(name)
            .ok_or_else(|| ProtocolError::not_found("connector", name.as_str()))
    }

    pub(crate) fn limits(&self) -> ConnectorLimits {
        self.policy
            .active_policy()
            .map(|p| p.connectors)
            .unwrap_or_default()
    }

    fn credentials(&self) -> Result<&vault::Vault, ProtocolError> {
        let daemon = self
            .host
            .get()
            .and_then(|host| host.daemon.upgrade())
            .ok_or_else(blocked)?;
        self.vault
            .for_host(daemon.is_remote_mode() || self.store.is_postgres())
    }

    pub(crate) fn store_name(&self, organization: Option<&str>) -> &'static str {
        self.credentials()
            .map_or("Unavailable", |store| store.label(organization))
    }

    pub(crate) fn allowed(&self, provider: &BridgeName, organization: Option<&str>) -> bool {
        let limits = self.limits();
        (limits.providers_allow.is_empty()
            || limits
                .providers_allow
                .iter()
                .any(|p| p == provider.as_str()))
            && self
                .credentials()
                .is_ok_and(|store| store.permits(organization, &limits.stores_allow))
    }

    fn permits(&self, entry: &Connection) -> bool {
        !entry.bindings.is_empty() && self.permits_account(entry)
    }

    fn permits_account(&self, entry: &Connection) -> bool {
        entry.active(&self.limits(), now_ms())
            && self.allowed(&entry.provider, entry.organization.as_deref())
            && self
                .program(&entry.provider)
                .is_ok_and(|program| program.installed() && entry.approval == program.approval())
    }

    #[cfg(test)]
    pub(crate) fn seed(&self, name: BridgeName, policy: ConnectorPolicy) {
        self.seed_routing(
            name.clone(),
            Routing {
                provider: name,
                organization: None,
                policy,
                users: None,
            },
        );
    }

    #[cfg(test)]
    pub(crate) fn seed_routing(&self, name: BridgeName, routing: Routing) {
        self.fixtures
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name, routing);
    }

    pub(crate) fn managed(&self, name: &BridgeName) -> Result<bool, ProtocolError> {
        #[cfg(test)]
        if self
            .fixtures
            .read()
            .map_err(|_| storage_error())?
            .contains_key(name)
        {
            return Ok(true);
        }
        Ok(reserved(name)
            || match self.programs.get(name) {
                Some(program) => {
                    program.snapshot()?.managed() || self.registry()?.entries.contains_key(name)
                }
                None => false,
            })
    }

    pub(crate) fn audit_target(
        &self,
        method: &str,
        params: &Value,
        auth: &AuthContext,
    ) -> Option<ConnectorAudit> {
        let action = if auth.role == Role::BridgeRelay {
            "use"
        } else {
            method.strip_prefix("connector.")?
        };
        let target = if auth.role == Role::BridgeRelay {
            BridgeName::parse(&auth.actor_id).ok()
        } else {
            params
                .get("connection")
                .and_then(Value::as_str)
                .and_then(|s| BridgeName::parse(s).ok())
        };
        if let Some(id) = target {
            let operation = if method == "connector.control" {
                let choice: ConnectorAction =
                    serde_json::from_value(params.get("action")?.clone()).ok()?;
                serde_json::to_value(choice).ok()?.as_str()?.to_owned()
            } else {
                action.to_owned()
            };
            return Some(self.registry().ok()?.get(&id).ok()?.audit(operation));
        }
        let provider = BridgeName::parse(params.get("name")?.as_str()?).ok()?;
        let revision = self.programs.get(&provider)?.snapshot().ok()?.revision;
        Some(ConnectorAudit {
            provider,
            organization: None,
            connection: None,
            revision,
            action: action.to_owned(),
        })
    }

    pub(crate) fn routing(&self, name: &BridgeName) -> Result<Option<Routing>, ProtocolError> {
        #[cfg(test)]
        if let Some(route) = self.fixtures.read().map_err(|_| storage_error())?.get(name) {
            return Ok(Some(route.clone()));
        }
        if !self.managed(name)? {
            return Ok(None);
        }
        let registry = self.registry()?;
        let entry = registry.get(name)?;
        if !self.permits(entry)
            || !entry.bindings.keys().any(|source| {
                if source.is_empty() {
                    !entry.policy.routes.is_empty()
                } else {
                    entry.policy.routes.contains_key(source)
                }
            })
        {
            return Err(blocked());
        }
        Ok(Some(Routing {
            provider: entry.provider.clone(),
            organization: entry.organization.clone(),
            policy: entry.policy.clone(),
            users: entry.access.users.clone(),
        }))
    }

    pub(crate) fn admit(
        &self,
        auth: &AuthContext,
        method: Method,
        params: &Value,
    ) -> Result<(), ProtocolError> {
        if method == Method::ConnectorPullRequestChanged {
            ForgeListener::from_auth(auth)?;
        } else if method.name().starts_with("connector.")
            && !matches!(method, Method::ConnectorList | Method::ConnectorChoices)
            && auth.transport != Transport::Protected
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
        let Ok(name) = BridgeName::parse(&auth.actor_id) else {
            return Ok(());
        };
        let Transport::Connector { revision, source } = &auth.transport else {
            #[cfg(test)]
            if self
                .fixtures
                .read()
                .map_err(|_| storage_error())?
                .contains_key(&name)
            {
                return Ok(());
            }
            return if self.managed(&name)? {
                Err(blocked())
            } else {
                Ok(())
            };
        };
        self.require_leader()?;
        let registry = self.registry()?;
        let entry = registry.get(&name)?;
        if !self.permits(entry) || entry.revision != *revision {
            return Err(blocked());
        }
        let Some(id) = source else {
            return if self.program(&entry.provider)?.manifest.per_source {
                Err(blocked())
            } else {
                Ok(())
            };
        };
        if !entry.bindings.contains_key(id) {
            return Err(blocked());
        }
        let purpose = self
            .program(&entry.provider)?
            .listener_purpose(entry, id)
            .ok_or_else(blocked)?;
        match method {
            Method::Initialize | Method::BridgeRegister => return Ok(()),
            Method::ConnectorPullRequestChanged => {
                return purpose.sends_notices().then_some(()).ok_or_else(blocked)
            }
            _ if !purpose.accepts_work() => return Err(blocked()),
            _ => {}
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
        let expected = entry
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
}
