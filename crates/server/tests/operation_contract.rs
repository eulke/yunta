//! End-to-end regression tests for published-operation static contract validation at
//! `workspace.save` and drift/invocation validation at `work.submit` and `initiative.check`.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_domain::{event::Surface, id::Timestamp};
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::{
    error::{ErrorCode, ProtocolError},
    methods::Role,
    rpc::{RpcId, RpcRequest},
};
use yunta_server::{auth::AuthContext, dispatch::Dispatcher};

fn open(tmp: &TempDir) -> Dispatcher {
    let data = tmp.path().join("data");
    let engine = Engine::open(
        tmp.path().join("shop"),
        tmp.path().join("person"),
        data.clone(),
        Arc::new(InMemoryForge::new()),
        Arc::new(|| Timestamp::from_millis(1_760_000_000_000)),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    Dispatcher::new(Arc::new(engine), data.join("daemon.sock"), "admin".into()).unwrap()
}

fn user(id: &str, role: Role) -> AuthContext {
    AuthContext::remote_principal(id.to_owned(), role, None)
}

async fn rpc(
    d: &Dispatcher,
    auth: &AuthContext,
    method: &str,
    p: Value,
) -> Result<Value, ProtocolError> {
    let r = d
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), method, p),
            Surface::Web,
            auth,
        )
        .await;
    if let Some(e) = r.error {
        return Err(e.data);
    }
    Ok(r.result.unwrap())
}

async fn admin(d: &Dispatcher, method: &str, p: Value) -> Value {
    rpc(d, &user("admin", Role::Admin), method, p)
        .await
        .map_err(|e| format!("{method} failed: {e:?}"))
        .unwrap()
}

fn init_git_repo(root: &Path) {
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
            .current_dir(root)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

fn write_workflow(repo_root: &Path, name: &str, yaml: &str) {
    std::fs::write(
        repo_root
            .join(".yunta/workflows")
            .join(format!("{name}.yaml")),
        yaml,
    )
    .unwrap();
}

async fn setup_repos_and_workspaces() -> (TempDir, Dispatcher, Value) {
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("person/workflows")).unwrap();
    for name in ["shop", "vault"] {
        let root = tmp.path().join(name);
        std::fs::create_dir_all(root.join(".yunta/workflows")).unwrap();
        std::fs::write(root.join(".yunta/config.yaml"), "version: 1\n").unwrap();
        write_workflow(
            &root,
            "ping",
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
        );
        if name == "vault" {
            write_workflow(
                &root,
                "check-order",
                r#"version: 1
inputs:
  request: {type: text, required: false}
  order-id: {type: text, required: true}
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
        }
        std::fs::write(root.join("README.md"), name).unwrap();
        init_git_repo(&root);
    }

    let d = open(&tmp);
    for name in ["shop", "vault"] {
        admin(
            &d,
            "project.add",
            json!({"name": name, "path": tmp.path().join(name)}),
        )
        .await;
    }

    admin(
        &d,
        "workspace.save",
        json!({"workspace": {
            "id": "checkout",
            "name": "Checkout",
            "projects": ["shop"],
            "members": [
                {"subject": "alice", "project": "shop", "access": "run"}
            ]
        }}),
    )
    .await;

    let bank = admin(
        &d,
        "workspace.save",
        json!({"workspace": {
            "id": "bank",
            "name": "Bank",
            "projects": ["vault"],
            "members": [
                {"subject": "pay", "project": "vault", "access": "approve"}
            ],
            "operations": [{
                "name": "ping",
                "project": "vault",
                "workflow": "ping",
                "consumers": ["checkout"]
            }]
        }}),
    )
    .await;

    (tmp, d, bank)
}

/// Publishing a workflow that requires `order-id` without declaring `order-id` in the
/// operation contract must fail at `workspace.save` and leave the saved catalog unchanged.
#[tokio::test]
async fn workspace_save_rejects_missing_required_workflow_input_and_preserves_catalog() {
    let (_tmp, d, bank) = setup_repos_and_workspaces().await;
    let before = admin(&d, "workspace.list", json!({})).await;

    let mut invalid_bank = bank.clone();
    invalid_bank["operations"] = json!([
        {
            "name": "ping",
            "project": "vault",
            "workflow": "ping",
            "consumers": ["checkout"]
        },
        {
            "name": "missing",
            "project": "vault",
            "workflow": "check-order",
            "consumers": ["checkout"],
            "inputs": [],
            "outputs": []
        }
    ]);

    let err = rpc(
        &d,
        &user("admin", Role::Admin),
        "workspace.save",
        json!({"workspace": invalid_bank}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Invalid);
    assert_eq!(err.rule.as_deref(), Some("operation_contract"));

    let after = admin(&d, "workspace.list", json!({})).await;
    assert_eq!(
        after, before,
        "rejected workspace.save must leave catalog unchanged"
    );

    let mut valid_bank = bank;
    valid_bank["operations"] = json!([
        {
            "name": "ping",
            "project": "vault",
            "workflow": "ping",
            "consumers": ["checkout"]
        },
        {
            "name": "reconcile",
            "project": "vault",
            "workflow": "check-order",
            "consumers": ["checkout"],
            "inputs": ["order-id"],
            "outputs": ["ledger-ref"]
        }
    ]);
    let saved = admin(&d, "workspace.save", json!({"workspace": valid_bank})).await;
    assert_eq!(saved["operations"].as_array().unwrap().len(), 2);

    let alice = user("alice", Role::Runner);
    let pay = user("pay", Role::Approver);
    let submitted = rpc(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "operation": "reconcile",
            "request": "Reconcile order ORD-42",
            "workflow": "",
            "inputs": {"order-id": "ORD-42"},
            "idempotency_key": "reconcile-42"
        }),
    )
    .await
    .unwrap();
    let accepted = rpc(
        &d,
        &pay,
        "work.respond",
        json!({"id": submitted["id"], "action": "accept"}),
    )
    .await
    .unwrap();
    assert_eq!(accepted["status"], "running");
    assert!(accepted["run_id"].as_str().is_some());
}

/// Operations whose workflows rely on automatic request mapping, defaults, or optional exposed
/// inputs must save and run cleanly without falsely demanding omitted optional inputs.
#[tokio::test]
async fn operation_contract_honors_request_mapping_defaults_and_optional_exposed_inputs() {
    let (tmp, d, bank) = setup_repos_and_workspaces().await;
    let vault = tmp.path().join("vault");
    write_workflow(
        &vault,
        "auto-and-optional",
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

    let mut updated_bank = bank;
    updated_bank["operations"] = json!([
        {
            "name": "auto-only",
            "project": "vault",
            "workflow": "auto-and-optional",
            "consumers": ["checkout"],
            "inputs": [],
            "outputs": ["summary-out"]
        },
        {
            "name": "with-optionals",
            "project": "vault",
            "workflow": "auto-and-optional",
            "consumers": ["checkout"],
            "inputs": ["retries", "note"],
            "outputs": ["summary-out"]
        }
    ]);
    admin(&d, "workspace.save", json!({"workspace": updated_bank})).await;

    let alice = user("alice", Role::Runner);
    let pay = user("pay", Role::Approver);

    let item1 = rpc(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "operation": "auto-only",
            "request": "Run automatic check",
            "workflow": "",
            "idempotency_key": "auto-1"
        }),
    )
    .await
    .unwrap();
    let accepted1 = rpc(
        &d,
        &pay,
        "work.respond",
        json!({"id": item1["id"], "action": "accept"}),
    )
    .await
    .unwrap();
    assert_eq!(accepted1["status"], "running");

    let item2 = rpc(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "operation": "with-optionals",
            "request": "Run with defaults",
            "workflow": "",
            "idempotency_key": "opt-omit"
        }),
    )
    .await
    .unwrap();
    let accepted2 = rpc(
        &d,
        &pay,
        "work.respond",
        json!({"id": item2["id"], "action": "accept"}),
    )
    .await
    .unwrap();
    assert_eq!(accepted2["status"], "running");

    let item3 = rpc(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "operation": "with-optionals",
            "request": "Run with custom retries",
            "workflow": "",
            "inputs": {"retries": "5", "note": "expedite"},
            "idempotency_key": "opt-valid"
        }),
    )
    .await
    .unwrap();
    let accepted3 = rpc(
        &d,
        &pay,
        "work.respond",
        json!({"id": item3["id"], "action": "accept"}),
    )
    .await
    .unwrap();
    assert_eq!(accepted3["status"], "running");

    let bad_err = rpc(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "operation": "with-optionals",
            "request": "Bad retries",
            "workflow": "",
            "inputs": {"retries": "not-an-int"},
            "idempotency_key": "opt-invalid"
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(bad_err.code, ErrorCode::Invalid);
    assert_eq!(bad_err.rule.as_deref(), Some("operation_contract"));
}

/// `workspace.save` must reject undeclared inputs, non-scalar inputs/outputs, invalid defaults,
/// unpublishable required document inputs, and personal-only workflows without altering the catalog.
#[tokio::test]
async fn workspace_save_rejects_unsupported_contracts_and_personal_workflows() {
    let (tmp, d, bank) = setup_repos_and_workspaces().await;
    let vault = tmp.path().join("vault");

    write_workflow(
        &vault,
        "doc-input",
        r#"version: 1
inputs:
  request: {type: text, required: false}
  review: {type: bool, default: false}
  spec-doc: {type: spec, required: false}
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#,
    );
    write_workflow(
        &vault,
        "required-doc-input",
        r#"version: 1
inputs:
  request: {type: text, required: false}
  review: {type: bool, default: false}
  spec-doc: {type: spec, required: true}
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#,
    );
    write_workflow(
        &vault,
        "paths-output",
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
    write_workflow(
        &vault,
        "bad-default",
        r#"version: 1
inputs:
  request: {type: text, required: false}
  review: {type: bool, default: false}
  retries: {type: int, default: not-an-int}
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#,
    );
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

    let before = admin(&d, "workspace.list", json!({})).await;

    let cases = [
        (
            "unknown-input",
            json!({
                "name": "bad-in",
                "project": "vault",
                "workflow": "ping",
                "consumers": ["checkout"],
                "inputs": ["ghost-input"]
            }),
            "operation_contract",
        ),
        (
            "unknown-output",
            json!({
                "name": "bad-out",
                "project": "vault",
                "workflow": "ping",
                "consumers": ["checkout"],
                "outputs": ["ghost-output"]
            }),
            "operation_contract",
        ),
        (
            "exposed-document-input",
            json!({
                "name": "bad-doc-in",
                "project": "vault",
                "workflow": "doc-input",
                "consumers": ["checkout"],
                "inputs": ["spec-doc"]
            }),
            "operation_contract",
        ),
        (
            "required-document-input",
            json!({
                "name": "bad-req-doc",
                "project": "vault",
                "workflow": "required-doc-input",
                "consumers": ["checkout"],
                "inputs": []
            }),
            "operation_contract",
        ),
        (
            "non-scalar-paths-output",
            json!({
                "name": "bad-paths-out",
                "project": "vault",
                "workflow": "paths-output",
                "consumers": ["checkout"],
                "outputs": ["changed-files"]
            }),
            "operation_contract",
        ),
        (
            "invalid-default",
            json!({
                "name": "bad-default-op",
                "project": "vault",
                "workflow": "bad-default",
                "consumers": ["checkout"],
                "inputs": []
            }),
            "operation_contract",
        ),
        (
            "personal-only-workflow",
            json!({
                "name": "personal-op",
                "project": "vault",
                "workflow": "personal-only",
                "consumers": ["checkout"]
            }),
            "operation_workflow",
        ),
    ];

    for (label, op, expected_rule) in cases {
        let mut candidate = bank.clone();
        candidate["operations"] = json!([op]);
        let err = rpc(
            &d,
            &user("admin", Role::Admin),
            "workspace.save",
            json!({"workspace": candidate}),
        )
        .await
        .expect_err(&format!("case `{label}` must be rejected"));
        assert_eq!(err.code, ErrorCode::Invalid, "case `{label}`");
        assert_eq!(
            err.rule.as_deref(),
            Some(expected_rule),
            "case `{label}` error: {err:?}"
        );
    }

    let after = admin(&d, "workspace.list", json!({})).await;
    assert_eq!(after, before);
}

/// When an owner workflow drifts after `workspace.save` to require a new unexposed input,
/// both `work.submit` and `initiative.check` must reject the invocation without leaking
/// private input, workflow, project, or owner workspace names to the consumer.
#[tokio::test]
async fn workflow_drift_rejects_submit_and_initiative_check_without_leaking_private_names() {
    let (tmp, d, mut bank) = setup_repos_and_workspaces().await;
    bank["operations"] = json!([{
        "name": "reconcile",
        "project": "vault",
        "workflow": "check-order",
        "consumers": ["checkout"],
        "inputs": ["order-id"],
        "outputs": ["ledger-ref"]
    }]);
    admin(&d, "workspace.save", json!({"workspace": bank})).await;

    write_workflow(
        &tmp.path().join("vault"),
        "check-order",
        r#"version: 1
inputs:
  request: {type: text, required: false}
  order-id: {type: text, required: true}
  secret-vault-token: {type: text, required: true}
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

    let alice = user("alice", Role::Runner);

    let submit_err = rpc(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "operation": "reconcile",
            "request": "Reconcile order ORD-42",
            "workflow": "",
            "inputs": {"order-id": "ORD-42"},
            "idempotency_key": "drift-submit"
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(submit_err.code, ErrorCode::Invalid);
    assert_eq!(submit_err.rule.as_deref(), Some("operation_contract"));
    let submit_text = format!("{submit_err:?}");
    for secret in ["secret-vault-token", "check-order", "vault", "bank"] {
        assert!(
            !submit_text.contains(secret),
            "work.submit error leaked `{secret}`: {submit_text}"
        );
    }

    let chk = rpc(
        &d,
        &alice,
        "initiative.check",
        json!({
            "workspace": "checkout",
            "spec": {
                "id": "drift-init",
                "description": "Check drifted operation",
                "stages": [{
                    "id": "pay",
                    "project_id": "shop",
                    "operation": "reconcile",
                    "inputs": {"order-id": "ORD-42"}
                }]
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(chk["ok"], false, "drifted operation must fail check: {chk}");
    let chk_text = chk.to_string();
    for secret in ["secret-vault-token", "check-order", "vault", "bank"] {
        assert!(
            !chk_text.contains(secret),
            "initiative.check leaked `{secret}`: {chk_text}"
        );
    }
}

/// Direct `work.submit` and rendered initiative dispatch must reject placeholder-looking strings
/// for typed scalar inputs while allowing the exact spelling on literal text inputs and keeping
/// valid stage templates working across `initiative.check`, `initiative.define`, and
/// `initiative.resume`.
#[tokio::test]
async fn typed_inputs_reject_placeholder_strings_on_concrete_invocations_and_keep_valid_templates()
{
    let (tmp, d, mut bank) = setup_repos_and_workspaces().await;
    write_workflow(
        &tmp.path().join("vault"),
        "emit-placeholder",
        r#"version: 1
inputs:
  request: {type: text, required: false}
  review: {type: bool, default: false}
outputs:
  flag: "'${stages.other.outputs.flag}'"
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#,
    );
    bank["operations"] = json!([
        {
            "name": "reconcile",
            "project": "vault",
            "workflow": "check-order",
            "consumers": ["checkout"],
            "inputs": ["order-id", "review"],
            "outputs": ["ledger-ref"]
        },
        {
            "name": "emit-placeholder",
            "project": "vault",
            "workflow": "emit-placeholder",
            "consumers": ["checkout"],
            "inputs": [],
            "outputs": ["flag"]
        }
    ]);
    admin(&d, "workspace.save", json!({"workspace": bank})).await;

    let alice = user("alice", Role::Runner);
    let pay = user("pay", Role::Approver);
    let placeholder = "${stages.prep.outputs.flag}";

    let err = rpc(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "operation": "reconcile",
            "request": "Direct placeholder bool",
            "workflow": "",
            "inputs": {"order-id": "ORD-1", "review": placeholder},
            "idempotency_key": "direct-bad-bool"
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Invalid);
    assert_eq!(err.rule.as_deref(), Some("operation_contract"));
    let listed = rpc(&d, &alice, "work.list", json!({"workspace": "checkout"}))
        .await
        .unwrap();
    assert!(
        listed["items"].as_array().unwrap().is_empty(),
        "rejected direct submit must not persist a work item: {listed}"
    );

    let submitted = rpc(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "operation": "reconcile",
            "request": "Direct literal placeholder text",
            "workflow": "",
            "inputs": {"order-id": placeholder, "review": "false"},
            "idempotency_key": "direct-literal-text"
        }),
    )
    .await
    .unwrap();
    let accepted = rpc(
        &d,
        &pay,
        "work.respond",
        json!({"id": submitted["id"], "action": "accept"}),
    )
    .await
    .unwrap();
    let run_id = accepted["run_id"].as_str().unwrap().to_string();
    let run = rpc(&d, &pay, "run.get", json!({"run_id": run_id}))
        .await
        .unwrap();
    let decision_id = run["decisions"][0]["id"].as_str().unwrap().to_string();
    rpc(
        &d,
        &pay,
        "decision.resolve",
        json!({"run_id": run_id, "decision_id": decision_id, "option": "approve-run"}),
    )
    .await
    .unwrap();
    let detail = rpc(&d, &alice, "work.list", json!({"target": submitted["id"]}))
        .await
        .unwrap();
    assert_eq!(detail["items"][0]["status"], "finished");
    assert_eq!(
        detail["items"][0]["outputs"],
        json!({"ledger-ref": placeholder})
    );

    let bad_plan = json!({
        "id": "bad-literal-plan",
        "description": "Reject non-template invalid bool",
        "stages": [{
            "id": "verify",
            "project_id": "shop",
            "operation": "reconcile",
            "inputs": {"order-id": "ORD-2", "review": "not-a-bool"}
        }]
    });
    let bad_chk = rpc(
        &d,
        &alice,
        "initiative.check",
        json!({"workspace": "checkout", "spec": bad_plan}),
    )
    .await
    .unwrap();
    assert_eq!(bad_chk["ok"], false, "non-template invalid bool must fail");
    assert!(rpc(
        &d,
        &alice,
        "initiative.define",
        json!({"workspace": "checkout", "spec": bad_plan}),
    )
    .await
    .is_err());

    let valid_plan = json!({
        "id": "typed-template-ok",
        "description": "Valid typed template flow",
        "stages": [
            {
                "id": "prep",
                "project_id": "shop",
                "operation": "reconcile",
                "inputs": {"order-id": "false", "review": "false"}
            },
            {
                "id": "verify",
                "project_id": "shop",
                "operation": "reconcile",
                "after": ["prep"],
                "inputs": {
                    "order-id": "ORD-3",
                    "review": "${stages.prep.outputs.ledger-ref}"
                }
            }
        ]
    });
    let valid_chk = rpc(
        &d,
        &alice,
        "initiative.check",
        json!({"workspace": "checkout", "spec": valid_plan}),
    )
    .await
    .unwrap();
    assert_eq!(
        valid_chk["ok"], true,
        "valid typed template failed: {valid_chk}"
    );
    rpc(
        &d,
        &alice,
        "initiative.define",
        json!({"workspace": "checkout", "spec": valid_plan}),
    )
    .await
    .unwrap();
    rpc(
        &d,
        &alice,
        "initiative.start",
        json!({"id": "typed-template-ok", "workspace": "checkout"}),
    )
    .await
    .unwrap();
    d.tick_initiatives().await;

    let view = rpc(
        &d,
        &alice,
        "initiative.get",
        json!({"id": "typed-template-ok"}),
    )
    .await
    .unwrap();
    let prep_handoff = view["stages"][0]["work_item_id"]
        .as_str()
        .unwrap()
        .to_string();
    let prep_accepted = rpc(
        &d,
        &pay,
        "work.respond",
        json!({"id": prep_handoff, "action": "accept"}),
    )
    .await
    .unwrap();
    let prep_run_id = prep_accepted["run_id"].as_str().unwrap().to_string();
    let prep_run = rpc(&d, &pay, "run.get", json!({"run_id": prep_run_id}))
        .await
        .unwrap();
    let prep_dec = prep_run["decisions"][0]["id"].as_str().unwrap().to_string();
    rpc(
        &d,
        &pay,
        "decision.resolve",
        json!({"run_id": prep_run_id, "decision_id": prep_dec, "option": "approve-run"}),
    )
    .await
    .unwrap();
    d.tick_initiatives().await;

    let after_prep = rpc(
        &d,
        &alice,
        "initiative.get",
        json!({"id": "typed-template-ok"}),
    )
    .await
    .unwrap();
    let verify_handoff_1 = after_prep["stages"][1]["work_item_id"]
        .as_str()
        .expect("rendered bool `false` must dispatch verify stage")
        .to_string();

    rpc(
        &d,
        &pay,
        "work.respond",
        json!({"id": verify_handoff_1, "action": "decline"}),
    )
    .await
    .unwrap();
    let resumed = rpc(
        &d,
        &alice,
        "initiative.resume",
        json!({"id": "typed-template-ok"}),
    )
    .await
    .unwrap();
    assert_eq!(resumed["state"], "running");
    assert_eq!(resumed["stages"][1]["attempt"], 2);
    assert!(resumed["stages"][1]["work_item_id"].as_str().is_some());

    let bad_render_plan = json!({
        "id": "typed-template-bad-render",
        "description": "Upstream emits placeholder-looking text into bool input",
        "stages": [
            {
                "id": "prep",
                "project_id": "shop",
                "operation": "emit-placeholder",
                "inputs": {}
            },
            {
                "id": "verify",
                "project_id": "shop",
                "operation": "reconcile",
                "after": ["prep"],
                "inputs": {
                    "order-id": "ORD-4",
                    "review": "${stages.prep.outputs.flag}"
                }
            }
        ]
    });
    rpc(
        &d,
        &alice,
        "initiative.define",
        json!({"workspace": "checkout", "spec": bad_render_plan}),
    )
    .await
    .unwrap();
    rpc(
        &d,
        &alice,
        "initiative.start",
        json!({"id": "typed-template-bad-render", "workspace": "checkout"}),
    )
    .await
    .unwrap();
    d.tick_initiatives().await;

    let bad_view = rpc(
        &d,
        &alice,
        "initiative.get",
        json!({"id": "typed-template-bad-render"}),
    )
    .await
    .unwrap();
    let bad_prep_handoff = bad_view["stages"][0]["work_item_id"]
        .as_str()
        .unwrap()
        .to_string();
    let bad_prep_accepted = rpc(
        &d,
        &pay,
        "work.respond",
        json!({"id": bad_prep_handoff, "action": "accept"}),
    )
    .await
    .unwrap();
    let bad_prep_run_id = bad_prep_accepted["run_id"].as_str().unwrap().to_string();
    let bad_prep_run = rpc(&d, &pay, "run.get", json!({"run_id": bad_prep_run_id}))
        .await
        .unwrap();
    let bad_prep_dec = bad_prep_run["decisions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    rpc(
        &d,
        &pay,
        "decision.resolve",
        json!({"run_id": bad_prep_run_id, "decision_id": bad_prep_dec, "option": "approve-run"}),
    )
    .await
    .unwrap();
    d.tick_initiatives().await;

    let after_bad_render = rpc(
        &d,
        &alice,
        "initiative.get",
        json!({"id": "typed-template-bad-render"}),
    )
    .await
    .unwrap();
    assert_eq!(after_bad_render["stages"][0]["status"], "succeeded");
    assert!(
        after_bad_render["stages"][1]["work_item_id"].is_null(),
        "rendered placeholder-looking string for bool input must not dispatch handoff: {after_bad_render}"
    );
}
