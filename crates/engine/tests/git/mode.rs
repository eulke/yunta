//! Hermetic `GitMode` boundaries and config-immune plumbing across audit,
//! status, numstat, scope expansion, and unit landing.

use std::path::Path;

use yunta_engine::git::{numstat, push_branch, push_upstream, tree_state, Effect};
use yunta_engine::{
    changed_between, commit_tree, commit_work, head_commit, land, rebase_onto, snapshot_commit,
    Birth, UnitHome, UnitId,
};
use yunta_testkit::{git, git_output, init_repo, Owner};

fn install_failing_hooks(dir: &Path) {
    for name in [
        "pre-commit",
        "commit-msg",
        "post-checkout",
        "post-merge",
        "post-rewrite",
        "reference-transaction",
    ] {
        yunta_testkit_core::program::write(&dir.join(name), "#!/bin/sh\nexit 1\n");
    }
}

async fn open_unit_in(
    root: &Path,
    repo: &Path,
    run_id: &str,
    owner: &Owner,
) -> (yunta_engine::Unit, yunta_engine::Lease) {
    let pool = yunta_engine::CheckoutPool::new(
        &root.join("wt"),
        repo,
        root,
        std::sync::Arc::new(yunta_testkit_core::FixedClock),
    );
    let base = head_commit(repo, owner.supervision()).await.unwrap();
    let run = yunta_core::RunId::from(run_id);
    let home = UnitHome {
        repo,
        run_dir: root,
        run_id: &run,
        base: &base,
    };
    pool.open(home, UnitId::Task("T1".into()), 1, owner.supervision())
        .await
        .unwrap()
}

#[tokio::test]
async fn engine_mode_ignores_failing_hooks_in_git_hooks_and_custom_hooks_path() {
    let owner = Owner::new();
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);
    install_failing_hooks(&repo.join(".git/hooks"));
    let custom = root.path().join("custom-hooks");
    std::fs::create_dir_all(&custom).unwrap();
    install_failing_hooks(&custom);
    git(
        &repo,
        &["config", "core.hooksPath", custom.to_str().unwrap()],
    );

    yunta_engine::git::change(
        &repo,
        Effect::Checkout,
        &["switch", "-c", "side"],
        owner.supervision(),
    )
    .await
    .unwrap();
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    assert!(commit_tree(&repo, "tree commit", owner.supervision())
        .await
        .unwrap()
        .commit
        .is_some());

    let (unit, _lease) =
        open_unit_in(root.path(), &repo, "01JHOOKIMMUNITY00000000000", &owner).await;
    std::fs::write(unit.worktree.join("u.txt"), "unit\n").unwrap();
    commit_work(&unit, "unit work", owner.supervision())
        .await
        .unwrap();
    rebase_onto(&unit, &repo, owner.supervision())
        .await
        .unwrap();
    land(&unit, &repo, owner.supervision()).await.unwrap();
}

#[tokio::test]
async fn engine_mode_ignores_gpg_signing_on_all_commit_paths() {
    let owner = Owner::new();
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);
    git(&repo, &["config", "commit.gpgsign", "true"]);
    git(&repo, &["config", "gpg.program", "/nonexistent/gpg"]);

    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    assert!(commit_tree(&repo, "tree", owner.supervision())
        .await
        .unwrap()
        .commit
        .is_some());
    std::fs::write(repo.join("b.txt"), "two\n").unwrap();
    snapshot_commit(&repo, "snap", owner.supervision())
        .await
        .unwrap();

    let pool = yunta_engine::CheckoutPool::new(
        &root.path().join("wt"),
        &repo,
        root.path(),
        std::sync::Arc::new(yunta_testkit_core::FixedClock),
    );
    let base = head_commit(&repo, owner.supervision()).await.unwrap();
    let run = yunta_core::RunId::from("01JGPGIMMUNITY000000000000");
    let (unit, _lease) = pool
        .open(
            UnitHome {
                repo: &repo,
                run_dir: root.path(),
                run_id: &run,
                base: &base,
            },
            UnitId::Task("T1".into()),
            1,
            owner.supervision(),
        )
        .await
        .unwrap();
    std::fs::write(unit.worktree.join("u.txt"), "unit\n").unwrap();
    commit_work(&unit, "unit", owner.supervision())
        .await
        .unwrap();
}

fn setup_remote_with_pre_push(
    root: &Path,
    exit_code: i32,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let repo = root.join("repo");
    let bare = root.join("origin.git");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);
    git(&repo, &["init", "--bare", bare.to_str().unwrap()]);
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    let marker = root.join("pre-push-ran");
    let hook = repo.join(".git/hooks/pre-push");
    let script = format!(
        "#!/bin/sh\ntouch '{}'\nexit {exit_code}\n",
        marker.display()
    );
    yunta_testkit_core::program::write(&hook, &script);
    (repo, marker)
}

#[tokio::test]
async fn remote_push_mode_runs_pre_push_hook_on_push_branch_and_push_upstream() {
    let owner = Owner::new();
    let root = tempfile::tempdir().unwrap();
    let (repo, marker) = setup_remote_with_pre_push(root.path(), 0);
    git(&repo, &["switch", "-c", "feat"]);

    push_branch(&repo, "origin", "feat", owner.supervision())
        .await
        .unwrap();
    assert!(marker.exists(), "push_branch must run pre-push hook");
    assert!(!git_output(
        &root.path().join("origin.git"),
        &["rev-parse", "refs/heads/feat"]
    )
    .is_empty());

    std::fs::remove_file(&marker).unwrap();
    std::fs::write(repo.join("more.txt"), "more\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "more"]);

    push_upstream(&repo, owner.supervision()).await.unwrap();
    assert!(marker.exists(), "push_upstream must run pre-push hook");
}

#[tokio::test]
async fn remote_push_mode_surfaces_pre_push_hook_failure() {
    let owner = Owner::new();
    let root = tempfile::tempdir().unwrap();
    let (repo, marker) = setup_remote_with_pre_push(root.path(), 1);
    git(&repo, &["switch", "-c", "feat"]);

    let err = push_branch(&repo, "origin", "feat", owner.supervision())
        .await
        .unwrap_err();
    assert!(marker.exists(), "pre-push hook must execute before failing");
    assert!(!err.to_string().is_empty());
}

#[tokio::test]
async fn changed_between_ignores_diff_renames_relative_and_prefix_configs() {
    let owner = Owner::new();
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    init_repo(&repo);
    std::fs::write(repo.join("sub/old.txt"), "same content\n").unwrap();
    std::fs::write(repo.join("root.txt"), "before\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    let from = git_output(&repo, &["rev-parse", "HEAD"]);

    std::fs::rename(repo.join("sub/old.txt"), repo.join("sub/new.txt")).unwrap();
    std::fs::write(repo.join("root.txt"), "after\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "rename and root"]);
    let to = git_output(&repo, &["rev-parse", "HEAD"]);

    for (key, val) in [
        ("diff.renames", "copies"),
        ("diff.relative", "true"),
        ("diff.ignoreSubmodules", "all"),
        ("diff.noprefix", "true"),
        ("diff.mnemonicPrefix", "true"),
    ] {
        git(&repo, &["config", key, val]);
    }

    let sub = repo.join("sub");
    let mut changed = changed_between(&sub, &from, &to, owner.supervision())
        .await
        .unwrap();
    changed.sort();
    let expected = ["root.txt", "sub/new.txt", "sub/old.txt"]
        .into_iter()
        .map(std::path::PathBuf::from)
        .collect::<Vec<_>>();
    assert_eq!(changed, expected);
    assert!(changed_between(&repo, &to, &to, owner.supervision())
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn tree_state_and_numstat_ignore_hostile_git_configs() {
    let owner = Owner::new();
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    init_repo(&repo);
    std::fs::write(repo.join("root.txt"), "a\n").unwrap();
    std::fs::write(repo.join("sub/a.txt"), "b\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    let from = git_output(&repo, &["rev-parse", "HEAD"]);

    std::fs::write(repo.join("root.txt"), "a\nb\n").unwrap();
    std::fs::write(repo.join("sub/a.txt"), "b\nc\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "second"]);
    let to = git_output(&repo, &["rev-parse", "HEAD"]);

    git(&repo, &["config", "status.showUntrackedFiles", "no"]);
    git(&repo, &["config", "diff.relative", "true"]);
    git(&repo, &["config", "diff.external", "/bin/false"]);

    let stat = numstat(&repo.join("sub"), &from, &to, owner.supervision())
        .await
        .unwrap();
    assert_eq!(stat.files, 2);

    let req = yunta_engine::scope_expansion::SCOPE_EXPANSION_REQUEST_FILE;
    std::fs::write(repo.join(req), "req").unwrap();
    assert!(
        tree_state(&repo, &[req], owner.supervision())
            .await
            .unwrap()
            .clean
    );
    std::fs::write(repo.join("untracked.txt"), "hello\n").unwrap();
    assert!(
        !tree_state(&repo, &[], owner.supervision())
            .await
            .unwrap()
            .clean
    );
}

#[tokio::test]
async fn commit_work_commits_plumbing_leaving_request_and_ignored_files() {
    let owner = Owner::new();
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);
    std::fs::write(repo.join(".gitignore"), "ignored.txt\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "ignore"]);
    install_failing_hooks(&repo.join(".git/hooks"));
    git(&repo, &["config", "commit.gpgsign", "true"]);
    git(&repo, &["config", "gpg.program", "/nonexistent/gpg"]);

    let (unit, _lease) =
        open_unit_in(root.path(), &repo, "01JSTAGEDPLUMBING000000000", &owner).await;
    let req = yunta_engine::scope_expansion::SCOPE_EXPANSION_REQUEST_FILE;
    std::fs::write(unit.worktree.join("kept.txt"), "kept\n").unwrap();
    std::fs::write(unit.worktree.join("ignored.txt"), "ignored\n").unwrap();
    std::fs::write(unit.worktree.join(req), "req\n").unwrap();

    commit_work(&unit, "plumbing commit", owner.supervision())
        .await
        .unwrap();

    let head = head_commit(&unit.worktree, owner.supervision())
        .await
        .unwrap();
    assert_ne!(head, unit.base);
    assert_eq!(
        git_output(&repo, &["rev-parse", unit.keeps.name()]),
        head.as_str()
    );
    assert!(
        tree_state(&unit.worktree, &[req], owner.supervision())
            .await
            .unwrap()
            .clean
    );
    let tree_files = git_output(&unit.worktree, &["ls-tree", "-r", "--name-only", "HEAD"]);
    assert!(tree_files.contains("kept.txt"));
    assert!(!tree_files.contains("ignored.txt") && !tree_files.contains(req));
    assert!(unit.worktree.join("ignored.txt").exists() && unit.worktree.join(req).exists());
    let _ = Birth::Builds;
}
