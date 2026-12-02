//! `yunta pack add/remove/list/update` end to end:
//! the real compiled binary against a local git repo standing in for a
//! real pack source — no network dependency, same reasoning every other
//! `git`-touching test in this workspace uses a local repo for.

use std::path::Path;
use std::process::Output;

use yunta_core::process::signal::Signal;
use yunta_testkit::{git, init_repo, stderr, stdout, unwrapped, yunta_in, INITIAL_BRANCH};

/// Builds a minimal, valid pack repo at `dir`: `pack.yaml` (declarative,
/// no executors) plus one workflow file it lists in `contents`.
fn write_pack_v1(dir: &Path) {
    std::fs::create_dir_all(dir.join("workflows")).unwrap();
    std::fs::write(
        dir.join("pack.yaml"),
        "name: review-pack\n\
         publisher: acme\n\
         version: 1.0.0\n\
         description: v1\n\
         declares:\n  permissions: read-only\n  network: false\n  executors: []\n\
         contents:\n  workflows: [workflows/review.yaml]\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("workflows/review.yaml"),
        "name: review\nnodes:\n  - id: noop\n    kind: bash\n    run: \"true\"\n",
    )
    .unwrap();
}

fn write_pack_v2(dir: &Path) {
    std::fs::write(
        dir.join("pack.yaml"),
        "name: review-pack\n\
         publisher: acme\n\
         version: 2.0.0\n\
         description: v2\n\
         declares:\n  permissions: read-only\n  network: false\n  executors: []\n\
         contents:\n  workflows: [workflows/review.yaml]\n",
    )
    .unwrap();
}

fn commit_all(dir: &Path, message: &str) {
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", message]);
}

fn setup() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let root = tempfile::tempdir().unwrap();
    let upstream = root.path().join("upstream");
    std::fs::create_dir_all(&upstream).unwrap();
    init_repo(&upstream);
    write_pack_v1(&upstream);
    commit_all(&upstream, "v1");
    git(&upstream, &["tag", "v1.0.0"]);

    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);

    let home = root.path().join("state");
    (root, upstream, repo, home)
}

/// Two `pack add` of different packs started at once both stand in the lock.
/// What holds them apart is the API's: its own test makes an install wait on
/// packs another holds.
#[test]
fn two_adds_at_once_both_stand_in_the_lock() {
    let (root, upstream, repo, home) = setup();
    let notes = root.path().join("notes");
    std::fs::create_dir_all(notes.join("workflows")).unwrap();
    init_repo(&notes);
    std::fs::write(
        notes.join("pack.yaml"),
        "name: notes-pack\n\
         publisher: acme\n\
         version: 1.0.0\n\
         description: notes\n\
         declares:\n  permissions: read-only\n  network: false\n  executors: []\n\
         contents:\n  workflows: [workflows/notes.yaml]\n",
    )
    .unwrap();
    std::fs::write(
        notes.join("workflows/notes.yaml"),
        "name: notes\nnodes:\n  - id: noop\n    kind: bash\n    run: \"true\"\n",
    )
    .unwrap();
    commit_all(&notes, "v1");

    let add = |source: &Path| yunta_in!(&repo, &home, &["pack", "add", source.to_str().unwrap()]);
    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| add(&upstream));
        let second = scope.spawn(|| add(&notes));
        (first.join().unwrap(), second.join().unwrap())
    });
    assert!(first.status.success(), "{}", stderr(&first));
    assert!(second.status.success(), "{}", stderr(&second));

    let listed = yunta_in!(&repo, &home, &["pack", "list"]);
    let said = stdout(&listed);
    assert!(
        said.contains("acme/review-pack") && said.contains("acme/notes-pack"),
        "{said}"
    );
}

/// A `pack add` a person interrupts, here while another command holds the
/// packs, exits as a shell reports any process SIGINT ended, with no failure
/// of its own said. Wherever the interrupt lands after the inventory (the
/// git it asks, or the wait for the packs) the stop is the person's.
#[test]
fn an_add_a_person_interrupts_exits_as_interrupted() {
    let (root, upstream, repo, home) = setup();
    let held = Held::packs_of(&repo);
    let log = root.path().join("add.log");
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_yunta"));
    yunta_testkit::hermetic(&mut command, &repo, &home);
    command.args(["pack", "add", upstream.to_str().unwrap()]);
    let adding = yunta_testkit::CliChild::spawn(command, Some(&log)).unwrap();
    yunta_testkit::wait_until(
        || {
            std::fs::read_to_string(&log)
                .unwrap_or_default()
                .contains("installing")
        },
        || "the add never showed what it installs".to_string(),
    );

    yunta_core::process::signal::signal_process(adding.pid(), Signal::SIGINT).unwrap();
    let ended = adding.wait_with_output().unwrap();
    drop(held);

    assert_eq!(ended.status.code(), Some(130), "{}", stderr(&ended));
    assert!(
        !stderr(&ended).contains("interrupted by a person"),
        "{}",
        stderr(&ended)
    );
    assert!(!repo.join(".yunta/yunta.lock").exists());
}

/// A repository's packs held by the test, as another pack command would hold
/// them; dropped, they are let go.
struct Held {
    path: std::path::PathBuf,
    owner: yunta_engine::lock::LockOwner,
}

impl Held {
    /// Holds the packs of the repository at `repo`.
    fn packs_of(repo: &Path) -> Held {
        use yunta_engine::lock::{acquire, Acquired, Contention, SystemProbe};
        let path = repo.join(".yunta/yunta.lock.held");
        std::fs::create_dir_all(repo.join(".yunta")).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let acquired = runtime.block_on(acquire(
            &path,
            Contention::Refuse,
            &SystemProbe,
            &yunta_testkit_core::FixedClock,
            &tokio_util::sync::CancellationToken::new(),
            &|_| false,
        ));
        let Ok(Acquired::Fresh(owner)) = acquired else {
            panic!("nothing held the packs before the test");
        };
        Held { path, owner }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        yunta_engine::lock::release(&self.path, &self.owner).unwrap();
    }
}

#[test]
fn add_vendors_the_pack_and_writes_a_lock_entry() {
    let (_root, upstream, repo, home) = setup();

    let out = yunta_in!(&repo, &home, &["pack", "add", upstream.to_str().unwrap()]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("pack acme/review-pack · installed"),
        "{}",
        stdout(&out)
    );

    let vendored = repo.join(".yunta/packs/acme/review-pack");
    assert!(vendored.join("pack.yaml").exists());
    assert!(vendored.join("workflows/review.yaml").exists());
    assert!(
        !vendored.join(".git").exists(),
        "vendored tree must not carry .git"
    );

    let lock: yunta_core::yaml::Value =
        yunta_core::yaml::parse(&std::fs::read_to_string(repo.join(".yunta/yunta.lock")).unwrap())
            .unwrap();
    let entry = &lock["packs"]["acme/review-pack"];
    assert_eq!(entry["publisher"], "acme");
    assert_eq!(entry["name"], "review-pack");
    assert_eq!(entry["origin"]["kind"], "git");
    assert_eq!(entry["origin"]["ref"], INITIAL_BRANCH);
    assert!(entry["origin"]["commit"].as_str().unwrap().len() >= 7);
    assert!(!entry["content_hash"].as_str().unwrap().is_empty());
}

#[test]
fn add_with_an_explicit_ref_pins_and_records_it() {
    let (_root, upstream, repo, home) = setup();

    let source = format!("{}@v1.0.0", upstream.to_str().unwrap());
    let out = yunta_in!(&repo, &home, &["pack", "add", &source]);
    assert!(out.status.success(), "{}", stderr(&out));

    let lock: yunta_core::yaml::Value =
        yunta_core::yaml::parse(&std::fs::read_to_string(repo.join(".yunta/yunta.lock")).unwrap())
            .unwrap();
    assert_eq!(lock["packs"]["acme/review-pack"]["origin"]["ref"], "v1.0.0");
}

#[test]
fn add_refuses_a_pack_already_installed() {
    let (_root, upstream, repo, home) = setup();
    let first = yunta_in!(&repo, &home, &["pack", "add", upstream.to_str().unwrap()]);
    assert!(first.status.success(), "{}", stderr(&first));

    let second = yunta_in!(&repo, &home, &["pack", "add", upstream.to_str().unwrap()]);
    assert!(!second.status.success());
    // The refusal is drawn at a page's width, which wraps it wherever the
    // path it names happens to end.
    let refusal = unwrapped(&stderr(&second));
    assert!(refusal.contains("already installed"), "{refusal}");
    assert!(
        refusal.contains("`yunta pack update acme/review-pack <ref>`")
            && refusal.contains("`yunta pack remove acme/review-pack`"),
        "the refusal names the lines that change the installed pack: {refusal}"
    );
}

#[test]
fn list_reports_every_locked_pack_and_verifies_it_against_the_lock() {
    let (_root, upstream, repo, home) = setup();
    let add_out = yunta_in!(&repo, &home, &["pack", "add", upstream.to_str().unwrap()]);
    assert!(add_out.status.success(), "{}", stderr(&add_out));

    let list_out = yunta_in!(&repo, &home, &["pack", "list"]);
    assert!(list_out.status.success(), "{}", stderr(&list_out));
    let listed = stdout(&list_out);
    assert!(listed.starts_with("✓ packs · 1 installed\n"), "{listed}");
    let row = yunta_testkit::checked(&listed, "acme/review-pack").unwrap_or_default();
    assert!(
        row.starts_with(&format!("{INITIAL_BRANCH} (")) && row.ends_with("as its lock records it"),
        "the vendored pack verifies clean against the lock: {listed}"
    );

    // Tamper with the vendored content directly (never through `add`) —
    // `list` must notice the mismatch against the lock, not just echo
    // the lock's own numbers back.
    std::fs::write(
        repo.join(".yunta/packs/acme/review-pack/workflows/review.yaml"),
        "tampered",
    )
    .unwrap();
    let list_after_tamper = yunta_in!(&repo, &home, &["pack", "list"]);
    assert!(
        stdout(&list_after_tamper).starts_with("✓ packs · 1 installed · 1 thing worth a look\n"),
        "a pack that no longer matches its lock is worth a look: {}",
        stdout(&list_after_tamper)
    );
    assert!(
        yunta_testkit::checked(&stdout(&list_after_tamper), "acme/review-pack")
            .unwrap_or_default()
            .contains("modified: its files no longer match its lock"),
        "{}",
        stdout(&list_after_tamper)
    );
}

#[test]
fn list_with_nothing_installed_says_so_without_erroring() {
    let (_root, _upstream, repo, home) = setup();
    let out = yunta_in!(&repo, &home, &["pack", "list"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("packs · none installed"),
        "{}",
        stdout(&out)
    );
}

/// A vendored file that cannot be read is reported as unreadable, not as a
/// pack whose directory is missing.
#[cfg(unix)]
#[test]
fn list_says_a_vendored_file_it_cannot_read_is_unreadable_not_missing() {
    use std::os::unix::fs::PermissionsExt;
    let (_root, upstream, repo, home) = setup();
    let add = yunta_in!(&repo, &home, &["pack", "add", upstream.to_str().unwrap()]);
    assert!(add.status.success(), "{}", stderr(&add));
    let file = repo.join(".yunta/packs/acme/review-pack/workflows/review.yaml");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    let listed = stdout(&yunta_in!(&repo, &home, &["pack", "list"]));
    let row = yunta_testkit::checked(&listed, "acme/review-pack").unwrap_or_default();
    assert!(
        row.contains("cannot be read") && !row.contains("missing"),
        "{listed}"
    );
}

#[test]
fn update_revendors_at_the_new_ref_and_keeps_the_remembered_source() {
    let (_root, upstream, repo, home) = setup();
    let add_out = yunta_in!(&repo, &home, &["pack", "add", upstream.to_str().unwrap()]);
    assert!(add_out.status.success(), "{}", stderr(&add_out));

    write_pack_v2(&upstream);
    commit_all(&upstream, "v2");
    git(&upstream, &["tag", "v2.0.0"]);

    let update_out = yunta_in!(
        &repo,
        &home,
        &["pack", "update", "acme/review-pack", "v2.0.0"]
    );
    assert!(update_out.status.success(), "{}", stderr(&update_out));
    assert!(
        stdout(&update_out).contains("pack acme/review-pack · updated · to v2.0.0"),
        "{}",
        stdout(&update_out)
    );

    let vendored_manifest: yunta_core::yaml::Value = yunta_core::yaml::parse(
        &std::fs::read_to_string(repo.join(".yunta/packs/acme/review-pack/pack.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        vendored_manifest["version"], "2.0.0",
        "update re-vendors the manifest at the new version"
    );

    let lock: yunta_core::yaml::Value =
        yunta_core::yaml::parse(&std::fs::read_to_string(repo.join(".yunta/yunta.lock")).unwrap())
            .unwrap();
    assert_eq!(lock["packs"]["acme/review-pack"]["origin"]["ref"], "v2.0.0");
}

/// A pack at a directory of a larger repository, named
/// `<repository>//<directory>`, installs from there alone, and an update to a
/// later commit fetches it again from the same directory, which the lock
/// records with its source.
#[test]
fn a_pack_added_from_a_directory_of_its_repository_updates_from_there() {
    let (root, _upstream, repo, home) = setup();
    let monorepo = root.path().join("monorepo");
    let pack = monorepo.join("packs/demo");
    std::fs::create_dir_all(&pack).unwrap();
    init_repo(&monorepo);
    write_pack_v1(&pack);
    std::fs::write(monorepo.join("README.md"), "many things\n").unwrap();
    commit_all(&monorepo, "v1 among other things");
    let source = format!("file://{}//packs/demo", monorepo.display());

    let added = yunta_in!(&repo, &home, &["pack", "add", &source]);
    assert!(added.status.success(), "{}", stderr(&added));
    assert!(
        stdout(&added).contains("pack acme/review-pack · installed"),
        "{}",
        stdout(&added)
    );
    let vendored = repo.join(".yunta/packs/acme/review-pack");
    assert!(vendored.join("workflows/review.yaml").exists());
    assert!(!vendored.join("README.md").exists());
    assert!(!vendored.join("packs").exists());

    write_pack_v2(&pack);
    commit_all(&monorepo, "v2");
    let later = yunta_testkit::git_output(&monorepo, &["rev-parse", "HEAD"]);
    let updated = yunta_in!(
        &repo,
        &home,
        &["pack", "update", "acme/review-pack", &later]
    );
    assert!(updated.status.success(), "{}", stderr(&updated));

    let manifest: yunta_core::yaml::Value =
        yunta_core::yaml::parse(&std::fs::read_to_string(vendored.join("pack.yaml")).unwrap())
            .unwrap();
    assert_eq!(manifest["version"], "2.0.0");
    let lock: yunta_core::yaml::Value =
        yunta_core::yaml::parse(&std::fs::read_to_string(repo.join(".yunta/yunta.lock")).unwrap())
            .unwrap();
    let entry = &lock["packs"]["acme/review-pack"];
    assert_eq!(entry["origin"]["kind"], "git");
    assert_eq!(
        entry["origin"]["source"],
        format!("file://{}", monorepo.display()).as_str()
    );
    assert_eq!(entry["origin"]["directory"], "packs/demo");
    assert_eq!(entry["origin"]["ref"], later.as_str());
    assert_eq!(entry["origin"]["commit"], later.as_str());
}

#[test]
fn update_on_an_uninstalled_pack_is_refused() {
    let (_root, _upstream, repo, home) = setup();
    let out = yunta_in!(
        &repo,
        &home,
        &["pack", "update", "acme/review-pack", "v2.0.0"]
    );
    assert!(!out.status.success());
    let refusal = unwrapped(&stderr(&out));
    assert!(refusal.contains("isn't installed"), "{refusal}");
    assert!(
        refusal.contains("`yunta pack add <source>` it first"),
        "{refusal}"
    );
}

#[test]
fn remove_deletes_the_vendored_tree_and_the_lock_entry() {
    let (_root, upstream, repo, home) = setup();
    let add_out = yunta_in!(&repo, &home, &["pack", "add", upstream.to_str().unwrap()]);
    assert!(add_out.status.success(), "{}", stderr(&add_out));

    let remove_out = yunta_in!(&repo, &home, &["pack", "remove", "acme/review-pack"]);
    assert!(remove_out.status.success(), "{}", stderr(&remove_out));
    assert!(
        stdout(&remove_out).starts_with("✓ pack acme/review-pack · removed\n"),
        "{}",
        stdout(&remove_out)
    );

    assert!(!repo.join(".yunta/packs/acme/review-pack").exists());
    let lock: yunta_core::yaml::Value =
        yunta_core::yaml::parse(&std::fs::read_to_string(repo.join(".yunta/yunta.lock")).unwrap())
            .unwrap();
    assert!(lock["packs"].as_mapping().unwrap().is_empty());
}

/// A pack whose repo ships a symlink — `add` refuses it as it is fetched,
/// naming the link, before its inventory is read or printed: nothing of
/// the pack is read through a link, so nothing outside it can be shown or
/// copied in.
#[test]
fn add_refuses_symlinks() {
    let (_root, upstream, repo, home) = setup();
    std::os::unix::fs::symlink("/etc/hostname", upstream.join("workflows/link.yaml")).unwrap();
    commit_all(&upstream, "with a symlink");

    let out = yunta_in!(&repo, &home, &["pack", "add", upstream.to_str().unwrap()]);
    assert!(!out.status.success(), "{}", stdout(&out));
    let refused = stderr(&out).replace("\n  ", " ");
    assert!(
        refused.contains("symbolic link") && refused.contains("workflows/link.yaml"),
        "{}",
        stderr(&out)
    );
    assert!(stdout(&out).is_empty(), "no inventory: {}", stdout(&out));
    assert!(!repo.join(".yunta/packs/acme/review-pack").exists());
    assert!(!repo.join(".yunta/yunta.lock").exists());
}

/// Writes a pack that ships an executor and a test case whose only node
/// leaves a marker file in `$YUNTA_TEST_MARKER_DIR` when it runs — the
/// one observable trace of the pack's tests having executed.
fn write_pack_with_executor_and_tests(dir: &Path) {
    std::fs::create_dir_all(dir.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(dir.join(".yunta/tests/fixtures")).unwrap();
    std::fs::write(
        dir.join("pack.yaml"),
        "name: tool-pack\n\
         publisher: acme\n\
         version: 1.0.0\n\
         declares:\n  permissions: edit\n  network: false\n  executors: [lint]\n\
         contents:\n  workflows: [.yunta/workflows/mark.yaml]\n",
    )
    .unwrap();
    std::fs::write(
        dir.join(".yunta/workflows/mark.yaml"),
        "name: mark\nnodes:\n  - id: mark\n    kind: bash\n    run: \"touch \\\"$YUNTA_TEST_MARKER_DIR/ran\\\"\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join(".yunta/config.yaml"),
        "project:\n  base_branch: master\n",
    )
    .unwrap();
    std::fs::write(
        dir.join(".yunta/tests/mark.yaml"),
        "workflow: mark\nfixture: fixtures/mark.yaml\nexpect:\n  final_state: finished\n",
    )
    .unwrap();
    std::fs::write(
        dir.join(".yunta/tests/fixtures/mark.yaml"),
        "dialect: claude-code\nsessions: []\n",
    )
    .unwrap();
}

fn yunta_with_marker(dir: &Path, home: &Path, marker_dir: &Path, args: &[&str]) -> Output {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_yunta"));
    yunta_testkit::hermetic(&mut command, dir, home);
    command
        .args(args)
        .env("YUNTA_TEST_MARKER_DIR", marker_dir)
        .output()
        .expect("failed to run the yunta binary")
}

/// A pack that ships executors needs `--yes`; until it is given, nothing
/// of the pack runs — its own test cases included.
#[test]
fn add_never_executes_before_confirmation() {
    let root = tempfile::tempdir().unwrap();
    let upstream = root.path().join("upstream");
    std::fs::create_dir_all(&upstream).unwrap();
    init_repo(&upstream);
    write_pack_with_executor_and_tests(&upstream);
    commit_all(&upstream, "v1");
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);
    let home = root.path().join("state");
    let marker = root.path().join("marker");
    std::fs::create_dir_all(&marker).unwrap();

    let refused = yunta_with_marker(
        &repo,
        &home,
        &marker,
        &["pack", "add", "--run-tests", upstream.to_str().unwrap()],
    );
    assert!(!refused.status.success(), "{}", stdout(&refused));
    assert!(stderr(&refused).contains("--yes"), "{}", stderr(&refused));
    assert!(
        !marker.join("ran").exists(),
        "the pack's tests ran before the executor confirmation"
    );
    assert!(!repo.join(".yunta/packs/acme/tool-pack").exists());

    let confirmed = yunta_with_marker(
        &repo,
        &home,
        &marker,
        &[
            "pack",
            "add",
            "--yes",
            "--run-tests",
            upstream.to_str().unwrap(),
        ],
    );
    assert!(confirmed.status.success(), "{}", stderr(&confirmed));
    assert!(
        marker.join("ran").exists(),
        "with `--yes --run-tests` the tests run: {}\n{}",
        stdout(&confirmed),
        stderr(&confirmed)
    );
    assert!(
        stdout(&confirmed).contains("tests        1 case, 0 failed"),
        "{}",
        stdout(&confirmed)
    );
}

/// Without `--run-tests`, `add` vendors and locks without running a
/// single node of the pack: the audit is read, not executed.
#[test]
fn add_runs_the_packs_tests_only_when_asked() {
    let root = tempfile::tempdir().unwrap();
    let upstream = root.path().join("upstream");
    std::fs::create_dir_all(&upstream).unwrap();
    init_repo(&upstream);
    write_pack_with_executor_and_tests(&upstream);
    commit_all(&upstream, "v1");
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);
    let home = root.path().join("state");
    let marker = root.path().join("marker");
    std::fs::create_dir_all(&marker).unwrap();

    let out = yunta_with_marker(
        &repo,
        &home,
        &marker,
        &["pack", "add", "--yes", upstream.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        !marker.join("ran").exists(),
        "tests ran without `--run-tests`"
    );
    assert!(
        stdout(&out).contains("tests        1 case shipped, not run (pass --run-tests)"),
        "{}",
        stdout(&out)
    );
    assert!(repo.join(".yunta/packs/acme/tool-pack/pack.yaml").exists());
}

/// When the lock cannot be written, nothing of the install survives:
/// no vendored tree, no half-written lock.
#[test]
fn add_is_atomic_when_lock_write_fails() {
    let (_root, upstream, repo, home) = setup();
    // A directory where the lock file goes makes every write to it fail.
    std::fs::create_dir_all(repo.join(".yunta/yunta.lock")).unwrap();

    let out = yunta_in!(&repo, &home, &["pack", "add", upstream.to_str().unwrap()]);
    assert!(!out.status.success(), "{}", stdout(&out));
    assert!(stderr(&out).contains("yunta.lock"), "{}", stderr(&out));
    assert!(
        !repo.join(".yunta/packs/acme/review-pack").exists(),
        "the vendored tree must be rolled back when the lock cannot be written"
    );
    assert!(
        std::fs::read_dir(repo.join(".yunta/packs")).map_or(true, |mut d| d.next().is_none()),
        "no staging directory may be left behind"
    );
}

/// A manifest whose `contents` reach outside the pack, or whose
/// publisher or name is not a single path segment, is refused before
/// anything is vendored.
#[test]
fn add_refuses_a_manifest_whose_names_escape_the_pack() {
    let (_root, upstream, repo, home) = setup();
    std::fs::write(
        upstream.join("pack.yaml"),
        "name: review-pack\n\
         publisher: acme\n\
         version: 1.0.0\n\
         declares:\n  permissions: read-only\n  network: false\n  executors: []\n\
         contents:\n  workflows: [../outside/review.yaml]\n",
    )
    .unwrap();
    commit_all(&upstream, "escaping contents");
    let out = yunta_in!(&repo, &home, &["pack", "add", upstream.to_str().unwrap()]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("../outside/review.yaml")
            && stderr(&out).contains("contents.workflows"),
        "{}",
        stderr(&out)
    );

    std::fs::write(
        upstream.join("pack.yaml"),
        "name: review-pack\n\
         publisher: acme/../..\n\
         version: 1.0.0\n\
         declares:\n  permissions: read-only\n  network: false\n  executors: []\n\
         contents:\n  workflows: [workflows/review.yaml]\n",
    )
    .unwrap();
    commit_all(&upstream, "escaping publisher");
    let out = yunta_in!(&repo, &home, &["pack", "add", upstream.to_str().unwrap()]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("publisher"), "{}", stderr(&out));
    assert!(
        !repo.join(".yunta/packs").exists()
            || std::fs::read_dir(repo.join(".yunta/packs"))
                .unwrap()
                .next()
                .is_none()
    );
}

/// `update` vendors the new ref beside the installed tree and only then
/// swaps them: a ref that cannot be vendored leaves the installed pack
/// untouched and the lock unchanged.
#[test]
fn update_keeps_the_installed_tree_when_the_new_ref_cannot_be_vendored() {
    let (_root, upstream, repo, home) = setup();
    let add = yunta_in!(&repo, &home, &["pack", "add", upstream.to_str().unwrap()]);
    assert!(add.status.success(), "{}", stderr(&add));
    let lock_before = std::fs::read_to_string(repo.join(".yunta/yunta.lock")).unwrap();

    std::os::unix::fs::symlink("/etc/hostname", upstream.join("workflows/link.yaml")).unwrap();
    commit_all(&upstream, "v2 with a symlink");
    git(&upstream, &["tag", "v2.0.0"]);

    let out = yunta_in!(
        &repo,
        &home,
        &["pack", "update", "acme/review-pack", "v2.0.0"]
    );
    assert!(!out.status.success(), "{}", stdout(&out));
    assert!(
        repo.join(".yunta/packs/acme/review-pack/workflows/review.yaml")
            .exists(),
        "the installed tree must survive a failed update"
    );
    assert_eq!(
        std::fs::read_to_string(repo.join(".yunta/yunta.lock")).unwrap(),
        lock_before
    );
}

/// A failed update leaves the installed pack in place when the lock cannot
/// be written.
#[cfg(unix)]
#[test]
fn update_restores_the_installed_pack_when_the_lock_cannot_be_written() {
    use std::os::unix::fs::PermissionsExt;
    let (_root, upstream, repo, home) = setup();
    let add = yunta_in!(&repo, &home, &["pack", "add", upstream.to_str().unwrap()]);
    assert!(add.status.success(), "{}", stderr(&add));

    write_pack_v2(&upstream);
    commit_all(&upstream, "v2");
    git(&upstream, &["tag", "v2.0.0"]);
    // The swap happens under packs/; the lock is written in .yunta/, which is read-only.
    let yunta = repo.join(".yunta");
    std::fs::set_permissions(&yunta, std::fs::Permissions::from_mode(0o555)).unwrap();
    let out = yunta_in!(
        &repo,
        &home,
        &["pack", "update", "acme/review-pack", "v2.0.0"]
    );
    std::fs::set_permissions(&yunta, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(!out.status.success(), "{}", stdout(&out));
    let installed =
        std::fs::read_to_string(repo.join(".yunta/packs/acme/review-pack/pack.yaml")).unwrap();
    assert!(
        installed.contains("description: v1"),
        "the failed update left: {installed}"
    );
}

#[test]
fn pack_new_produces_a_pack_that_passes_check_and_test() {
    let (_root, _upstream, repo, home) = setup();
    let out = yunta_in!(&repo, &home, &["pack", "new", "acme/demo"]);
    assert!(out.status.success(), "pack new failed: {}", stderr(&out));
    let page = stdout(&out);
    assert!(page.starts_with("✓ pack acme/demo · written\n"), "{page}");
    assert!(
        page.lines()
            .any(|line| line.trim_start().starts_with("tests ")
                && line.trim_end().ends_with("1 case, 0 failed")),
        "the scaffold's own case ran and held: {page}"
    );

    let pack = repo.join("demo");
    assert!(pack.join("pack.yaml").is_file(), "pack.yaml is written");
    let readme = std::fs::read_to_string(pack.join("README.md")).expect("a README is written");
    assert!(
        readme.contains("scaffolded by `yunta pack new acme/demo`"),
        "the README names the line that made it: {readme}"
    );
    assert!(
        pack.join(".yunta/workflows/example.yaml").is_file(),
        "a workflow is written"
    );
    assert!(
        pack.join(".yunta/tests/example.yaml").is_file(),
        "a test case is written"
    );

    // The scaffold passes its own test run, unassisted — the shape it
    // teaches is a verified one from the first command.
    let tested = yunta_in!(&repo, &home, &["test", "--dir", "demo"]);
    assert!(
        tested.status.success(),
        "the scaffolded pack must pass `yunta test`: {}",
        stderr(&tested)
    );
    assert!(
        stdout(&tested).contains("0 failed"),
        "test output: {}",
        stdout(&tested)
    );
}

/// A pack states the schema major it needs. `add` checks it against the
/// binary's own before vendoring anything: a pack installed under a
/// binary that cannot run it is a failure the first run discovers, after
/// the tree is already on disk.
#[test]
fn add_refuses_a_pack_whose_schema_range_this_binary_is_outside_of() {
    let (_root, upstream, repo, home) = setup();
    std::fs::write(
        upstream.join("pack.yaml"),
        "name: review-pack\n\
         publisher: acme\n\
         version: 1.0.0\n\
         yunta_schema: \">=99\"\n\
         declares:\n  permissions: read-only\n  network: false\n  executors: []\n\
         contents:\n  workflows: [workflows/review.yaml]\n",
    )
    .unwrap();
    commit_all(&upstream, "needs a newer schema");

    let out = yunta_in!(&repo, &home, &["pack", "add", upstream.to_str().unwrap()]);
    assert!(!out.status.success(), "{}", stdout(&out));
    let said = stderr(&out);
    assert!(
        said.contains(">=99") && said.contains("yunta_schema"),
        "the refusal names the range it could not satisfy: {said}"
    );
    assert!(
        !repo.join(".yunta/packs/acme/review-pack").exists(),
        "nothing is vendored under a range this binary is outside of"
    );
}
