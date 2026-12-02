//! APFS case-collision handling under `Isolation::None`: pure `HEAD`
//! collision is `CheckoutDrift`, while `rm`, `git add`, and `chmod +x`
//! on colliding files remain `DirtyTree`.

#![cfg(target_os = "macos")]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use yunta_core::Isolation;
use yunta_engine::{head_commit, prepare_worktree, WorktreeError};
use yunta_testkit::{git, git_output, init_repo, Owner};

fn is_case_insensitive(dir: &Path) -> bool {
    let upper = dir.join("case_probe_ABC");
    let lower = dir.join("case_probe_abc");
    std::fs::write(&upper, "1").unwrap();
    let insensitive = lower.exists();
    let _ = std::fs::remove_file(&upper);
    insensitive
}

fn commit_dup_collision(repo: &Path) {
    let scratch = repo.parent().unwrap();
    std::fs::write(scratch.join("b1"), b"upper-dup\n").unwrap();
    std::fs::write(scratch.join("b2"), b"lower-dup\n").unwrap();
    let o1 = git_output(
        repo,
        &["hash-object", "-w", scratch.join("b1").to_str().unwrap()],
    );
    let o2 = git_output(
        repo,
        &["hash-object", "-w", scratch.join("b2").to_str().unwrap()],
    );
    git(
        repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{},Dup.txt", o1.trim()),
        ],
    );
    git(
        repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{},dup.txt", o2.trim()),
        ],
    );
    let tree = git_output(repo, &["write-tree"]);
    let head = git_output(repo, &["rev-parse", "HEAD"]);
    let commit = git_output(
        repo,
        &[
            "commit-tree",
            tree.trim(),
            "-p",
            head.trim(),
            "-m",
            "case collision",
        ],
    );
    git(repo, &["update-ref", "HEAD", commit.trim()]);
    git(repo, &["reset", "-q", "--hard"]);
}

async fn prepare_none_err(repo: &Path) -> WorktreeError {
    let owner = Owner::new();
    let base = head_commit(repo, owner.supervision()).await.unwrap();
    prepare_worktree(
        repo,
        repo,
        &base,
        "unused",
        Isolation::None,
        owner.supervision(),
    )
    .await
    .unwrap_err()
}

#[tokio::test]
async fn isolation_none_distinguishes_pure_case_collision_from_user_edits() {
    let root = tempfile::tempdir().unwrap();
    if !is_case_insensitive(root.path()) {
        return;
    }

    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);
    commit_dup_collision(&repo);

    // Pure APFS case collision in HEAD -> CheckoutDrift.
    match prepare_none_err(&repo).await {
        WorktreeError::CheckoutDrift { reason, .. } => {
            assert!(reason.contains("case collision"), "{reason}");
        }
        other => panic!("expected CheckoutDrift, got {other:?}"),
    }

    // Deleting the colliding file on disk (neither variant remains) -> DirtyTree.
    std::fs::remove_file(repo.join("dup.txt")).unwrap();
    assert!(
        matches!(
            prepare_none_err(&repo).await,
            WorktreeError::DirtyTree { .. }
        ),
        "rm of colliding file must be DirtyTree"
    );

    // Staging bytes matching the other case variant -> DirtyTree.
    git(&repo, &["reset", "-q", "--hard"]);
    std::fs::write(repo.join("dup.txt"), b"upper-dup\n").unwrap();
    git(&repo, &["add", "dup.txt"]);
    assert!(
        matches!(
            prepare_none_err(&repo).await,
            WorktreeError::DirtyTree { .. }
        ),
        "staged edit on colliding file must be DirtyTree"
    );

    // Changing executable mode on the colliding file -> DirtyTree.
    git(&repo, &["reset", "-q", "--hard"]);
    std::fs::set_permissions(repo.join("dup.txt"), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        matches!(
            prepare_none_err(&repo).await,
            WorktreeError::DirtyTree { .. }
        ),
        "chmod +x on colliding file must be DirtyTree"
    );
}
