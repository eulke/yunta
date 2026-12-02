//! A task's spec in the checkout its work happens in: the files its
//! tests live in, written where the task's work starts, and the tree
//! that start is judged from.
//!
//! The files are laid over the tree the unit began from, never committed
//! on its branch: the task's own commit carries them into the run's tree
//! with its work, and every path that puts work back into a unit — a
//! carried commit, a resumed session — finds them where they were. What
//! the unit's audit measures against is that tree with the files in it,
//! so the files are never the work's change, and a change to them is.

use std::path::Path;

use yunta_core::{InvalidId, TestFile, TreeId};

use super::WorktreeError;
use crate::git::{self, Effect};
use crate::process::Supervision;

/// `from` with `files` laid over it, as a tree of `repo`'s object
/// database: built through an ephemeral private index, touching no checkout.
///
/// Each file is hashed as `git add` would hash it at its own path, so the
/// tree is the one a checkout holding `from` and those files captures.
pub async fn tree_with(
    repo: &Path,
    from: &TreeId,
    files: &[TestFile],
    supervision: Supervision<'_>,
) -> Result<TreeId, WorktreeError> {
    let staging = tempfile::tempdir().map_err(|source| WorktreeError::Io {
        action: "create a temporary index directory".to_string(),
        path: repo.to_path_buf(),
        source,
    })?;
    let index =
        std::path::absolute(staging.path().join("index")).map_err(|source| WorktreeError::Io {
            action: "resolve the temporary index path".to_string(),
            path: staging.path().join("index"),
            source,
        })?;
    let mut env: Vec<(String, String)> = supervision.env.to_vec();
    env.push(("GIT_INDEX_FILE".to_string(), index.display().to_string()));
    let private = supervision.with_env(&env);
    let read_tree = ["read-tree", from.as_str()];
    git::change(repo, Effect::Objects, &read_tree, private).await?;
    let scratch = staging.path().join("blob");
    for file in files {
        lay_file(repo, &scratch, file, supervision, private).await?;
    }
    let write_tree = ["write-tree"];
    let printed = git::change(repo, Effect::Objects, &write_tree, private).await?;
    printed
        .trim()
        .parse()
        .map_err(|source: InvalidId| WorktreeError::NotATree {
            args: "write-tree".to_string(),
            cwd: repo.to_path_buf(),
            source,
        })
}

/// Hashes `file` at its own path and puts the entry in the private index.
/// The blob is written through `scratch`, a file beside the index.
async fn lay_file(
    repo: &Path,
    scratch: &Path,
    file: &TestFile,
    supervision: Supervision<'_>,
    private: Supervision<'_>,
) -> Result<(), WorktreeError> {
    let path = file.in_repo();
    tokio::fs::write(scratch, &file.content)
        .await
        .map_err(|source| WorktreeError::Io {
            action: format!("stage the content of `{path}`"),
            path: scratch.to_path_buf(),
            source,
        })?;
    let scratch_arg = scratch.display().to_string();
    let name = format!("--path={path}");
    let hash = ["hash-object", "-w", name.as_str(), scratch_arg.as_str()];
    let blob = git::change(repo, Effect::Objects, &hash, supervision).await?;
    let entry = format!("100644,{},{path}", blob.trim());
    let cache = ["update-index", "--add", "--cacheinfo", entry.as_str()];
    git::change(repo, Effect::Objects, &cache, private).await?;
    Ok(())
}

/// Takes `paths` out of `worktree`; one already gone is out.
pub async fn remove_files(
    worktree: &Path,
    paths: &[std::path::PathBuf],
) -> Result<(), WorktreeError> {
    for path in paths {
        let at = worktree.join(path);
        match tokio::fs::remove_file(&at).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(WorktreeError::Io {
                    action: "take out a test file an earlier spec gave".to_string(),
                    path: at,
                    source,
                })
            }
        }
    }
    Ok(())
}

/// Writes `files` into `worktree`, each whole, over whatever is there.
pub async fn write_files(worktree: &Path, files: &[TestFile]) -> Result<(), WorktreeError> {
    for file in files {
        let path = worktree.join(file.in_repo());
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|source| WorktreeError::Io {
                    action: "create the directory of a test file".to_string(),
                    path: parent.to_path_buf(),
                    source,
                })?;
        }
        tokio::fs::write(&path, &file.content)
            .await
            .map_err(|source| WorktreeError::Io {
                action: "write a test file".to_string(),
                path: path.clone(),
                source,
            })?;
    }
    Ok(())
}
