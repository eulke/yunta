//! Pack transports (`Git`, `Archive`, `Directory`) producing a single
//! [`Materialized`] candidate tree for the shared validation, policy, audit,
//! confirmation, atomic vendoring, and `yunta.lock` pipeline.

mod archive;
mod archive_extract;
mod directory;
mod git;

use std::path::{Path, PathBuf};

use yunta_core::refusal::{PackRefusal, PackSizeLimit, SourceDirectoryFault};
use yunta_core::PackOrigin;
use yunta_engine::process::Supervision;
use yunta_engine::{PackTree, PackWalkError};

use super::source::{Checkout, ResolvedSource, TransportKind};
use super::vendor::PackError;
use super::{failed, refused};
use crate::{Error, Failure, Stop};

pub(in crate::packs) use directory::copy_local_directory;

/// A candidate pack tree materialized into an isolated temporary directory,
/// paired with its verified [`PackOrigin`]. Dropped when no longer needed.
pub(in crate::packs) struct Materialized {
    _temp: tempfile::TempDir,
    tree: PackTree,
    origin: PackOrigin,
}

impl Materialized {
    pub(in crate::packs) fn new(
        temp: tempfile::TempDir,
        tree: PackTree,
        origin: PackOrigin,
    ) -> Self {
        Self {
            _temp: temp,
            tree,
            origin,
        }
    }

    pub(in crate::packs) fn tree(&self) -> &PackTree {
        &self.tree
    }

    pub(in crate::packs) fn origin(&self) -> &PackOrigin {
        &self.origin
    }
}

/// Materializes `resolved` through the matching transport into a validated
/// [`Materialized`] tree.
pub(in crate::packs) async fn materialize(
    resolved: ResolvedSource,
    tagged: bool,
    from: &Path,
    supervision: Supervision<'_>,
    stop: &Stop,
) -> Result<Materialized, Error> {
    let checkout = match resolved.effective_ref.as_deref() {
        Some(r) if tagged => Checkout::Tag(r),
        Some(r) => Checkout::Ref(r),
        None => Checkout::Landed,
    };
    match resolved.target {
        TransportKind::Git { url, directory } => {
            git::fetch(
                &resolved.named,
                &resolved.canonical_repo,
                resolved.canonical_directory,
                &url,
                directory.as_deref(),
                checkout,
                from,
                supervision,
            )
            .await
        }
        TransportKind::ArchiveHttp { url, directory } => {
            archive::fetch_http(
                &resolved.named,
                &resolved.canonical_repo,
                resolved.canonical_directory,
                &url,
                directory,
                stop,
            )
            .await
        }
        TransportKind::ArchiveFile { path, directory } => {
            archive::fetch_file(
                &resolved.named,
                &resolved.canonical_repo,
                resolved.canonical_directory,
                path,
                directory,
            )
            .await
        }
        TransportKind::Directory { path, directory } => {
            directory::fetch(&resolved.named, path, directory).await
        }
    }
}

/// Resolves `directory` inside `root`, rejecting any symlink along the path.
pub(super) fn pack_in(root: &Path, directory: Option<&str>, named: &str) -> Result<PathBuf, Error> {
    let Some(dir) = directory else {
        return Ok(root.to_path_buf());
    };
    let refused_for = |why| {
        refused(PackRefusal::SourceDirectory {
            named: named.to_string(),
            directory: dir.to_string(),
            why,
        })
    };
    let (mut at, mut walked) = (root.to_path_buf(), PathBuf::new());
    for name in Path::new(dir) {
        at.push(name);
        walked.push(name);
        let metadata = match std::fs::symlink_metadata(&at) {
            Ok(metadata) => metadata,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                return Err(refused_for(SourceDirectoryFault::Missing))
            }
            Err(source) => return Err(failed(PackError::Read { path: at, source })),
        };
        if metadata.file_type().is_symlink() {
            let link = walked.display().to_string();
            return Err(refused_for(SourceDirectoryFault::Linked { link }));
        }
        if !metadata.is_dir() {
            return Err(refused_for(SourceDirectoryFault::Missing));
        }
    }
    Ok(at)
}

/// Walks `pack_dir` with [`PackTree::walk`], translating walk violations into
/// structured [`PackRefusal`] or [`PackError`] values.
pub(super) fn walk_pack_tree(pack_dir: &Path, named: &str) -> Result<PackTree, Error> {
    PackTree::walk(pack_dir).map_err(|walked| map_walk_error(walked, named))
}

fn map_walk_error(walked: PackWalkError, named: &str) -> Error {
    match walked {
        PackWalkError::Link { link } => refused(PackRefusal::LinkInPack {
            named: named.to_string(),
            link: link.display().to_string(),
        }),
        PackWalkError::Hardlink { path, .. } => refused(PackRefusal::HardlinkInPack {
            named: named.to_string(),
            path: path.display().to_string(),
        }),
        PackWalkError::SpecialFile { path } => refused(PackRefusal::SpecialFileInPack {
            named: named.to_string(),
            path: path.display().to_string(),
        }),
        PackWalkError::TooManyFiles { max, found } => refused(PackRefusal::PackTooLarge {
            named: named.to_string(),
            limit: PackSizeLimit::FileCount { max, found },
        }),
        PackWalkError::FileTooLarge { path, max, found } => refused(PackRefusal::PackTooLarge {
            named: named.to_string(),
            limit: PackSizeLimit::FileBytes {
                path: path.display().to_string(),
                max,
                found,
            },
        }),
        PackWalkError::TotalTooLarge { max, found } => refused(PackRefusal::PackTooLarge {
            named: named.to_string(),
            limit: PackSizeLimit::TotalBytes { max, found },
        }),
        PackWalkError::Read { path, source } => failed(PackError::Read { path, source }),
    }
}

/// Temp directory creation failure.
#[derive(Debug, thiserror::Error)]
#[error("failed to create temporary directory for pack fetch: {0}")]
pub(super) struct TempDirUncreated(#[source] pub(super) std::io::Error);

pub(super) async fn join_blocking<F, T>(f: F) -> Result<T, Error>
where
    F: FnOnce() -> Result<T, Error> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Failed(Failure::new(BlockingTaskPanicked(e))))?
}

#[derive(Debug, thiserror::Error)]
#[error("pack transport task failed: {0}")]
struct BlockingTaskPanicked(#[source] tokio::task::JoinError);
