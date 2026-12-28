//! The folders of runs that somebody is making or removing at this moment, in any project of the
//! daemon.
//!
//! Git takes some milliseconds for either, and a folder that is half made or half removed does not
//! say whose it is. Whoever makes or removes one takes it here before the first step and keeps it
//! until after the last. Nobody else makes or removes it meanwhile, nor one above it or inside it.
//!
//! Not [`crate::lease::LeaseTable`], which tells who reads and writes in a folder that is ready.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::lease::canonical_tree;

/// Every [`BusyFolder`] of the daemon.
#[derive(Debug, Clone, Default)]
pub(crate) struct BusyFolders(Arc<Mutex<BTreeSet<PathBuf>>>);

/// A folder that only whoever has this makes or removes, until it is dropped.
#[derive(Debug)]
pub(crate) struct BusyFolder {
    folders: BusyFolders,
    name: PathBuf,
}

impl BusyFolders {
    /// Takes `folder`, or returns `None` when somebody has it already, one above it or one inside it.
    pub(crate) fn take(&self, folder: &Path) -> Option<BusyFolder> {
        let name = name_on_disk(folder);
        let mut busy = self.lock();
        if overlap(&busy, &name) {
            return None;
        }
        busy.insert(name.clone());
        drop(busy);
        Some(BusyFolder {
            folders: self.clone(),
            name,
        })
    }

    /// Whether somebody has `folder`, one above it or one inside it.
    pub(crate) fn overlap(&self, folder: &Path) -> bool {
        let name = name_on_disk(folder);
        overlap(&self.lock(), &name)
    }

    fn lock(&self) -> MutexGuard<'_, BTreeSet<PathBuf>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for BusyFolder {
    fn drop(&mut self) {
        self.folders.lock().remove(&self.name);
    }
}

fn overlap(busy: &BTreeSet<PathBuf>, name: &Path) -> bool {
    busy.iter()
        .any(|other| other.starts_with(name) || name.starts_with(other))
}

/// One name for all those of `folder`. Many disks take `PAY-42` and `pay-42` for one folder.
fn name_on_disk(folder: &Path) -> PathBuf {
    canonical_tree(folder)
        .to_string_lossy()
        .to_lowercase()
        .into()
}
