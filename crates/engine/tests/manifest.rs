//! The manifest a run freezes at birth: what its hash covers, and what
//! reading one back says.
//!
//! The same inputs always hash the same, a prompt is frozen by its
//! content rather than its path, each content hash reacts only to its
//! own content, and the defaults a run needs are resolved into the
//! manifest rather than re-read later. A manifest from a newer writer is
//! read with its unknown keys named; one this binary cannot read says
//! which version it supports.

use std::collections::HashMap;

use yunta_core::inputs::InputsProblem;
use yunta_core::{ConfigLayer, Workflow};
use yunta_engine::{build_manifest, ManifestError};
use yunta_testkit::{git_output, init_repo, Owner};

fn workflow(yaml: &str) -> Workflow {
    yunta_core::yaml::parse(yaml).unwrap()
}

fn config(yaml: &str) -> ConfigLayer {
    yunta_core::yaml::parse(yaml).unwrap()
}

const WORKFLOW: &str = r#"
name: bootstrap
nodes:
  - id: plan
    kind: bash
    run: "cp tasks.yaml artifacts/plan.yaml"
  - id: implement
    kind: loop
    until: all_tasks_complete
    prompt: "Read your task from the tasks document and implement it."
    depends_on: [plan]
"#;

const CONFIG: &str = r#"
runners:
  executor:
    - { provider: mock, model: fixture }
"#;

#[tokio::test]
async fn the_same_inputs_always_produce_the_same_manifest_hash() {
    let owner = Owner::new();
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());

    let a = build_manifest(
        &workflow(WORKFLOW),
        &config(CONFIG),
        dir.path(),
        dir.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;
    let b = build_manifest(
        &workflow(WORKFLOW),
        &config(CONFIG),
        dir.path(),
        dir.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    assert_eq!(a.manifest_hash(), b.manifest_hash());
    assert_eq!(a.workflow_hash, b.workflow_hash);
    assert_eq!(a.config_hash, b.config_hash);
}

#[tokio::test]
async fn a_file_prompt_is_frozen_by_content_not_by_path() {
    let owner = Owner::new();
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());
    std::fs::create_dir_all(dir.path().join("prompts")).unwrap();
    std::fs::write(dir.path().join("prompts/plan.md"), "first version").unwrap();

    let wf = workflow(
        r#"
name: with-file-prompt
nodes:
  - id: plan
    kind: prompt
    prompt: { file: prompts/plan.md }
"#,
    );

    let frozen = build_manifest(
        &wf,
        &config(CONFIG),
        dir.path(),
        dir.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;
    assert_eq!(
        frozen.prompts.get("plan").map(String::as_str),
        Some("first version")
    );

    // Editing the file after freezing must not affect the frozen manifest,
    // and a rebuild must see the new content as a different manifest.
    std::fs::write(dir.path().join("prompts/plan.md"), "edited later").unwrap();
    assert_eq!(
        frozen.prompts.get("plan").map(String::as_str),
        Some("first version")
    );
    let rebuilt = build_manifest(
        &wf,
        &config(CONFIG),
        dir.path(),
        dir.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;
    assert_ne!(frozen.manifest_hash(), rebuilt.manifest_hash());
}

#[tokio::test]
async fn an_inline_prompt_freezes_nothing_from_disk() {
    let owner = Owner::new();
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());

    let manifest = build_manifest(
        &workflow(WORKFLOW),
        &config(CONFIG),
        dir.path(),
        dir.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    assert!(manifest.prompts.is_empty());
}

#[tokio::test]
async fn a_missing_prompt_file_is_a_typed_error_naming_the_node() {
    let owner = Owner::new();
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());

    let wf = workflow(
        r#"
name: broken
nodes:
  - id: plan
    kind: prompt
    prompt: { file: prompts/missing.md }
"#,
    );

    let err = build_manifest(
        &wf,
        &config(CONFIG),
        dir.path(),
        dir.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap_err();
    // The freeze refuses the prompt by naming the node and the file it could not read.
    assert!(matches!(err, ManifestError::Frozen(_)), "{err}");
    let message = err.to_string();
    assert!(
        message.contains("node `plan`") && message.contains("prompts/missing.md"),
        "{message}"
    );
}

#[tokio::test]
async fn base_commit_is_the_repository_head() {
    let owner = Owner::new();
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());

    let head = git_output(dir.path(), &["rev-parse", "HEAD"]);

    let manifest = build_manifest(
        &workflow(WORKFLOW),
        &config(CONFIG),
        dir.path(),
        dir.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    assert_eq!(manifest.base_commit.as_str(), head);
}

#[tokio::test]
async fn a_non_git_directory_is_a_typed_error_not_a_panic() {
    let owner = Owner::new();
    let dir = tempfile::tempdir().unwrap(); // no git init

    let err = build_manifest(
        &workflow(WORKFLOW),
        &config(CONFIG),
        dir.path(),
        dir.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ManifestError::Git(_)));
}

#[tokio::test]
async fn each_content_hash_reacts_only_to_its_own_content() {
    let owner = Owner::new();
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());

    let base = build_manifest(
        &workflow(WORKFLOW),
        &config(CONFIG),
        dir.path(),
        dir.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    let other_config = config(
        r#"
runners:
  executor:
    - { provider: mock, model: a-different-model }
"#,
    );
    let changed = build_manifest(
        &workflow(WORKFLOW),
        &other_config,
        dir.path(),
        dir.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    assert_eq!(base.workflow_hash, changed.workflow_hash);
    assert_ne!(base.config_hash, changed.config_hash);
    assert_ne!(base.manifest_hash(), changed.manifest_hash());
}

#[tokio::test]
async fn a_manifest_survives_yaml_round_trip_with_the_same_hash() {
    let owner = Owner::new();
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());

    let manifest = build_manifest(
        &workflow(WORKFLOW),
        &config(CONFIG),
        dir.path(),
        dir.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    let yaml = yunta_core::yaml::to_string(&manifest).unwrap();
    let reread: yunta_core::Manifest = yunta_core::yaml::parse(&yaml).unwrap();

    assert_eq!(manifest.manifest_hash(), reread.manifest_hash());
    assert_eq!(manifest, reread);
}

#[tokio::test]
async fn isolation_defaults_to_worktree_and_freezes_into_the_manifest() {
    let owner = Owner::new();
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());

    let manifest = build_manifest(
        &workflow(WORKFLOW),
        &config(CONFIG),
        dir.path(),
        dir.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    assert_eq!(manifest.isolation, yunta_core::Isolation::Worktree);
}

#[tokio::test]
async fn an_explicit_none_isolation_freezes_as_none() {
    let owner = Owner::new();
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());
    let cfg = config("defaults:\n  isolation: none\n");

    let manifest = build_manifest(
        &workflow(WORKFLOW),
        &cfg,
        dir.path(),
        dir.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    assert_eq!(manifest.isolation, yunta_core::Isolation::None);
}

#[tokio::test]
async fn max_parallel_nodes_defaults_to_1_and_freezes_into_the_manifest() {
    let owner = Owner::new();
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());

    let manifest = build_manifest(
        &workflow(WORKFLOW),
        &config(CONFIG),
        dir.path(),
        dir.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    assert_eq!(manifest.max_parallel_nodes, 1);
}

#[tokio::test]
async fn an_explicit_max_parallel_nodes_freezes_that_value() {
    let owner = Owner::new();
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());
    let cfg = config("defaults:\n  max_parallel_nodes: 4\n");

    let manifest = build_manifest(
        &workflow(WORKFLOW),
        &cfg,
        dir.path(),
        dir.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    assert_eq!(manifest.max_parallel_nodes, 4);
}

// --- inputs: freeze into the manifest -----------------------------------------

const WORKFLOW_WITH_INPUT: &str = r#"
name: with-input
inputs:
  idea:
    type: string
    required: true
nodes:
  - id: plan
    kind: bash
    run: "true"
"#;

#[tokio::test]
async fn a_required_input_with_no_value_refuses_before_any_worktree_work() {
    let owner = Owner::new();
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());

    let err = build_manifest(
        &workflow(WORKFLOW_WITH_INPUT),
        &config(CONFIG),
        dir.path(),
        dir.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap_err();

    assert!(
        matches!(
            &err,
            ManifestError::Inputs(InputsProblem::Missing { name }) if name == "idea"
        ),
        "got: {err:?}"
    );
}

#[tokio::test]
async fn a_provided_input_value_freezes_into_the_manifest() {
    let owner = Owner::new();
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());

    let provided = HashMap::from([("idea".into(), "build a thing".to_string())]);
    let manifest = build_manifest(
        &workflow(WORKFLOW_WITH_INPUT),
        &config(CONFIG),
        dir.path(),
        dir.path(),
        &provided,
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    assert_eq!(
        manifest.inputs.get("idea").map(String::as_str),
        Some("build a thing")
    );
}

// --- `runners:` fan-out expands statically in the manifest --------------------

#[tokio::test]
async fn a_runners_fanout_node_expands_into_one_node_per_role() {
    let owner = Owner::new();
    let yaml = r#"
name: fanout
modes:
  alpha: { include: [work, review] }
  beta: { include: all }
nodes:
  - id: work
    kind: bash
    run: "true"
  - id: review
    kind: prompt
    runners: [reviewer, reviewer-alt]
    depends_on: [work]
    prompt: "Audit as {{runner.name}}."
  - id: ship
    kind: bash
    depends_on: [review]
    run: "true"
"#;
    let workflow: yunta_core::Workflow = yunta_core::yaml::parse(yaml).unwrap();
    let config: yunta_core::ConfigLayer = yunta_core::yaml::parse(
        "runners:\n  reviewer:\n    - { provider: mock, model: m }\n  reviewer-alt:\n    - { provider: mock, model: m }\n",
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());
    let manifest = yunta_engine::build_manifest(
        &workflow,
        &config,
        dir.path(),
        dir.path(),
        &std::collections::HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    let ids: Vec<&str> = manifest
        .workflow
        .nodes
        .iter()
        .map(|n| n.id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec!["work", "review@reviewer", "review@reviewer-alt", "ship"]
    );

    let expanded = &manifest.workflow.nodes[1];
    assert_eq!(
        expanded.runner.as_ref().map(|value| value.as_str()),
        Some("reviewer")
    );
    assert!(expanded.runners.is_empty());

    // Downstream dependencies rewire onto every expanded sibling.
    let ship = manifest
        .workflow
        .nodes
        .iter()
        .find(|n| n.id.as_str() == "ship")
        .unwrap();
    let deps: Vec<&str> = ship.depends_on.iter().map(|d| d.as_str()).collect();
    assert_eq!(deps, vec!["review@reviewer", "review@reviewer-alt"]);

    // Mode include lists rewrite too — `alpha` covers the review.
    let alpha = &manifest.workflow.modes.as_ref().unwrap()["alpha"];
    match &alpha.include {
        yunta_core::ModeInclude::Nodes(nodes) => {
            let names: Vec<&str> = nodes.iter().map(|n| n.as_str()).collect();
            assert_eq!(
                names,
                vec!["work", "review@reviewer", "review@reviewer-alt"]
            );
        }
        other => panic!("got {other:?}"),
    }
}

// --- reading a manifest a later binary wrote ---------------------------

#[tokio::test]
async fn a_manifest_from_a_newer_writer_is_read_and_its_unknown_keys_are_named() {
    // A manifest of a version this binary reads, carrying a key it does
    // not know: the run is interpretable, and what could not be
    // understood is a fact the reader can state rather than something
    // quietly dropped.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("manifest.yaml");
    let manifest = frozen_manifest().await;
    let mut text = String::from_utf8(
        yunta_core::persisted::PersistedDoc::of(manifest.clone())
            .write()
            .unwrap(),
    )
    .unwrap();
    text.push_str("something_a_later_binary_records: 7\n");
    std::fs::write(&path, &text).unwrap();

    let read = yunta_engine::read_manifest(&path)
        .await
        .expect("a manifest of a version this binary reads");
    assert_eq!(read.doc.workflow.name, manifest.workflow.name);
    assert_eq!(read.unknown_keys(), ["something_a_later_binary_records"]);
}

#[tokio::test]
async fn a_manifest_the_binary_cannot_read_says_which_version_it_supports() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("manifest.yaml");
    let supported = <yunta_core::Manifest as yunta_core::persisted::Persisted>::SCHEMA_VERSION;
    let text = String::from_utf8(
        yunta_core::persisted::PersistedDoc::of(frozen_manifest().await)
            .write()
            .unwrap(),
    )
    .unwrap()
    .replace(
        &format!("schema_version: {supported}"),
        &format!("schema_version: {}", supported + 1),
    );
    std::fs::write(&path, text).unwrap();

    let error = yunta_engine::read_manifest(&path)
        .await
        .expect_err("a manifest from a binary that knows more than this one");
    let said = yunta_core::describe(&error);
    assert!(said.contains(&(supported + 1).to_string()), "{said}");
    assert!(said.contains(&supported.to_string()), "{said}");
    assert!(
        said.contains("upgrade yunta"),
        "what to do about it: {said}"
    );
}

/// A manifest as `build_manifest` freezes one, for the tests above that
/// are about reading a manifest rather than about building it.
async fn frozen_manifest() -> yunta_core::Manifest {
    let owner = Owner::new();
    let repo = tempfile::tempdir().unwrap();
    init_repo(repo.path());
    let workflow: Workflow = yunta_core::yaml::parse(WORKFLOW).unwrap();
    let config: ConfigLayer = yunta_core::yaml::parse(CONFIG).unwrap();
    build_manifest(
        &workflow,
        &config,
        repo.path(),
        repo.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest
}

#[tokio::test]
async fn a_manifest_records_the_repository_it_was_frozen_in() {
    let owner = Owner::new();
    let repo = tempfile::tempdir().unwrap();
    init_repo(repo.path());
    let workflow: Workflow = yunta_core::yaml::parse(WORKFLOW).unwrap();
    let config: ConfigLayer = yunta_core::yaml::parse(CONFIG).unwrap();
    let manifest = build_manifest(
        &workflow,
        &config,
        repo.path(),
        repo.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    let expected = tokio::fs::canonicalize(repo.path().join(".git"))
        .await
        .unwrap();
    assert_eq!(
        manifest.project.map(|project| project.git_common_dir),
        Some(expected)
    );
}

/// The links the base commit holds where an agent CLI loads travel in the
/// manifest, each resolved inside the checkout. A link a CLI does not load
/// through, and one the commit does not hold yet, are left out.
#[cfg(unix)]
#[tokio::test]
async fn a_manifest_records_the_committed_links_a_cli_loads_through() {
    let owner = Owner::new();
    let repo = tempfile::tempdir().unwrap();
    init_repo(repo.path());
    yunta_testkit::write(&repo.path().join("tools/hooks/run.sh"), "true\n");
    std::fs::create_dir_all(repo.path().join(".claude")).unwrap();
    std::os::unix::fs::symlink("../tools/hooks", repo.path().join(".claude/hooks")).unwrap();
    std::os::unix::fs::symlink("tools", repo.path().join("scripts")).unwrap();
    git_output(repo.path(), &["add", "-A"]);
    git_output(repo.path(), &["commit", "-q", "-m", "links"]);
    std::os::unix::fs::symlink("tools", repo.path().join(".codex")).unwrap();

    let manifest = build_manifest(
        &workflow(WORKFLOW),
        &config(CONFIG),
        repo.path(),
        repo.path(),
        &HashMap::new(),
        owner.supervision(),
        None,
    )
    .await
    .unwrap()
    .manifest;

    assert_eq!(
        manifest.loaded_links,
        vec![yunta_core::protected::LoadedLink {
            path: ".claude/hooks".into(),
            target: "tools/hooks".into(),
            passed: vec!["tools".into()],
            tree: true,
        }]
    );
}
