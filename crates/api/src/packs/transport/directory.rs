//! Local directory transport: materializes an unpacked directory (without
//! requiring `.git`) through `PackTree::walk` and copies regular files into an
//! isolated temporary directory so audit and install inspect an immutable tree.

use std::path::{Path, PathBuf};

use yunta_core::refusal::PackRefusal;
use yunta_core::PackOrigin;
use yunta_engine::PackTree;

use super::{join_blocking, pack_in, walk_pack_tree, Materialized, TempDirUncreated};
use crate::packs::vendor::PackError;
use crate::packs::{failed, refused};
use crate::{Error, Failure};

/// Materializes a local directory source (`[//<directory>]`) into a temp tree.
pub(super) async fn fetch(
    named: &str,
    dir: PathBuf,
    directory: Option<String>,
) -> Result<Materialized, Error> {
    let named = named.to_string();
    join_blocking(move || {
        let pack_src = resolve_pack_dir(&named, &dir, directory.as_deref())?;
        let (temp, tree) = copy_local_directory(&pack_src, &named)?;
        Ok(Materialized::new(
            temp,
            tree,
            PackOrigin::Directory { path: pack_src },
        ))
    })
    .await
}

/// Validates and copies `pack_src` into a fresh `TempDir` and returns `(temp, tree)`.
pub(in crate::packs) fn copy_local_directory(
    pack_src: &Path,
    named: &str,
) -> Result<(tempfile::TempDir, PackTree), Error> {
    let src_tree = walk_pack_tree(pack_src, named)?;
    let temp = tempfile::tempdir().map_err(|e| Failure::new(TempDirUncreated(e)))?;
    for relative in src_tree.files() {
        let from = src_tree.root().join(relative);
        let to = temp.path().join(relative);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).map_err(|source| {
                failed(PackError::Write {
                    path: parent.to_path_buf(),
                    source,
                })
            })?;
        }
        std::fs::copy(&from, &to)
            .map_err(|source| failed(PackError::Write { path: to, source }))?;
    }
    let tree = walk_pack_tree(temp.path(), named)?;
    Ok((temp, tree))
}

fn resolve_pack_dir(named: &str, dir: &Path, subdir: Option<&str>) -> Result<PathBuf, Error> {
    let meta = match std::fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(source) => {
            return Err(failed(PackError::Read {
                path: dir.to_path_buf(),
                source,
            }))
        }
    };
    if meta.file_type().is_symlink() {
        return Err(refused(PackRefusal::LinkInPack {
            named: named.to_string(),
            link: dir.display().to_string(),
        }));
    }
    if !meta.is_dir() {
        return Err(failed(PackError::Read {
            path: dir.to_path_buf(),
            source: std::io::Error::new(std::io::ErrorKind::NotADirectory, "not a directory"),
        }));
    }
    pack_in(dir, subdir, named)
}
