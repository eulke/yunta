//! Readers-writer lease table over workspace trees.
//!
//! Multiple read-only sessions (`LeaseKind::Shared`) may read the same tree
//! concurrently, whereas a writing session (`LeaseKind::Exclusive`) holds
//! exclusive ownership until released.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use yunta_domain::id::LeaseId;

use crate::git::WorkspaceError;

/// Access mode of a tree lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseKind {
    Shared,
    Exclusive,
}

#[derive(Debug, Clone)]
struct ActiveLease {
    id: LeaseId,
    holder: String,
    kind: LeaseKind,
}

/// Shared readers-writer lease registry tracking active tree owners.
#[derive(Debug, Default, Clone)]
pub struct LeaseTable {
    inner: Arc<Mutex<BTreeMap<PathBuf, Vec<ActiveLease>>>>,
}

/// Active lease guard returned by [`LeaseTable::acquire`]. Releases on drop.
#[derive(Debug)]
pub struct TreeLease {
    table: LeaseTable,
    tree: PathBuf,
    id: LeaseId,
    kind: LeaseKind,
}

impl TreeLease {
    /// Returns the leased tree path.
    pub fn path(&self) -> &Path {
        &self.tree
    }

    /// Returns the lease identifier recorded in event logs.
    pub fn id(&self) -> &LeaseId {
        &self.id
    }

    /// Returns whether this lease is shared or exclusive.
    pub fn kind(&self) -> LeaseKind {
        self.kind
    }
}

impl Drop for TreeLease {
    fn drop(&mut self) {
        self.table.release_exact(&self.tree, &self.id);
    }
}

impl LeaseTable {
    /// Creates an empty [`LeaseTable`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Attempts to acquire a `kind` lease on `tree` for `holder`.
    pub fn acquire(
        &self,
        tree: PathBuf,
        id: LeaseId,
        holder: impl Into<String>,
        kind: LeaseKind,
    ) -> Result<TreeLease, WorkspaceError> {
        let key = canonicalize_lease_key(&tree);
        let holder = holder.into();
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| WorkspaceError::LeaseConflict {
                tree: key.clone(),
                holder: "poisoned lock".to_string(),
            })?;

        let list = guard.entry(key.clone()).or_default();
        match kind {
            LeaseKind::Shared => {
                if let Some(writer) = list.iter().find(|l| l.kind == LeaseKind::Exclusive) {
                    return Err(WorkspaceError::LeaseConflict {
                        tree: key,
                        holder: writer.holder.clone(),
                    });
                }
            }
            LeaseKind::Exclusive => {
                if let Some(existing) = list.first() {
                    return Err(WorkspaceError::LeaseConflict {
                        tree: key,
                        holder: existing.holder.clone(),
                    });
                }
            }
        }

        list.push(ActiveLease {
            id: id.clone(),
            holder,
            kind,
        });

        Ok(TreeLease {
            table: self.clone(),
            tree: key,
            id,
            kind,
        })
    }

    /// Releases a specific lease id on `tree`.
    pub fn release(&self, tree: &Path, id: &LeaseId) {
        let key = canonicalize_lease_key(tree);
        self.release_exact(&key, id);
    }

    fn release_exact(&self, key: &Path, id: &LeaseId) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(list) = guard.get_mut(key) {
                list.retain(|entry| &entry.id != id);
                if list.is_empty() {
                    guard.remove(key);
                }
            }
        }
    }

    /// Returns the number of active leases currently held on `tree`.
    pub fn active_count(&self, tree: &Path) -> usize {
        let key = canonicalize_lease_key(tree);
        self.inner
            .lock()
            .ok()
            .and_then(|g| g.get(&key).map(Vec::len))
            .unwrap_or(0)
    }
}

/// Canonicalizes a workspace tree path so symlink aliases (for example `/tmp` vs `/private/tmp`)
/// always map to the same [`LeaseTable`] key even before a leaf directory exists.
fn canonicalize_lease_key(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push("..");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    let abs = if normalized.is_absolute() {
        normalized
    } else if let Ok(cwd) = std::fs::canonicalize(".") {
        cwd.join(normalized)
    } else {
        normalized
    };
    if let Ok(canon) = std::fs::canonicalize(&abs) {
        return canon;
    }
    let mut cur = abs.as_path();
    let mut tail = Vec::new();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut canon) = std::fs::canonicalize(parent) {
            for seg in tail.into_iter().rev() {
                canon.push(seg);
            }
            return canon;
        }
        cur = parent;
    }
    abs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readers_share_while_writer_excludes() {
        let table = LeaseTable::new();
        let tree = PathBuf::from("/tmp/tree");
        let l1 = table
            .acquire(
                tree.clone(),
                LeaseId::from_parts(1, 1),
                "rev-1",
                LeaseKind::Shared,
            )
            .unwrap();
        let l2 = table
            .acquire(
                tree.clone(),
                LeaseId::from_parts(1, 2),
                "rev-2",
                LeaseKind::Shared,
            )
            .unwrap();
        assert_eq!(table.active_count(&tree), 2);
        assert!(table
            .acquire(
                tree.clone(),
                LeaseId::from_parts(1, 3),
                "writer",
                LeaseKind::Exclusive,
            )
            .is_err());

        drop(l1);
        drop(l2);
        let w = table
            .acquire(
                tree.clone(),
                LeaseId::from_parts(1, 3),
                "writer",
                LeaseKind::Exclusive,
            )
            .unwrap();
        assert!(table
            .acquire(
                tree.clone(),
                LeaseId::from_parts(1, 4),
                "rev-3",
                LeaseKind::Shared,
            )
            .is_err());
        drop(w);
        assert_eq!(table.active_count(&tree), 0);
    }

    #[cfg(unix)]
    #[test]
    fn canonicalizes_symlink_aliases_to_same_lease_key() {
        let tmp = tempfile::tempdir().unwrap();
        let real_tree = tmp.path().join("real-tree");
        let alias_tree = tmp.path().join("alias-tree");
        std::fs::create_dir_all(&real_tree).unwrap();
        std::os::unix::fs::symlink(&real_tree, &alias_tree).unwrap();

        let table = LeaseTable::new();
        let lease = table
            .acquire(
                real_tree.clone(),
                LeaseId::from_parts(2, 1),
                "writer-a",
                LeaseKind::Exclusive,
            )
            .unwrap();
        assert_eq!(table.active_count(&alias_tree), 1);
        assert!(
            table
                .acquire(
                    alias_tree.clone(),
                    LeaseId::from_parts(2, 2),
                    "writer-b",
                    LeaseKind::Exclusive,
                )
                .is_err(),
            "symlink alias must collide with canonical lease key"
        );
        drop(lease);
        assert_eq!(table.active_count(&real_tree), 0);
        assert_eq!(table.active_count(&alias_tree), 0);
    }
}
