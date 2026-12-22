//! Verifies that authorized operation inputs reach the owner workflow as literal
//! values even when they match reserved ingestion routing expressions, while
//! routing rules still evaluate those expressions against the work item envelope.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::sync::Arc;

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_domain::event::{EventBody, Surface};
use yunta_domain::id::{RunId, Timestamp};
use yunta_domain::ingestion::{
    ContentTrust, WorkItemEnvelope, WorkItemPayload, WorkItemPriority, WorkItemSource,
    WorkItemTarget, WorkItemTriggerActor,
};
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{IngestionSubmitParams, IngestionSubmitResult, Role};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;

fn open_dispatcher(tmp: &TempDir) -> Dispatcher {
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

async fn rpc_ok(d: &Dispatcher, auth: &AuthContext, method: &str, params: Value) -> Value {
    let reply = d
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), method, params),
            Surface::Web,
            auth,
        )
        .await;
    assert!(reply.error.is_none(), "{method} failed: {:?}", reply.error);
    reply.result.unwrap()
}

fn init_git_repo(root: &std::path::Path) {
    for args in [
        &["init", "-b", "main"][..],
        &["add", "."][..],
        &[
            "-c",
            "user.email=test@yunta.invalid",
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
        assert!(out.status.success(), "git {args:?} failed");
    }
}

async fn setup_operation_fixture() -> (TempDir, Dispatcher) {
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("person")).unwrap();
    for name in ["shop", "vault"] {
        let root = tmp.path().join(name);
        std::fs::create_dir_all(root.join(".yunta/workflows")).unwrap();
        std::fs::write(root.join(".yunta/config.yaml"), "version: 1\n").unwrap();
        std::fs::write(root.join("README.md"), name).unwrap();
        if name == "vault" {
            std::fs::write(
                root.join(".yunta/workflows/check-order.yaml"),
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
            )
            .unwrap();
        }
        init_git_repo(&root);
    }
    let d = open_dispatcher(&tmp);
    let admin = user("admin", Role::Admin);
    for name in ["shop", "vault"] {
        rpc_ok(
            &d,
            &admin,
            "project.add",
            json!({"name": name, "path": tmp.path().join(name)}),
        )
        .await;
    }
    rpc_ok(
        &d,
        &admin,
        "workspace.save",
        json!({
            "workspace": {
                "id": "checkout",
                "name": "Checkout",
                "projects": ["shop"],
                "members": [{"subject": "alice", "project": "shop", "access": "run"}]
            }
        }),
    )
    .await;
    rpc_ok(
        &d,
        &admin,
        "workspace.save",
        json!({
            "workspace": {
                "id": "payments",
                "name": "Payments",
                "projects": ["vault"],
                "members": [{"subject": "pay", "project": "vault", "access": "approve"}],
                "operations": [{
                    "name": "reconcile",
                    "project": "vault",
                    "workflow": "check-order",
                    "consumers": ["checkout"],
                    "inputs": ["order-id"],
                    "outputs": ["ledger-ref"]
                }]
            }
        }),
    )
    .await;
    (tmp, d)
}

/// Reached by: `crates/domain/src/ingestion.rs`, `crates/engine/src/engine.rs`, `crates/server/src/dispatch/work.rs`.
#[tokio::test]
async fn direct_operation_preserves_reserved_expression_strings_as_literal_inputs_and_outputs() {
    let (_tmp, d) = setup_operation_fixture().await;
    let alice = user("alice", Role::Runner);
    let owner = user("pay", Role::Approver);

    let cases = [
        ("ord-plain", "ORD-42"),
        ("ord-title", "payload.title"),
        ("ord-body", "payload.body_markdown"),
        ("ord-issue-type", "payload.issue_type"),
        ("ord-external-id", "external_id"),
        ("ord-fingerprint", "fingerprint"),
    ];

    for (key, literal_order_id) in cases {
        let submitted = rpc_ok(
            &d,
            &alice,
            "work.submit",
            json!({
                "workspace": "checkout",
                "operation": "reconcile",
                "request": "Check this order",
                "workflow": "",
                "inputs": {"order-id": literal_order_id},
                "idempotency_key": key
            }),
        )
        .await;
        let work_id = submitted["id"].as_str().unwrap().to_string();

        let owner_detail = rpc_ok(&d, &owner, "work.list", json!({"target": work_id})).await;
        assert_eq!(
            owner_detail["items"][0]["operation_inputs"],
            json!({"order-id": literal_order_id}),
            "owner review must show exact literal input for `{literal_order_id}`"
        );

        let accepted = rpc_ok(
            &d,
            &owner,
            "work.respond",
            json!({"id": work_id, "action": "accept"}),
        )
        .await;
        let owner_run_id = accepted["run_id"].as_str().unwrap().to_string();
        let owner_run = rpc_ok(&d, &owner, "run.get", json!({"run_id": owner_run_id})).await;
        let decision_id = owner_run["decisions"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let decision = rpc_ok(
            &d,
            &owner,
            "decision.get",
            json!({"run_id": owner_run_id, "decision_id": decision_id}),
        )
        .await;
        assert_eq!(
            decision["operation_inputs"],
            json!({"order-id": literal_order_id}),
            "owner approval decision must display exact literal input for `{literal_order_id}`"
        );

        let events = d
            .engine()
            .events_for_run(&RunId::parse(&owner_run_id).unwrap())
            .unwrap();
        let created_inputs = events
            .iter()
            .find_map(|ev| match &ev.body {
                EventBody::RunCreated { inputs, .. } => Some(inputs.clone()),
                _ => None,
            })
            .expect("run_created event");
        assert_eq!(
            created_inputs.get("order-id").map(String::as_str),
            Some(literal_order_id),
            "workflow must run with exact literal order-id `{literal_order_id}`"
        );
        assert_eq!(
            created_inputs.get("request").map(String::as_str),
            Some("Check this order"),
            "implicit request metadata must be preserved"
        );
        assert_eq!(
            created_inputs.get("work_item_id").map(String::as_str),
            Some(work_id.as_str()),
            "implicit work_item_id metadata must be preserved"
        );
        assert_eq!(
            created_inputs.get("work_item_source").map(String::as_str),
            Some("workspace"),
            "implicit work_item_source metadata must be preserved"
        );

        rpc_ok(
            &d,
            &owner,
            "decision.resolve",
            json!({"run_id": owner_run_id, "decision_id": decision_id, "option": "approve-run"}),
        )
        .await;

        let requester_detail = rpc_ok(&d, &alice, "work.list", json!({"target": work_id})).await;
        let item = &requester_detail["items"][0];
        assert_eq!(item["status"], "finished");
        assert_eq!(
            item["outputs"],
            json!({"ledger-ref": literal_order_id}),
            "public output must return exact literal order-id `{literal_order_id}`"
        );
    }
}

/// Reached by: `crates/domain/src/ingestion.rs`, `crates/engine/src/engine.rs`, `crates/server/src/dispatch.rs`.
#[tokio::test]
async fn ingestion_routing_rule_input_map_still_evaluates_envelope_expressions() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("shop");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(project.join("README.md"), "shop\n").unwrap();
    std::fs::write(
        project.join(".yunta/config.yaml"),
        r#"version: 1
server:
  ingestion:
    routing:
      - match:
          source: github
        project_id: default
        workflow: map-check
        input_map:
          mapped-title: payload.title
          mapped-body: payload.body_markdown
          mapped-type: payload.issue_type
          mapped-ext: external_id
          mapped-fp: fingerprint
          mapped-const: static-tag
"#,
    )
    .unwrap();
    std::fs::write(
        project.join(".yunta/workflows/map-check.yaml"),
        r#"version: 1
inputs:
  mapped-title: {type: text, required: true}
  mapped-body: {type: text, required: true}
  mapped-type: {type: text, required: true}
  mapped-ext: {type: text, required: true}
  mapped-fp: {type: text, required: true}
  mapped-const: {type: text, required: true}
nodes:
  gate-entry:
    kind: gate
    ask: always
    options: [{id: approve, label: Approve}]
"#,
    )
    .unwrap();
    init_git_repo(&project);

    let d = open_dispatcher(&tmp);
    let admin = user("admin", Role::Admin);
    let params = IngestionSubmitParams {
        envelope: WorkItemEnvelope {
            source: WorkItemSource::Github,
            external_id: "acme/shop#77".into(),
            fingerprint: WorkItemEnvelope::github_fingerprint("acme", "shop", 77),
            idempotency_key: "route-expr-77".into(),
            target: WorkItemTarget {
                workspace: None,
                work_item: None,
                project_id: "default".into(),
                workflow: String::new(),
                priority: WorkItemPriority::Normal,
            },
            trigger_actor: WorkItemTriggerActor {
                external_account_id: "octocat".into(),
            },
            content_trust: ContentTrust::Internal,
            payload: WorkItemPayload {
                title: "Fix checkout totals".into(),
                body_markdown: "Totals drift by one cent".into(),
                issue_type: Some("Bug".into()),
                labels: vec!["billing".into()],
                acceptance_criteria: Vec::new(),
                artifacts: Vec::new(),
            },
            callback: None,
        },
        cooldown_ms: None,
    };
    let res: IngestionSubmitResult = serde_json::from_value(
        rpc_ok(
            &d,
            &admin,
            "ingestion.submit",
            serde_json::to_value(&params).unwrap(),
        )
        .await,
    )
    .unwrap();
    let run_id = res.run_id.expect("run_id");
    let events = d.engine().events_for_run(&run_id).unwrap();
    let inputs = events
        .iter()
        .find_map(|ev| match &ev.body {
            EventBody::RunCreated { inputs, .. } => Some(inputs.clone()),
            _ => None,
        })
        .expect("run_created");
    assert_eq!(
        inputs.get("mapped-title").map(String::as_str),
        Some("Fix checkout totals")
    );
    assert_eq!(
        inputs.get("mapped-body").map(String::as_str),
        Some("Totals drift by one cent")
    );
    assert_eq!(inputs.get("mapped-type").map(String::as_str), Some("Bug"));
    assert_eq!(
        inputs.get("mapped-ext").map(String::as_str),
        Some("acme/shop#77")
    );
    assert_eq!(
        inputs.get("mapped-fp").map(String::as_str),
        Some("github:acme/shop#77")
    );
    assert_eq!(
        inputs.get("mapped-const").map(String::as_str),
        Some("static-tag")
    );
    assert_eq!(
        inputs.get("request").map(String::as_str),
        Some("Fix checkout totals\n\nTotals drift by one cent")
    );
}

/// Reached by: `crates/domain/src/ingestion.rs`, `crates/engine/src/engine.rs`.
#[tokio::test]
async fn resolved_ingestion_route_keeps_literal_and_expression_bindings_distinct() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("shop");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(project.join("README.md"), "shop\n").unwrap();
    std::fs::write(project.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    std::fs::write(
        project.join(".yunta/workflows/echo.yaml"),
        r#"version: 1
inputs:
  a-title: {type: text, required: true}
  b-body: {type: text, required: true}
  c-type: {type: text, required: true}
  d-ext: {type: text, required: true}
  e-fp: {type: text, required: true}
nodes:
  gate-entry:
    kind: gate
    ask: always
    options: [{id: approve, label: Approve}]
"#,
    )
    .unwrap();
    init_git_repo(&project);

    let d = open_dispatcher(&tmp);
    let engine = d.engine();
    let raw_bindings: std::collections::BTreeMap<String, String> = [
        ("a-title".into(), "payload.title".into()),
        ("b-body".into(), "payload.body_markdown".into()),
        ("c-type".into(), "payload.issue_type".into()),
        ("d-ext".into(), "external_id".into()),
        ("e-fp".into(), "fingerprint".into()),
    ]
    .into();

    let make_params = |suffix: &str| IngestionSubmitParams {
        envelope: WorkItemEnvelope {
            source: WorkItemSource::Workspace,
            external_id: format!("ext-{suffix}"),
            fingerprint: format!("fp-{suffix}"),
            idempotency_key: format!("key-{suffix}"),
            target: WorkItemTarget {
                workspace: None,
                work_item: None,
                project_id: "default".into(),
                workflow: "echo".into(),
                priority: WorkItemPriority::Normal,
            },
            trigger_actor: WorkItemTriggerActor::default(),
            content_trust: ContentTrust::Internal,
            payload: WorkItemPayload {
                title: "Check this order".into(),
                body_markdown: "Order body".into(),
                issue_type: Some("Order".into()),
                labels: Vec::new(),
                acceptance_criteria: Vec::new(),
                artifacts: Vec::new(),
            },
            callback: None,
        },
        cooldown_ms: None,
    };

    let (literal_res, _) = engine
        .ingest_work_item_with_resolved_route(
            &make_params("lit"),
            None,
            yunta_domain::event::Actor::engine(),
            None,
            Some(yunta_engine::engine::ResolvedIngestionRoute {
                project_id: "default".into(),
                workflow: "echo".into(),
                inputs: yunta_domain::ingestion::IngestionInputBindings::Literals(
                    raw_bindings.clone(),
                ),
            }),
            None,
            false,
        )
        .await
        .unwrap();
    let literal_inputs = engine
        .events_for_run(&literal_res.run_id.unwrap())
        .unwrap()
        .into_iter()
        .find_map(|ev| match ev.body {
            EventBody::RunCreated { inputs, .. } => Some(inputs),
            _ => None,
        })
        .expect("literal run_created");
    assert_eq!(
        literal_inputs.get("a-title").map(String::as_str),
        Some("payload.title")
    );
    assert_eq!(
        literal_inputs.get("b-body").map(String::as_str),
        Some("payload.body_markdown")
    );
    assert_eq!(
        literal_inputs.get("c-type").map(String::as_str),
        Some("payload.issue_type")
    );
    assert_eq!(
        literal_inputs.get("d-ext").map(String::as_str),
        Some("external_id")
    );
    assert_eq!(
        literal_inputs.get("e-fp").map(String::as_str),
        Some("fingerprint")
    );
    assert_eq!(
        literal_inputs.get("request").map(String::as_str),
        Some("Check this order\n\nOrder body")
    );

    let (expr_res, _) = engine
        .ingest_work_item_with_resolved_route(
            &make_params("expr"),
            None,
            yunta_domain::event::Actor::engine(),
            None,
            Some(yunta_engine::engine::ResolvedIngestionRoute {
                project_id: "default".into(),
                workflow: "echo".into(),
                inputs: yunta_domain::ingestion::IngestionInputBindings::Expressions(raw_bindings),
            }),
            None,
            false,
        )
        .await
        .unwrap();
    let expr_inputs = engine
        .events_for_run(&expr_res.run_id.unwrap())
        .unwrap()
        .into_iter()
        .find_map(|ev| match ev.body {
            EventBody::RunCreated { inputs, .. } => Some(inputs),
            _ => None,
        })
        .expect("expr run_created");
    assert_eq!(
        expr_inputs.get("a-title").map(String::as_str),
        Some("Check this order")
    );
    assert_eq!(
        expr_inputs.get("b-body").map(String::as_str),
        Some("Order body")
    );
    assert_eq!(expr_inputs.get("c-type").map(String::as_str), Some("Order"));
    assert_eq!(
        expr_inputs.get("d-ext").map(String::as_str),
        Some("ext-expr")
    );
    assert_eq!(expr_inputs.get("e-fp").map(String::as_str), Some("fp-expr"));
}
