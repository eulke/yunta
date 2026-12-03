//! Committing the run's own tree: what a node left in it, or what a node
//! found in it when it started, as a commit on the run's branch.

use std::path::{Path, PathBuf};

use yunta_core::{CommitSha, InvalidId, TreeId};

use super::capture::capture_for_commit;
use super::{head_commit, head_tree, WorktreeError};
use crate::git::{self, Effect};
use crate::process::Supervision;

/// What a checkout held when it was committed: the tree, read once, and
/// the commit made of it — `None` when the tree was `HEAD`'s already.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Captured {
    pub tree: TreeId,
    pub commit: Option<CommitSha>,
}

/// Commits everything `repo` holds — its `HEAD` plus whatever lies in it
/// uncommitted, less what git ignores — on top of `HEAD`, moving its
/// branch, and answers with the tree it holds and the commit made of it. A
/// tree that is `HEAD`'s already makes no commit: nothing changed. The tree
/// is answered either way, so nobody reads it again.
///
/// No hook runs. The tree committed is exactly the one captured, the
/// same tree id the log names, and a hook that reformats a file or fails
/// cannot make the branch disagree with it. The branch moves by
/// compare-and-swap from the `HEAD` this read, and the checkout's own
/// index follows so `git status` reads clean; its files are not touched.
pub async fn commit_tree(
    repo: &Path,
    message: &str,
    supervision: Supervision<'_>,
) -> Result<Captured, WorktreeError> {
    let tree = capture_for_commit(repo, supervision).await?;
    if tree == head_tree(repo, supervision).await? {
        return Ok(Captured { tree, commit: None });
    }
    let commit = commit_onto_head(repo, &tree, message, supervision).await?;
    git::change(repo, Effect::Checkout, &["reset", "-q"], supervision).await?;
    Ok(Captured {
        tree,
        commit: Some(commit),
    })
}

/// Creates a commit object from `tree` with parent `parent` and `message`,
/// without moving any ref.
pub(super) async fn commit_tree_object(
    repo: &Path,
    tree: &TreeId,
    parent: &CommitSha,
    message: &str,
    supervision: Supervision<'_>,
) -> Result<CommitSha, WorktreeError> {
    let create = [
        "commit-tree",
        tree.as_str(),
        "-p",
        parent.as_str(),
        "-m",
        message,
    ];
    let printed = git::change(repo, Effect::Objects, &create, supervision).await?;
    printed
        .trim()
        .parse()
        .map_err(|source: InvalidId| WorktreeError::NotACommit {
            args: "commit-tree".to_string(),
            cwd: repo.to_path_buf(),
            source,
        })
}

/// Commits `tree` on top of `repo`'s current `HEAD` and moves `HEAD`
/// atomically by compare-and-swap. Leaves `.git/index` and the working tree
/// untouched.
pub(super) async fn commit_onto_head(
    repo: &Path,
    tree: &TreeId,
    message: &str,
    supervision: Supervision<'_>,
) -> Result<CommitSha, WorktreeError> {
    let head = head_commit(repo, supervision).await?;
    let commit = commit_tree_object(repo, tree, &head, message, supervision).await?;
    let moved = [
        "update-ref",
        "-m",
        message,
        "HEAD",
        commit.as_str(),
        head.as_str(),
    ];
    git::change(repo, Effect::Refs, &moved, supervision).await?;
    Ok(commit)
}

/// Puts `paths` in `repo` back as its `HEAD` holds them: a path `HEAD`
/// has, as a file or as a directory, is checked out from it, and one it
/// does not have is removed.
/// What a run refuses to commit goes back to where the branch had it,
/// so nothing later commits it by accident.
pub async fn restore(
    repo: &Path,
    paths: &[PathBuf],
    supervision: Supervision<'_>,
) -> Result<(), WorktreeError> {
    if paths.is_empty() {
        return Ok(());
    }
    let names = as_arguments(paths)?;
    let mut listing = vec!["ls-tree", "-r", "-z", "--name-only", "HEAD", "--"];
    listing.extend(names.iter().copied());
    let listed = git::read(repo, &listing, supervision).await?;
    let tracked: Vec<&str> = listed.split('\0').filter(|name| !name.is_empty()).collect();
    if !tracked.is_empty() {
        let mut checkout = vec!["checkout", "HEAD", "--"];
        checkout.extend(tracked.iter().copied());
        git::change(repo, Effect::Checkout, &checkout, supervision).await?;
    }
    for (path, name) in paths.iter().zip(&names) {
        // A link or a file put where `HEAD` has a directory is gone once the
        // directory's files are checked out.
        if tracked
            .iter()
            .any(|known| Path::new(known).starts_with(name))
        {
            continue;
        }
        match tokio::fs::remove_file(repo.join(path)).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(WorktreeError::Io {
                    action: "remove a path the run refused to commit".to_string(),
                    path: repo.join(path),
                    source,
                })
            }
        }
    }
    Ok(())
}

/// The paths as the text git takes on its command line. A path that is not
/// UTF-8 cannot be named to git, so it is an error and not a different path.
fn as_arguments(paths: &[PathBuf]) -> Result<Vec<&str>, WorktreeError> {
    paths
        .iter()
        .map(|path| {
            path.to_str().ok_or_else(|| WorktreeError::Io {
                action: "name a path to git".to_string(),
                path: path.clone(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "the path is not UTF-8",
                ),
            })
        })
        .collect()
}
