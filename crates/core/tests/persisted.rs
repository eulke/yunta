//! What core's own persisted documents promise, and what a tolerant
//! reader does with a file a newer writer wrote.

use std::collections::BTreeMap;

use yunta_core::persisted::{Encoding, Persisted, PersistedDoc, PersistedError};
use yunta_core::PackLock;
use yunta_testkit_core::persisted::holds_its_version;

#[test]
fn every_persisted_file_carries_its_version() {
    holds_its_version(PackLock::default());
    holds_its_version(manifest());
}

/// The smallest manifest a run could be created with — enough to
/// assert what every persisted document owes, which is about the
/// document rather than about any one run.
fn manifest() -> yunta_core::Manifest {
    yunta_core::Manifest {
        schema_version: <yunta_core::Manifest as Persisted>::SCHEMA_VERSION,
        workflow: yunta_core::yaml::parse(
            "name: ship\nnodes:\n  - { id: only, kind: bash, run: \"true\" }\n",
        )
        .expect("a workflow"),
        config: yunta_core::ConfigLayer::default(),
        inputs: BTreeMap::new(),
        prompts: BTreeMap::new(),
        base_branch: "main".to_string(),
        base_commit: "deadbeef".into(),
        isolation: yunta_core::Isolation::None,
        max_parallel_nodes: 1,
        workflow_hash: yunta_core::sha256_hex(b"workflow"),
        config_hash: yunta_core::sha256_hex(b"config"),
        paths: None,
        pack: None,
        project: None,
        adapter: None,
        frozen: None,
        provenance_gaps: Vec::new(),
        loaded_links: Vec::new(),
    }
}

#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct JsonDocument {
    name: String,
}

impl Persisted for JsonDocument {
    const SCHEMA_VERSION: u32 = 1;
    const NAME: &'static str = "JSON document";
    const ENCODING: Encoding = Encoding::Json;
}

#[test]
fn a_json_persisted_document_keeps_its_encoding_and_unknown_fields() {
    let read =
        PersistedDoc::<JsonDocument>::read(br#"{"schema_version":1,"name":"kept","future":42}"#)
            .expect("JSON document reads");
    assert_eq!(read.doc.name, "kept");
    assert_eq!(read.unknown_keys(), ["future"]);
    let bytes = read.write().expect("JSON document writes");
    let back: serde_json::Value = serde_json::from_slice(&bytes).expect("still JSON");
    assert_eq!(back["name"], "kept");
    assert_eq!(back["future"], 42);
    assert_eq!(back["schema_version"], 1);
}

#[test]
fn what_a_newer_writer_added_survives_an_older_binary_rewriting_the_file() {
    // The whole reason a persisted document is tolerant: an older
    // binary that read a newer file and wrote it back must not silently
    // delete what the newer one recorded.
    let written = "schema_version: 1\npacks: {}\nsomething_later: [1, 2]\n";
    let read =
        PersistedDoc::<PackLock>::read(written.as_bytes()).expect("an older binary reads it");
    assert_eq!(read.unknown_keys(), ["something_later"]);
    assert_eq!(read.doc, PackLock::default());

    let back = String::from_utf8(read.write().expect("and writes it back")).expect("as text");
    assert!(
        back.contains("something_later"),
        "what it did not understand is still there: {back}"
    );
}

#[test]
fn a_file_from_a_newer_writer_says_which_version_this_binary_supports() {
    let ahead = format!(
        "schema_version: {}\npacks: {{}}\n",
        <PackLock as Persisted>::SCHEMA_VERSION + 1
    );
    let error = PersistedDoc::<PackLock>::read(ahead.as_bytes()).expect_err("too new to read");
    assert!(matches!(error, PersistedError::NewerWriter { .. }));
    let text = error.to_string();
    assert!(text.contains("pack lock"), "{text}");
    assert!(
        text.contains("upgrade yunta"),
        "what to do about it: {text}"
    );
}

#[test]
fn a_file_stamped_with_no_version_is_read_as_the_oldest_one() {
    // Every file written before its type stamped a version: older than
    // this binary, so this binary reads it — which is the whole of what
    // tolerance means in this direction.
    let read = PersistedDoc::<PackLock>::read(b"packs: {}\n").expect("an unstamped lock reads");
    assert_eq!(read.schema_version, 0);
    assert_eq!(read.unknown, BTreeMap::new());
}

#[test]
fn a_version_that_is_not_a_whole_number_is_refused_not_read_as_zero() {
    let text = PersistedDoc::<JsonDocument>::read(br#"{"schema_version":"2","name":"x"}"#);
    assert!(text.is_err(), "a string version was read as {text:?}");
    let overflow =
        PersistedDoc::<JsonDocument>::read(br#"{"schema_version":4294967297,"name":"x"}"#);
    assert!(
        overflow.is_err(),
        "an overflowing version was read as {overflow:?}"
    );
}

#[test]
fn a_file_that_is_not_the_document_is_refused_as_that_document() {
    let error = PersistedDoc::<PackLock>::read(b"packs: \"not a map\"\n")
        .expect_err("that is not a pack lock");
    assert!(matches!(error, PersistedError::Unreadable { .. }));
    assert!(error.to_string().contains("pack lock"));
}

/// A manifest frozen while `inherit` was still a word reads as what that
/// word meant, at the run's own level and at a node's alike: refusing it
/// would strand a run that is mid-flight, and a frozen file is never
/// rewritten to be readable.
#[test]
fn a_frozen_manifest_that_says_inherit_reads_as_none() {
    let frozen = format!(
        "schema_version: {}\n\
         isolation: inherit\n\
         base_branch: main\n\
         base_commit: deadbeef\n\
         max_parallel_nodes: 1\n\
         workflow_hash: {}\n\
         config_hash: {}\n\
         inputs: {{}}\n\
         prompts: {{}}\n\
         config: {{}}\n\
         workflow:\n\
         \x20 name: ship\n\
         \x20 nodes:\n\
         \x20   - id: phase-1\n\
         \x20     kind: workflow\n\
         \x20     use: implement-phase\n\
         \x20     isolation: inherit\n",
        <yunta_core::Manifest as Persisted>::SCHEMA_VERSION,
        yunta_core::sha256_hex(b"workflow"),
        yunta_core::sha256_hex(b"config"),
    );

    let read: PersistedDoc<yunta_core::Manifest> =
        PersistedDoc::read(frozen.as_bytes()).expect("a manifest this binary can still act on");

    assert_eq!(read.doc.isolation, yunta_core::Isolation::None);
    let yunta_core::NodeKind::Workflow { isolation, .. } = &read.doc.workflow.nodes[0].kind else {
        panic!("expected a workflow node");
    };
    assert_eq!(*isolation, yunta_core::Isolation::None);
}

#[test]
fn a_frozen_fanout_manifest_round_trips_without_reordering_modes() {
    let mut manifest = manifest();
    manifest.workflow = yunta_core::workflow::read::read(
        "name: ship\nmodes:\n  alpha: { include: [review] }\n  beta: { include: [review] }\n  gamma: { include: all }\nnodes:\n  - id: review\n    kind: prompt\n    runners: [first, second]\n    prompt: audit\n",
        std::path::Path::new("ship.yaml"),
    ).expect("an authored fan-out expands");
    let bytes = PersistedDoc::of(manifest.clone())
        .write()
        .expect("manifest writes");
    let text = String::from_utf8(bytes.clone()).expect("YAML is UTF-8");
    let alpha = text.find("alpha:").expect("alpha is present");
    let beta = text.find("beta:").expect("beta is present");
    let gamma = text.find("gamma:").expect("gamma is present");
    assert!(
        alpha < beta && beta < gamma,
        "declaration order survives writing: {text}"
    );
    let read = PersistedDoc::<yunta_core::Manifest>::read(&bytes).expect("generated ids read");
    let modes: Vec<_> = read
        .doc
        .workflow
        .modes
        .as_ref()
        .expect("modes")
        .keys()
        .map(|name| name.as_str())
        .collect();
    assert_eq!(modes, ["alpha", "beta", "gamma"]);
    let ids: Vec<_> = read
        .doc
        .workflow
        .nodes
        .iter()
        .map(|node| node.id.as_str())
        .collect();
    assert_eq!(ids, ["review@first", "review@second"]);
    assert_eq!(read.doc.workflow, manifest.workflow);
}

/// A schema 4 manifest names its adapter as a bare id; it reads as the
/// named adapter, not as a mock.
#[test]
fn a_schema_four_manifest_reads_its_named_adapter_as_named() {
    let text = include_str!("fixtures/manifest_v4_codex.yaml");
    let read: PersistedDoc<yunta_core::Manifest> =
        PersistedDoc::read(text.as_bytes()).expect("a schema 4 manifest reads");
    assert_eq!(read.schema_version, 4);
    let codex = yunta_core::ProviderId::from("codex");
    assert_eq!(read.doc.adapter, Some(yunta_core::RunAdapter::Named(codex)));
}

/// A manifest that holds `yunta_version`, a key the binaries before this one wrote and
/// this one retired, reads with no key left unread: the file is older, not newer.
#[test]
fn a_manifest_holding_a_retired_key_reads_with_no_unread_key() {
    let text = include_str!("fixtures/manifest_v4_codex.yaml");
    assert!(
        text.contains("\nyunta_version: "),
        "the fixture holds the retired key"
    );
    let read: PersistedDoc<yunta_core::Manifest> =
        PersistedDoc::read(text.as_bytes()).expect("a schema 4 manifest reads");
    assert_eq!(read.unknown_keys(), Vec::<&str>::new());
}

/// The hash of the schema 4 manifest in `fixtures/manifest_v4_codex.yaml`,
/// read as a manifest. A manifest's hash is its identity: a change that moved
/// it would move the hash of every run already written.
const GOLDEN_MANIFEST_HASH: &str =
    "a35ecfc1d4ba1a152b8a9b8200645b4a168a2070e04acb8a296849db8abe26a4";

#[test]
fn a_non_mock_manifest_keeps_its_hash() {
    let text = include_str!("fixtures/manifest_v4_codex.yaml");
    let read: PersistedDoc<yunta_core::Manifest> =
        PersistedDoc::read(text.as_bytes()).expect("a schema 4 manifest reads");
    assert_eq!(read.doc.manifest_hash().as_str(), GOLDEN_MANIFEST_HASH);
}

/// What a person asked the run for is the value of the one input the
/// workflow declares as its request, as it was given; a workflow that
/// declares none has nothing to quote.
#[test]
fn a_manifest_quotes_the_input_its_workflow_declares_as_the_request() {
    let mut manifest = manifest();
    manifest.workflow = yunta_core::yaml::parse(
        "name: ship\ninputs:\n  idea: { type: string, request: true }\n  branch: { type: string, default: main }\nnodes:\n  - { id: only, kind: bash, run: \"true\" }\n",
    )
    .expect("a workflow");
    manifest.inputs = BTreeMap::from([
        ("idea".into(), "greet people by name".to_string()),
        ("branch".into(), "main".to_string()),
    ]);
    assert_eq!(manifest.request(), Some("greet people by name"));
    let frozen = yunta_core::yaml::to_string(&manifest.workflow.inputs["branch"]).unwrap();
    assert!(!frozen.contains("request"), "{frozen}");
    manifest.workflow.inputs.remove("idea");
    assert_eq!(manifest.request(), None);
}

/// A workflow that marks no input reads its one required string input as
/// the request, so its manifest quotes the value given there.
#[test]
fn a_manifest_quotes_the_one_required_string_its_workflow_leaves_unmarked() {
    let mut manifest = manifest();
    manifest.workflow = yunta_core::yaml::parse(
        "name: ship\ninputs:\n  idea: { type: string }\n  branch: { type: string, default: main }\nnodes:\n  - { id: only, kind: bash, run: \"true\" }\n",
    )
    .expect("a workflow");
    manifest.inputs = BTreeMap::from([
        ("idea".into(), "greet people by name".to_string()),
        ("branch".into(), "main".to_string()),
    ]);
    assert_eq!(manifest.request(), Some("greet people by name"));
}

/// `request: false` survives the freeze: a manifest written and read back
/// still takes no request from the one input that says it is not one.
#[test]
fn request_false_survives_a_frozen_manifest_read_back() {
    let mut manifest = manifest();
    manifest.workflow = yunta_core::yaml::parse(
        "name: ship\ninputs:\n  idea: { type: string, request: false }\nnodes:\n  - { id: only, kind: bash, run: \"true\" }\n",
    )
    .expect("a workflow");
    manifest.inputs = BTreeMap::from([("idea".into(), "greet people by name".to_string())]);
    assert_eq!(manifest.request(), None);
    let bytes = PersistedDoc::of(manifest)
        .write()
        .expect("a manifest writes");
    let read = yunta_core::Manifest::read_frozen(&bytes).expect("and reads back");
    assert_eq!(read.doc.request(), None);
}
