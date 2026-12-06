//! Pool clean-checkout postcondition (`PreparedCheckout`) and pre-session
//! `CheckoutDrift` detection before any agent session runs.

use std::path::Path;

use yunta_core::events::{EventPayload, Failure, NodeEvent, TokenUsage};
use yunta_core::protected::Protected;
use yunta_core::Isolation;
use yunta_engine::scope_expansion::SCOPE_EXPANSION_REQUEST_FILE;
use yunta_engine::{
    hand_over_run_checkout, head_commit, prepare_worktree, Birth, BirthArtifact, BirthOrigin,
    CheckoutPool, RunTerminal, UnitHome, UnitId, WorktreeError,
};
use yunta_testkit::{git, git_output, init_repo, Bench, Owner};

use crate::pool_world::{write, World};

fn protect_local_settings(pool: &CheckoutPool) {
    let protected = Protected::new(
        &[yunta_core::ScopeGlob::from(".claude/settings.local.json")],
        &[],
    )
    .expect("protected set");
    pool.protect(protected.pathspecs());
}

fn plant_leftovers(checkout: &Path) {
    write(&checkout.join("target/marker"), "warm");
    write(
        &checkout.join(".claude/settings.local.json"),
        "{\"deny\":1}",
    );
    write(
        &checkout.join(SCOPE_EXPANSION_REQUEST_FILE),
        "paths: [x.rs]\nreason: r\n",
    );
}

fn assert_cleaned_except_builds(checkout: &Path) {
    assert!(
        checkout.join("target/marker").exists(),
        "gitignored build remains"
    );
    assert!(
        !checkout.join(".claude/settings.local.json").exists(),
        "protected ignored file removed"
    );
    assert!(
        !checkout.join(SCOPE_EXPANSION_REQUEST_FILE).exists(),
        "request file removed"
    );
}

fn configure_ignored_and_protected(world: &World) {
    write(
        &world.repo.join(".gitignore"),
        "target/\n.claude/settings.local.json\n*.yaml\n",
    );
    git(&world.repo, &["add", ".gitignore"]);
    git(&world.repo, &["commit", "-q", "-m", "ignore"]);
    protect_local_settings(&world.pool);
}

#[tokio::test]
async fn prepared_checkout_cleans_open_detached_open_run_and_reopen_run() {
    let world = World::new();
    configure_ignored_and_protected(&world);
    let sup = world.owner.supervision();

    let (detached, held) = world.pool.open_detached(&world.head(), sup).await.unwrap();
    plant_leftovers(&detached);
    world.pool.give_back(held, sup).await.unwrap();
    let (reused, held) = world.pool.open_detached(&world.head(), sup).await.unwrap();
    assert_eq!(reused, detached);
    assert_cleaned_except_builds(&reused);
    world.pool.give_back(held, sup).await.unwrap();

    let (run_tree, held) = world
        .pool
        .open_run(&world.run, &world.head(), Birth::Builds, sup)
        .await
        .unwrap();
    plant_leftovers(&run_tree);
    world.pool.give_back(held, sup).await.unwrap();

    // Reopen when still on the run's own branch (`on == branch`) must still clean.
    let (reopened, _held) = world.pool.reopen_run(&world.run, sup).await.unwrap();
    assert_eq!(reopened, run_tree);
    assert_cleaned_except_builds(&reopened);
}

#[tokio::test]
async fn prepared_checkout_cleans_follow_build_and_hand_over_run_checkout() {
    let world = World::new();
    configure_ignored_and_protected(&world);
    let sup = world.owner.supervision();

    let (run_tree, held) = world
        .pool
        .open_run(&world.run, &world.head(), Birth::FollowsUnits, sup)
        .await
        .unwrap();
    drop(held);

    let (built, built_held) = world.open("T001").await;
    plant_leftovers(&built.worktree);
    world.land(&built, &built_held).await;
    world.give_back(&built, built_held).await;

    let moved = world
        .pool
        .follow_build(&world.run, &run_tree, sup)
        .await
        .unwrap()
        .expect("follows build");
    assert_eq!(moved, built.worktree);
    assert_cleaned_except_builds(&moved);

    plant_leftovers(&moved);
    let successor = yunta_core::RunId::from("01JSUCCESSOR000000000000000");
    let covered = Protected::new(
        &[yunta_core::ScopeGlob::from(".claude/settings.local.json")],
        &[],
    )
    .expect("protected set")
    .pathspecs();
    hand_over_run_checkout(&moved, &successor, &covered, sup)
        .await
        .unwrap();
    assert_cleaned_except_builds(&moved);
}

fn commit_eol_crlf_drift(repo: &Path) {
    std::fs::write(repo.join("f.txt"), b"hello\r\nworld\r\n").unwrap();
    git(repo, &["add", "f.txt"]);
    git(repo, &["commit", "-q", "-m", "crlf blob"]);
    std::fs::write(repo.join(".gitattributes"), "* eol=lf\n").unwrap();
    git(repo, &["add", ".gitattributes"]);
    git(repo, &["commit", "-q", "-m", "eol=lf"]);
}

fn commit_broken_clean_filter_drift(repo: &Path) {
    std::fs::write(repo.join("g.txt"), b"lowercase\n").unwrap();
    git(repo, &["add", "g.txt"]);
    git(repo, &["commit", "-q", "-m", "blob"]);
    std::fs::write(repo.join(".gitattributes"), "g.txt filter=up\n").unwrap();
    git(repo, &["add", ".gitattributes"]);
    git(repo, &["commit", "-q", "-m", "filter attr"]);
    git(repo, &["config", "filter.up.clean", "tr a-z A-Z"]);
}

fn commit_failing_required_clean_filter_drift(repo: &Path) {
    std::fs::write(repo.join("config.secret"), b"secret-value\n").unwrap();
    git(repo, &["add", "config.secret"]);
    git(repo, &["commit", "-q", "-m", "secret blob"]);
    std::fs::write(repo.join(".gitattributes"), "*.secret filter=broken\n").unwrap();
    git(repo, &["add", ".gitattributes"]);
    git(repo, &["commit", "-q", "-m", "required filter attr"]);
    git(repo, &["config", "filter.broken.clean", "sh -c 'exit 1'"]);
    git(repo, &["config", "filter.broken.smudge", "cat"]);
    git(repo, &["config", "filter.broken.required", "true"]);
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
    match world
        .pool
        .open(
            home,
            UnitId::Task("T1".into()),
            1,
            world.owner.supervision(),
        )
        .await
    {
        Err(err) => err,
        Ok(_) => panic!("expected CheckoutDrift"),
    }
}

fn assert_pooled_drift(
    bench: &Bench,
    report: yunta_engine::RunReport,
    expected_file: Option<&str>,
    expected_reason: &str,
) {
    assert!(matches!(report.terminal, RunTerminal::Paused { .. }));
    assert!(bench.mock().requests_seen().is_empty());
    let failed = bench
        .events()
        .into_iter()
        .find_map(|event| match event.payload() {
            Some(EventPayload::Node(NodeEvent::Failed(p))) => Some(p.clone()),
            _ => None,
        })
        .expect("node_failed recorded");
    assert_eq!(failed.tokens_used, TokenUsage::default());
    match failed.failure {
        Failure::CheckoutDrift { checkout_drift } => {
            if let Some(expected_file) = expected_file {
                assert!(
                    checkout_drift
                        .files
                        .iter()
                        .any(|p| p == Path::new(expected_file)),
                    "{:?}",
                    checkout_drift.files
                );
            }
            assert!(
                checkout_drift.reason.contains(expected_reason),
                "{}",
                checkout_drift.reason
            );
        }
        other => panic!("expected CheckoutDrift, got {other:?}"),
    }
}

#[tokio::test]
async fn checkout_drift_is_detected_for_crlf_under_eol_lf_and_aborts_before_session() {
    let world = World::new();
    commit_eol_crlf_drift(&world.repo);
    match open_expecting_drift(&world).await {
        WorktreeError::CheckoutDrift { files, reason, .. } => {
            assert!(files.iter().any(|p| p == Path::new("f.txt")), "{files:?}");
            assert!(reason.contains("line ending"), "{reason}");
        }
        other => panic!("expected CheckoutDrift, got {other:?}"),
    }

    let bench = Bench::new().pooled();
    commit_eol_crlf_drift(&bench.worktree);
    let workflow = "name: drift\nnodes:\n  - { id: ask, kind: prompt, runner: executor, scope: [\"*\"], prompt: \"Edit.\" }\n";
    let report = bench
        .try_run(workflow, "sessions: []\n")
        .await
        .expect("pooled run records pre-session drift on log");
    assert_pooled_drift(&bench, report, Some("f.txt"), "line ending");
}

#[tokio::test]
async fn checkout_drift_aborts_loop_and_broken_clean_filter_with_zero_tokens() {
    let world = World::new();
    commit_broken_clean_filter_drift(&world.repo);
    match open_expecting_drift(&world).await {
        WorktreeError::CheckoutDrift { files, reason, .. } => {
            assert!(files.iter().any(|p| p == Path::new("g.txt")), "{files:?}");
            assert!(reason.contains("clean filter"), "{reason}");
        }
        other => panic!("expected CheckoutDrift, got {other:?}"),
    }

    let tasks_yaml = "tasks:\n  - id: T1\n    title: One\n    scope: [g.txt]\n    criteria:\n      - cmd: test -f done.txt\n";
    let tasks: yunta_core::TasksFile =
        yunta_core::shape::read(tasks_yaml.as_bytes(), "tasks").unwrap();
    let born = vec![BirthArtifact {
        artifact: yunta_core::events::ArtifactId::Interpreted {
            kind: yunta_core::ArtifactKind::Tasks,
        },
        origin: BirthOrigin::Input {
            input: "tasks".into(),
        },
        bytes: yunta_core::shape::render(&tasks).unwrap().into_bytes(),
    }];
    let bench = Bench::new().pooled().born_holding(born);
    commit_broken_clean_filter_drift(&bench.worktree);
    let workflow = "name: loop-drift\nnodes:\n  - { id: work, kind: loop, runner: executor, until: all_tasks_complete, prompt: \"Do it.\" }\n";
    let report = bench
        .try_run(workflow, "sessions: []\n")
        .await
        .expect("pooled loop run records pre-session drift on log");
    assert_pooled_drift(&bench, report, Some("g.txt"), "clean filter");
}

#[tokio::test]
async fn checkout_drift_is_detected_for_failing_required_clean_filter() {
    let world = World::new();
    commit_failing_required_clean_filter_drift(&world.repo);
    match open_expecting_drift(&world).await {
        WorktreeError::CheckoutDrift { files, reason, .. } => {
            assert!(
                files.iter().any(|p| p == Path::new("config.secret")),
                "{files:?}"
            );
            assert!(reason.contains("clean filter"), "{reason}");
        }
        other => panic!("expected CheckoutDrift, got {other:?}"),
    }
}

#[cfg(target_os = "macos")]
fn commit_case_collision(repo: &Path) {
    let scratch = repo.parent().unwrap();
    std::fs::write(scratch.join("b1"), b"one\n").unwrap();
    std::fs::write(scratch.join("b2"), b"two\n").unwrap();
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
            &format!("100644,{o1},Foo.txt"),
        ],
    );
    git(
        repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{o2},foo.txt"),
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
            "collision",
        ],
    );
    git(repo, &["update-ref", "HEAD", commit.trim()]);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn checkout_drift_detects_apfs_case_collision_before_session() {
    let bench = Bench::new().pooled();
    let scratch = bench.worktree.parent().unwrap();
    std::fs::write(scratch.join("case_probe_ABC"), "1").unwrap();
    if !scratch.join("case_probe_abc").exists() {
        return;
    }
    commit_case_collision(&bench.worktree);

    let workflow = "name: case\nnodes:\n  - { id: ask, kind: prompt, runner: executor, scope: [\"*\"], prompt: \"Edit.\" }\n";
    let report = bench
        .try_run(workflow, "sessions: []\n")
        .await
        .expect("pooled case collision records pre-session drift on log");
    assert_pooled_drift(&bench, report, None, "case collision");
}

#[cfg(unix)]
struct RestoreDirMode(std::path::PathBuf);

#[cfg(unix)]
impl Drop for RestoreDirMode {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn follow_build_rolls_back_branch_and_releases_leases_when_prepare_fails() {
    use std::os::unix::fs::PermissionsExt;

    let world = World::new();
    configure_ignored_and_protected(&world);
    let sup = world.owner.supervision();

    let (run_tree, held) = world
        .pool
        .open_run(&world.run, &world.head(), Birth::FollowsUnits, sup)
        .await
        .unwrap();
    drop(held);

    let (built, built_held) = world.open("T001").await;
    plant_leftovers(&built.worktree);
    world.land(&built, &built_held).await;
    world.give_back(&built, built_held).await;

    let protected_dir = built.worktree.join(".claude");
    std::fs::set_permissions(&protected_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let _restore = RestoreDirMode(protected_dir);

    let err = world
        .pool
        .follow_build(&world.run, &run_tree, sup)
        .await
        .expect_err("unremovable protected file fails PreparedCheckout");
    assert!(matches!(err, WorktreeError::Git(_)), "{err:?}");

    assert_eq!(
        git_output(&run_tree, &["branch", "--show-current"]).trim(),
        world.run.branch()
    );
    assert_eq!(
        git_output(&built.worktree, &["branch", "--show-current"]).trim(),
        ""
    );
    let home = world.pool.home(sup).await.unwrap();
    let lock_count = std::fs::read_dir(&home)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().and_then(|s| s.to_str()) == Some("lock"))
        .count();
    assert_eq!(lock_count, 0, "no pool lock files leak on prepare failure");
}

async fn prepare_none_err(repo: &Path) -> WorktreeError {
    let owner = Owner::new();
    let base = head_commit(repo, owner.supervision()).await.unwrap();
    let s = owner.supervision();
    prepare_worktree(repo, repo, &base, "unused", Isolation::None, s)
        .await
        .unwrap_err()
}

async fn assert_none_drift(repo: &Path, expected_file: &str, expected_reason: &str) {
    match prepare_none_err(repo).await {
        WorktreeError::CheckoutDrift { files, reason, .. } => {
            assert!(
                files.iter().any(|p| p == Path::new(expected_file)),
                "{files:?}"
            );
            assert!(reason.contains(expected_reason), "{reason}");
        }
        other => panic!("expected CheckoutDrift, got {other:?}"),
    }
}

fn commit_nested_crlf_drift(repo: &Path, rel: &str) {
    let full = repo.join(rel);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(&full, b"line one\r\nline two\r\n").unwrap();
    git(repo, &["add", rel]);
    git(repo, &["commit", "-q", "-m", "nested crlf blob"]);
    std::fs::write(repo.join(".gitattributes"), "* eol=lf\n").unwrap();
    git(repo, &["add", ".gitattributes"]);
    git(repo, &["commit", "-q", "-m", "eol=lf"]);
}

#[tokio::test]
async fn isolation_none_detects_nested_crlf_drift_and_broken_clean_filter() {
    let root = tempfile::tempdir().unwrap();
    let (crlf_repo, filter_repo) = (root.path().join("crlf"), root.path().join("filter"));
    for repo in [&crlf_repo, &filter_repo] {
        std::fs::create_dir_all(repo).unwrap();
        init_repo(repo);
    }
    commit_nested_crlf_drift(&crlf_repo, "deep/nested/win.txt");
    assert_none_drift(&crlf_repo, "deep/nested/win.txt", "line ending").await;
    commit_failing_required_clean_filter_drift(&filter_repo);
    assert_none_drift(&filter_repo, "config.secret", "clean filter").await;
}

/// A file whose line endings its attributes rewrite is drift however old
/// the file is. Git takes a file older than its index as unchanged by its
/// time and size, so a check that asked git only that would read this
/// checkout as clean.
#[tokio::test]
async fn isolation_none_detects_drift_in_a_file_older_than_its_index() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);
    let file = repo.join("win.txt");
    std::fs::write(&file, b"line one\r\nline two\r\n").unwrap();
    // An hour before any index of this repository is written.
    let written = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(written)
        .unwrap();
    git(&repo, &["add", "win.txt"]);
    git(&repo, &["commit", "-q", "-m", "crlf blob"]);
    std::fs::write(repo.join(".gitattributes"), "* eol=lf\n").unwrap();
    git(&repo, &["add", ".gitattributes"]);
    git(&repo, &["commit", "-q", "-m", "eol=lf"]);
    let seen = git_output(&repo, &["--no-optional-locks", "status", "--porcelain"]);
    assert_eq!(seen.trim(), "", "git takes the old file as unchanged");

    assert_none_drift(&repo, "win.txt", "line ending").await;
}

#[tokio::test]
async fn isolation_none_still_refuses_genuine_edits_and_untracked_files_as_dirty_tree() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);
    commit_nested_crlf_drift(&repo, "deep/nested/win.txt");

    // Untracked file alongside HEAD drift, edited drifted file, and staged edit are DirtyTree.
    std::fs::write(repo.join("notes.txt"), "wip").unwrap();
    assert!(matches!(
        prepare_none_err(&repo).await,
        WorktreeError::DirtyTree { .. }
    ));
    std::fs::remove_file(repo.join("notes.txt")).unwrap();
    std::fs::write(repo.join("deep/nested/win.txt"), b"edited\r\n").unwrap();
    assert!(matches!(
        prepare_none_err(&repo).await,
        WorktreeError::DirtyTree { .. }
    ));
    git(&repo, &["add", "deep/nested/win.txt"]);
    assert!(matches!(
        prepare_none_err(&repo).await,
        WorktreeError::DirtyTree { .. }
    ));
}
