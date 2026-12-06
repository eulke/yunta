//! Pre-lock cleanliness and `HEAD` round-trip drift check for
//! `Isolation::None`, distinguishing genuine uncommitted user work
//! (`DirtyTree`) from pre-existing `HEAD` round-trip drift (`CheckoutDrift`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::prepared::{classify_drift, filter_failure_files, head_paths_by_lower};
use crate::git;
use crate::process::Supervision;
use crate::worktree::capture::ContentIndex;
use crate::worktree::WorktreeError;

/// Verifies a repository opened under `Isolation::None` is clean, distinguishing
/// pure `HEAD` round-trip drift (`CheckoutDrift`) from genuine uncommitted work
/// (`DirtyTree`). Pays a single `git status` call when the checkout is clean,
/// one that compares each tracked file by content (see [`ContentIndex`]): a
/// drifted file older than the index would otherwise read as clean.
pub(in crate::worktree) async fn verify_none_clean(
    repo: &Path,
    supervision: Supervision<'_>,
) -> Result<(), WorktreeError> {
    let by_content = ContentIndex::of(repo, supervision).await?;
    let read = supervision.with_env(by_content.env());
    let entries = match git::dirty_entries(repo, read).await {
        Ok(entries) => entries,
        Err(git_err) => {
            if let Some(files) = filter_failure_files(repo, &git_err, supervision).await {
                return Err(WorktreeError::CheckoutDrift {
                    path: repo.to_path_buf(),
                    files,
                    reason: "clean filter fails on checked-out content".to_string(),
                });
            }
            return Err(git_err.into());
        }
    };
    if entries.is_empty() {
        return Ok(());
    }
    if all_entries_are_head_drift(repo, &entries, supervision).await? {
        let files: Vec<PathBuf> = entries.into_iter().map(|entry| entry.path).collect();
        let reason = classify_drift(repo, &files, supervision).await;
        return Err(WorktreeError::CheckoutDrift {
            path: repo.to_path_buf(),
            files,
            reason,
        });
    }
    Err(WorktreeError::DirtyTree {
        path: repo.to_path_buf(),
    })
}

async fn all_entries_are_head_drift(
    repo: &Path,
    entries: &[git::DirtyEntry],
    supervision: Supervision<'_>,
) -> Result<bool, WorktreeError> {
    let mut collisions: Option<HashMap<String, Vec<PathBuf>>> = None;
    for entry in entries {
        let git::DirtyKind::Ordinary {
            index,
            worktree,
            submodule,
            mode_head,
            mode_worktree,
            head_object,
        } = &entry.kind
        else {
            return Ok(false);
        };
        if *submodule {
            return Ok(false);
        }
        if *index == b'.'
            && *worktree == b'M'
            && mode_head == mode_worktree
            && matches!(mode_head.as_str(), "100644" | "100755")
            && !head_object.bytes().all(|b| b == b'0')
            && disk_matches_head_blob(repo, &entry.path, head_object, supervision).await?
        {
            continue;
        }
        let by_lower = match &collisions {
            Some(map) => map,
            None => collisions.insert(head_paths_by_lower(repo, supervision).await),
        };
        if !is_case_collision_drift(repo, entry, by_lower, supervision).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn disk_matches_head_blob(
    repo: &Path,
    path: &Path,
    head_object: &str,
    supervision: Supervision<'_>,
) -> Result<bool, WorktreeError> {
    let disk_path = repo.join(path);
    let Ok(meta) = tokio::fs::symlink_metadata(&disk_path).await else {
        return Ok(false);
    };
    if !meta.is_file() {
        return Ok(false);
    }
    let Ok(disk_bytes) = tokio::fs::read(&disk_path).await else {
        return Ok(false);
    };
    let head_bytes = git::read_bytes(repo, &["cat-file", "blob", head_object], supervision).await?;
    Ok(disk_bytes == head_bytes)
}

async fn is_case_collision_drift(
    repo: &Path,
    entry: &git::DirtyEntry,
    by_lower: &HashMap<String, Vec<PathBuf>>,
    supervision: Supervision<'_>,
) -> Result<bool, WorktreeError> {
    let lower = entry.path.to_string_lossy().to_lowercase();
    let Some(group) = by_lower.get(&lower).filter(|group| group.len() > 1) else {
        return Ok(false);
    };
    let git::DirtyKind::Ordinary {
        index,
        worktree,
        submodule,
        mode_head,
        mode_worktree,
        ..
    } = &entry.kind
    else {
        return Ok(false);
    };
    if *submodule || *index != b'.' || !matches!(mode_head.as_str(), "100644" | "100755") {
        return Ok(false);
    }
    match *worktree {
        b'M' => {
            if mode_head != mode_worktree {
                return Ok(false);
            }
            disk_matches_group_blob(repo, &entry.path, group, supervision).await
        }
        b'D' => {
            for candidate in group {
                if disk_matches_group_blob(repo, candidate, group, supervision).await? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        _ => Ok(false),
    }
}

async fn disk_matches_group_blob(
    repo: &Path,
    disk_rel: &Path,
    group: &[PathBuf],
    supervision: Supervision<'_>,
) -> Result<bool, WorktreeError> {
    let disk_path = repo.join(disk_rel);
    let Ok(meta) = tokio::fs::symlink_metadata(&disk_path).await else {
        return Ok(false);
    };
    if !meta.is_file() {
        return Ok(false);
    }
    let Ok(disk_bytes) = tokio::fs::read(&disk_path).await else {
        return Ok(false);
    };
    for candidate in group {
        let spec = format!("HEAD:{}", candidate.to_string_lossy());
        if let Ok(head_bytes) =
            git::read_bytes(repo, &["cat-file", "blob", &spec], supervision).await
        {
            if disk_bytes == head_bytes {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use tokio_util::sync::CancellationToken;

    use super::is_case_collision_drift;
    use crate::git::{DirtyEntry, DirtyKind};
    use crate::process::Supervision;

    fn ordinary(
        path: &str,
        index: u8,
        worktree: u8,
        submodule: bool,
        mode_head: &str,
        mode_worktree: &str,
    ) -> DirtyEntry {
        DirtyEntry {
            kind: DirtyKind::Ordinary {
                index,
                worktree,
                submodule,
                mode_head: mode_head.to_string(),
                mode_worktree: mode_worktree.to_string(),
                head_object: "0000000000000000000000000000000000000000".to_string(),
            },
            path: PathBuf::from(path),
        }
    }

    #[tokio::test]
    async fn case_collision_drift_rejects_staged_mode_typechange_submodule_and_missing_delete() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        yunta_testkit::init_repo(&repo);
        std::fs::write(root.path().join("b1"), b"upper\n").unwrap();
        std::fs::write(root.path().join("b2"), b"lower\n").unwrap();
        let o1 = yunta_testkit::git_output(
            &repo,
            &[
                "hash-object",
                "-w",
                root.path().join("b1").to_str().unwrap(),
            ],
        );
        let o2 = yunta_testkit::git_output(
            &repo,
            &[
                "hash-object",
                "-w",
                root.path().join("b2").to_str().unwrap(),
            ],
        );
        yunta_testkit::git(
            &repo,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{},Dup.txt", o1.trim()),
            ],
        );
        yunta_testkit::git(
            &repo,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{},dup.txt", o2.trim()),
            ],
        );
        let tree = yunta_testkit::git_output(&repo, &["write-tree"]);
        let head = yunta_testkit::git_output(&repo, &["rev-parse", "HEAD"]);
        let commit = yunta_testkit::git_output(
            &repo,
            &[
                "commit-tree",
                tree.trim(),
                "-p",
                head.trim(),
                "-m",
                "collision",
            ],
        );
        yunta_testkit::git(&repo, &["update-ref", "HEAD", commit.trim()]);

        let mut by_lower = HashMap::new();
        by_lower.insert(
            "dup.txt".to_string(),
            vec![PathBuf::from("Dup.txt"), PathBuf::from("dup.txt")],
        );
        let cancel = CancellationToken::new();
        let sup = Supervision::outside_any_run(&cancel, &yunta_testkit_core::FixedClock);

        // Neither file on disk -> `worktree == b'D'` must be rejected.
        let del = ordinary("Dup.txt", b'.', b'D', false, "100644", "000000");
        assert!(!is_case_collision_drift(&repo, &del, &by_lower, sup)
            .await
            .unwrap());

        // Write `dup.txt` with the colliding sibling's bytes (`HEAD:Dup.txt`):
        // `M` on `dup.txt` with clean index/modes matches on both case-sensitive
        // and case-insensitive filesystems, `D` on `Dup.txt` matches because a
        // group candidate exists on disk matching `HEAD`, while staged (`M.`),
        // mode change (`100755`), typechange (`T`), symlink mode, and submodule
        // all reject.
        std::fs::write(repo.join("dup.txt"), b"upper\n").unwrap();
        assert!(is_case_collision_drift(&repo, &del, &by_lower, sup)
            .await
            .unwrap());
        let pure_m = ordinary("dup.txt", b'.', b'M', false, "100644", "100644");
        assert!(is_case_collision_drift(&repo, &pure_m, &by_lower, sup)
            .await
            .unwrap());
        for rejected in [
            ordinary("dup.txt", b'M', b'.', false, "100644", "100644"),
            ordinary("dup.txt", b'.', b'M', false, "100644", "100755"),
            ordinary("dup.txt", b'.', b'T', false, "100644", "120000"),
            ordinary("dup.txt", b'.', b'M', false, "120000", "120000"),
            ordinary("dup.txt", b'.', b'M', true, "100644", "100644"),
        ] {
            assert!(
                !is_case_collision_drift(&repo, &rejected, &by_lower, sup)
                    .await
                    .unwrap(),
                "expected {rejected:?} to be rejected"
            );
        }
    }
}
