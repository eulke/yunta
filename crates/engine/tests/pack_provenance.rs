//! The run manifest freezes which pack (and exactly which version) its
//! top-level workflow came from — pure
//! `build_manifest` behavior, no live run needed.

use std::collections::HashMap;

use yunta_core::ConfigLayer;
use yunta_engine::build_manifest;
use yunta_testkit::{init_repo, write, Owner};

const LEAF: &str = "name: leaf\nnodes:\n  - { id: work, kind: bash, run: \"true\" }\n";

#[tokio::test]
async fn a_repo_origin_workflow_freezes_no_pack_provenance() {
    let owner = Owner::new();
    let repo = tempfile::tempdir().unwrap();
    init_repo(repo.path());
    let workflow_dir = repo.path().join(".yunta/workflows");
    std::fs::create_dir_all(&workflow_dir).unwrap();

    let workflow = yunta_core::yaml::parse(LEAF).unwrap();
    let manifest = build_manifest(
        &workflow,
        &ConfigLayer::default(),
        &workflow_dir,
        repo.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    assert!(manifest.pack.is_none());
}

#[tokio::test]
async fn a_pack_origin_workflow_freezes_publisher_name_and_version() {
    let owner = Owner::new();
    let repo = tempfile::tempdir().unwrap();
    init_repo(repo.path());
    let pack_dir = repo.path().join(".yunta/packs/acme/review-pack");
    write(
        &pack_dir.join("pack.yaml"),
        "name: review-pack\npublisher: acme\nversion: 1.2.3\ndeclares:\n  \
         permissions: read-only\ncontents:\n  workflows: [review.yaml]\n",
    );
    write(&pack_dir.join("review.yaml"), LEAF);

    let workflow = yunta_core::yaml::parse(LEAF).unwrap();
    let manifest = build_manifest(
        &workflow,
        &ConfigLayer::default(),
        &pack_dir,
        repo.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    let provenance = manifest.pack.expect("pack-origin workflow freezes pack");
    assert_eq!(provenance.publisher, "acme");
    assert_eq!(provenance.name, "review-pack");
    assert_eq!(provenance.version, "1.2.3");
    assert!(provenance.commit.is_none(), "no yunta.lock entry exists");
    assert!(
        manifest.provenance_gaps.is_empty(),
        "a repository with no lock is not a gap: {:?}",
        manifest.provenance_gaps
    );
}

#[tokio::test]
async fn a_pack_origin_workflow_also_freezes_the_locked_commit_when_one_exists() {
    let owner = Owner::new();
    let repo = tempfile::tempdir().unwrap();
    init_repo(repo.path());
    let pack_dir = repo.path().join(".yunta/packs/acme/review-pack");
    write(
        &pack_dir.join("pack.yaml"),
        "name: review-pack\npublisher: acme\nversion: 1.2.3\ndeclares:\n  \
         permissions: read-only\ncontents:\n  workflows: [review.yaml]\n",
    );
    write(&pack_dir.join("review.yaml"), LEAF);
    write(
        &repo.path().join(".yunta/yunta.lock"),
        "schema_version: 2\npacks:\n  acme/review-pack:\n    publisher: acme\n    name: review-pack\n    \
         origin:\n      kind: git\n      source: https://example.invalid/acme/review-pack\n      \
         ref: v1.2.3\n      commit: abcdef0123456789abcdef0123456789abcdef01\n    \
         content_hash: 4862f447f2c7f272fa2f4aaf89dadb3b1ac09105bd5864f8d1a0c9452bb0a226\n",
    );

    let workflow = yunta_core::yaml::parse(LEAF).unwrap();
    let manifest = build_manifest(
        &workflow,
        &ConfigLayer::default(),
        &pack_dir,
        repo.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    let provenance = manifest.pack.expect("pack-origin workflow freezes pack");
    assert_eq!(
        provenance
            .commit
            .as_ref()
            .map(yunta_core::CommitSha::as_str),
        Some("abcdef0123456789abcdef0123456789abcdef01")
    );
}

#[tokio::test]
async fn a_pack_with_no_readable_manifest_freezes_no_provenance_rather_than_failing_the_run() {
    let owner = Owner::new();
    let repo = tempfile::tempdir().unwrap();
    init_repo(repo.path());
    // The directory exists (so origin_of reports Pack) but pack.yaml
    // itself doesn't — a self-inconsistent local state this function
    // has no better answer for than omitting provenance, and it names
    // the file it could not read.
    let pack_dir = repo.path().join(".yunta/packs/acme/review-pack");
    std::fs::create_dir_all(&pack_dir).unwrap();

    let workflow = yunta_core::yaml::parse(LEAF).unwrap();
    let manifest = build_manifest(
        &workflow,
        &ConfigLayer::default(),
        &pack_dir,
        repo.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    assert!(manifest.pack.is_none());
    assert!(
        manifest
            .provenance_gaps
            .iter()
            .any(|gap| gap.file.ends_with("review-pack/pack.yaml")),
        "the gap names the pack file: {:?}",
        manifest.provenance_gaps
    );
}

#[tokio::test]
async fn a_pack_whose_lock_cannot_be_read_keeps_its_provenance_and_names_the_lock() {
    let owner = Owner::new();
    let repo = tempfile::tempdir().unwrap();
    init_repo(repo.path());
    let pack_dir = repo.path().join(".yunta/packs/acme/review-pack");
    write(
        &pack_dir.join("pack.yaml"),
        "name: review-pack\npublisher: acme\nversion: 1.2.3\ndeclares:\n  \
         permissions: read-only\ncontents:\n  workflows: [review.yaml]\n",
    );
    write(&pack_dir.join("review.yaml"), LEAF);
    write(
        &repo.path().join(".yunta/yunta.lock"),
        "packs: [not a mapping\n",
    );

    let workflow = yunta_core::yaml::parse(LEAF).unwrap();
    let manifest = build_manifest(
        &workflow,
        &ConfigLayer::default(),
        &pack_dir,
        repo.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    let provenance = manifest
        .pack
        .expect("the pack manifest reads, so the pack is known");
    assert_eq!(provenance.version, "1.2.3");
    assert!(provenance.commit.is_none(), "the lock names no commit");
    assert_eq!(
        manifest.provenance_gaps.len(),
        1,
        "{:?}",
        manifest.provenance_gaps
    );
    assert!(manifest.provenance_gaps[0]
        .file
        .ends_with(".yunta/yunta.lock"));
}

/// A lock a newer binary wrote is read as the API reads it: refused whole,
/// never parsed into a shape that happens to fit. The provenance keeps the
/// pack it knows, trusts no commit from that lock, and names it as a gap.
#[tokio::test]
async fn a_lock_a_newer_binary_wrote_is_a_gap_and_names_no_commit() {
    let owner = Owner::new();
    let repo = tempfile::tempdir().unwrap();
    init_repo(repo.path());
    let pack_dir = repo.path().join(".yunta/packs/acme/review-pack");
    write(
        &pack_dir.join("pack.yaml"),
        "name: review-pack\npublisher: acme\nversion: 1.2.3\ndeclares:\n  \
         permissions: read-only\ncontents:\n  workflows: [review.yaml]\n",
    );
    write(&pack_dir.join("review.yaml"), LEAF);
    write(
        &repo.path().join(".yunta/yunta.lock"),
        "schema_version: 99\npacks:\n  acme/review-pack:\n    publisher: acme\n    \
         name: review-pack\n    origin:\n      kind: git\n      \
         source: https://example.invalid/acme/review-pack\n      ref: v1.2.3\n      \
         commit: abcdef0123456789abcdef0123456789abcdef01\n    \
         content_hash: 4862f447f2c7f272fa2f4aaf89dadb3b1ac09105bd5864f8d1a0c9452bb0a226\n",
    );

    let workflow = yunta_core::Workflow::parse(LEAF).unwrap();
    let manifest = build_manifest(
        &workflow,
        &ConfigLayer::default(),
        &pack_dir,
        repo.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    let provenance = manifest
        .pack
        .expect("the pack manifest reads, so the pack is known");
    assert!(
        provenance.commit.is_none(),
        "a newer lock's commit is not trusted: {:?}",
        provenance.commit
    );
    assert_eq!(
        manifest.provenance_gaps.len(),
        1,
        "{:?}",
        manifest.provenance_gaps
    );
    assert!(manifest.provenance_gaps[0]
        .file
        .ends_with(".yunta/yunta.lock"));
}

#[tokio::test]
async fn an_archive_or_directory_pack_freezes_no_commit_and_no_gap() {
    let owner = Owner::new();
    let repo = tempfile::tempdir().unwrap();
    init_repo(repo.path());
    let pack_dir = repo.path().join(".yunta/packs/acme/review-pack");
    write(
        &pack_dir.join("pack.yaml"),
        "name: review-pack\npublisher: acme\nversion: 1.2.3\ndeclares:\n  \
         permissions: read-only\ncontents:\n  workflows: [review.yaml]\n",
    );
    write(&pack_dir.join("review.yaml"), LEAF);
    write(
        &repo.path().join(".yunta/yunta.lock"),
        "schema_version: 2\npacks:\n  acme/review-pack:\n    publisher: acme\n    name: review-pack\n    \
         origin:\n      kind: archive\n      source: https://example.invalid/acme/review-pack.tar.gz\n      \
         archive_sha256: 4862f447f2c7f272fa2f4aaf89dadb3b1ac09105bd5864f8d1a0c9452bb0a226\n    \
         content_hash: 4862f447f2c7f272fa2f4aaf89dadb3b1ac09105bd5864f8d1a0c9452bb0a226\n",
    );

    let workflow = yunta_core::yaml::parse(LEAF).unwrap();
    let manifest = build_manifest(
        &workflow,
        &ConfigLayer::default(),
        &pack_dir,
        repo.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    let provenance = manifest.pack.expect("pack-origin workflow freezes pack");
    assert!(provenance.commit.is_none());
    assert!(manifest.provenance_gaps.is_empty());
}
