//! Path resolution and checkout reset helpers for the worktree pool.

use std::path::{Path, PathBuf};

use yunta_core::protected::Pathspecs;
use yunta_core::CommitSha;

use super::super::capture::clean_covered;
use super::super::WorktreeError;
use crate::git::Effect;
use crate::process::Supervision;

/// `path` named the way the file system names it — every link resolved —
/// whether or not it exists: what exists of it is resolved, and the
/// rest follows as written. A checkout is named by its resolved path, so
/// the pool's own directory has to be too.
pub(super) async fn settled(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    loop {
        if let Ok(resolved) = tokio::fs::canonicalize(&existing).await {
            return rest.iter().rev().fold(resolved, |at, part| at.join(part));
        }
        match (
            existing.file_name().map(ToOwned::to_owned),
            existing.parent(),
        ) {
            (Some(part), Some(parent)) => {
                rest.push(part);
                existing = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Puts `checkout` at `base` — on `branch`, cut anew there, or on none —
/// with nothing of whoever worked there before but what git ignores
/// outside the protected paths `protected` names.
pub(super) async fn reset(
    checkout: &Path,
    branch: Option<&str>,
    base: &CommitSha,
    protected: &Pathspecs,
    supervision: Supervision<'_>,
) -> Result<(), WorktreeError> {
    let mut switch = vec!["switch", "--discard-changes", "-q"];
    match branch {
        Some(branch) => switch.extend(["-C", branch]),
        None => switch.push("--detach"),
    }
    switch.push(base.as_str());
    crate::git::change(checkout, Effect::Metadata, &switch, supervision).await?;
    crate::git::change(
        checkout,
        Effect::Checkout,
        &["clean", "-q", "-ffd"],
        supervision,
    )
    .await?;
    clean_covered(checkout, protected, supervision).await?;
    let request = checkout.join(crate::scope_expansion::SCOPE_EXPANSION_REQUEST_FILE);
    if let Err(source) = tokio::fs::remove_file(&request).await {
        if source.kind() != std::io::ErrorKind::NotFound {
            return Err(WorktreeError::Io {
                action: "clear the scope request a unit left".to_string(),
                path: request,
                source,
            });
        }
    }
    Ok(())
}
