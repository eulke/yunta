//! Contract tests for durable work item history, audience-separated detail projection,
//! continuity into initiatives, and published operations as first-class Initiative DAG stages.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use serde_json::{json, Value};
use std::sync::Arc;
use tempfile::TempDir;
use yunta_domain::{
    event::{
        Actor, CriterionJudgment, CriterionPhase, CriterionVerdict, EventBody, RunOutcome,
        RunStatus, Surface,
    },
    id::{Digest, NodePath, RunId, StepId, Timestamp},
    merge_queue::TrackedPrRecord,
};
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::{
    error::ErrorCode,
    methods::Role,
    rpc::{RpcId, RpcRequest},
};
use yunta_server::{auth::AuthContext, dispatch::Dispatcher};
use yunta_testkit::parity::until;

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

async fn rpc(
    d: &Dispatcher,
    auth: &AuthContext,
    method: &str,
    p: Value,
) -> Result<Value, ErrorCode> {
    let r = d
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), method, p),
            Surface::Web,
            auth,
        )
        .await;
    if let Some(e) = r.error {
        eprintln!("{method} {:?}", e.data);
        return Err(e.data.code);
    }
    Ok(r.result.unwrap())
}

async fn admin(d: &Dispatcher, method: &str, p: Value) -> Value {
    rpc(d, &user("admin", Role::Admin), method, p)
        .await
        .unwrap()
}

/// Waits until the runs the daemon drives by itself have ended or wait for a person.
async fn runs_settle(d: &Dispatcher) {
    until("every run settling", || {
        let runs = d.engine().list_runs().unwrap();
        runs.iter().all(|run| run.status != RunStatus::Running)
    })
    .await;
}

async fn fixture() -> (TempDir, Dispatcher, Value, Value) {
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
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#,
        )
        .unwrap();
        if name == "shop" {
            std::fs::write(
                root.join(".yunta/workflows/investigate.yaml"),
                r#"version: 1
inputs:
  request: {type: text, required: false}
nodes:
  approve:
    kind: gate
    ask: always
    options: [{id: approve, label: Approve}]
"#,
            )
            .unwrap();
        }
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
            "members": [
                {"subject": "alice", "project": "shop", "access": "run"},
                {"subject": "group:web", "project": "mobile", "access": "run"},
                {"subject": "bob", "project": "shop", "access": "read"}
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
                "name": "reconcile",
                "project": "vault",
                "workflow": "check-order",
                "consumers": ["checkout"],
                "inputs": ["order-id"],
                "outputs": ["ledger-ref"]
            }]
        }}),
    )
    .await;
    (tmp, d, checkout, bank)
}

fn recorded_commit(sha: &str) -> EventBody {
    EventBody::CommitRecorded {
        sha: sha.into(),
        node: NodePath::parse("approve").unwrap(),
        task: None,
        step: StepId::example(),
    }
}

/// A green check covers its commit only. A later failure, a skipped check or a
/// different commit changes the verdict while earlier judgments stay in history.
/// Reached by: `crates/server/src/dispatch/initiative_ops.rs`, `crates/engine/src/projection.rs`.
#[tokio::test]
async fn work_verification_follows_the_last_check_on_the_current_commit() {
    let (_tmp, d, _, _) = fixture().await;
    let alice = user("alice", Role::Runner);
    let run = rpc(
        &d,
        &alice,
        "run.start",
        json!({
            "workspace":"checkout", "project":"shop", "workflow":"investigate"
        }),
    )
    .await
    .unwrap();
    let id = RunId::parse(run["id"].as_str().unwrap()).unwrap();
    let head = run["head_commit"].as_str().unwrap();
    assert!(!head.is_empty());
    let check = |verdict| EventBody::DeliveryJudged {
        step: StepId::example(),
        commit: head.into(),
        delivery_point: "delivery".into(),
        results: vec![CriterionJudgment {
            name: "tests".into(),
            verdict,
            output: None,
            duration_ms: 10,
            reused: false,
            phase: CriterionPhase::Delivered,
            red_on_base: false,
        }],
        includes_enclosing_invariants: true,
    };
    for (event, expected) in [
        (check(CriterionVerdict::Green), json!(true)),
        (check(CriterionVerdict::Red { exit_code: 2 }), json!(false)),
        (
            check(CriterionVerdict::Skipped {
                reason: "No changes".into(),
            }),
            Value::Null,
        ),
        (check(CriterionVerdict::Green), json!(true)),
        (recorded_commit("different"), Value::Null),
    ] {
        d.engine()
            .store_arc()
            .append_next_batch(
                &id,
                Timestamp::from_millis(TEST_CLOCK_MS + 10),
                vec![(Actor::engine(), event)],
            )
            .unwrap();
        let page = rpc(&d, &alice, "work.list", json!({"target":run["id"]}))
            .await
            .unwrap();
        let item = &page["items"][0];
        assert_eq!(item["runs"][0]["verified"], expected);
    }
    let page = rpc(&d, &alice, "work.list", json!({"target":run["id"]}))
        .await
        .unwrap();
    let history = page["items"][0]["history"].as_array().unwrap();
    let judgments = history
        .iter()
        .filter(|event| event["kind"] == "delivery_verified")
        .collect::<Vec<_>>();
    assert_eq!(judgments.len(), 4);
    assert!(judgments[0]["summary"].as_str().unwrap().contains(head));
    assert!(judgments[2]["summary"]
        .as_str()
        .unwrap()
        .contains("No checks"));
}

#[tokio::test]
async fn work_detail_history_runs_continuity_and_deliveries_survive_restart() {
    let (tmp, d, _, _) = fixture().await;
    let mut alice = user("alice", Role::Runner);
    alice.groups.push("web".into());

    // 1. Submit work item needing selection, select `shop`, start initial investigation run.
    let submitted = rpc(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "request": "Investigate checkout latency",
            "workflow": "review",
            "idempotency_key": "hist-1"
        }),
    )
    .await
    .unwrap();
    let work_id = submitted["id"].as_str().unwrap().to_string();
    assert_eq!(submitted["status"], "needs_selection");

    rpc(
        &d,
        &alice,
        "work.respond",
        json!({"id": work_id, "action": "select", "project": "shop"}),
    )
    .await
    .unwrap();
    let started = rpc(
        &d,
        &alice,
        "work.respond",
        json!({"id": work_id, "action": "start"}),
    )
    .await
    .unwrap();
    let primary_run_id = started["run_id"].as_str().unwrap().to_string();

    // Also verify delivery/PR/receipt projection on a run with explicit delivery + PR + receipt events.
    let gated = rpc(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "project": "shop",
            "request": "Deliver checkout patch",
            "workflow": "investigate",
            "idempotency_key": "hist-deliver-1"
        }),
    )
    .await
    .unwrap();
    let gated_work_id = gated["id"].as_str().unwrap().to_string();
    let gated_started = rpc(
        &d,
        &alice,
        "work.respond",
        json!({"id": gated_work_id, "action": "start"}),
    )
    .await
    .unwrap();
    let delivered_run_id = gated_started["run_id"].as_str().unwrap().to_string();
    let rid = RunId::parse(&delivered_run_id).unwrap();
    let receipt = Digest::of_bytes(b"delivery-receipt-1");
    d.engine()
        .store_arc()
        .append_next_batch(
            &rid,
            Timestamp::from_millis(TEST_CLOCK_MS + 10),
            vec![
                (Actor::engine(), recorded_commit("abc123")),
                (
                    Actor::engine(),
                    EventBody::DeliveryJudged {
                        step: StepId::example(),
                        commit: "abc123".into(),
                        delivery_point: "delivery".into(),
                        results: vec![CriterionJudgment {
                            name: "tests".into(),
                            verdict: CriterionVerdict::Green,
                            output: None,
                            duration_ms: 10,
                            reused: false,
                            phase: CriterionPhase::Delivered,
                            red_on_base: false,
                        }],
                        includes_enclosing_invariants: true,
                    },
                ),
                (
                    Actor::engine(),
                    EventBody::PullRequestOpened {
                        number: 77,
                        url: "https://forge.example/shop/pull/77".into(),
                        receipt: receipt.clone(),
                        head_branch: "yunta/fix".into(),
                        base_branch: "main".into(),
                    },
                ),
                (
                    Actor::engine(),
                    EventBody::RunFinished {
                        outcome: RunOutcome::Delivered,
                        receipt,
                    },
                ),
            ],
        )
        .unwrap();
    d.engine()
        .store_arc()
        .upsert_tracked_pr(&TrackedPrRecord {
            project_id: "shop".into(),
            pr_number: 77,
            run_id: delivered_run_id.clone(),
            branch_name: "yunta/shop-77".into(),
            head_sha: "abc123".into(),
            merge_sha: Some("merge-77".into()),
            merged_at_ms: Some(TEST_CLOCK_MS + 20),
        })
        .unwrap();

    // 2. Continue the SAME work item into a 2-stage initiative.
    rpc(
        &d,
        &alice,
        "initiative.define",
        json!({
            "spec": {
                "id": "rollout-cont",
                "description": "Roll out fix across shop and mobile",
                "stages": [
                    {"id": "web", "project_id": "shop", "workflow": "review"},
                    {"id": "app", "project_id": "mobile", "workflow": "review", "after": ["web"], "on_upstream_no_changes": "continue"}
                ]
            }
        }),
    )
    .await
    .unwrap();
    let init_view = rpc(
        &d,
        &alice,
        "initiative.start",
        json!({"id": "rollout-cont", "workspace": "checkout", "work_item": work_id}),
    )
    .await
    .unwrap();
    let stage_web_run = init_view["stages"][0]["run_id"]
        .as_str()
        .unwrap()
        .to_string();
    let stage_web_body = rpc(&d, &alice, "run.get", json!({"run_id": stage_web_run}))
        .await
        .unwrap();
    assert_eq!(stage_web_body["target"]["work_item"], work_id);

    d.tick_initiatives().await;
    let init_after = rpc(&d, &alice, "initiative.get", json!({"id": "rollout-cont"}))
        .await
        .unwrap();
    let stage_app_run = init_after["stages"][1]["run_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 3. Restart the daemon and query detail by work_id, stage_app_run, and initiative_id.
    drop(d);
    let d = open(&tmp);

    for target in [&work_id, &stage_app_run, &"rollout-cont".to_string()] {
        let detail_page = rpc(&d, &alice, "work.list", json!({"target": target}))
            .await
            .unwrap();
        let items = detail_page["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "expected 1 detail item for target {target}");
        let item = &items[0];
        assert_eq!(item["id"], work_id);
        assert_eq!(item["initiative_id"], "rollout-cont");

        let history = item["history"].as_array().unwrap();
        let kinds: Vec<&str> = history.iter().filter_map(|e| e["kind"].as_str()).collect();
        assert!(kinds.contains(&"submitted"), "missing submitted: {kinds:?}");
        assert!(
            kinds.contains(&"project_selected"),
            "missing project_selected: {kinds:?}"
        );
        assert!(
            kinds.contains(&"run_started"),
            "missing run_started: {kinds:?}"
        );
        assert!(
            kinds.contains(&"initiative_started"),
            "missing initiative_started: {kinds:?}"
        );
        assert!(
            kinds.contains(&"stage_started"),
            "missing stage_started: {kinds:?}"
        );

        let runs = item["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 3, "expected primary + 2 stage runs: {runs:?}");
        let primary = runs
            .iter()
            .find(|r| r["run_id"] == primary_run_id)
            .expect("primary run present");
        assert_eq!(primary["project"], "shop");
        assert!(primary["receipt"].is_string());

        let app_summary = runs
            .iter()
            .find(|r| r["run_id"] == stage_app_run)
            .expect("stage app run present");
        assert_eq!(app_summary["stage_id"], "app");
        assert_eq!(app_summary["project"], "mobile");
        assert_eq!(app_summary["visit"], 1);

        assert_eq!(item["explanation"]["audience"], "requester");
        assert_eq!(item["explanation"]["current_access"], "run");
    }

    // Verify delivery, PR, merge SHA, verification, and receipt on the delivered work item detail.
    let delivered_detail = rpc(&d, &alice, "work.list", json!({"target": delivered_run_id}))
        .await
        .unwrap();
    let del_item = &delivered_detail["items"][0];
    assert_eq!(del_item["id"], gated_work_id);
    let del_kinds: Vec<&str> = del_item["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert!(del_kinds.contains(&"pull_request_opened"));
    assert!(del_kinds.contains(&"delivery_verified"));
    assert!(del_kinds.contains(&"run_finished"));
    let del_run = &del_item["runs"][0];
    assert_eq!(del_run["run_id"], delivered_run_id);
    assert_eq!(del_run["pr_url"], "https://forge.example/shop/pull/77");
    assert_eq!(del_run["merge_sha"], "merge-77");
    assert_eq!(del_run["verified"], true);
    assert!(del_run["receipt"].is_string());
}

#[tokio::test]
async fn initiative_operation_stage_validates_contracts_forwards_declared_outputs_and_preserves_privacy(
) {
    let (tmp, d, _, _) = fixture().await;
    let mut alice = user("alice", Role::Runner);
    alice.groups.push("web".into());
    let owner = user("pay", Role::Approver);

    // 1. Contract check rejects missing required input, undeclared input, undeclared output, and private merge_sha.
    for bad_spec in [
        // Missing required `order-id`
        json!({
            "id": "bad-missing",
            "description": "Missing input",
            "stages": [
                {"id": "pay", "project_id": "shop", "operation": "reconcile", "inputs": {}}
            ]
        }),
        // Undeclared input `extra`
        json!({
            "id": "bad-extra",
            "description": "Extra input",
            "stages": [
                {"id": "pay", "project_id": "shop", "operation": "reconcile", "inputs": {"order-id": "42", "extra": "nope"}}
            ]
        }),
        // Downstream referencing undeclared output `internal-secret`
        json!({
            "id": "bad-out",
            "description": "Undeclared output",
            "stages": [
                {"id": "pay", "project_id": "shop", "operation": "reconcile", "inputs": {"order-id": "42"}},
                {"id": "ship", "project_id": "mobile", "workflow": "review", "after": ["pay"], "inputs": {"request": "Leak ${stages.pay.outputs.internal-secret}"}}
            ]
        }),
        // Downstream referencing private `merge_sha` on operation stage
        json!({
            "id": "bad-sha",
            "description": "Private git sha",
            "stages": [
                {"id": "pay", "project_id": "shop", "operation": "reconcile", "inputs": {"order-id": "42"}},
                {"id": "ship", "project_id": "mobile", "workflow": "review", "after": ["pay"], "inputs": {"request": "Leak ${stages.pay.merge_sha}"}}
            ]
        }),
    ] {
        let chk = rpc(
            &d,
            &alice,
            "initiative.check",
            json!({"spec": bad_spec, "workspace": "checkout"}),
        )
        .await
        .unwrap();
        assert_eq!(chk["ok"], false, "bad spec must fail check: {chk}");
        let raw = chk.to_string();
        assert!(!raw.contains("vault"), "must not leak owner project: {raw}");
        assert!(
            !raw.contains("bank"),
            "must not leak owner workspace: {raw}"
        );
        assert!(
            !raw.contains("check-order"),
            "must not leak owner workflow: {raw}"
        );
    }

    // 2. Valid DAG with consumer project -> operation stage -> downstream consumer project.
    let spec = json!({
        "id": "order-flow",
        "description": "Coordinate payment reconciliation before shipping mobile",
        "stages": [
            {"id": "prep", "project_id": "shop", "workflow": "review"},
            {
                "id": "pay",
                "project_id": "shop",
                "operation": "reconcile",
                "after": ["prep"],
                "on_upstream_no_changes": "continue",
                "inputs": {"order-id": "ORD-42", "request": "Reconcile order ORD-42"}
            },
            {
                "id": "ship",
                "project_id": "mobile",
                "workflow": "review",
                "after": ["pay"],
                "on_upstream_no_changes": "continue",
                "inputs": {"request": "Ship mobile for ${stages.pay.outputs.ledger-ref}"}
            }
        ]
    });

    let chk = rpc(
        &d,
        &alice,
        "initiative.check",
        json!({"spec": spec, "workspace": "checkout"}),
    )
    .await
    .unwrap();
    assert_eq!(
        chk["ok"], true,
        "valid operation DAG must pass check: {chk}"
    );

    rpc(
        &d,
        &alice,
        "initiative.define",
        json!({"spec": spec, "workspace": "checkout"}),
    )
    .await
    .unwrap();
    rpc(
        &d,
        &alice,
        "initiative.start",
        json!({"id": "order-flow", "workspace": "checkout"}),
    )
    .await
    .unwrap();

    // Advance `prep` (finished with no_changes) -> dispatches `pay` operation handoff.
    d.tick_initiatives().await;
    let mid = rpc(&d, &alice, "initiative.get", json!({"id": "order-flow"}))
        .await
        .unwrap();
    assert_eq!(mid["stages"][0]["status"], "no_changes");
    assert_eq!(mid["stages"][1]["status"], "running");
    assert_eq!(mid["stages"][1]["operation"], "reconcile");
    assert_eq!(mid["stages"][1]["operation_status"], "requested");
    assert!(mid["stages"][1]["run_id"].is_null());
    let handoff_id = mid["stages"][1]["work_item_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(mid["stages"][2]["status"], "pending");

    // Consumer cannot self-approve or manually start the initiative handoff.
    assert!(rpc(
        &d,
        &alice,
        "work.respond",
        json!({"id": handoff_id, "action": "accept"})
    )
    .await
    .is_err());
    assert!(rpc(
        &d,
        &alice,
        "work.respond",
        json!({"id": handoff_id, "action": "start"})
    )
    .await
    .is_err());

    // Owner sees the private operation request and accepts it.
    let owner_list = rpc(&d, &owner, "work.list", json!({})).await.unwrap();
    let owner_item = owner_list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == handoff_id)
        .expect("owner sees operation stage handoff");
    assert_eq!(owner_item["project"], "vault");
    assert_eq!(owner_item["workflow"], "check-order");
    assert_eq!(owner_item["can_respond"], true);

    let accepted = rpc(
        &d,
        &owner,
        "work.respond",
        json!({"id": handoff_id, "action": "accept"}),
    )
    .await
    .unwrap();
    let owner_run_id = accepted["run_id"].as_str().unwrap().to_string();

    // Owner run starts with untrusted external input gate open.
    let owner_run = rpc(&d, &owner, "run.get", json!({"run_id": owner_run_id}))
        .await
        .unwrap();
    assert_eq!(owner_run["status"], "waiting");
    let decision_id = owner_run["decisions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Consumer probing `work.list` with private `owner_run_id` gets zero items (no oracle leak!).
    let probe = rpc(&d, &alice, "work.list", json!({"target": owner_run_id}))
        .await
        .unwrap();
    assert_eq!(probe["items"], json!([]));

    // Owner querying `work.list` with `owner_run_id` sees owner audience detail.
    let owner_detail = rpc(&d, &owner, "work.list", json!({"target": owner_run_id}))
        .await
        .unwrap();
    assert_eq!(owner_detail["items"][0]["explanation"]["audience"], "owner");
    assert_eq!(owner_detail["items"][0]["runs"][0]["run_id"], owner_run_id);

    // Restart daemon mid-flight and tick: no duplicate handoffs or runs!
    drop(d);
    let d = open(&tmp);
    d.tick_initiatives().await;
    let mid_restart = rpc(&d, &alice, "initiative.get", json!({"id": "order-flow"}))
        .await
        .unwrap();
    assert_eq!(mid_restart["stages"][1]["work_item_id"], handoff_id);
    assert_eq!(mid_restart["stages"][1]["operation_status"], "running");
    assert_eq!(mid_restart["stages"][2]["status"], "pending");

    // Owner approves the untrusted input gate -> owner run finishes.
    rpc(
        &d,
        &owner,
        "decision.resolve",
        json!({"run_id": owner_run_id, "decision_id": decision_id, "option": "approve-run"}),
    )
    .await
    .unwrap();

    // Tick advances `pay` -> exports ONLY declared `ledger-ref` -> launches downstream `ship`!
    d.tick_initiatives().await;
    let done = rpc(&d, &alice, "initiative.get", json!({"id": "order-flow"}))
        .await
        .unwrap();
    assert_eq!(done["stages"][1]["status"], "succeeded");
    assert_eq!(done["stages"][1]["operation_status"], "finished");
    assert_eq!(
        done["stages"][1]["outputs"],
        json!({"ledger-ref": "ORD-42"})
    );
    assert!(done["stages"][1]["run_id"].is_null());
    let ship_run_id = done["stages"][2]["run_id"].as_str().unwrap().to_string();
    let ship_run = rpc(&d, &alice, "run.get", json!({"run_id": ship_run_id}))
        .await
        .unwrap();
    assert_eq!(ship_run["request"], "Ship mobile for ORD-42");

    // Verify complete privacy across consumer initiative view and work detail.
    let work_detail = rpc(&d, &alice, "work.list", json!({"target": "order-flow"}))
        .await
        .unwrap();
    let all_consumer_json = format!("{done}{work_detail}");
    for secret in [
        "vault",
        "bank",
        "check-order",
        owner_run_id.as_str(),
        "top-secret-vault-value",
    ] {
        assert!(
            !all_consumer_json.contains(secret),
            "consumer payload leaked private datum `{secret}`: {all_consumer_json}"
        );
    }
}

#[tokio::test]
async fn initiative_operation_decline_and_resume_retry_without_duplicating_completed_stages() {
    let (tmp, d, _, _) = fixture().await;
    let mut alice = user("alice", Role::Runner);
    alice.groups.push("web".into());
    let owner = user("pay", Role::Approver);

    let spec = json!({
        "id": "retry-flow",
        "description": "Retry declined operation stage",
        "stages": [
            {"id": "prep", "project_id": "shop", "workflow": "review"},
            {
                "id": "pay",
                "project_id": "shop",
                "operation": "reconcile",
                "after": ["prep"],
                "on_upstream_no_changes": "continue",
                "inputs": {"order-id": "ORD-99"}
            },
            {
                "id": "ship",
                "project_id": "mobile",
                "workflow": "review",
                "after": ["pay"],
                "on_upstream_no_changes": "continue",
                "inputs": {"request": "Ship ${stages.pay.outputs.ledger-ref}"}
            }
        ]
    });

    rpc(
        &d,
        &alice,
        "initiative.define",
        json!({"spec": spec, "workspace": "checkout"}),
    )
    .await
    .unwrap();
    rpc(
        &d,
        &alice,
        "initiative.start",
        json!({"id": "retry-flow", "workspace": "checkout"}),
    )
    .await
    .unwrap();
    d.tick_initiatives().await;

    let before_decline = rpc(&d, &alice, "initiative.get", json!({"id": "retry-flow"}))
        .await
        .unwrap();
    let prep_run_id = before_decline["stages"][0]["run_id"]
        .as_str()
        .unwrap()
        .to_string();
    let handoff_1 = before_decline["stages"][1]["work_item_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Owner declines the first visit.
    rpc(
        &d,
        &owner,
        "work.respond",
        json!({"id": handoff_1, "action": "decline"}),
    )
    .await
    .unwrap();

    let failed = rpc(&d, &alice, "initiative.get", json!({"id": "retry-flow"}))
        .await
        .unwrap();
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["stages"][1]["status"], "failed");
    assert_eq!(failed["stages"][1]["operation_status"], "declined");
    assert_eq!(failed["stages"][2]["status"], "pending");

    // Resume visits ONLY the failed stage `pay` again, without re-running `prep`.
    let resumed = rpc(&d, &alice, "initiative.resume", json!({"id": "retry-flow"}))
        .await
        .unwrap();
    assert_eq!(resumed["state"], "running");
    assert_eq!(resumed["stages"][0]["run_id"], prep_run_id);
    assert_eq!(resumed["stages"][1]["status"], "running");
    assert_eq!(resumed["stages"][1]["visit"], 2);
    let handoff_2 = resumed["stages"][1]["work_item_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(handoff_1, handoff_2);

    // Calling resume again and restarting daemon never creates a third visit.
    let resumed_again = rpc(&d, &alice, "initiative.resume", json!({"id": "retry-flow"}))
        .await
        .unwrap();
    assert_eq!(resumed_again["stages"][1]["visit"], 2);
    assert_eq!(resumed_again["stages"][1]["work_item_id"], handoff_2);

    // An older daemon wrote all this, and had the number of a visit under another name.
    drop(d);
    let store = rusqlite::Connection::open(tmp.path().join("data/yunta.db")).unwrap();
    for (table, body) in [("initiatives", "spec_json"), ("workspace_events", "body")] {
        let older = format!(
            "UPDATE {table} SET {body} = replace({body}, '\"visit\":', '\"attempt\":')
             WHERE instr({body}, '\"visit\":') > 0"
        );
        assert!(store.execute(&older, []).unwrap() > 0, "{table}");
    }
    drop(store);
    let d = open(&tmp);
    d.tick_initiatives().await;
    let reopened = rpc(&d, &alice, "initiative.get", json!({"id": "retry-flow"}))
        .await
        .unwrap();
    assert_eq!(reopened["stages"][1]["visit"], 2);
    assert_eq!(reopened["stages"][1]["work_item_id"], handoff_2);

    // Owner accepts the second visit and resolves the untrusted gate.
    let accepted = rpc(
        &d,
        &owner,
        "work.respond",
        json!({"id": handoff_2, "action": "accept"}),
    )
    .await
    .unwrap();
    let owner_run_id = accepted["run_id"].as_str().unwrap().to_string();
    let owner_run = rpc(&d, &owner, "run.get", json!({"run_id": owner_run_id}))
        .await
        .unwrap();
    let decision_id = owner_run["decisions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    rpc(
        &d,
        &owner,
        "decision.resolve",
        json!({"run_id": owner_run_id, "decision_id": decision_id, "option": "approve-run"}),
    )
    .await
    .unwrap();

    d.tick_initiatives().await;
    let completed = rpc(&d, &alice, "initiative.get", json!({"id": "retry-flow"}))
        .await
        .unwrap();
    assert_eq!(completed["stages"][1]["status"], "succeeded");
    assert_eq!(completed["stages"][2]["status"], "running");
    assert!(completed["stages"][2]["run_id"].is_string());

    // Exactly 3 total runs across the server: prep + the owner's second visit + ship.
    let all_runs = admin(&d, "run.list", json!({"all": true})).await;
    assert_eq!(all_runs["items"].as_array().unwrap().len(), 3);

    // Extra ticks and restart never duplicate the milestones or runs of the second visit.
    d.tick_initiatives().await;
    drop(d);
    let d = open(&tmp);
    d.tick_initiatives().await;

    let detail = rpc(&d, &alice, "work.list", json!({"target": "retry-flow"}))
        .await
        .unwrap();
    let kinds: Vec<&str> = detail["items"][0]["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert_eq!(
        kinds
            .iter()
            .filter(|&&k| k == "operation_requested")
            .count(),
        2,
        "operation_requested must be preserved for both visits: {kinds:?}"
    );
    assert_eq!(
        kinds.iter().filter(|&&k| k == "operation_declined").count(),
        1,
        "the decline of the first visit must be recorded once: {kinds:?}"
    );
    assert_eq!(
        kinds.iter().filter(|&&k| k == "initiative_resumed").count(),
        1,
        "resume must be recorded once: {kinds:?}"
    );
    assert_eq!(
        kinds.iter().filter(|&&k| k == "operation_accepted").count(),
        1,
        "the acceptance of the second visit must be recorded once: {kinds:?}"
    );
    assert_eq!(
        kinds
            .iter()
            .filter(|&&k| k == "operation_succeeded")
            .count(),
        1,
        "the success of the second visit must be recorded once: {kinds:?}"
    );
    assert_eq!(
        kinds.iter().filter(|&&k| k == "stage_started").count(),
        2,
        "prep and ship stage_started must each be recorded once: {kinds:?}"
    );
}

#[tokio::test]
async fn initiative_operation_revocation_blocks_acceptance_and_output_export() {
    let (_tmp, d, _, mut bank) = fixture().await;
    let mut alice = user("alice", Role::Runner);
    alice.groups.push("web".into());
    let owner = user("pay", Role::Approver);

    let spec = json!({
        "id": "revoke-flow",
        "description": "Revoke operation mid-flight",
        "stages": [
            {
                "id": "pay",
                "project_id": "shop",
                "operation": "reconcile",
                "inputs": {"order-id": "ORD-7"}
            },
            {
                "id": "ship",
                "project_id": "mobile",
                "workflow": "review",
                "after": ["pay"],
                "on_upstream_no_changes": "continue",
                "inputs": {"request": "Ship ${stages.pay.outputs.ledger-ref}"}
            }
        ]
    });

    rpc(
        &d,
        &alice,
        "initiative.define",
        json!({"spec": spec, "workspace": "checkout"}),
    )
    .await
    .unwrap();
    let started = rpc(
        &d,
        &alice,
        "initiative.start",
        json!({"id": "revoke-flow", "workspace": "checkout"}),
    )
    .await
    .unwrap();
    let handoff_id = started["stages"][0]["work_item_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Revoke the published operation from `bank` before owner accepts.
    bank["operations"] = json!([]);
    admin(&d, "workspace.save", json!({"workspace": bank})).await;

    // Owner can no longer accept the revoked operation.
    assert!(rpc(
        &d,
        &owner,
        "work.respond",
        json!({"id": handoff_id, "action": "accept"})
    )
    .await
    .is_err());

    // Tick detects revocation, fails stage, and never launches `ship`.
    d.tick_initiatives().await;
    let after = rpc(&d, &alice, "initiative.get", json!({"id": "revoke-flow"}))
        .await
        .unwrap();
    assert_eq!(after["state"], "failed");
    assert_eq!(after["stages"][0]["status"], "failed");
    assert_eq!(after["stages"][0]["operation_status"], "closed");
    assert_eq!(after["stages"][1]["status"], "pending");
    assert!(after["stages"][1]["run_id"].is_null());
}

#[tokio::test]
async fn initiative_operation_revoked_after_acceptance_blocks_output_export() {
    let (_tmp, d, _, mut bank) = fixture().await;
    let mut alice = user("alice", Role::Runner);
    alice.groups.push("web".into());
    let owner = user("pay", Role::Approver);

    let spec = json!({
        "id": "revoke-after-accept",
        "description": "Revoke operation after owner acceptance",
        "stages": [
            {
                "id": "pay",
                "project_id": "shop",
                "operation": "reconcile",
                "inputs": {"order-id": "ORD-88"}
            },
            {
                "id": "ship",
                "project_id": "mobile",
                "workflow": "review",
                "after": ["pay"],
                "on_upstream_no_changes": "continue",
                "inputs": {"request": "Ship ${stages.pay.outputs.ledger-ref}"}
            }
        ]
    });

    rpc(
        &d,
        &alice,
        "initiative.define",
        json!({"spec": spec, "workspace": "checkout"}),
    )
    .await
    .unwrap();
    let started = rpc(
        &d,
        &alice,
        "initiative.start",
        json!({"id": "revoke-after-accept", "workspace": "checkout"}),
    )
    .await
    .unwrap();
    let handoff_id = started["stages"][0]["work_item_id"]
        .as_str()
        .unwrap()
        .to_string();

    let accepted = rpc(
        &d,
        &owner,
        "work.respond",
        json!({"id": handoff_id, "action": "accept"}),
    )
    .await
    .unwrap();
    let owner_run_id = accepted["run_id"].as_str().unwrap().to_string();
    let owner_run = rpc(&d, &owner, "run.get", json!({"run_id": owner_run_id}))
        .await
        .unwrap();
    let decision_id = owner_run["decisions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    rpc(
        &d,
        &owner,
        "decision.resolve",
        json!({"run_id": owner_run_id, "decision_id": decision_id, "option": "approve-run"}),
    )
    .await
    .unwrap();

    // Revoke the published operation before `tick_initiatives` exports outputs.
    bank["operations"] = json!([]);
    admin(&d, "workspace.save", json!({"workspace": bank})).await;

    d.tick_initiatives().await;
    let after = rpc(
        &d,
        &alice,
        "initiative.get",
        json!({"id": "revoke-after-accept"}),
    )
    .await
    .unwrap();
    assert_eq!(after["state"], "failed");
    assert_eq!(after["stages"][0]["status"], "failed");
    assert_eq!(after["stages"][0]["operation_status"], "closed");
    assert!(after["stages"][0]["outputs"].is_null() || after["stages"][0]["outputs"] == json!({}));
    assert_eq!(after["stages"][1]["status"], "pending");
    assert!(after["stages"][1]["run_id"].is_null());
}

#[tokio::test]
async fn direct_work_submit_operation_enforces_input_contract_and_exports_only_declared_outputs() {
    let (tmp, d, _, _) = fixture().await;
    let alice = user("alice", Role::Runner);
    let owner = user("pay", Role::Approver);

    assert!(rpc(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "operation": "reconcile",
            "request": "Check order",
            "workflow": "",
            "idempotency_key": "op-missing"
        }),
    )
    .await
    .is_err());

    assert!(rpc(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "operation": "reconcile",
            "request": "Check order",
            "workflow": "",
            "inputs": {"order-id": "ORD-5", "extra": "bad"},
            "idempotency_key": "op-extra"
        }),
    )
    .await
    .is_err());

    let submitted = rpc(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "operation": "reconcile",
            "request": "Check order ORD-5",
            "workflow": "",
            "inputs": {"order-id": "ORD-5"},
            "idempotency_key": "op-valid"
        }),
    )
    .await
    .unwrap();
    let work_id = submitted["id"].as_str().unwrap().to_string();

    let accepted = rpc(
        &d,
        &owner,
        "work.respond",
        json!({"id": work_id, "action": "accept"}),
    )
    .await
    .unwrap();
    let owner_run_id = accepted["run_id"].as_str().unwrap().to_string();
    let owner_run = rpc(&d, &owner, "run.get", json!({"run_id": owner_run_id}))
        .await
        .unwrap();
    let decision_id = owner_run["decisions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    rpc(
        &d,
        &owner,
        "decision.resolve",
        json!({"run_id": owner_run_id, "decision_id": decision_id, "option": "approve-run"}),
    )
    .await
    .unwrap();

    drop(d);
    let d = open(&tmp);

    let detail = rpc(&d, &alice, "work.list", json!({"target": work_id}))
        .await
        .unwrap();
    let item = &detail["items"][0];
    assert_eq!(item["status"], "finished");
    assert_eq!(item["outputs"], json!({"ledger-ref": "ORD-5"}));
    assert_eq!(item["explanation"]["audience"], "requester");
    let kinds: Vec<&str> = item["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert_eq!(
        kinds,
        vec!["submitted", "operation_accepted", "operation_succeeded"],
        "standalone direct operation must project operation_succeeded: {kinds:?}"
    );
    let raw = detail.to_string();
    assert!(!raw.contains("top-secret-vault-value"));
    assert!(!raw.contains("vault"));
    assert!(!raw.contains(&owner_run_id));
}

#[tokio::test]
async fn eventless_records_preserve_initial_submission_and_status_across_selection_and_handoff() {
    let (tmp, d, _, _) = fixture().await;
    let mut alice = user("alice", Role::Runner);
    alice.groups.push("web".into());
    let owner = user("pay", Role::Approver);

    // Seed an earlier-format record stored without `events` awaiting project selection.
    let prior_select_id = "prior-select-eventless";
    let prior_select_body = json!({
        "revision": 1,
        "catalog_revision": 1,
        "submitted": {
            "workspace": "checkout",
            "request": "Check the retry behavior on mobile",
            "workflow": "review",
            "idempotency_key": "prior-select-key"
        },
        "item": {
            "id": prior_select_id,
            "source": "workspace",
            "workspace": "checkout",
            "request": "Check the retry behavior on mobile",
            "workflow": "review",
            "choices": ["shop", "mobile"],
            "actor": "alice",
            "status": "needs_selection",
            "can_respond": true
        },
        "handoff": null
    });
    assert!(d
        .engine()
        .store_arc()
        .append_workspace_event(
            &format!("item:{prior_select_id}"),
            1,
            &prior_select_body.to_string(),
        )
        .unwrap());

    let before = rpc(&d, &alice, "work.list", json!({"target": prior_select_id}))
        .await
        .unwrap();
    let before_hist = before["items"][0]["history"].as_array().unwrap();
    assert_eq!(before_hist.len(), 1);
    assert_eq!(before_hist[0]["revision"], 1);
    assert_eq!(before_hist[0]["kind"], "submitted");
    assert_eq!(before_hist[0]["status"], "needs_selection");
    assert!(before_hist[0]["project"].is_null());

    // Selecting `mobile` must preserve rev 1 `submitted` (needs_selection) before rev 2 `project_selected`.
    rpc(
        &d,
        &alice,
        "work.respond",
        json!({"id": prior_select_id, "action": "select", "project": "mobile"}),
    )
    .await
    .unwrap();
    let after_select = rpc(&d, &alice, "work.list", json!({"target": prior_select_id}))
        .await
        .unwrap();
    let hist = after_select["items"][0]["history"].as_array().unwrap();
    assert_eq!(hist.len(), 2, "rev 1 submitted must be preserved: {hist:?}");
    assert_eq!(hist[0]["revision"], 1);
    assert_eq!(hist[0]["kind"], "submitted");
    assert_eq!(hist[0]["status"], "needs_selection");
    assert!(hist[0]["project"].is_null());
    assert_eq!(hist[1]["revision"], 2);
    assert_eq!(hist[1]["kind"], "project_selected");
    assert_eq!(hist[1]["status"], "ready");
    assert_eq!(hist[1]["project"], "mobile");

    rpc(
        &d,
        &alice,
        "work.respond",
        json!({"id": prior_select_id, "action": "start"}),
    )
    .await
    .unwrap();

    // Also verify a record that already lost rev 1 prior to upgrade still reconstructs it on read.
    let prior_post_select_id = "prior-post-select-rev2";
    let prior_post_select_body = json!({
        "revision": 2,
        "catalog_revision": 1,
        "submitted": {
            "workspace": "checkout",
            "request": "Check the retry behavior on mobile",
            "workflow": "review",
            "idempotency_key": "prior-post-select-key"
        },
        "item": {
            "id": prior_post_select_id,
            "source": "workspace",
            "workspace": "checkout",
            "request": "Check the retry behavior on mobile",
            "workflow": "review",
            "project": "mobile",
            "choices": [],
            "actor": "alice",
            "status": "ready",
            "can_respond": true
        },
        "handoff": null,
        "events": [{
            "revision": 2,
            "at_ms": TEST_CLOCK_MS,
            "status": "ready",
            "kind": "project_selected",
            "audience": "requester",
            "actor": "alice",
            "summary": "Selected destination project `mobile`.",
            "project": "mobile",
            "workflow": "review",
            "catalog_revision": 1
        }]
    });
    assert!(d
        .engine()
        .store_arc()
        .append_workspace_event(
            &format!("item:{prior_post_select_id}"),
            1,
            &prior_select_body.to_string(),
        )
        .unwrap());
    assert!(d
        .engine()
        .store_arc()
        .append_workspace_event(
            &format!("item:{prior_post_select_id}"),
            2,
            &prior_post_select_body.to_string(),
        )
        .unwrap());
    let reconstructed = rpc(
        &d,
        &alice,
        "work.list",
        json!({"target": prior_post_select_id}),
    )
    .await
    .unwrap();
    let rec_hist = reconstructed["items"][0]["history"].as_array().unwrap();
    assert_eq!(rec_hist.len(), 2);
    assert_eq!(rec_hist[0]["revision"], 1);
    assert_eq!(rec_hist[0]["kind"], "submitted");
    assert_eq!(rec_hist[0]["status"], "needs_selection");
    assert!(rec_hist[0]["project"].is_null());
    assert_eq!(rec_hist[1]["revision"], 2);
    assert_eq!(rec_hist[1]["kind"], "project_selected");

    // Seed an earlier-format handoff record without `events` and verify owner acceptance preserves
    // rev 1 for both audiences without leaking owner details to the requester.
    let prior_handoff_id = "prior-handoff-eventless";
    let prior_handoff_body = json!({
        "revision": 1,
        "catalog_revision": 2,
        "submitted": {
            "workspace": "checkout",
            "project": "shop",
            "request": "Reconcile prior order",
            "workflow": "review",
            "operation": "reconcile",
            "inputs": {"order-id": "ORD-PRIOR"},
            "idempotency_key": "prior-handoff-key"
        },
        "item": {
            "id": prior_handoff_id,
            "source": "workspace",
            "workspace": "checkout",
            "request": "Reconcile prior order",
            "workflow": "review",
            "project": "shop",
            "operation": "reconcile",
            "choices": [],
            "actor": "alice",
            "status": "requested",
            "can_respond": false
        },
        "handoff": {
            "workspace": "bank",
            "project": "vault",
            "workflow": "check-order",
            "responder": null,
            "run": null,
            "inputs": {"order-id": "ORD-PRIOR"},
            "declared_outputs": ["ledger-ref"]
        }
    });
    assert!(d
        .engine()
        .store_arc()
        .append_workspace_event(
            &format!("item:{prior_handoff_id}"),
            1,
            &prior_handoff_body.to_string(),
        )
        .unwrap());

    let accepted = rpc(
        &d,
        &owner,
        "work.respond",
        json!({"id": prior_handoff_id, "action": "accept"}),
    )
    .await
    .unwrap();
    let owner_run_id = accepted["run_id"].as_str().unwrap().to_string();

    drop(d);
    let d = open(&tmp);

    let after_start = rpc(&d, &alice, "work.list", json!({"target": prior_select_id}))
        .await
        .unwrap();
    let start_kinds: Vec<&str> = after_start["items"][0]["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert_eq!(start_kinds[0], "submitted");
    assert_eq!(start_kinds[1], "project_selected");
    assert_eq!(start_kinds[2], "run_started");

    let req_handoff = rpc(&d, &alice, "work.list", json!({"target": prior_handoff_id}))
        .await
        .unwrap();
    let req_hist = req_handoff["items"][0]["history"].as_array().unwrap();
    assert_eq!(req_hist[0]["revision"], 1);
    assert_eq!(req_hist[0]["kind"], "submitted");
    assert_eq!(req_hist[0]["status"], "requested");
    assert_eq!(req_hist[1]["kind"], "operation_accepted");
    let req_raw = req_handoff.to_string();
    for secret in ["vault", "bank", "check-order", "pay", owner_run_id.as_str()] {
        assert!(
            !req_raw.contains(secret),
            "requester prior handoff view leaked `{secret}`: {req_raw}"
        );
    }

    let owner_handoff = rpc(&d, &owner, "work.list", json!({"target": owner_run_id}))
        .await
        .unwrap();
    let owner_hist = owner_handoff["items"][0]["history"].as_array().unwrap();
    assert_eq!(owner_hist[0]["revision"], 1);
    assert_eq!(owner_hist[0]["kind"], "operation_requested");
    assert_eq!(owner_hist[0]["project"], "vault");
    assert_eq!(owner_hist[1]["kind"], "operation_accepted");
    assert_eq!(
        owner_handoff["items"][0]["explanation"]["current_access"],
        "approve"
    );
}

#[tokio::test]
async fn direct_handoff_records_operation_succeeded_before_local_run_and_handles_failures() {
    let (tmp, d, _, mut bank) = fixture().await;
    let alice = user("alice", Role::Runner);
    let owner = user("pay", Role::Approver);

    // Direct handoff WITH local follow-up: operation_succeeded must precede run_started.
    let submitted = rpc(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "project": "shop",
            "workflow": "investigate",
            "operation": "reconcile",
            "request": "Verify retry after reconcile",
            "inputs": {"order-id": "ORD-11"},
            "idempotency_key": "direct-followup-1"
        }),
    )
    .await
    .unwrap();
    let work_id = submitted["id"].as_str().unwrap().to_string();
    let accepted = rpc(
        &d,
        &owner,
        "work.respond",
        json!({"id": work_id, "action": "accept"}),
    )
    .await
    .unwrap();
    let owner_run_id = accepted["run_id"].as_str().unwrap().to_string();
    let owner_run = rpc(&d, &owner, "run.get", json!({"run_id": owner_run_id}))
        .await
        .unwrap();
    let decision_id = owner_run["decisions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    rpc(
        &d,
        &owner,
        "decision.resolve",
        json!({"run_id": owner_run_id, "decision_id": decision_id, "option": "approve-run"}),
    )
    .await
    .unwrap();

    // Before local follow-up starts, work detail already shows `operation_succeeded` and `ready`.
    let ready_detail = rpc(&d, &alice, "work.list", json!({"target": work_id}))
        .await
        .unwrap();
    assert_eq!(ready_detail["items"][0]["status"], "ready");
    assert_eq!(
        ready_detail["items"][0]["outputs"],
        json!({"ledger-ref": "ORD-11"})
    );
    let ready_kinds: Vec<&str> = ready_detail["items"][0]["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert_eq!(
        ready_kinds,
        vec!["submitted", "operation_accepted", "operation_succeeded"]
    );

    // Requester confirms local follow-up -> `operation_succeeded` persists strictly before `run_started`.
    let started = rpc(
        &d,
        &alice,
        "work.respond",
        json!({"id": work_id, "action": "start"}),
    )
    .await
    .unwrap();
    assert!(started["run_id"].is_string());

    drop(d);
    let d = open(&tmp);
    let final_detail = rpc(&d, &alice, "work.list", json!({"target": work_id}))
        .await
        .unwrap();
    let final_kinds: Vec<&str> = final_detail["items"][0]["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    let op_ok_idx = final_kinds
        .iter()
        .position(|&k| k == "operation_succeeded")
        .expect("operation_succeeded present");
    let run_start_idx = final_kinds
        .iter()
        .position(|&k| k == "run_started")
        .expect("run_started present");
    assert!(
        op_ok_idx < run_start_idx,
        "operation_succeeded must precede run_started: {final_kinds:?}"
    );
    let final_raw = final_detail.to_string();
    for secret in [
        "vault",
        "bank",
        "check-order",
        "top-secret-vault-value",
        owner_run_id.as_str(),
    ] {
        assert!(
            !final_raw.contains(secret),
            "consumer detail leaked `{secret}`: {final_raw}"
        );
    }

    // Failure case 1: owner closes the handoff run -> `operation_failed` and local start blocked.
    let closed_sub = rpc(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "project": "shop",
            "workflow": "review",
            "operation": "reconcile",
            "request": "Direct failure close",
            "inputs": {"order-id": "ORD-FAIL"},
            "idempotency_key": "direct-fail-close"
        }),
    )
    .await
    .unwrap();
    let closed_id = closed_sub["id"].as_str().unwrap().to_string();
    let closed_acc = rpc(
        &d,
        &owner,
        "work.respond",
        json!({"id": closed_id, "action": "accept"}),
    )
    .await
    .unwrap();
    let closed_owner_run = closed_acc["run_id"].as_str().unwrap().to_string();
    admin(&d, "run.close", json!({"run_id": closed_owner_run})).await;

    let failed_detail = rpc(&d, &alice, "work.list", json!({"target": closed_id}))
        .await
        .unwrap();
    assert_eq!(failed_detail["items"][0]["status"], "closed");
    assert_eq!(failed_detail["items"][0]["can_respond"], false);
    let failed_kinds: Vec<&str> = failed_detail["items"][0]["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert!(
        failed_kinds.contains(&"operation_failed"),
        "closed direct handoff must show operation_failed: {failed_kinds:?}"
    );
    assert!(rpc(
        &d,
        &alice,
        "work.respond",
        json!({"id": closed_id, "action": "start"})
    )
    .await
    .is_err());

    // Failure case 2: published operation is revoked before local start -> `operation_revoked` blocks start.
    let rev_sub = rpc(
        &d,
        &alice,
        "work.submit",
        json!({
            "workspace": "checkout",
            "project": "shop",
            "workflow": "review",
            "operation": "reconcile",
            "request": "Direct failure revoke",
            "inputs": {"order-id": "ORD-REV"},
            "idempotency_key": "direct-fail-revoke"
        }),
    )
    .await
    .unwrap();
    let rev_id = rev_sub["id"].as_str().unwrap().to_string();
    let rev_acc = rpc(
        &d,
        &owner,
        "work.respond",
        json!({"id": rev_id, "action": "accept"}),
    )
    .await
    .unwrap();
    let rev_owner_run_id = rev_acc["run_id"].as_str().unwrap().to_string();
    let rev_owner_run = rpc(&d, &owner, "run.get", json!({"run_id": rev_owner_run_id}))
        .await
        .unwrap();
    let rev_decision_id = rev_owner_run["decisions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    rpc(
        &d,
        &owner,
        "decision.resolve",
        json!({"run_id": rev_owner_run_id, "decision_id": rev_decision_id, "option": "approve-run"}),
    )
    .await
    .unwrap();

    bank["operations"] = json!([]);
    admin(&d, "workspace.save", json!({"workspace": bank})).await;

    let rev_detail = rpc(&d, &alice, "work.list", json!({"target": rev_id}))
        .await
        .unwrap();
    assert_eq!(rev_detail["items"][0]["status"], "closed");
    assert_eq!(rev_detail["items"][0]["can_respond"], false);
    assert!(
        rev_detail["items"][0]["outputs"].is_null()
            || rev_detail["items"][0]["outputs"] == json!({})
    );
    let rev_kinds: Vec<&str> = rev_detail["items"][0]["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert!(
        rev_kinds.contains(&"operation_revoked"),
        "revoked direct handoff must show operation_revoked: {rev_kinds:?}"
    );
    assert!(rpc(
        &d,
        &alice,
        "work.respond",
        json!({"id": rev_id, "action": "start"})
    )
    .await
    .is_err());
}

#[tokio::test]
async fn concurrent_ticks_and_parallel_handoffs_preserve_all_milestones_without_duplicate_runs() {
    let (tmp, d, _, _) = fixture().await;
    let mut alice = user("alice", Role::Runner);
    alice.groups.push("web".into());
    let owner = user("pay", Role::Approver);

    let spec = json!({
        "id": "parallel-ops",
        "description": "Run two parallel published operations before shipping mobile",
        "stages": [
            {
                "id": "pay-a",
                "project_id": "shop",
                "operation": "reconcile",
                "inputs": {"order-id": "ORD-A"}
            },
            {
                "id": "pay-b",
                "project_id": "shop",
                "operation": "reconcile",
                "inputs": {"order-id": "ORD-B"}
            },
            {
                "id": "ship",
                "project_id": "mobile",
                "workflow": "review",
                "after": ["pay-a", "pay-b"],
                "on_upstream_no_changes": "continue",
                "inputs": {"request": "Ship ${stages.pay-a.outputs.ledger-ref}+${stages.pay-b.outputs.ledger-ref}"}
            }
        ]
    });

    rpc(
        &d,
        &alice,
        "initiative.define",
        json!({"spec": spec, "workspace": "checkout"}),
    )
    .await
    .unwrap();
    let started = rpc(
        &d,
        &alice,
        "initiative.start",
        json!({"id": "parallel-ops", "workspace": "checkout"}),
    )
    .await
    .unwrap();
    let handoff_a = started["stages"][0]["work_item_id"]
        .as_str()
        .unwrap()
        .to_string();
    let handoff_b = started["stages"][1]["work_item_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Concurrent ticks while awaiting owner acceptance must not duplicate handoffs or milestones.
    let _ = tokio::join!(
        d.tick_initiatives(),
        d.tick_initiatives(),
        d.tick_initiatives()
    );

    // Concurrent owner acceptances + tick race on the same parent initiative work item.
    let (acc_a, acc_b, _) = tokio::join!(
        rpc(
            &d,
            &owner,
            "work.respond",
            json!({"id": handoff_a, "action": "accept"})
        ),
        rpc(
            &d,
            &owner,
            "work.respond",
            json!({"id": handoff_b, "action": "accept"})
        ),
        d.tick_initiatives(),
    );
    let run_a = acc_a.unwrap()["run_id"].as_str().unwrap().to_string();
    let run_b = acc_b.unwrap()["run_id"].as_str().unwrap().to_string();

    for owner_run_id in [&run_a, &run_b] {
        let run = rpc(&d, &owner, "run.get", json!({"run_id": owner_run_id}))
            .await
            .unwrap();
        let decision_id = run["decisions"][0]["id"].as_str().unwrap().to_string();
        rpc(
            &d,
            &owner,
            "decision.resolve",
            json!({"run_id": owner_run_id, "decision_id": decision_id, "option": "approve-run"}),
        )
        .await
        .unwrap();
    }

    // Concurrent ticks advancing both finished operations and spawning downstream `ship`.
    let _ = tokio::join!(
        d.tick_initiatives(),
        d.tick_initiatives(),
        d.tick_initiatives()
    );
    runs_settle(&d).await;

    drop(d);
    let d = open(&tmp);
    let _ = tokio::join!(d.tick_initiatives(), d.tick_initiatives());

    let done = rpc(&d, &alice, "initiative.get", json!({"id": "parallel-ops"}))
        .await
        .unwrap();
    assert_eq!(done["state"], "completed");
    assert_eq!(done["stages"][0]["status"], "succeeded");
    assert_eq!(done["stages"][1]["status"], "succeeded");
    let ship_run_id = done["stages"][2]["run_id"].as_str().unwrap().to_string();
    let ship_run = rpc(&d, &alice, "run.get", json!({"run_id": ship_run_id}))
        .await
        .unwrap();
    assert_eq!(ship_run["request"], "Ship ORD-A+ORD-B");

    // Exactly 3 runs total: owner A + owner B + ship.
    let all_runs = admin(&d, "run.list", json!({"all": true})).await;
    assert_eq!(all_runs["items"].as_array().unwrap().len(), 3);

    // Parent history must preserve BOTH parallel stages' milestones without dropping or duplicating any.
    let detail = rpc(&d, &alice, "work.list", json!({"target": "parallel-ops"}))
        .await
        .unwrap();
    let hist = detail["items"][0]["history"].as_array().unwrap();
    for kind in [
        "operation_requested",
        "operation_accepted",
        "operation_succeeded",
    ] {
        let stages: Vec<&str> = hist
            .iter()
            .filter(|e| e["kind"] == kind)
            .filter_map(|e| e["stage_id"].as_str())
            .collect();
        assert_eq!(
            stages.len(),
            2,
            "expected exactly 2 `{kind}` events (one per parallel stage): {stages:?}"
        );
        assert!(stages.contains(&"pay-a") && stages.contains(&"pay-b"));
    }
    assert_eq!(
        hist.iter().filter(|e| e["kind"] == "stage_started").count(),
        1
    );
    let runs = detail["items"][0]["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["run_id"], ship_run_id);
}

#[tokio::test]
async fn work_explanations_apply_role_capped_effective_access_for_requester_and_owner() {
    let (_tmp, d, _, _) = fixture().await;
    let alice_viewer = user("alice", Role::Viewer);
    let alice_runner = user("alice", Role::Runner);

    let submitted = rpc(
        &d,
        &alice_runner,
        "work.submit",
        json!({
            "workspace": "checkout",
            "project": "shop",
            "workflow": "review",
            "request": "Check effective access cap",
            "idempotency_key": "eff-access-1"
        }),
    )
    .await
    .unwrap();
    let work_id = submitted["id"].as_str().unwrap().to_string();

    // `alice` has a workspace `run` grant on `shop`, but a `Viewer` token caps `current_access` at `read`.
    let viewer_detail = rpc(&d, &alice_viewer, "work.list", json!({"target": work_id}))
        .await
        .unwrap();
    assert_eq!(
        viewer_detail["items"][0]["explanation"]["current_access"],
        "read"
    );
    assert_eq!(viewer_detail["items"][0]["can_respond"], false);

    let runner_detail = rpc(&d, &alice_runner, "work.list", json!({"target": work_id}))
        .await
        .unwrap();
    assert_eq!(
        runner_detail["items"][0]["explanation"]["current_access"],
        "run"
    );
    assert_eq!(runner_detail["items"][0]["can_respond"], true);
}
