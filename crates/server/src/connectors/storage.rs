//! The whole installation, including its private fields, changes with one rename. Nothing from
//! a provider supplies a file name. The run history and the account directory belong to Yunta
//! and stay outside these folders.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use yunta_protocol::connectors::ConnectorPolicy;
use yunta_protocol::error::ProtocolError;

use super::{storage_error, Program};

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Saved {
    pub revision: u64,
    pub owner: Owner,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Owner {
    #[default]
    Available,
    /// Account links still belong to this program until an administrator forgets it.
    Reserved,
    Installed(Installation),
}

#[derive(Serialize, Deserialize)]
pub(super) struct Installation {
    pub version: String,
    pub setup: Option<Setup>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Setup {
    pub account: String,
    pub account_label: Option<String>,
    pub credentials: BTreeMap<String, String>,
    pub policy: ConnectorPolicy,
    /// The empty key is the single listener shared by all sources of one account.
    pub bindings: BTreeMap<String, Binding>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Binding {
    pub port: u16,
    pub key: String,
    /// Verification belongs to one set of credentials, even when they change while paused.
    pub since: u64,
}

impl Saved {
    pub fn read(root: &Path) -> Result<Self, ProtocolError> {
        let file = root.join("settings.json");
        let info = match fs::symlink_metadata(&file) {
            Ok(info) => info,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(_) => return Err(storage_error()),
        };
        private_dir(root)?;
        if !info.is_file() {
            return Err(storage_error());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if info.permissions().mode() & 0o077 != 0 {
                return Err(storage_error());
            }
        }
        let contents = fs::read(file).map_err(|_| storage_error())?;
        serde_json::from_slice(&contents).map_err(|_| storage_error())
    }

    pub fn next(&self, owner: Owner) -> Result<Self, ProtocolError> {
        let revision = self.revision.checked_add(1).ok_or_else(storage_error)?;
        Ok(Self { revision, owner })
    }

    pub fn managed(&self) -> bool {
        !matches!(self.owner, Owner::Available)
    }

    pub fn installation(&self) -> Option<&Installation> {
        match &self.owner {
            Owner::Installed(installation) => Some(installation),
            Owner::Available | Owner::Reserved => None,
        }
    }

    pub fn setup(&self) -> Option<&Setup> {
        self.installation()?.setup.as_ref()
    }

    pub fn active(&self) -> Option<&Setup> {
        let installed = self.installation()?;
        installed
            .setup
            .as_ref()
            .filter(|s| installed.version == env!("CARGO_PKG_VERSION") && !s.bindings.is_empty())
    }
}

pub(super) fn private_dir(path: &Path) -> Result<(), ProtocolError> {
    let mut dir = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir.mode(0o700);
    }
    dir.recursive(true)
        .create(path)
        .map_err(|_| storage_error())?;
    let info = fs::symlink_metadata(path).map_err(|_| storage_error())?;
    if !info.is_dir() {
        return Err(storage_error());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if info.permissions().mode() & 0o077 != 0 {
            return Err(storage_error());
        }
    }
    Ok(())
}

impl Program {
    pub(super) fn executable(&self) -> PathBuf {
        self.root
            .join("bridges")
            .join(format!("yunta-bridge-{}", self.manifest.description.name))
    }

    pub(super) fn compatible(&self, installation: &Installation) -> bool {
        installation.version == env!("CARGO_PKG_VERSION") && self.executable().is_file()
    }

    pub(super) fn commit(&self, next: Saved) -> Result<Arc<Saved>, ProtocolError> {
        private_dir(&self.root)?;
        let mut temp = tempfile::NamedTempFile::new_in(&self.root).map_err(|_| storage_error())?;
        serde_json::to_writer(&mut temp, &next).map_err(|_| storage_error())?;
        temp.flush()
            .and_then(|()| temp.as_file().sync_all())
            .map_err(|_| storage_error())?;
        let next = Arc::new(next);
        let mut live = self.saved.write().map_err(|_| storage_error())?;
        temp.persist(self.root.join("settings.json"))
            .map_err(|_| storage_error())?;
        *live = Some(Arc::clone(&next));
        Ok(next)
    }

    pub(super) fn remove_files(&self) -> Result<(), ProtocolError> {
        for folder in ["bridges", "readers"] {
            match fs::remove_dir_all(self.root.join(folder)) {
                Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(storage_error()),
                _ => {}
            }
        }
        Ok(())
    }

    /// A saved callback address survives a change to project membership and a daemon restart.
    /// Reserve new ports together so a batch cannot receive the same port twice.
    pub(super) fn bindings(
        &self,
        saved: &Saved,
        policy: &ConnectorPolicy,
        credentials: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, Binding>, ProtocolError> {
        let old = saved.setup();
        let since = saved.revision.checked_add(1).ok_or_else(storage_error)?;
        let mut reserved = Vec::new();
        let mut bindings = BTreeMap::new();
        for id in policy.routes.keys() {
            let key = if self.manifest.per_source {
                id.as_str()
            } else {
                ""
            };
            if bindings.contains_key(key) {
                continue;
            }
            let binding = if let Some(existing) = old.and_then(|s| s.bindings.get(key)) {
                let mut binding = existing.clone();
                if old.is_none_or(|s| &s.credentials != credentials) {
                    binding.since = since;
                }
                binding
            } else {
                let listener =
                    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| storage_error())?;
                let address = listener.local_addr().map_err(|_| storage_error())?;
                reserved.push(listener);
                let mut bytes = [0u8; 16];
                getrandom::fill(&mut bytes).map_err(|_| storage_error())?;
                Binding {
                    port: address.port(),
                    key: const_hex::encode(bytes),
                    since,
                }
            };
            bindings.insert(key.to_owned(), binding);
        }
        Ok(bindings)
    }
}
