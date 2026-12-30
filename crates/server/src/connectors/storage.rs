//! Each host receipt pins exactly one program version and digest. The control
//! store owns connection metadata and the credential store owns the grant.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use yunta_protocol::error::ProtocolError;

use super::{storage_error, Program};

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Saved {
    pub revision: u64,
    pub owner: Owner,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Owner {
    #[default]
    Available,
    Reserved,
    Installed(Installation),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Installation {
    pub approval: Option<[u8; 32]>,
    pub version: String,
    pub digest: [u8; 32],
    #[serde(skip)]
    pub rejected: AtomicBool,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Binding {
    pub port: u16,
    /// A delivery for an earlier grant does not verify its replacement.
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
            use std::os::unix::fs::MetadataExt;
            if info.uid() != nix::unistd::geteuid().as_raw() || info.mode() & 0o077 != 0 {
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
        use std::os::unix::fs::MetadataExt;
        if info.uid() != nix::unistd::geteuid().as_raw() || info.mode() & 0o077 != 0 {
            return Err(storage_error());
        }
    }
    Ok(())
}

impl Program {
    pub(super) fn executable(&self) -> PathBuf {
        self.root
            .join("bridges")
            .join(format!("yunta-bridge-{}", self.name()))
    }

    pub(super) fn compatible(&self, installation: &Installation) -> bool {
        !installation.rejected.load(Ordering::Relaxed)
            && installation.approval == self.approval()
            && self
                .package
                .as_ref()
                .is_none_or(|p| p.digest == installation.digest)
            && installation.version == self.version()
            && self
                .executable()
                .symlink_metadata()
                .is_ok_and(|m| m.is_file())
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
        #[cfg(unix)]
        fs::File::open(&self.root)
            .and_then(|dir| dir.sync_all())
            .map_err(|_| storage_error())?;
        Ok(next)
    }

    pub(super) fn remove_files(&self) -> Result<(), ProtocolError> {
        for folder in ["bridges", "readers"] {
            match fs::remove_dir_all(self.root.join(folder)) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return Err(storage_error()),
                Ok(()) => {}
            }
        }
        Ok(())
    }
}
