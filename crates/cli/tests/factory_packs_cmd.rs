//! `yunta/starter` and `yunta/fragua` installed
//! and checked through the real pack pipeline — `pack add`, `check`,
//! and `pack audit`'s own test discovery — against the actual pack
//! directories this repo ships at `packs/starter`/`packs/fragua`, not a
//! synthetic stand-in.

use std::path::Path;

use yunta_testkit::{git, stderr, stdout, yunta_at, Checkout};

fn repo_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// Copies a pack directory into a fresh git repo — `pack add` clones by
/// ref, so the source needs to be a real repository, not the pack's own
/// (uncommitted-as-a-repo) place inside this monorepo.
fn git_ify(pack_dir: &Path) -> tempfile::TempDir {
    let staged = tempfile::tempdir().unwrap();
    copy_dir(pack_dir, staged.path());
    git(staged.path(), &["init", "-q", "-b", "master"]);
    git(staged.path(), &["config", "user.email", "test@example.com"]);
    git(staged.path(), &["config", "user.name", "Test"]);
    git(staged.path(), &["add", "."]);
    git(staged.path(), &["commit", "-q", "-m", "snapshot"]);
    staged
}

fn copy_dir(src: &Path, dst: &Path) {
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let dest = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&dest).unwrap();
            copy_dir(&entry.path(), &dest);
        } else {
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            std::fs::copy(entry.path(), &dest).unwrap();
        }
    }
}

/// The project a pack is installed into: the runners the factory packs
/// name, bound to the mock, and the `src/` tree a pack's own cases work
/// in.
fn setup_project() -> Checkout {
    let project = Checkout::new().config(
        "runners:\n  executor:\n    - { provider: mock, model: mock-model }\n  reviewer:\n    - { provider: mock, model: mock-model }\n  reviewer-alt:\n    - { provider: mock, model: mock-model }\n",
    );
    std::fs::create_dir_all(project.repo.join("src")).unwrap();
    project.committed()
}

#[test]
fn yunta_starter_installs_checks_and_self_tests_through_the_real_pack_pipeline() {
    let pack_source = git_ify(&repo_root().join("packs/starter"));
    let project = setup_project();

    let add_out = yunta_at!(
        project,
        &[
            "pack",
            "add",
            "--run-tests",
            pack_source.path().to_str().unwrap(),
        ]
    );
    assert!(add_out.status.success(), "{}", stderr(&add_out));
    let add_text = stdout(&add_out);
    assert!(
        add_text.contains("tests        2 cases, 0 failed"),
        "{add_text}"
    );

    let check_fix = yunta_at!(project, &["check", "yunta/fix"]);
    assert!(check_fix.status.success(), "{}", stderr(&check_fix));
    let check_review = yunta_at!(project, &["check", "yunta/review"]);
    assert!(check_review.status.success(), "{}", stderr(&check_review));

    let audit = yunta_at!(project, &["pack", "audit", "yunta/starter"]);
    assert!(audit.status.success(), "{}", stderr(&audit));
    assert!(stdout(&audit).contains("tests        2 cases, 0 failed"));
}

#[test]
fn yunta_fragua_installs_and_checks_every_declared_mode_through_the_real_pack_pipeline() {
    let pack_source = git_ify(&repo_root().join("packs/fragua"));
    let project = setup_project();
    // fragua's own runners, beyond the review-fanout pair setup() already
    // configures, and the forge its `pr` opens the pull request through.
    // The project declares no `lint`, so its runs leave that node out.
    let config_path = project.repo.join(".yunta/config.yaml");
    std::fs::write(
        &config_path,
        "runners:\n  planner:\n    - { provider: mock, model: mock-model }\n  executor:\n    - { provider: mock, model: mock-model }\n  mechanical:\n    - { provider: mock, model: mock-model }\n  reviewer:\n    - { provider: mock, model: mock-model }\n  reviewer-alt:\n    - { provider: mock, model: mock-model }\nproject:\n  base_branch: master\nbaseline:\n  suite: \"true\"\nforge:\n  github: { repo: acme/web, token_env: ACME_TOKEN }\n",
    )
    .unwrap();
    git(&project.repo, &["add", "."]);
    git(&project.repo, &["commit", "-q", "-m", "fragua runners"]);

    let add_out = yunta_at!(
        project,
        &[
            "pack",
            "add",
            "--run-tests",
            pack_source.path().to_str().unwrap(),
        ]
    );
    assert!(add_out.status.success(), "{}", stderr(&add_out));
    // fragua ships one case per declared mode, and one that runs without
    // the file `plan` reads as optional; `--run-tests` runs them against
    // the mock once the pack is installed.
    assert!(
        stdout(&add_out).contains("tests        4 cases, 0 failed"),
        "{}",
        stdout(&add_out)
    );

    // `check` validates mode-coherence for every declared mode in one
    // pass — this is real schema/reference validation against
    // the actual installed file, not a hand-copied stand-in.
    let check = yunta_at!(project, &["check", "yunta/fragua"]);
    assert!(check.status.success(), "{}", stderr(&check));
    assert!(stdout(&check).contains(" · can run here"));
}

/// The plan's gate puts what was asked in front of the person before the
/// plan that answers it: the brief first, then the plan and its spec.
#[test]
fn fragua_s_plan_gate_shows_the_brief_before_the_plan() {
    let text =
        std::fs::read_to_string(repo_root().join("packs/fragua/.yunta/workflows/fragua.yaml"))
            .unwrap();
    let workflow: yunta_core::Workflow = yunta_core::yaml::parse(&text).unwrap();
    let gate = workflow
        .iter_nodes()
        .find(|node| node.id.as_str() == "approve-plan")
        .expect("fragua asks a person to approve its plan");
    let yunta_core::NodeKind::Gate { shows, .. } = &gate.kind else {
        panic!("`approve-plan` is a gate: {:?}", gate.kind);
    };
    let shown: Vec<(Option<&str>, yunta_core::events::ArtifactId)> = shows
        .iter()
        .map(|reference| {
            (
                reference.node.as_ref().map(|node| node.as_str()),
                yunta_core::events::ArtifactId::from(&reference.id),
            )
        })
        .collect();
    assert_eq!(
        shown[0],
        (
            Some("brief"),
            yunta_core::events::ArtifactId::Opaque {
                name: "brief.md".to_string()
            }
        ),
        "{shown:?}"
    );
    assert_eq!(shown[1].0, Some("plan"), "{shown:?}");
}

#[test]
fn test_dir_runs_a_packs_own_cases_from_outside_its_root() {
    let project = setup_project();
    let pack = repo_root().join("packs/starter");

    let out = yunta_at!(project, &["test", "--dir", pack.to_str().unwrap()]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.lines()
            .any(|l| l.ends_with("yunta test · 2 cases, 0 failed")),
        "the pack's own two cases run and pass: {text}"
    );
}

/// Uninstalling either pack leaves the engine's own capabilities
/// untouched — checked by structural test in
/// `crates/cli/tests/factory_packs_structural.rs` (no crate source
/// references these packs by name); this one checks the CLI-visible
/// half of the same claim: nothing else in the project breaks once the
/// pack is gone.
#[test]
fn removing_a_factory_pack_leaves_the_rest_of_the_project_working() {
    let pack_source = git_ify(&repo_root().join("packs/starter"));
    let project = setup_project();
    std::fs::create_dir_all(project.repo.join(".yunta/workflows")).unwrap();
    std::fs::write(
        project.repo.join(".yunta/workflows/local.yaml"),
        "name: local\nnodes:\n  - id: noop\n    kind: bash\n    run: \"true\"\n",
    )
    .unwrap();

    let add_out = yunta_at!(
        project,
        &[
            "pack",
            "add",
            "--run-tests",
            pack_source.path().to_str().unwrap(),
        ]
    );
    assert!(add_out.status.success(), "{}", stderr(&add_out));

    let remove_out = yunta_at!(project, &["pack", "remove", "yunta/starter"]);
    assert!(remove_out.status.success(), "{}", stderr(&remove_out));
    assert!(!project.repo.join(".yunta/packs/yunta/starter").exists());

    let check = yunta_at!(project, &["check", "local"]);
    assert!(check.status.success(), "{}", stderr(&check));
}
