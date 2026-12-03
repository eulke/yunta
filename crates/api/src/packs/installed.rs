//! Installed and audited pack records plus atomic vendoring and lock update.

use std::path::{Path, PathBuf};

use yunta_core::{
    ContentHash, PackAudit, PackLock, PackLockEntry, PackManifest, PackOrigin, PackRef, PackScope,
    PackStore,
};
use yunta_engine::PackTree;
use yunta_render::page::pack::{Cases, Needs, VendoredTree};

use super::needs;
use super::vendor::{self, PackError};
use crate::{Error, Project, Remarks, Stop, Workspace};

/// A pack vendored in a store and recorded in its lock.
pub struct InstalledPack {
    pub(super) workspace: Workspace,
    pub pack: PackRef,
    pub manifest: PackManifest,
    /// Verified provenance recorded in `yunta.lock`.
    pub origin: PackOrigin,
    /// Content hash of the vendored tree recorded in `yunta.lock`.
    pub content_hash: ContentHash,
    /// Store scope the pack was installed into.
    pub scope: PackScope,
    /// Where it is vendored.
    pub dir: PathBuf,
}

impl InstalledPack {
    /// The pack's own cases, counted, none of them run.
    pub fn shipped_cases(&self) -> Cases {
        crate::cases::shipped(&self.dir)
    }

    /// The pack's own cases, each run on its vendored copy.
    pub async fn run_cases(&self, remarks: &dyn Remarks, stop: &Stop) -> Cases {
        self.workspace.cases_run(&self.dir, remarks, stop).await
    }

    /// What the pack's workflows need from `project` that its config does not declare.
    pub async fn needs(&self, project: &Project, stop: &Stop) -> Result<Needs, Error> {
        needs::unmet(project, &self.dir, &self.manifest, stop).await
    }
}

/// An installed pack's audit, and what its own cases did.
#[derive(Debug)]
pub struct AuditedPack {
    pub audit: PackAudit,
    pub cases: Cases,
}

/// Vendors `tree` as `pack` in `store` through a staging directory and records
/// it in `lock`, returning the installed directory and content hash.
pub(super) fn vendor_and_lock(
    store: &PackStore,
    tree: &PackTree,
    pack: &PackRef,
    mut lock: PackLock,
    entry: impl FnOnce(ContentHash) -> PackLockEntry,
    remarks: &dyn Remarks,
) -> Result<(PathBuf, ContentHash), PackError> {
    let at = store.pack_dir(pack);
    let staging = vendor::staging_dir(store, pack);
    let swap = vendor::vendor_into_place(tree, &staging, &at)?;
    let content_hash = match vendor::hash_tree(&at) {
        Ok(hash) => hash,
        Err(cause) => return Err(vendor::with_cleanup(cause, swap.undo())),
    };
    lock.packs.insert(pack.clone(), entry(content_hash.clone()));
    if let Err(cause) = vendor::save_lock(store, &lock) {
        return Err(vendor::with_cleanup(cause, swap.undo()));
    }
    swap.commit(remarks);
    Ok((at, content_hash))
}

pub(super) fn vendored_tree(at: &Path, entry: &PackLockEntry) -> VendoredTree {
    match vendor::hash_tree(at) {
        Ok(hash) if hash == entry.content_hash => VendoredTree::AsLocked,
        Ok(_) => VendoredTree::Modified,
        Err(PackError::Read { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            VendoredTree::Missing
        }
        Err(error) => VendoredTree::Unreadable(yunta_core::describe(&error)),
    }
}
