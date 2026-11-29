//! See [`super`]. The user's packs with no repository at all: each command on them, run in
//! a directory no repository stands in, its state root its own, does there what it does in
//! a project, and writes nothing where it runs.

use super::*;

/// The pack's repository at `1.0.0`, tagged, a directory under the root that stands in no
/// repository, and the state root: `(root, upstream, outside, home)`, the pack installed
/// among the user's packs, from a project, where `installed` says so, so each command is
/// proven outside on its own.
fn outside(installed: bool) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let (root, upstream, repo, home) = setup("read-only", BASH);
    let outside = root.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    if installed {
        added_for_every_project(&upstream, &repo, &home);
    }
    (root, upstream, outside, home)
}

#[test]
fn add_for_every_project_works_outside_any_repository() {
    let (_root, upstream, outside, home) = outside(false);

    let source = upstream.to_str().unwrap();
    let added = yunta_in!(&outside, &home, &["pack", "add", "--global", source]);

    assert!(added.status.success(), "{}", stderr(&added));
    assert!(home.join("packs/acme/review-pack/pack.yaml").is_file());
    assert!(home.join("yunta.lock").is_file());
    assert!(!outside.join(".yunta").exists());
}

#[test]
fn list_for_every_project_works_outside_any_repository() {
    let (_root, _, outside, home) = outside(true);

    let listed = yunta_in!(&outside, &home, &["pack", "list", "--global"]);

    assert!(listed.status.success(), "{}", stderr(&listed));
    let rows = yunta_testkit::checks(&stdout(&listed), "acme/review-pack");
    assert!(
        rows.iter()
            .any(|said| said.ends_with("as its lock records it")),
        "{}",
        stdout(&listed)
    );
}

#[test]
fn audit_for_every_project_works_outside_any_repository() {
    let (_root, _, outside, home) = outside(true);

    let audited = yunta_in!(
        &outside,
        &home,
        &["pack", "audit", "--global", "acme/review-pack"]
    );

    assert!(audited.status.success(), "{}", stderr(&audited));
    assert!(stdout(&audited).contains("noop"), "{}", stdout(&audited));
}

#[test]
fn update_for_every_project_works_outside_any_repository() {
    let (_root, upstream, outside, home) = outside(true);
    write_pack(&upstream, "2.0.0", "read-only", BASH);
    git(&upstream, &["tag", "v2.0.0"]);

    let updated = yunta_in!(
        &outside,
        &home,
        &["pack", "update", "--global", "acme/review-pack", "v2.0.0"]
    );

    assert!(updated.status.success(), "{}", stderr(&updated));
    let manifest = std::fs::read_to_string(home.join("packs/acme/review-pack/pack.yaml")).unwrap();
    assert!(manifest.contains("version: 2.0.0"), "{manifest}");
    assert!(!outside.join(".yunta").exists());
}

#[test]
fn remove_for_every_project_works_outside_any_repository() {
    let (_root, _, outside, home) = outside(true);

    let removed = yunta_in!(
        &outside,
        &home,
        &["pack", "remove", "--global", "acme/review-pack"]
    );

    assert!(removed.status.success(), "{}", stderr(&removed));
    assert!(!home.join("packs/acme/review-pack").exists());
    assert!(!outside.join(".yunta").exists());
}
