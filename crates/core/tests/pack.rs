//! `pack.yaml` — schema and parsing.

use std::path::PathBuf;

use yunta_core::{NodePermissions, PackLock, PackLockEntry, PackManifest, PackOrigin, PackRef};

#[test]
fn the_reference_pack_parses_and_round_trips() {
    let yaml = include_str!("fixtures/reference-pack.yaml");
    let pack: PackManifest =
        yunta_core::yaml::parse(yaml).expect("the reference pack manifest must parse whole");

    assert_eq!(pack.name, "review-pack");
    assert_eq!(pack.publisher, "acme");
    assert_eq!(pack.version, "1.2.0");
    assert_eq!(
        pack.description.as_deref(),
        Some("Multi-runner review with consolidated findings")
    );
    assert_eq!(pack.license.as_deref(), Some("MIT"));
    assert_eq!(
        pack.yunta_schema
            .as_ref()
            .map(yunta_core::SchemaRange::as_str),
        Some(">=1 <2")
    );

    assert_eq!(pack.requires.runners.len(), 2);
    assert_eq!(pack.requires.runners[0].name, "reviewer");
    assert!(pack.requires.runners[0].retired_permissions.is_some());
    assert_eq!(pack.requires.runners[1].name, "mechanical");
    assert!(pack.requires.runners[1].retired_permissions.is_none());
    assert_eq!(pack.requires.mcp_servers, vec!["internal-docs"]);
    assert_eq!(pack.requires.programs, vec!["gh", "cargo"]);

    assert_eq!(pack.declares.permissions, NodePermissions::ReadOnly);
    assert!(!pack.declares.network);
    assert!(pack.declares.executors.is_empty());

    assert_eq!(
        pack.contents.workflows,
        vec!["review.yaml", "review-docs.yaml"]
    );
    assert_eq!(pack.contents.skills, vec!["review-rubric/"]);
    assert!(pack.contents.knowledge.is_empty());
    assert_eq!(pack.contents.docs, vec!["README.md"]);

    // Round-trip at the serde-tree level: what parses serializes back to
    // the same value, except the retired key, which is never written back.
    let reserialized = yunta_core::yaml::to_string(&pack).unwrap();
    let reparsed: PackManifest = yunta_core::yaml::parse(&reserialized).unwrap();
    let mut expected = pack.clone();
    expected.requires.runners[0].retired_permissions = None;
    assert_eq!(expected, reparsed);
}

#[test]
fn a_pack_may_be_knowledge_only_with_no_workflows_or_skills() {
    let yaml = r#"
name: org-knowledge
publisher: acme
version: 1.0.0
declares:
  permissions: read-only
contents:
  knowledge: [adrs/, conventions.md]
"#;
    let pack: PackManifest =
        yunta_core::yaml::parse(yaml).expect("a knowledge-only pack must parse");
    assert!(pack.contents.workflows.is_empty());
    assert!(pack.contents.skills.is_empty());
    assert_eq!(pack.contents.knowledge, vec!["adrs/", "conventions.md"]);
}

#[test]
fn requires_and_contents_default_to_empty_when_omitted() {
    let yaml = r#"
name: minimal
publisher: acme
version: 0.1.0
declares:
  permissions: full
"#;
    let pack: PackManifest = yunta_core::yaml::parse(yaml)
        .expect("declares is the only hard requirement beyond identity");
    assert!(pack.requires.runners.is_empty());
    assert!(pack.requires.mcp_servers.is_empty());
    assert!(pack.requires.programs.is_empty());
    assert!(pack.contents.workflows.is_empty());
}

#[test]
fn declares_is_mandatory_the_ceiling_is_never_implicit() {
    let yaml = r#"
name: no-ceiling
publisher: acme
version: 0.1.0
"#;
    let result: Result<PackManifest, _> = yunta_core::yaml::parse(yaml);
    assert!(
        result.is_err(),
        "a pack with no declared ceiling must fail to parse, not default to some assumed one"
    );
}

#[test]
fn yunta_lock_round_trips_and_keys_by_publisher_slash_name() {
    let mut lock = PackLock::default();
    let git_key: PackRef = "acme/review-pack".parse().unwrap();
    assert_eq!(git_key.to_string(), "acme/review-pack");
    lock.packs.insert(
        git_key.clone(),
        PackLockEntry {
            publisher: "acme".into(),
            name: "review-pack".into(),
            origin: PackOrigin::Git {
                source: "https://github.com/acme/review-pack".to_string(),
                directory: Some("packs/review".to_string()),
                r#ref: "v1.2.0".to_string(),
                commit: "abc123def456".into(),
            },
            content_hash: yunta_core::sha256_hex(b"deadbeef"),
        },
    );
    let yaml = yunta_core::yaml::to_string(&lock).unwrap();
    let reparsed: PackLock = yunta_core::yaml::parse(&yaml).unwrap();
    assert_eq!(lock, reparsed);
    assert_eq!(
        reparsed.packs[&git_key].origin.commit().map(|c| c.as_str()),
        Some("abc123def456")
    );
    assert_eq!(
        reparsed.packs[&git_key].origin.source_spec(),
        "https://github.com/acme/review-pack//packs/review"
    );
}

#[test]
fn archive_and_directory_pack_origins_round_trip() {
    let mut lock = PackLock::default();
    let archive_key: PackRef = "acme/archive-pack".parse().unwrap();
    let dir_key: PackRef = "acme/dir-pack".parse().unwrap();
    lock.packs.insert(
        archive_key.clone(),
        PackLockEntry {
            publisher: "acme".into(),
            name: "archive-pack".into(),
            origin: PackOrigin::Archive {
                source: "https://artifacts.example.com/archive-pack.tar.gz".to_string(),
                directory: None,
                archive_sha256: yunta_core::sha256_hex(b"tarball"),
            },
            content_hash: yunta_core::sha256_hex(b"extracted"),
        },
    );
    lock.packs.insert(
        dir_key.clone(),
        PackLockEntry {
            publisher: "acme".into(),
            name: "dir-pack".into(),
            origin: PackOrigin::Directory {
                path: PathBuf::from("/opt/packs/dir-pack"),
            },
            content_hash: yunta_core::sha256_hex(b"dir-content"),
        },
    );
    let reparsed: PackLock =
        yunta_core::yaml::parse(&yunta_core::yaml::to_string(&lock).unwrap()).unwrap();
    assert_eq!(lock, reparsed);
    assert_eq!(
        reparsed.packs[&archive_key].origin.archive_sha256(),
        Some(&yunta_core::sha256_hex(b"tarball"))
    );
    assert_eq!(
        reparsed.packs[&dir_key].origin.directory_path(),
        Some(std::path::Path::new("/opt/packs/dir-pack"))
    );
}

#[test]
fn v1_flat_pack_lock_entry_is_refused() {
    let v1 = "\
schema_version: 1
packs:
  acme/review-pack:
    publisher: acme
    name: review-pack
    source: https://github.com/acme/review-pack
    ref: v1.2.0
    commit: abc123def456
    content_hash: 4862f447f2c7f272fa2f4aaf89dadb3b1ac09105bd5864f8d1a0c9452bb0a226
";
    assert!(
        PackLock::read(v1.as_bytes()).is_err(),
        "clean break: flat v1 lock entry must fail to parse"
    );
}

/// `yunta_schema:` is a comparator range, and one nobody can evaluate
/// is refused where the manifest is read: a pack that states a
/// requirement no version could satisfy or fail has stated nothing.
#[test]
fn a_pack_schema_range_that_does_not_parse_is_refused() {
    let yaml = r#"
name: broken
publisher: acme
version: "1.0.0"
yunta_schema: "~>1"
declares: {}
"#;
    let error = yunta_core::yaml::parse::<PackManifest>(yaml)
        .expect_err("a range that does not parse should not parse");

    let text = error.to_string();
    assert!(
        text.contains("~>"),
        "the refusal names the comparator it could not read: {text}"
    );
}

/// Every comparator in a range is evaluated against the binary's own
/// schema major: the whole range holds, or it does not.
#[test]
fn a_schema_range_holds_only_when_every_comparator_does() {
    let range: yunta_core::SchemaRange = ">=1 <2".parse().unwrap();
    assert!(range.holds_for(1));
    assert!(!range.holds_for(2));
    assert_eq!(range.to_string(), ">=1 <2");
}
