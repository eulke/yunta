//! Discovery and listeners execute a private copy of the bytes the host verifies.
//! Removing a program keeps its name reserved until the operator clears its account links.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use sha2::{Digest, Sha256};
use tempfile::TempPath;
use yunta_domain::id::BridgeName;
use yunta_protocol::connectors::manifest::ListenerPurpose;
use yunta_protocol::connectors::{ConnectorChange, ConnectorState, ConnectorView};
use yunta_protocol::error::{ErrorCode, ProtocolError};

use super::storage::{private_dir, Binding, Installation, Owner, Saved};
use super::{
    blocked, conflict, invalid, reserved, storage_error, Connection, Connectors, Program, Registry,
};

fn verify_error() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Unavailable,
        Some("connector_integrity"),
        "Yunta cannot verify this connector. Install a trusted copy on this host.",
    )
}

impl Program {
    pub(super) fn version(&self) -> &str {
        self.manifest
            .program_version
            .as_deref()
            .unwrap_or(env!("CARGO_PKG_VERSION"))
    }

    pub(super) fn approval(&self) -> Option<[u8; 32]> {
        self.package.as_ref().map(|p| p.approval)
    }

    pub(super) fn name(&self) -> &BridgeName {
        &self.manifest.description.name
    }

    pub(super) fn snapshot(&self) -> Result<Arc<Saved>, ProtocolError> {
        self.saved
            .read()
            .map_err(|_| storage_error())?
            .clone()
            .ok_or_else(storage_error)
    }

    pub(super) fn at(&self, revision: u64) -> Result<Arc<Saved>, ProtocolError> {
        let saved = self.snapshot()?;
        if saved.revision != revision {
            return Err(conflict());
        }
        Ok(saved)
    }

    pub(super) fn installed(&self) -> bool {
        self.snapshot()
            .is_ok_and(|s| s.installation().is_some_and(|i| self.compatible(i)))
    }

    pub(super) async fn verified(&self) -> Result<Arc<TempPath>, ProtocolError> {
        let receipt = self.snapshot()?;
        receipt
            .installation()
            .filter(|i| self.compatible(i))
            .ok_or_else(verify_error)?;
        let executable = self.executable();
        tokio::task::spawn_blocking(move || {
            let installation = receipt.installation().ok_or_else(verify_error)?;
            let parent = executable.parent().ok_or_else(verify_error)?;
            private_dir(parent)?;
            let mut input = fs::File::open(executable.as_path()).map_err(|_| verify_error())?;
            let mut output =
                tempfile::NamedTempFile::new_in(parent).map_err(|_| storage_error())?;
            let mut hasher = Sha256::new();
            let mut buf = vec![0; 64 * 1024];
            loop {
                let n = input.read(&mut buf).map_err(|_| verify_error())?;
                if n == 0 {
                    break;
                }
                let bytes = buf.get(..n).ok_or_else(verify_error)?;
                output.write_all(bytes).map_err(|_| storage_error())?;
                hasher.update(bytes);
            }
            if <[u8; 32]>::from(hasher.finalize()) != installation.digest {
                installation.rejected.store(true, Ordering::Relaxed);
                return Err(verify_error());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                output
                    .as_file()
                    .set_permissions(fs::Permissions::from_mode(0o500))
                    .map_err(|_| storage_error())?;
            }
            Ok(Arc::new(output.into_temp_path()))
        })
        .await
        .map_err(|_| storage_error())?
    }

    /// The port identifies the source. The current routes and grants determine what it can do.
    pub(super) fn listener_purpose(
        &self,
        entry: &Connection,
        source: &str,
    ) -> Option<ListenerPurpose> {
        if !self.manifest.per_source {
            return (source.is_empty() && !entry.policy.routes.is_empty())
                .then_some(ListenerPurpose::Work);
        }
        match (
            entry.policy.routes.contains_key(source),
            self.has_notice_grant(entry, source),
        ) {
            (true, false) => Some(ListenerPurpose::Work),
            (false, true) => Some(ListenerPurpose::PullRequests),
            (true, true) => Some(ListenerPurpose::Both),
            (false, false) => None,
        }
    }

    pub(super) fn bindings(
        &self,
        entry: &Connection,
        replace: bool,
    ) -> Result<BTreeMap<String, Binding>, ProtocolError> {
        let mut sockets = Vec::new();
        let mut bindings = BTreeMap::new();
        for source in &entry.policy.sources {
            let key = if self.manifest.per_source {
                source.id.as_str()
            } else {
                ""
            };
            if bindings.contains_key(key) || self.listener_purpose(entry, key).is_none() {
                continue;
            }
            let mut binding = if let Some(saved) = entry.bindings.get(key) {
                saved.clone()
            } else {
                let listener =
                    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| storage_error())?;
                let port = listener.local_addr().map_err(|_| storage_error())?.port();
                sockets.push(listener);
                Binding {
                    port,
                    since: entry.revision,
                }
            };
            if replace {
                binding.since = entry.revision;
            }
            bindings.insert(key.to_owned(), binding);
        }
        Ok(bindings)
    }
}

impl Connectors {
    pub(crate) fn rebind(&self, entry: &mut Connection) -> Result<(), ProtocolError> {
        if !entry.removing() {
            entry.bindings = self.program(&entry.provider)?.bindings(entry, false)?;
        }
        Ok(())
    }

    pub(crate) fn programs(
        &self,
        registry: &Registry,
        external: &BTreeSet<BridgeName>,
        organization: Option<&str>,
        installer: bool,
    ) -> Vec<ConnectorView> {
        self.programs
            .iter()
            .map(|(name, program)| {
                let saved = program.snapshot().ok();
                let state = match saved.as_deref() {
                    None => ConnectorState::Unavailable,
                    Some(s) if !s.managed() && external.contains(name) => ConnectorState::External,
                    Some(s) if s.installation().is_none() => ConnectorState::Available,
                    Some(_) if !program.installed() => ConnectorState::NeedsUpdate,
                    Some(_) => ConnectorState::Installed,
                };
                let can_remove = installer
                    && matches!(
                        state,
                        ConnectorState::Installed | ConnectorState::NeedsUpdate
                    )
                    && !registry.uses(name);
                ConnectorView {
                    publisher: program.package.as_ref().map(|p| p.publisher.clone()),
                    description: program.manifest.description.clone(),
                    revision: saved.as_deref().map_or(0, |s| s.revision),
                    state,
                    can_remove,
                    allowed: self.allowed(name, organization),
                    connections: Vec::new(),
                }
            })
            .collect()
    }

    pub(crate) async fn install(
        &self,
        change: ConnectorChange,
        external: bool,
    ) -> Result<(), ProtocolError> {
        let program = self.program(&change.name)?;
        let _writer = program.writer.lock().await;
        let old = program.at(change.revision)?;
        if !old.managed() && external {
            return Err(blocked());
        }
        let limits = self.limits();
        if !limits.providers_allow.is_empty()
            && !limits
                .providers_allow
                .iter()
                .any(|p| p == change.name.as_str())
        {
            return Err(blocked());
        }
        self.require_leader()?;
        let install = self.host.get().ok_or_else(blocked)?.install;
        private_dir(&program.root)?;
        if matches!(old.owner, Owner::Reserved) {
            program.remove_files()?;
        }
        private_dir(&program.root.join("bridges"))?;
        let approval = program.approval();
        if !self.registry()?.accepts_package(&change.name, approval) {
            return Err(invalid(
                "Restore the approved package and revoke its connections before replacing it.",
            ));
        }
        let digest = install(program.root.clone(), change.name, program.package.clone()).await.map_err(|_| {
            ProtocolError::new(ErrorCode::Unavailable, Some("connector_download"),
                "Yunta cannot verify the release. Check the host's release verification settings and try again.")
        })?;
        self.require_leader()?;
        let installation = Installation {
            approval,
            version: program.version().to_owned(),
            digest,
            rejected: Default::default(),
        };
        program.commit(old.next(Owner::Installed(installation))?)?;
        program.stop_all().await;
        Ok(())
    }

    pub(crate) async fn remove(&self, change: ConnectorChange) -> Result<(), ProtocolError> {
        let program = self.program(&change.name)?;
        let _writer = program.writer.lock().await;
        self.require_leader()?;
        let old = program.at(change.revision)?;
        if !old.managed() {
            return Err(blocked());
        }
        if self.registry()?.uses(&change.name) {
            return Err(invalid(
                "Revoke each connection before removing the shared program.",
            ));
        }
        if old.installation().is_some() {
            program.commit(old.next(Owner::Reserved)?)?;
        }
        program.stop_all().await;
        program.remove_files()
    }

    pub(crate) fn forget(
        &self,
        name: &BridgeName,
        clear: impl FnOnce(bool) -> Result<(), ProtocolError>,
    ) -> Result<(), ProtocolError> {
        if self.registry()?.entries.contains_key(name) {
            return Err(ProtocolError::refused(
                "connector_installed",
                "Revoke this connection in Settings first.",
            ));
        }
        let Some(program) = self.programs.get(name) else {
            return clear(reserved(name));
        };
        let _writer = program.writer.try_lock().map_err(|_| conflict())?;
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
}
