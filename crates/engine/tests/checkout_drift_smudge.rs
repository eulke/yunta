//! Pre-session `CheckoutDrift` for failing required smudge filters, bounded
//! drift classification, and `reopen_unit` stale lock recovery.

use std::path::Path;

use yunta_engine::scope_expansion::SCOPE_EXPANSION_REQUEST_FILE;
use yunta_engine::{head_commit, RunError, UnitHome, UnitId, WorktreeError};
use yunta_testkit::{git, git_output, Bench};

use crate::pool_world::{write, World};

fn commit_failing_required_smudge_filter_drift(repo: &Path) {
    std::fs::write(repo.join("config.secret"), b"secret-value\n").unwrap();
    git(repo, &["add", "config.secret"]);
    git(repo, &["commit", "-q", "-m", "secret blob"]);
    std::fs::write(repo.join(".gitattributes"), "*.secret filter=secret\n").unwrap();
    git(repo, &["add", ".gitattributes"]);
    git(repo, &["commit", "-q", "-m", "required smudge attr"]);
    git(repo, &["config", "filter.secret.clean", "cat"]);
    git(repo, &["config", "filter.secret.smudge", "sh -c 'exit 1'"]);
    git(repo, &["config", "filter.secret.required", "true"]);
}

fn pool_lock_count(home: &Path) -> usize {
    std::fs::read_dir(home)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().and_then(|s| s.to_str()) == Some("lock"))
        .count()
}

async fn open_expecting_drift(world: &World) -> WorktreeError {
    let base = head_commit(&world.repo, world.owner.supervision())
        .await
        .unwrap();
    let home = UnitHome {
        repo: &world.repo,
        run_dir: world.root.path(),
        run_id: &world.run,
        base: &base,
    };
    world
        .pool
        .open(
            home,
            UnitId::Task("T1".into()),
            1,
            world.owner.supervision(),
        )
        .await
        .err()
        .expect("expected CheckoutDrift")
}

#[tokio::test]
async fn checkout_drift_is_detected_for_failing_required_smudge_filter_on_add_and_run() {
    let world = World::new();
    let sup = world.owner.supervision();
    commit_failing_required_smudge_filter_drift(&world.repo);
    match open_expecting_drift(&world).await {
        WorktreeError::CheckoutDrift { files, reason, .. } => {
            assert!(
                files.iter().any(|p| p == Path::new("config.secret")),
                "{files:?}"
            );
            assert!(reason.contains("smudge filter"), "{reason}");
        }
        other => panic!("expected CheckoutDrift, got {other:?}"),
    }
    assert!(world.slots().await.is_empty(), "partial slot cleaned up");
    assert_eq!(pool_lock_count(&world.pool.home(sup).await.unwrap()), 0);

    let bench = Bench::new().pooled();
    commit_failing_required_smudge_filter_drift(&bench.worktree);
    let workflow = "name: smudge-drift\nnodes:\n  - { id: ask, kind: prompt, runner: executor, scope: [\"*\"], prompt: \"Edit.\" }\n";
    let err = bench
        .try_run(workflow, "dialect: claude-code\nsessions: []\n")
        .await
        .unwrap_err();
    assert!(
        matches!(err, RunError::Worktree(WorktreeError::CheckoutDrift { .. })),
        "{err:?}"
    );
}

#[tokio::test]
async fn checkout_drift_is_detected_for_failing_required_smudge_filter_on_reuse() {
    let world = World::new();
    let sup = world.owner.supervision();
    let (detached, held) = world.pool.open_detached(&world.head(), sup).await.unwrap();
    world.pool.give_back(held, sup).await.unwrap();
    assert!(detached.exists());
    commit_failing_required_smudge_filter_drift(&world.repo);

    match open_expecting_drift(&world).await {
        WorktreeError::CheckoutDrift { files, reason, .. } => {
            assert!(
                files.iter().any(|p| p == Path::new("config.secret")),
                "{files:?}"
            );
            assert!(reason.contains("smudge filter"), "{reason}");
        }
        other => panic!("expected CheckoutDrift, got {other:?}"),
    }
    assert_eq!(pool_lock_count(&world.pool.home(sup).await.unwrap()), 0);
}

#[tokio::test]
async fn checkout_drift_caps_classification_at_64_drifted_files() {
    let world = World::new();
    for idx in 0..80 {
        std::fs::write(
            world.repo.join(format!("f{idx:02}.txt")),
            b"hello\r\nworld\r\n",
        )
        .unwrap();
    }
    git(&world.repo, &["add", "."]);
    git(&world.repo, &["commit", "-q", "-m", "eighty crlf blobs"]);
    std::fs::write(world.repo.join(".gitattributes"), "* eol=lf\n").unwrap();
    git(&world.repo, &["add", ".gitattributes"]);
    git(&world.repo, &["commit", "-q", "-m", "eol=lf"]);

    match open_expecting_drift(&world).await {
        WorktreeError::CheckoutDrift { files, reason, .. } => {
            assert_eq!(files.len(), 80);
            assert!(reason.contains("line ending"), "{reason}");
        }
        other => panic!("expected CheckoutDrift, got {other:?}"),
    }
}

fn plant_unit_wip_and_stale_lock(unit: &yunta_engine::Unit) -> std::path::PathBuf {
    write(&unit.worktree.join("wip.txt"), "unsaved");
    write(
        &unit.worktree.join(".claude/settings.local.json"),
        "{\"kept\":true}",
    );
    write(
        &unit.worktree.join(SCOPE_EXPANSION_REQUEST_FILE),
        "paths: [wip.txt]\nreason: need it\n",
    );
    let lock_rel = git_output(&unit.worktree, &["rev-parse", "--git-path", "index.lock"]);
    let index_lock = unit.worktree.join(lock_rel.trim());
    write(&index_lock, "");
    index_lock
}

#[tokio::test]
async fn reopen_unit_handles_stale_index_lock_and_preserves_uncommitted_work() {
    let world = World::new();
    let sup = world.owner.supervision();
    let (unit, held) = world.open("T001").await;
    let index_lock = plant_unit_wip_and_stale_lock(&unit);
    drop(held);

    let (reopened, _held) = world
        .pool
        .reopen_unit(&world.run, UnitId::Task("T001".into()), None, sup)
        .await
        .unwrap()
        .expect("kept checkout");
    assert!(!index_lock.exists(), "stale index.lock cleared on reopen");
    assert_eq!(
        std::fs::read_to_string(reopened.worktree.join("wip.txt")).unwrap(),
        "unsaved"
    );
    assert!(reopened
        .worktree
        .join(".claude/settings.local.json")
        .exists());
    assert!(reopened
        .worktree
        .join(SCOPE_EXPANSION_REQUEST_FILE)
        .exists());
}

#[tokio::test]
async fn reopen_unit_with_left_commit_clears_stale_index_lock() {
    let world = World::new();
    let sup = world.owner.supervision();
    let (unit, held) = world.open("T001").await;
    let index_lock = plant_unit_wip_and_stale_lock(&unit);
    drop(held);

    let (reopened, held) = world
        .pool
        .reopen_unit(&world.run, UnitId::Task("T001".into()), None, sup)
        .await
        .unwrap()
        .expect("kept checkout");
    yunta_engine::commit_work(&reopened, "save wip", sup)
        .await
        .unwrap();
    let left = world.head_of(&reopened.worktree);
    write(&index_lock, "");
    drop(held);

    let (again, _held) = world
        .pool
        .reopen_unit(&world.run, UnitId::Task("T001".into()), Some(&left), sup)
        .await
        .unwrap()
        .expect("reopened from left commit");
    assert!(
        !index_lock.exists(),
        "stale index.lock cleared before reset"
    );
    assert_eq!(
        std::fs::read_to_string(again.worktree.join("wip.txt")).unwrap(),
        "unsaved"
    );
}
