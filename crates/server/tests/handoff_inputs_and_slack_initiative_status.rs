//! Regression tests for owner-only operation input projections, accept-time contract
//! revalidation, and scoped minimal Slack status for initiative-backed work items.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use serde_json::{json, Value};
use std::sync::Arc;
use tempfile::TempDir;
use yunta_domain::{event::Surface, id::Timestamp};
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::{
    error::ErrorCode,
    methods::Role,
    rpc::{RpcId, RpcRequest},
};
use yunta_server::{auth::AuthContext, dispatch::Dispatcher};

/// Deterministic test clock epoch (milliseconds since Unix epoch).
const TEST_CLOCK_MS: i64 = 1_760_000_000_000;

fn open(tmp: &TempDir) -> Dispatcher {
    let data = tmp.path().join("data");
    let engine = Engine::open(
        tmp.path().join("shop"),
        tmp.path().join("person"),
        data.clone(),
        Arc::new(InMemoryForge::new()),
        Arc::new(|| Timestamp::from_millis(TEST_CLOCK_MS)),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    Dispatcher::new(Arc::new(engine), data.join("daemon.sock"), "admin".into()).unwrap()
}

fn user(id: &str, role: Role) -> AuthContext {
    AuthContext::remote_principal(id.to_owned(), role, None)
}

fn scoped_user(id: &str, role: Role, project: &str) -> AuthContext {
    AuthContext::remote_principal(id.to_owned(), role, Some(project.to_owned()))
}

async fn rpc(
    d: &Dispatcher,
    auth: &AuthContext,
    method: &str,
    p: Value,
) -> Result<Value, (ErrorCode, Option<String>, String)> {
    let r = d
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), method, p),
            Surface::Web,
            auth,
        )
        .await;
    if let Some(e) = r.error {
        return Err((e.data.code, e.data.rule, e.message));
    }
    Ok(r.result.unwrap())
}

async fn rpc_ok(d: &Dispatcher, auth: &AuthContext, method: &str, p: Value) -> Value {
    rpc(d, auth, method, p).await.unwrap()
}

async fn admin(d: &Dispatcher, method: &str, p: Value) -> Value {
    rpc_ok(d, &user("admin", Role::Admin), method, p).await
}

async fn setup_fixture() -> (TempDir, Dispatcher, Value, Value) {
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("person")).unwrap();
    for name in ["shop", "mobile", "vault"] {
        let root = tmp.path().join(name);
        std::fs::create_dir_all(root.join(".yunta/workflows")).unwrap();
        std::fs::write(root.join(".yunta/config.yaml"), "version: 1\n").unwrap();
        std::fs::write(
            root.join(".yunta/workflows/review.yaml"),
            r#"version: 1
inputs:
  request: {type: text, required: false}
  review: {type: bool, default: false}
outputs:
  order-code: "'ORD-RENDERED-77'"
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#,
        )
        .unwrap();
        if name == "vault" {
            std::fs::write(
                root.join(".yunta/workflows/check-order.yaml"),
                r#"version: 1
inputs:
  request: {type: text, required: false}
  review: {type: bool, default: false}
  order-id: {type: text, required: true}
  internal-note: {type: text, default: top-secret-vault-value}
outputs:
  ledger-ref: inputs.order-id
  internal-secret: inputs.internal-note
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#,
            )
            .unwrap();
            std::fs::write(
                root.join(".yunta/workflows/check-order-gated.yaml"),
                r#"version: 1
inputs:
  request: {type: text, required: true}
  order-id: {type: text, required: true}
  internal-note: {type: text, default: top-secret-gated-default}
outputs:
  ledger-ref: inputs.order-id
nodes:
  approve:
    kind: gate
    ask: always
    options: [{id: approve, label: Approve}]
"#,
            )
            .unwrap();
        }
        std::fs::write(root.join("README.md"), name).unwrap();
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
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(status.status.success());
        }
    }
    let d = open(&tmp);
    for name in ["shop", "mobile", "vault"] {
        admin(
            &d,
            "project.add",
            json!({"name": name, "path": tmp.path().join(name)}),
        )
        .await;
    }
    let checkout = admin(
        &d,
        "workspace.save",
        json!({"workspace": {
            "id": "checkout",
            "name": "Checkout",
            "projects": ["shop", "mobile"],
            "channels": [
                {"team_id": "T1", "channel_id": "C1", "project": "shop"},
                {"team_id": "T1", "channel_id": "C2", "project": "shop"}
            ],
            "members": [
                {"subject": "alice", "slack_user_id": "U_ALICE", "project": "shop", "access": "run"},
                {"subject": "alice", "slack_user_id": "U_ALICE", "project": "mobile", "access": "run"},
                {"subject": "bob", "slack_user_id": "U_BOB", "project": "shop", "access": "run"},
                {"subject": "bob", "slack_user_id": "U_BOB", "project": "mobile", "access": "run"}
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
                {"subject": "pay", "project": "vault", "access": "approve"},
                {"subject": "pay2", "project": "vault", "access": "approve"},
                {"subject": "alice", "project": "vault", "access": "approve"},
                {"subject": "vault-reader", "project": "vault", "access": "read"},
                {"subject": "vault-runner", "project": "vault", "access": "run"}
            ],
            "operations": [
                {
                    "name": "reconcile",
                    "project": "vault",
                    "workflow": "check-order",
                    "consumers": ["checkout"],
                    "inputs": ["order-id"],
                    "outputs": ["ledger-ref"]
                },
                {
                    "name": "reconcile-gated",
                    "project": "vault",
                    "workflow": "check-order-gated",
                    "consumers": ["checkout"],
                    "inputs": ["order-id", "request"],
                    "outputs": ["ledger-ref"]
                }
            ]
        }}),
    )
    .await;
    (tmp, d, checkout, bank)
}

#[tokio::test]
async fn owner_sees_validated_operation_inputs_in_work_list_and_external_decision_only() {
    let (_tmp, d, _, mut bank) = setup_fixture().await;
    let alice_runner = user("alice", Role::Runner);
    let alice_approver = user("alice", Role::Approver);
    let pay = user("pay", Role::Approver);
    let vault_reader = user("vault-reader", Role::Viewer);
    let vault_runner = user("vault-runner", Role::Runner);
    let bob = user("bob", Role::Approver);
    let relay = user("slack-bridge", Role::BridgeRelay);

    let mismatch = rpc(
        &d,
        &alice_runner,
        "work.submit",
        json!({
            "workspace": "checkout",
            "operation": "reconcile",
            "request": "Visible request",
            "workflow": "",
            "inputs": {"order-id": "ORD-42", "request": "Silent override"},
            "idempotency_key": "override-attempt"
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(mismatch.0, ErrorCode::Invalid);
    assert_eq!(mismatch.1.as_deref(), Some("operation_contract"));

    let gated_mismatch = rpc(
        &d,
        &alice_runner,
        "work.submit",
        json!({
            "workspace": "checkout",
            "operation": "reconcile-gated",
            "request": "Visible gated request",
            "workflow": "",
            "inputs": {"order-id": "ORD-GATED", "request": "Sneaky override"},
            "idempotency_key": "gated-override"
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(gated_mismatch.0, ErrorCode::Invalid);

    let submitted = rpc_ok(
        &d,
        &alice_runner,
        "work.submit",
        json!({
            "workspace": "checkout",
            "operation": "reconcile-gated",
            "request": "Audit order ORD-42",
            "workflow": "",
            "inputs": {"order-id": "ORD-42"},
            "idempotency_key": "direct-op-inputs-1"
        }),
    )
    .await;
    let work_id = submitted["id"].as_str().unwrap().to_string();
    assert!(
        submitted.get("operation_inputs").is_none(),
        "requester must not see operation_inputs on submit: {submitted}"
    );

    let (_, raw_record) = d
        .engine()
        .store_arc()
        .workspace_head(&format!("item:{work_id}"))
        .unwrap()
        .unwrap();
    let stored_json: Value = serde_json::from_str(&raw_record).unwrap();
    assert!(
        stored_json["item"].get("operation_inputs").is_none(),
        "operation_inputs must be server-derived only, never persisted on item: {stored_json}"
    );

    let owner_summary = rpc_ok(&d, &pay, "work.list", json!({})).await;
    let summary_item = owner_summary["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == work_id)
        .unwrap();
    assert_eq!(
        summary_item["operation_inputs"],
        json!({"order-id": "ORD-42", "request": "Audit order ORD-42"})
    );
    assert!(!summary_item
        .to_string()
        .contains("top-secret-gated-default"));

    let owner_detail = rpc_ok(&d, &pay, "work.list", json!({"target": work_id})).await;
    assert_eq!(
        owner_detail["items"][0]["operation_inputs"],
        json!({"order-id": "ORD-42", "request": "Audit order ORD-42"})
    );
    assert!(!owner_detail
        .to_string()
        .contains("top-secret-gated-default"));

    for actor in [&alice_runner, &alice_approver] {
        let list = rpc_ok(&d, actor, "work.list", json!({})).await;
        assert!(list["items"][0].get("operation_inputs").is_none());
        let detail = rpc_ok(&d, actor, "work.list", json!({"target": work_id})).await;
        assert!(detail["items"][0].get("operation_inputs").is_none());
    }

    for actor in [&vault_reader, &vault_runner, &bob] {
        assert_eq!(
            rpc_ok(&d, actor, "work.list", json!({})).await["items"],
            json!([])
        );
        assert_eq!(
            rpc_ok(&d, actor, "work.list", json!({"target": work_id})).await["items"],
            json!([])
        );
    }

    let slack_status = rpc_ok(
        &d,
        &relay,
        "work.list",
        json!({
            "target": work_id,
            "slack": {"team_id": "T1", "channel_id": "C1", "user_id": "U_ALICE", "trigger_id": "t-1"}
        }),
    )
    .await;
    assert_eq!(slack_status["items"], json!([]));

    let accepted = rpc_ok(
        &d,
        &pay,
        "work.respond",
        json!({"id": work_id, "action": "accept"}),
    )
    .await;
    let owner_run_id = accepted["run_id"].as_str().unwrap().to_string();

    let run_view = rpc_ok(&d, &pay, "run.get", json!({"run_id": owner_run_id})).await;
    assert_eq!(run_view["status"], "waiting");
    assert!(run_view.get("operation_inputs").is_none());
    assert!(
        !run_view.to_string().contains("ORD-42") || run_view["request"] == "Audit order ORD-42"
    );
    let ext_decision_id = run_view["decisions"][0]["id"].as_str().unwrap().to_string();

    let owner_dec = rpc_ok(
        &d,
        &pay,
        "decision.get",
        json!({"run_id": owner_run_id, "decision_id": ext_decision_id}),
    )
    .await;
    assert_eq!(
        owner_dec["operation_inputs"],
        json!({"order-id": "ORD-42", "request": "Audit order ORD-42"})
    );
    assert!(!owner_dec.to_string().contains("top-secret-gated-default"));
    assert_eq!(menu_entry(&owner_dec, "approve-run")["offered"], true);
    assert!(menu_entry(&owner_dec, "approve-run")["not_offered_reason"].is_null());
    assert_eq!(menu_entry(&owner_dec, "close")["offered"], true);
    // One starts the run, the other ends it before anything starts.
    let starts = |option: &str| menu_entry(&owner_dec, option)["next_nodes"].clone();
    assert!(!starts("approve-run").as_array().unwrap().is_empty());
    assert_eq!(starts("close"), json!([]));

    for actor in [&alice_approver, &vault_reader, &vault_runner] {
        let dec = rpc_ok(
            &d,
            actor,
            "decision.get",
            json!({"run_id": owner_run_id, "decision_id": ext_decision_id}),
        )
        .await;
        assert!(
            dec.get("operation_inputs").is_none(),
            "non-approver or requester leaked operation_inputs on decision.get: {dec}"
        );
        let approve = menu_entry(&dec, "approve-run");
        assert_eq!(
            approve["offered"], false,
            "approve-run must not be offered to unauthorized actor: {dec}"
        );
        assert!(
            approve["not_offered_reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty()),
            "unavailable approve-run must include a reason: {dec}"
        );
        assert_eq!(menu_entry(&dec, "close")["offered"], true);
    }

    let self_approve_err = rpc(
        &d,
        &alice_approver,
        "decision.resolve",
        json!({"run_id": owner_run_id, "decision_id": ext_decision_id, "option": "approve-run"}),
    )
    .await
    .unwrap_err();
    assert_eq!(self_approve_err.0, ErrorCode::Forbidden);
    assert_eq!(
        self_approve_err.1.as_deref(),
        Some("operation_approval_forbidden")
    );
    assert_eq!(
        rpc_ok(&d, &pay, "run.get", json!({"run_id": owner_run_id})).await["status"],
        "waiting"
    );

    assert_eq!(
        rpc(
            &d,
            &bob,
            "decision.get",
            json!({"run_id": owner_run_id, "decision_id": ext_decision_id})
        )
        .await
        .unwrap_err()
        .0,
        ErrorCode::Forbidden
    );
    assert_eq!(
        rpc(
            &d,
            &scoped_user("pay", Role::Approver, "shop"),
            "decision.get",
            json!({"run_id": owner_run_id, "decision_id": ext_decision_id})
        )
        .await
        .unwrap_err()
        .0,
        ErrorCode::Forbidden
    );

    rpc_ok(
        &d,
        &pay,
        "decision.resolve",
        json!({"run_id": owner_run_id, "decision_id": ext_decision_id, "option": "approve-run"}),
    )
    .await;
    let after_approve = rpc_ok(&d, &pay, "run.get", json!({"run_id": owner_run_id})).await;
    let workflow_gate_id = after_approve["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|dec| dec["open"] == true)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let workflow_dec = rpc_ok(
        &d,
        &pay,
        "decision.get",
        json!({"run_id": owner_run_id, "decision_id": workflow_gate_id}),
    )
    .await;
    assert!(workflow_dec.get("operation_inputs").is_none());

    bank["operations"] = json!([]);
    admin(&d, "workspace.save", json!({"workspace": bank})).await;
    let dec_after_revoke = rpc_ok(
        &d,
        &pay,
        "decision.get",
        json!({"run_id": owner_run_id, "decision_id": ext_decision_id}),
    )
    .await;
    assert!(dec_after_revoke.get("operation_inputs").is_none());
}

#[tokio::test]
async fn rendered_initiative_operation_inputs_appear_for_owner_before_accept_and_approve_run() {
    let (_tmp, d, _, _) = setup_fixture().await;
    let alice = user("alice", Role::Runner);
    let pay = user("pay", Role::Approver);
    let vault_reader = user("vault-reader", Role::Viewer);

    let spec = json!({
        "id": "rendered-op-inputs",
        "description": "Render upstream stage output into downstream operation input",
        "stages": [
            {
                "id": "pay-first",
                "project_id": "shop",
                "operation": "reconcile",
                "inputs": {
                    "order-id": "ORD-77",
                    "request": "First reconcile"
                }
            },
            {
                "id": "pay-second",
                "project_id": "shop",
                "operation": "reconcile",
                "after": ["pay-first"],
                "on_upstream_no_changes": "continue",
                "inputs": {
                    "order-id": "FOLLOWUP-${stages.pay-first.outputs.ledger-ref}",
                    "request": "Reconcile rendered order ${stages.pay-first.outputs.ledger-ref}"
                }
            }
        ]
    });
    rpc_ok(
        &d,
        &alice,
        "initiative.define",
        json!({"spec": spec, "workspace": "checkout"}),
    )
    .await;
    rpc_ok(
        &d,
        &alice,
        "initiative.start",
        json!({"id": "rendered-op-inputs", "workspace": "checkout"}),
    )
    .await;

    let init_first = rpc_ok(
        &d,
        &alice,
        "initiative.get",
        json!({"id": "rendered-op-inputs"}),
    )
    .await;
    let first_handoff_id = init_first["stages"][0]["work_item_id"]
        .as_str()
        .unwrap()
        .to_string();
    let first_accepted = rpc_ok(
        &d,
        &pay,
        "work.respond",
        json!({"id": first_handoff_id, "action": "accept"}),
    )
    .await;
    let first_run_id = first_accepted["run_id"].as_str().unwrap().to_string();
    let first_run = rpc_ok(&d, &pay, "run.get", json!({"run_id": first_run_id})).await;
    let first_dec_id = first_run["decisions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    rpc_ok(
        &d,
        &pay,
        "decision.resolve",
        json!({"run_id": first_run_id, "decision_id": first_dec_id, "option": "approve-run"}),
    )
    .await;
    d.tick_initiatives().await;

    let init = rpc_ok(
        &d,
        &alice,
        "initiative.get",
        json!({"id": "rendered-op-inputs"}),
    )
    .await;
    let handoff_id = init["stages"][1]["work_item_id"]
        .as_str()
        .unwrap()
        .to_string();

    let summary = rpc_ok(&d, &pay, "work.list", json!({})).await;
    let item = summary["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == handoff_id)
        .unwrap();
    assert_eq!(
        item["operation_inputs"],
        json!({"order-id": "FOLLOWUP-ORD-77"})
    );
    assert!(!item.to_string().contains("${stages."));
    assert!(!item.to_string().contains("top-secret-vault-value"));

    let detail = rpc_ok(&d, &pay, "work.list", json!({"target": handoff_id})).await;
    assert_eq!(
        detail["items"][0]["operation_inputs"],
        json!({"order-id": "FOLLOWUP-ORD-77"})
    );

    let req_detail = rpc_ok(&d, &alice, "work.list", json!({"target": handoff_id})).await;
    assert!(req_detail["items"][0].get("operation_inputs").is_none());

    let accepted = rpc_ok(
        &d,
        &pay,
        "work.respond",
        json!({"id": handoff_id, "action": "accept"}),
    )
    .await;
    let owner_run_id = accepted["run_id"].as_str().unwrap().to_string();
    let owner_run = rpc_ok(&d, &pay, "run.get", json!({"run_id": owner_run_id})).await;
    let decision_id = owner_run["decisions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let dec = rpc_ok(
        &d,
        &pay,
        "decision.get",
        json!({"run_id": owner_run_id, "decision_id": decision_id}),
    )
    .await;
    assert_eq!(
        dec["operation_inputs"],
        json!({"order-id": "FOLLOWUP-ORD-77"})
    );
    assert!(!dec.to_string().contains("top-secret-vault-value"));

    let reader_dec = rpc_ok(
        &d,
        &vault_reader,
        "decision.get",
        json!({"run_id": owner_run_id, "decision_id": decision_id}),
    )
    .await;
    assert!(reader_dec.get("operation_inputs").is_none());
}

#[tokio::test]
async fn accept_revalidates_live_contract_before_reserving_responder_or_starting_run() {
    let (tmp, d, _, _) = setup_fixture().await;
    let alice = user("alice", Role::Runner);
    let pay = user("pay", Role::Approver);
    let pay2 = user("pay2", Role::Approver);

    let submitted = rpc_ok(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "operation": "reconcile",
            "request": "Reconcile order ORD-TEXT",
            "workflow": "",
            "inputs": {"order-id": "ORD-TEXT"},
            "idempotency_key": "revalidate-accept-1"
        }),
    )
    .await;
    let work_id = submitted["id"].as_str().unwrap().to_string();

    let wf_path = tmp.path().join("vault/.yunta/workflows/check-order.yaml");
    let original_wf = std::fs::read_to_string(&wf_path).unwrap();
    std::fs::write(
        &wf_path,
        r#"version: 1
inputs:
  request: {type: text, required: false}
  order-id: {type: int, required: true}
outputs:
  ledger-ref: inputs.order-id
nodes:
  approve:
    kind: gate
    when: false
    ask: always
    options: [{id: approve, label: Approve}]
"#,
    )
    .unwrap();

    let err = rpc(
        &d,
        &pay,
        "work.respond",
        json!({"id": work_id, "action": "accept"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.0, ErrorCode::Invalid);
    assert_eq!(err.1.as_deref(), Some("operation_contract"));

    assert_eq!(
        admin(&d, "run.list", json!({"all": true})).await["items"],
        json!([])
    );
    let (_, raw_record) = d
        .engine()
        .store_arc()
        .workspace_head(&format!("item:{work_id}"))
        .unwrap()
        .unwrap();
    let stored: Value = serde_json::from_str(&raw_record).unwrap();
    assert!(
        stored["handoff"]["responder"].is_null(),
        "failed accept must not reserve responder: {stored}"
    );
    let pay2_view = rpc_ok(&d, &pay2, "work.list", json!({"target": work_id})).await;
    assert_eq!(pay2_view["items"][0]["status"], "requested");
    assert_eq!(pay2_view["items"][0]["can_respond"], true);

    std::fs::write(&wf_path, original_wf).unwrap();
    let accepted = rpc_ok(
        &d,
        &pay2,
        "work.respond",
        json!({"id": work_id, "action": "accept"}),
    )
    .await;
    assert!(accepted["run_id"].is_string());
    assert_eq!(accepted["status"], "running");
}

#[tokio::test]
async fn slack_status_survives_initiative_continuation_and_restart_with_strict_isolation() {
    let (tmp, d, mut checkout, _) = setup_fixture().await;
    let relay = user("slack-bridge", Role::BridgeRelay);
    let alice = user("alice", Role::Runner);

    let origin_thread = "1700000001.000100";
    let slack_in_thread = json!({
        "team_id": "T1",
        "channel_id": "C1",
        "user_id": "U_ALICE",
        "trigger_id": "trig-submit",
        "thread_ts": origin_thread
    });

    let submitted = rpc_ok(
        &d,
        &relay,
        "work.submit",
        json!({
            "workflow": "review",
            "request": "Audit checkout order flow",
            "idempotency_key": "slack-init-1",
            "slack": slack_in_thread
        }),
    )
    .await;
    let work_id = submitted["id"].as_str().unwrap().to_string();
    assert_eq!(submitted["status"], "ready");
    assert_eq!(submitted["project"], "shop");

    let init_spec = json!({
        "id": "checkout-review",
        "description": "Cross-repo checkout review",
        "stages": [
            {"id": "shop-stage", "project_id": "shop", "workflow": "review"},
            {
                "id": "pay-stage",
                "project_id": "shop",
                "operation": "reconcile",
                "after": ["shop-stage"],
                "on_upstream_no_changes": "continue",
                "inputs": {"order-id": "ORD-SLACK-9", "request": "Reconcile order"}
            },
            {
                "id": "mobile-stage",
                "project_id": "mobile",
                "workflow": "review",
                "after": ["pay-stage"],
                "on_upstream_no_changes": "continue"
            }
        ]
    });
    rpc_ok(
        &d,
        &alice,
        "initiative.define",
        json!({"spec": init_spec, "workspace": "checkout"}),
    )
    .await;
    let started = rpc_ok(
        &d,
        &alice,
        "initiative.start",
        json!({"id": "checkout-review", "workspace": "checkout", "work_item": work_id}),
    )
    .await;
    let stage_run_id = started["stages"][0]["run_id"].as_str().unwrap().to_string();

    let non_slack_spec = json!({
        "id": "web-only-init",
        "description": "Direct web initiative",
        "stages": [{"id": "s1", "project_id": "shop", "workflow": "review"}]
    });
    rpc_ok(
        &d,
        &alice,
        "initiative.define",
        json!({"spec": non_slack_spec, "workspace": "checkout"}),
    )
    .await;
    rpc_ok(
        &d,
        &alice,
        "initiative.start",
        json!({"id": "web-only-init", "workspace": "checkout"}),
    )
    .await;
    let non_slack_work_id = rpc_ok(&d, &alice, "work.list", json!({"target": "web-only-init"}))
        .await["items"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    drop(d);
    let d = open(&tmp);

    let assert_minimal_slack_status = |page: &Value| {
        let items = page["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "expected 1 Slack status item: {page}");
        let item = &items[0];
        assert_eq!(item["id"], work_id);
        assert_eq!(item["workspace"], "checkout");
        assert_eq!(item["project"], "shop");
        assert_eq!(item["workflow"], "review");
        assert_eq!(item["status"], "running");
        assert_eq!(item["can_respond"], false);
        assert!(item.get("history").is_none());
        assert!(item.get("runs").is_none());
        assert!(item.get("explanation").is_none());
        assert!(item.get("outputs").is_none());
        assert!(item.get("operation_inputs").is_none());
        let raw = page.to_string();
        for private in [
            "vault",
            "bank",
            "check-order",
            "ORD-SLACK-9",
            "mobile-stage",
            "shop-stage",
            "pay-stage",
            stage_run_id.as_str(),
        ] {
            assert!(
                !raw.contains(private),
                "Slack status leaked private datum `{private}`: {raw}"
            );
        }
    };

    let by_target = rpc_ok(
        &d,
        &relay,
        "work.list",
        json!({
            "target": work_id,
            "slack": {"team_id": "T1", "channel_id": "C1", "user_id": "U_ALICE", "trigger_id": "t-target"}
        }),
    )
    .await;
    assert_minimal_slack_status(&by_target);

    let by_target_thread = rpc_ok(
        &d,
        &relay,
        "work.list",
        json!({
            "target": work_id,
            "slack": {
                "team_id": "T1",
                "channel_id": "C1",
                "user_id": "U_ALICE",
                "trigger_id": "t-target-thread",
                "thread_ts": origin_thread
            }
        }),
    )
    .await;
    assert_minimal_slack_status(&by_target_thread);

    let by_thread = rpc_ok(
        &d,
        &relay,
        "work.list",
        json!({
            "slack": {
                "team_id": "T1",
                "channel_id": "C1",
                "user_id": "U_ALICE",
                "trigger_id": "t-thread",
                "thread_ts": origin_thread
            }
        }),
    )
    .await;
    assert_minimal_slack_status(&by_thread);

    for refusal_params in [
        json!({
            "target": work_id,
            "slack": {"team_id": "T1", "channel_id": "C1", "user_id": "U_ALICE", "trigger_id": "t-r1", "thread_ts": "1700000099.999999"}
        }),
        json!({
            "slack": {"team_id": "T1", "channel_id": "C1", "user_id": "U_ALICE", "trigger_id": "t-r2", "thread_ts": "1700000099.999999"}
        }),
        json!({
            "slack": {"team_id": "T1", "channel_id": "C1", "user_id": "U_ALICE", "trigger_id": "t-r3"}
        }),
        json!({
            "target": work_id,
            "slack": {"team_id": "T1", "channel_id": "C1", "user_id": "U_BOB", "trigger_id": "t-r4", "thread_ts": origin_thread}
        }),
        json!({
            "target": work_id,
            "slack": {"team_id": "T1", "channel_id": "C2", "user_id": "U_ALICE", "trigger_id": "t-r5"}
        }),
        json!({
            "target": "checkout-review",
            "slack": {"team_id": "T1", "channel_id": "C1", "user_id": "U_ALICE", "trigger_id": "t-r6"}
        }),
        json!({
            "target": stage_run_id,
            "slack": {"team_id": "T1", "channel_id": "C1", "user_id": "U_ALICE", "trigger_id": "t-r7"}
        }),
        json!({
            "target": non_slack_work_id,
            "slack": {"team_id": "T1", "channel_id": "C1", "user_id": "U_ALICE", "trigger_id": "t-r8"}
        }),
    ] {
        assert_eq!(
            rpc_ok(&d, &relay, "work.list", refusal_params.clone()).await["items"],
            json!([]),
            "expected empty Slack status for {refusal_params}"
        );
    }

    assert_eq!(
        rpc(
            &d,
            &relay,
            "work.list",
            json!({
                "target": work_id,
                "slack": {"team_id": "T_OTHER", "channel_id": "C1", "user_id": "U_ALICE", "trigger_id": "t-team"}
            })
        )
        .await
        .unwrap_err()
        .0,
        ErrorCode::Forbidden
    );

    let shop_scoped_relay = scoped_user("slack-bridge", Role::BridgeRelay, "shop");
    assert_eq!(
        rpc_ok(
            &d,
            &shop_scoped_relay,
            "work.list",
            json!({
                "target": work_id,
                "slack": {"team_id": "T1", "channel_id": "C1", "user_id": "U_ALICE", "trigger_id": "t-scope"}
            })
        )
        .await["items"],
        json!([])
    );

    for action in ["start", "accept", "decline"] {
        assert_eq!(
            rpc(
                &d,
                &relay,
                "work.respond",
                json!({
                    "id": work_id,
                    "action": action,
                    "slack": {"team_id": "T1", "channel_id": "C1", "user_id": "U_ALICE", "trigger_id": "t-act"}
                })
            )
            .await
            .unwrap_err()
            .0,
            ErrorCode::Forbidden
        );
    }

    checkout["members"]
        .as_array_mut()
        .unwrap()
        .retain(|m| !(m["subject"] == "alice" && m["project"] == "mobile"));
    admin(&d, "workspace.save", json!({"workspace": checkout})).await;

    assert_eq!(
        rpc_ok(
            &d,
            &relay,
            "work.list",
            json!({
                "target": work_id,
                "slack": {"team_id": "T1", "channel_id": "C1", "user_id": "U_ALICE", "trigger_id": "t-revoked"}
            })
        )
        .await["items"],
        json!([])
    );
    assert_eq!(
        rpc_ok(
            &d,
            &relay,
            "work.list",
            json!({
                "slack": {"team_id": "T1", "channel_id": "C1", "user_id": "U_ALICE", "trigger_id": "t-revoked-th", "thread_ts": origin_thread}
            })
        )
        .await["items"],
        json!([])
    );
}

fn menu_entry<'a>(dec: &'a Value, option: &str) -> &'a Value {
    dec["menu"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["option"] == option)
        .unwrap()
}

#[tokio::test]
async fn untrusted_entry_approval_blocks_revoked_and_unauthorized_handoffs_while_preserving_close_and_non_handoffs(
) {
    let (_tmp, d, _, mut bank) = setup_fixture().await;
    let alice = user("alice", Role::Runner);
    let alice_approver = user("alice", Role::Approver);
    let pay = user("pay", Role::Approver);
    let admin_user = user("admin", Role::Admin);
    let relay = user("slack-bridge", Role::BridgeRelay);

    let submitted = rpc_ok(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "operation": "reconcile-gated",
            "request": "Audit before revoke",
            "workflow": "",
            "inputs": {"order-id": "ORD-REV-1"},
            "idempotency_key": "revoke-before-approve-1"
        }),
    )
    .await;
    let work_id = submitted["id"].as_str().unwrap().to_string();
    let accepted = rpc_ok(
        &d,
        &pay,
        "work.respond",
        json!({"id": work_id, "action": "accept"}),
    )
    .await;
    let owner_run_id = accepted["run_id"].as_str().unwrap().to_string();
    let run_before = rpc_ok(&d, &pay, "run.get", json!({"run_id": owner_run_id})).await;
    assert_eq!(run_before["status"], "waiting");
    let ext_decision_id = run_before["decisions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let dec_before = rpc_ok(
        &d,
        &pay,
        "decision.get",
        json!({"run_id": owner_run_id, "decision_id": ext_decision_id}),
    )
    .await;
    assert_eq!(
        dec_before["operation_inputs"],
        json!({"order-id": "ORD-REV-1", "request": "Audit before revoke"})
    );
    assert_eq!(menu_entry(&dec_before, "approve-run")["offered"], true);
    assert_eq!(menu_entry(&dec_before, "close")["offered"], true);

    bank["operations"]
        .as_array_mut()
        .unwrap()
        .retain(|op| op["name"] != "reconcile-gated");
    bank = admin(&d, "workspace.save", json!({"workspace": bank})).await;

    let dec_after = rpc_ok(
        &d,
        &pay,
        "decision.get",
        json!({"run_id": owner_run_id, "decision_id": ext_decision_id}),
    )
    .await;
    assert!(dec_after.get("operation_inputs").is_none());
    assert!(!dec_after.to_string().contains("ORD-REV-1"));
    assert_eq!(menu_entry(&dec_after, "approve-run")["offered"], false);
    assert!(menu_entry(&dec_after, "approve-run")["not_offered_reason"]
        .as_str()
        .is_some_and(|reason| !reason.is_empty()));
    assert_eq!(menu_entry(&dec_after, "close")["offered"], true);

    for actor in [&pay, &admin_user, &alice_approver] {
        let err = rpc(
            &d,
            actor,
            "decision.resolve",
            json!({"run_id": owner_run_id, "decision_id": ext_decision_id, "option": "approve-run"}),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, ErrorCode::Forbidden);
        assert_eq!(err.1.as_deref(), Some("operation_approval_forbidden"));
    }
    assert_eq!(
        rpc_ok(&d, &pay, "run.get", json!({"run_id": owner_run_id})).await["status"],
        "waiting"
    );

    let closed = rpc_ok(
        &d,
        &pay,
        "decision.resolve",
        json!({"run_id": owner_run_id, "decision_id": ext_decision_id, "option": "close"}),
    )
    .await;
    assert_eq!(closed["run"]["status"], "closed");
    assert!(closed["run"]["outcome"].is_null());
    let closed_dec = rpc_ok(
        &d,
        &pay,
        "decision.get",
        json!({"run_id": owner_run_id, "decision_id": ext_decision_id}),
    )
    .await;
    assert_eq!(closed_dec["open"], false);
    assert_eq!(closed_dec["resolved_option"], "close");

    // Closing a live operation at `untrusted-entry` closes the run without running,
    // never exports declared outputs, and never authorizes follow-up work or downstream stages.
    let live_close_sub = rpc_ok(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "project": "shop",
            "workflow": "review",
            "operation": "reconcile",
            "request": "Close live direct handoff",
            "inputs": {"order-id": "ORD-CLOSE-DIRECT"},
            "idempotency_key": "live-close-direct-1"
        }),
    )
    .await;
    let live_close_id = live_close_sub["id"].as_str().unwrap().to_string();
    let live_close_acc = rpc_ok(
        &d,
        &pay,
        "work.respond",
        json!({"id": live_close_id, "action": "accept"}),
    )
    .await;
    let live_close_run_id = live_close_acc["run_id"].as_str().unwrap().to_string();
    let live_close_run = rpc_ok(&d, &pay, "run.get", json!({"run_id": live_close_run_id})).await;
    let live_close_dec_id = live_close_run["decisions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let live_closed = rpc_ok(
        &d,
        &pay,
        "decision.resolve",
        json!({"run_id": live_close_run_id, "decision_id": live_close_dec_id, "option": "close"}),
    )
    .await;
    assert_eq!(live_closed["run"]["status"], "closed");
    assert!(live_closed["run"]["outcome"].is_null());
    assert!(live_closed["run"]["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .all(|dec| dec["open"] == false));

    let req_after_close = rpc_ok(&d, &alice, "work.list", json!({"target": live_close_id})).await;
    assert_eq!(req_after_close["items"][0]["status"], "closed");
    assert_eq!(req_after_close["items"][0]["can_respond"], false);
    assert!(
        req_after_close["items"][0].get("outputs").is_none()
            || req_after_close["items"][0]["outputs"] == json!({})
    );
    let close_history_kinds: Vec<&str> = req_after_close["items"][0]["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|ev| ev["kind"].as_str())
        .collect();
    assert!(
        close_history_kinds.contains(&"operation_failed"),
        "closed direct handoff must record operation_failed: {close_history_kinds:?}"
    );
    assert!(
        !close_history_kinds.contains(&"operation_succeeded"),
        "closed direct handoff must never record operation_succeeded: {close_history_kinds:?}"
    );
    assert!(!req_after_close.to_string().contains("ORD-CLOSE-DIRECT"));
    assert_eq!(
        rpc(
            &d,
            &alice,
            "work.respond",
            json!({"id": live_close_id, "action": "start"}),
        )
        .await
        .unwrap_err()
        .0,
        ErrorCode::Forbidden
    );

    let close_init_spec = json!({
        "id": "close-blocks-downstream",
        "description": "Closing untrusted entry fails stage without running downstream",
        "stages": [
            {
                "id": "pay-op",
                "project_id": "shop",
                "operation": "reconcile",
                "inputs": {"order-id": "ORD-CLOSE-INIT"}
            },
            {
                "id": "mobile-follow",
                "project_id": "mobile",
                "workflow": "review",
                "after": ["pay-op"],
                "on_upstream_no_changes": "continue"
            }
        ]
    });
    rpc_ok(
        &d,
        &alice,
        "initiative.define",
        json!({"spec": close_init_spec, "workspace": "checkout"}),
    )
    .await;
    rpc_ok(
        &d,
        &alice,
        "initiative.start",
        json!({"id": "close-blocks-downstream", "workspace": "checkout"}),
    )
    .await;
    let init_before_close = rpc_ok(
        &d,
        &alice,
        "initiative.get",
        json!({"id": "close-blocks-downstream"}),
    )
    .await;
    let init_handoff_id = init_before_close["stages"][0]["work_item_id"]
        .as_str()
        .unwrap()
        .to_string();
    let init_acc = rpc_ok(
        &d,
        &pay,
        "work.respond",
        json!({"id": init_handoff_id, "action": "accept"}),
    )
    .await;
    let init_run_id = init_acc["run_id"].as_str().unwrap().to_string();
    let init_run = rpc_ok(&d, &pay, "run.get", json!({"run_id": init_run_id})).await;
    let init_dec_id = init_run["decisions"][0]["id"].as_str().unwrap().to_string();
    let init_closed = rpc_ok(
        &d,
        &pay,
        "decision.resolve",
        json!({"run_id": init_run_id, "decision_id": init_dec_id, "option": "close"}),
    )
    .await;
    assert_eq!(init_closed["run"]["status"], "closed");
    assert!(init_closed["run"]["outcome"].is_null());
    d.tick_initiatives().await;

    let init_after_close = rpc_ok(
        &d,
        &alice,
        "initiative.get",
        json!({"id": "close-blocks-downstream"}),
    )
    .await;
    assert_eq!(init_after_close["state"], "failed");
    assert_eq!(init_after_close["stages"][0]["status"], "failed");
    assert_eq!(init_after_close["stages"][0]["operation_status"], "closed");
    assert!(
        init_after_close["stages"][0].get("outputs").is_none()
            || init_after_close["stages"][0]["outputs"] == json!({})
    );
    assert!(!init_after_close.to_string().contains("ORD-CLOSE-INIT"));
    assert!(init_after_close["stages"][1]["run_id"].is_null());
    assert_eq!(init_after_close["stages"][1]["status"], "pending");

    bank["operations"].as_array_mut().unwrap().push(json!({
        "name": "ping",
        "project": "vault",
        "workflow": "review",
        "consumers": ["checkout"],
        "inputs": [],
        "outputs": []
    }));
    admin(&d, "workspace.save", json!({"workspace": bank})).await;

    let ping_sub = rpc_ok(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "operation": "ping",
            "request": "Run no-input ping",
            "workflow": "",
            "idempotency_key": "no-input-ping-1"
        }),
    )
    .await;
    let ping_acc = rpc_ok(
        &d,
        &pay,
        "work.respond",
        json!({"id": ping_sub["id"], "action": "accept"}),
    )
    .await;
    let ping_run_id = ping_acc["run_id"].as_str().unwrap().to_string();
    let ping_run = rpc_ok(&d, &pay, "run.get", json!({"run_id": ping_run_id})).await;
    let ping_dec_id = ping_run["decisions"][0]["id"].as_str().unwrap().to_string();

    let ping_owner_dec = rpc_ok(
        &d,
        &pay,
        "decision.get",
        json!({"run_id": ping_run_id, "decision_id": ping_dec_id}),
    )
    .await;
    assert!(ping_owner_dec.get("operation_inputs").is_none());
    assert_eq!(menu_entry(&ping_owner_dec, "approve-run")["offered"], true);

    let ping_req_dec = rpc_ok(
        &d,
        &alice_approver,
        "decision.get",
        json!({"run_id": ping_run_id, "decision_id": ping_dec_id}),
    )
    .await;
    assert_eq!(menu_entry(&ping_req_dec, "approve-run")["offered"], false);
    assert_eq!(
        rpc(
            &d,
            &alice_approver,
            "decision.resolve",
            json!({"run_id": ping_run_id, "decision_id": ping_dec_id, "option": "approve-run"}),
        )
        .await
        .unwrap_err()
        .1
        .as_deref(),
        Some("operation_approval_forbidden")
    );

    let ping_finished = rpc_ok(
        &d,
        &pay,
        "decision.resolve",
        json!({"run_id": ping_run_id, "decision_id": ping_dec_id, "option": "approve-run"}),
    )
    .await;
    assert_eq!(ping_finished["run"]["status"], "finished");

    let slack_sub = rpc_ok(
        &d,
        &relay,
        "work.submit",
        json!({
            "workflow": "review",
            "request": "Ordinary Slack work item",
            "idempotency_key": "ordinary-slack-1",
            "slack": {"team_id": "T1", "channel_id": "C1", "user_id": "U_ALICE", "trigger_id": "t-ord"}
        }),
    )
    .await;
    let slack_started = rpc_ok(
        &d,
        &alice,
        "work.respond",
        json!({"id": slack_sub["id"], "action": "start"}),
    )
    .await;
    let slack_run_id = slack_started["run_id"].as_str().unwrap().to_string();
    let slack_run = rpc_ok(&d, &admin_user, "run.get", json!({"run_id": slack_run_id})).await;
    assert_eq!(slack_run["status"], "waiting");
    let slack_dec_id = slack_run["decisions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let slack_dec = rpc_ok(
        &d,
        &admin_user,
        "decision.get",
        json!({"run_id": slack_run_id, "decision_id": slack_dec_id}),
    )
    .await;
    assert!(slack_dec.get("operation_inputs").is_none());
    assert_eq!(menu_entry(&slack_dec, "approve-run")["offered"], true);
    let slack_finished = rpc_ok(
        &d,
        &admin_user,
        "decision.resolve",
        json!({"run_id": slack_run_id, "decision_id": slack_dec_id, "option": "approve-run"}),
    )
    .await;
    assert_eq!(slack_finished["run"]["status"], "finished");
}

#[tokio::test]
async fn workflow_gate_named_untrusted_entry_with_close_option_is_not_treated_as_synthetic_entry_gate(
) {
    let (tmp, d, _, mut bank) = setup_fixture().await;
    let alice = user("alice", Role::Runner);
    let alice_approver = user("alice", Role::Approver);
    let pay = user("pay", Role::Approver);

    std::fs::write(
        tmp.path()
            .join("vault/.yunta/workflows/colliding-gate.yaml"),
        r#"version: 1
inputs:
  request: {type: text, required: false}
  order-id: {type: text, required: true}
outputs:
  ledger-ref: inputs.order-id
nodes:
  untrusted-entry:
    kind: gate
    ask: always
    options:
      - {id: approve-run, label: Approve}
      - {id: close, label: Close}
"#,
    )
    .unwrap();
    bank["operations"].as_array_mut().unwrap().push(json!({
        "name": "colliding",
        "project": "vault",
        "workflow": "colliding-gate",
        "consumers": ["checkout"],
        "inputs": ["order-id"],
        "outputs": ["ledger-ref"]
    }));
    bank = admin(&d, "workspace.save", json!({"workspace": bank})).await;

    let sub = rpc_ok(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "operation": "colliding",
            "request": "Run colliding workflow gate",
            "workflow": "",
            "inputs": {"order-id": "ORD-COLLIDE-1"},
            "idempotency_key": "collide-1"
        }),
    )
    .await;
    let acc = rpc_ok(
        &d,
        &pay,
        "work.respond",
        json!({"id": sub["id"], "action": "accept"}),
    )
    .await;
    let run_id = acc["run_id"].as_str().unwrap().to_string();
    let run_before = rpc_ok(&d, &pay, "run.get", json!({"run_id": run_id})).await;
    let synthetic_dec_id = run_before["decisions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Approve the real synthetic entry gate first.
    rpc_ok(
        &d,
        &pay,
        "decision.resolve",
        json!({"run_id": run_id, "decision_id": synthetic_dec_id, "option": "approve-run"}),
    )
    .await;

    // Now the workflow opens its own real gate literally named `untrusted-entry`.
    let run_mid = rpc_ok(&d, &pay, "run.get", json!({"run_id": run_id})).await;
    let wf_dec_id = run_mid["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|dec| dec["open"] == true)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(wf_dec_id, synthetic_dec_id);

    // Even after revoking the operation, the real workflow gate is not projected or gated
    // as the synthetic entry gate.
    bank["operations"]
        .as_array_mut()
        .unwrap()
        .retain(|op| op["name"] != "colliding");
    admin(&d, "workspace.save", json!({"workspace": bank})).await;

    let owner_wf_dec = rpc_ok(
        &d,
        &pay,
        "decision.get",
        json!({"run_id": run_id, "decision_id": wf_dec_id}),
    )
    .await;
    assert!(owner_wf_dec.get("operation_inputs").is_none());
    assert_eq!(menu_entry(&owner_wf_dec, "approve-run")["offered"], true);

    let req_wf_dec = rpc_ok(
        &d,
        &alice_approver,
        "decision.get",
        json!({"run_id": run_id, "decision_id": wf_dec_id}),
    )
    .await;
    assert!(req_wf_dec.get("operation_inputs").is_none());
    assert_eq!(menu_entry(&req_wf_dec, "approve-run")["offered"], true);

    // Choosing `close` on the workflow-defined gate resolves normally rather than closing the run.
    let finished = rpc_ok(
        &d,
        &pay,
        "decision.resolve",
        json!({"run_id": run_id, "decision_id": wf_dec_id, "option": "close"}),
    )
    .await;
    assert_eq!(finished["run"]["status"], "finished");
}
