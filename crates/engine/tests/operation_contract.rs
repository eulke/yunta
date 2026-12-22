//! Targeted engine regression tests for published-operation contract validation.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use tempfile::TempDir;
use yunta_domain::id::Timestamp;
use yunta_engine::engine::{Engine, OperationContractCheck, OperationContractDefinition};
use yunta_forge::port::InMemoryForge;

fn init_engine() -> (TempDir, Engine) {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("vault");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(person.join("workflows")).unwrap();
    std::fs::write(project.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    std::fs::write(project.join("README.md"), "vault\n").unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["add", "."][..],
        &[
            "-c",
            "user.email=test@example.com",
            "-c",
            "user.name=Test",
            "commit",
            "-m",
            "init",
        ][..],
    ] {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&project)
            .output()
            .unwrap();
        assert!(out.status.success());
    }
    let engine = Engine::open(
        project,
        person,
        data,
        Arc::new(InMemoryForge::new()),
        Arc::new(|| Timestamp::from_millis(1_760_000_000_000)),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    (tmp, engine)
}

fn write_valid_wf(engine: &Engine, project: &Path, name: &str, yaml: &str) {
    let cfg = engine.load_config_scoped(false);
    let chk = engine.workflows().check_source(yaml, &cfg);
    assert!(
        chk.ok,
        "test fixture workflow `{name}` must pass workflow.check, got: {:?}",
        chk.diagnostics
    );
    std::fs::write(
        project
            .join(".yunta/workflows")
            .join(format!("{name}.yaml")),
        yaml,
    )
    .unwrap();
}

#[test]
fn validate_operation_contract_rejects_unexposed_required_input_without_leaking_private_names() {
    let (tmp, engine) = init_engine();
    write_valid_wf(
        &engine,
        &tmp.path().join("vault"),
        "check-order",
        r#"version: 1
inputs:
  request: {type: text, required: false}
  order-id: {type: text, required: true}
  secret-ledger-token: {type: text, required: true}
  review: {type: bool, default: false}
outputs:
  ledger-ref: inputs.order-id
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#,
    );

    let allowed = vec!["order-id".to_string()];
    let outputs = vec!["ledger-ref".to_string()];
    let mut supplied = BTreeMap::new();
    supplied.insert("order-id".to_string(), "ORD-42".to_string());

    let err = engine
        .validate_operation_contract_definition(OperationContractDefinition {
            operation_name: "reconcile",
            workflow: "check-order",
            allowed_inputs: &allowed,
            declared_outputs: &outputs,
            allow_person: false,
        })
        .expect_err("static definition check must reject unexposed required input");
    assert!(
        err.contains("secret-ledger-token"),
        "owner static check should identify the missing required input: {err}"
    );

    let err = engine
        .validate_operation_contract(OperationContractCheck {
            operation_name: "reconcile",
            workflow: "check-order",
            allowed_inputs: &allowed,
            declared_outputs: &outputs,
            supplied: &supplied,
            allow_person: false,
        })
        .expect_err("unexposed required input must fail contract validation");
    for secret in ["secret-ledger-token", "check-order"] {
        assert!(
            !err.contains(secret),
            "consumer contract error must not leak `{secret}`: {err}"
        );
    }
}

#[test]
fn validate_operation_contract_definition_rejects_personal_only_workflow_when_disallowed() {
    let (tmp, engine) = init_engine();
    std::fs::write(
        tmp.path().join("person/workflows/personal-only.yaml"),
        r#"version: 1
inputs:
  request: {type: text, required: false}
  review: {type: bool, default: false}
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#,
    )
    .unwrap();

    assert!(engine
        .validate_operation_contract_definition(OperationContractDefinition {
            operation_name: "personal-op",
            workflow: "personal-only",
            allowed_inputs: &[],
            declared_outputs: &[],
            allow_person: false,
        })
        .is_err());
}

#[test]
fn validate_operation_contract_honors_auto_request_defaults_and_optional_exposed_inputs() {
    let (tmp, engine) = init_engine();
    write_valid_wf(
        &engine,
        &tmp.path().join("vault"),
        "flexible",
        r#"version: 1
inputs:
  request: {type: text, required: true}
  summary: {type: text, required: true, request: true}
  retries: {type: int, default: 2}
  dry-run: {type: bool, required: true, default: false}
  note: {type: text, required: false}
  internal-spec: {type: spec, required: false}
outputs:
  summary-out: inputs.summary
nodes:
  approve:
    kind: gate
    when: inputs.dry-run
    ask: always
    options: [{id: approve, label: Approve}]
"#,
    );

    let empty = BTreeMap::new();
    let outputs = vec!["summary-out".to_string()];
    let res = engine
        .validate_operation_contract(OperationContractCheck {
            operation_name: "flex-auto",
            workflow: "flexible",
            allowed_inputs: &[],
            declared_outputs: &outputs,
            supplied: &empty,
            allow_person: false,
        })
        .unwrap();
    assert!(res.is_empty());

    let allowed = vec![
        "retries".to_string(),
        "dry-run".to_string(),
        "note".to_string(),
    ];
    let res = engine
        .validate_operation_contract(OperationContractCheck {
            operation_name: "flex-opt",
            workflow: "flexible",
            allowed_inputs: &allowed,
            declared_outputs: &outputs,
            supplied: &empty,
            allow_person: false,
        })
        .unwrap();
    assert!(res.is_empty());

    let mut valid_supplied = BTreeMap::new();
    valid_supplied.insert("retries".to_string(), "5".to_string());
    let res = engine
        .validate_operation_contract(OperationContractCheck {
            operation_name: "flex-opt",
            workflow: "flexible",
            allowed_inputs: &allowed,
            declared_outputs: &outputs,
            supplied: &valid_supplied,
            allow_person: false,
        })
        .unwrap();
    assert_eq!(res.get("retries").map(String::as_str), Some("5"));

    let mut invalid_supplied = BTreeMap::new();
    invalid_supplied.insert("retries".to_string(), "five".to_string());
    assert!(engine
        .validate_operation_contract(OperationContractCheck {
            operation_name: "flex-opt",
            workflow: "flexible",
            allowed_inputs: &allowed,
            declared_outputs: &outputs,
            supplied: &invalid_supplied,
            allow_person: false,
        })
        .is_err());

    let mut template_supplied = BTreeMap::new();
    template_supplied.insert(
        "retries".to_string(),
        "${stages.prep.outputs.count}".to_string(),
    );
    template_supplied.insert(
        "dry-run".to_string(),
        "${stages.prep.outputs.flag}".to_string(),
    );
    let res = engine
        .validate_operation_contract_plan(OperationContractCheck {
            operation_name: "flex-opt",
            workflow: "flexible",
            allowed_inputs: &allowed,
            declared_outputs: &outputs,
            supplied: &template_supplied,
            allow_person: false,
        })
        .unwrap();
    assert_eq!(
        res.get("retries").map(String::as_str),
        Some("${stages.prep.outputs.count}")
    );
    assert_eq!(
        res.get("dry-run").map(String::as_str),
        Some("${stages.prep.outputs.flag}")
    );
    assert!(engine
        .validate_operation_contract_plan(OperationContractCheck {
            operation_name: "flex-opt",
            workflow: "flexible",
            allowed_inputs: &allowed,
            declared_outputs: &outputs,
            supplied: &invalid_supplied,
            allow_person: false,
        })
        .is_err());
    for bad_template in ["${stages.", "${stages.prep}", "${stages.prep.bogus}"] {
        let mut malformed = BTreeMap::new();
        malformed.insert("dry-run".to_string(), bad_template.to_string());
        assert!(
            engine
                .validate_operation_contract_plan(OperationContractCheck {
                    operation_name: "flex-opt",
                    workflow: "flexible",
                    allowed_inputs: &allowed,
                    declared_outputs: &outputs,
                    supplied: &malformed,
                    allow_person: false,
                })
                .is_err(),
            "malformed stage template `{bad_template}` must fail static plan check"
        );
    }

    assert!(
        engine
            .validate_operation_contract(OperationContractCheck {
                operation_name: "flex-opt",
                workflow: "flexible",
                allowed_inputs: &allowed,
                declared_outputs: &outputs,
                supplied: &template_supplied,
                allow_person: false,
            })
            .is_err(),
        "concrete invocation check must reject stage-template strings on typed inputs"
    );
    let mut literal_text = BTreeMap::new();
    literal_text.insert(
        "note".to_string(),
        "${stages.prep.outputs.flag}".to_string(),
    );
    let res = engine
        .validate_operation_contract(OperationContractCheck {
            operation_name: "flex-opt",
            workflow: "flexible",
            allowed_inputs: &allowed,
            declared_outputs: &outputs,
            supplied: &literal_text,
            allow_person: false,
        })
        .unwrap();
    assert_eq!(
        res.get("note").map(String::as_str),
        Some("${stages.prep.outputs.flag}")
    );
}

#[test]
fn validate_operation_contract_rejects_non_scalar_paths_output_and_invalid_defaults() {
    let (tmp, engine) = init_engine();
    let vault = tmp.path().join("vault");
    write_valid_wf(
        &engine,
        &vault,
        "paths-out",
        r#"version: 1
inputs:
  request: {type: text, required: false}
  review: {type: bool, default: false}
outputs:
  changed-files: run.changed
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#,
    );
    write_valid_wf(
        &engine,
        &vault,
        "bad-default",
        r#"version: 1
inputs:
  request: {type: text, required: false}
  review: {type: bool, default: false}
  retries: {type: int, default: nope}
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#,
    );
    write_valid_wf(
        &engine,
        &vault,
        "non-text-request",
        r#"version: 1
inputs:
  request: {type: int, required: true}
  review: {type: bool, default: false}
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#,
    );

    let empty = BTreeMap::new();
    let changed = vec!["changed-files".to_string()];
    assert!(
        engine
            .validate_operation_contract(OperationContractCheck {
                operation_name: "paths",
                workflow: "paths-out",
                allowed_inputs: &[],
                declared_outputs: &changed,
                supplied: &empty,
                allow_person: false,
            })
            .is_err(),
        "run.changed Paths output must be rejected as non-scalar"
    );

    assert!(
        engine
            .validate_operation_contract(OperationContractCheck {
                operation_name: "bad-def",
                workflow: "bad-default",
                allowed_inputs: &[],
                declared_outputs: &[],
                supplied: &empty,
                allow_person: false,
            })
            .is_err(),
        "invalid workflow default must be rejected"
    );

    assert!(
        engine
            .validate_operation_contract(OperationContractCheck {
                operation_name: "int-req",
                workflow: "non-text-request",
                allowed_inputs: &[],
                declared_outputs: &[],
                supplied: &empty,
                allow_person: false,
            })
            .is_err(),
        "non-text required request input must not pass as auto-mapped"
    );
}
