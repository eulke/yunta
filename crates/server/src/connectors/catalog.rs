//! Reading the catalog never runs code. The operator approves both the form and the
//! executable, independently of whoever supplies the package. The installer checks
//! the exact bytes that enter its private copy before starting the support probe.

mod validate;

#[cfg(test)]
#[cfg(unix)]
mod tests;

use std::collections::BTreeSet;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};
use yunta_protocol::connectors::manifest::{CatalogFormat, ConnectorPackages, PackageApproval};

use super::Manifest;

/// The host accepts a small catalog without making the startup path read unbounded files.
const MAX_CATALOG: u64 = 256 * 1024;
/// A manifest has room for a square icon and a compact form.
const MAX_MANIFEST: u64 = 64 * 1024;
/// Match the managed release limit. An author can strip a larger development build.
const MAX_PROGRAM: u64 = 64 * 1024 * 1024;
/// Keep the full catalog, including inline icons, within an ordinary Settings reply.
const MAX_PACKAGES: usize = 64;

const BAD_CATALOG: &str =
    "Use an absolute path to a private, host-owned connector catalog outside the packages.";
const BAD_MANIFEST: &str = "Check the connector manifest, its format and its SHA-256 approval.";
const BAD_PROGRAM: &str = "Check the connector program and its SHA-256 approval.";

/// Only the host loader constructs a package. The RPC caller can select it by name.
#[derive(Clone)]
pub struct ApprovedPackage {
    pub(super) publisher: String,
    version: String,
    pub(super) approval: [u8; 32],
    pub(super) digest: [u8; 32],
    path: PathBuf,
}

impl ApprovedPackage {
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Return the approved bytes, never a path for the installer to reopen.
    pub async fn program(&self) -> Result<Vec<u8>, String> {
        let path = self.path.clone();
        let digest = self.digest;
        tokio::task::spawn_blocking(move || {
            let bytes = read_file(&path, MAX_PROGRAM, false).ok_or(BAD_PROGRAM)?;
            if <[u8; 32]>::from(Sha256::digest(&bytes)) != digest {
                return Err(BAD_PROGRAM.to_owned());
            }
            Ok(bytes)
        })
        .await
        .map_err(|_| BAD_PROGRAM)?
    }
}

fn read_file(path: &Path, limit: u64, private: bool) -> Option<Vec<u8>> {
    if !path.is_absolute() {
        return None;
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    let info = file.metadata().ok()?;
    if !info.is_file() || info.len() > limit {
        return None;
    }
    if private {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if info.nlink() != 1
                || info.mode() & 0o077 != 0
                || (info.uid() != 0 && info.uid() != nix::unistd::geteuid().as_raw())
            {
                return None;
            }
        }
        #[cfg(not(unix))]
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

type Entry = (Manifest, Option<ApprovedPackage>);

fn bundled() -> Result<Vec<Entry>, String> {
    let manifests: Vec<Manifest> =
        serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/connectors.json")))
            .map_err(|_| "Invalid bundled connector description.")?;
    manifests
        .into_iter()
        .map(|manifest| {
            validate::manifest(&manifest, true)?;
            Ok((manifest, None))
        })
        .collect()
}

fn distinct(entries: &[Entry]) -> Result<(), String> {
    let mut names = BTreeSet::new();
    let mut titles = BTreeSet::new();
    for (manifest, _) in entries {
        let card = &manifest.description;
        if !names.insert(&card.name) || !titles.insert(card.title.to_lowercase()) {
            return Err(
                "Each connector needs a distinct name and title, including built-in connectors."
                    .into(),
            );
        }
    }
    Ok(())
}

fn program_path(directory: &Path, manifest: &Manifest) -> PathBuf {
    directory.join(format!("yunta-bridge-{}", manifest.description.name))
}

fn parse(bytes: &[u8]) -> Result<Manifest, String> {
    let manifest = serde_json::from_slice(bytes).map_err(|_| BAD_MANIFEST)?;
    validate::manifest(&manifest, false)?;
    Ok(manifest)
}

fn approved(catalog: &Path, entry: PackageApproval) -> Result<Entry, String> {
    let dir = &entry.directory;
    if !dir.is_absolute() || catalog.starts_with(fs::canonicalize(dir).map_err(|_| BAD_CATALOG)?) {
        return Err(BAD_CATALOG.into());
    }
    validate::publisher(&entry.publisher)?;
    let bytes = read_file(&dir.join("connector.json"), MAX_MANIFEST, false).ok_or(BAD_MANIFEST)?;
    let manifest_digest = Sha256::digest(&bytes);
    if const_hex::encode(manifest_digest) != entry.manifest_sha256 {
        return Err(BAD_MANIFEST.into());
    }
    let manifest = parse(&bytes)?;
    let digest: [u8; 32] =
        const_hex::decode_to_array(&entry.program_sha256).map_err(|_| BAD_PROGRAM)?;
    if const_hex::encode(digest) != entry.program_sha256 {
        return Err(BAD_PROGRAM.into());
    }
    let approval = Sha256::new()
        .chain_update(manifest_digest)
        .chain_update(digest)
        .chain_update(entry.publisher.as_bytes())
        .finalize()
        .into();
    let package = ApprovedPackage {
        path: program_path(dir, &manifest),
        publisher: entry.publisher,
        version: manifest.program_version.clone().ok_or(BAD_MANIFEST)?,
        digest,
        approval,
    };
    Ok((manifest, Some(package)))
}

pub(super) fn load(path: Option<&Path>) -> Result<Vec<Entry>, String> {
    let mut entries = bundled()?;
    if let Some(path) = path {
        let data = read_file(path, MAX_CATALOG, true).ok_or(BAD_CATALOG)?;
        let catalog: ConnectorPackages = serde_json::from_slice(&data)
            .map_err(|_| "Check the connector catalog format and the fields of each approval.")?;
        if catalog.connectors.len() > MAX_PACKAGES {
            return Err("Too many packages in the connector catalog.".into());
        }
        let location = fs::canonicalize(path).map_err(|_| BAD_CATALOG)?;
        for entry in catalog.connectors {
            entries.push(approved(&location, entry)?);
        }
    }
    distinct(&entries)?;
    Ok(entries)
}

/// Prepare a candidate for review. Reading a directory neither executes nor installs it.
pub fn catalog_from_directories(
    directories: &[PathBuf],
    publisher: &str,
) -> Result<ConnectorPackages, String> {
    validate::publisher(publisher)?;
    if directories.is_empty() || directories.len() > MAX_PACKAGES {
        return Err(format!(
            "Choose between one and {MAX_PACKAGES} package directories."
        ));
    }
    let mut entries = bundled()?;
    let mut connectors = Vec::new();
    for directory in directories {
        let directory =
            fs::canonicalize(directory).map_err(|_| "Cannot open connector directory.")?;
        let bytes = read_file(&directory.join("connector.json"), MAX_MANIFEST, false)
            .ok_or(BAD_MANIFEST)?;
        let manifest = parse(&bytes)?;
        let program = read_file(&program_path(&directory, &manifest), MAX_PROGRAM, false)
            .filter(|bytes| !bytes.is_empty())
            .ok_or(BAD_PROGRAM)?;
        entries.push((manifest, None));
        connectors.push(PackageApproval {
            directory,
            publisher: publisher.to_owned(),
            manifest_sha256: const_hex::encode(Sha256::digest(bytes)),
            program_sha256: const_hex::encode(Sha256::digest(program)),
        });
    }
    distinct(&entries)?;
    Ok(ConnectorPackages {
        format: CatalogFormat::Catalog,
        connectors,
    })
}
