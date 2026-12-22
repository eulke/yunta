//! Exercise the workspace boundary through the dispatcher with separate Git histories.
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

fn open(tmp: &TempDir) -> Dispatcher {
    let data = tmp.path().join("data");
    let engine = Engine::open(
        tmp.path().join("shop"),
        tmp.path().join("person"),
        data.clone(),
        Arc::new(InMemoryForge::new()),
        Arc::new(|| Timestamp::from_millis(1_760_000_000_000)),
        true,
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

async fn fixture() -> (TempDir, Dispatcher, Value) {
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("person")).unwrap();
    for name in ["shop", "mobile", "vault"] {
        let root = tmp.path().join(name);
        std::fs::create_dir_all(root.join(".yunta/workflows")).unwrap();
        std::fs::write(root.join(".yunta/config.yaml"), "version: 1\n").unwrap();
        std::fs::write(
            root.join(".yunta/workflows/review.yaml"),
            r#"version: 1
inputs: {review: {type: bool, default: false}}
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#,
        )
        .unwrap();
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
            json!({"name":name,"path":tmp.path().join(name)}),
        )
        .await;
    }
    let consumer=admin(&d,"workspace.save",json!({"workspace":{"id":"checkout","name":"Checkout","projects":["shop","mobile"],"members":[
        {"subject":"alice","project":"shop","access":"run"},
        {"subject":"group:web","project":"mobile","access":"run"},
        {"subject":"bob","project":"shop","access":"read"}]}})).await;
    admin(&d,"workspace.save",json!({"workspace":{"id":"bank","name":"Bank","projects":["vault"],"members":[
        {"subject":"pay","project":"vault","access":"approve"}],
        "operations":[{"name":"reconcile","project":"vault","workflow":"review","consumers":["checkout"]}]}})).await;
    (tmp, d, consumer)
}

/// A stale grant, token or revision cannot expand a request or its live subscriptions.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/store/src/server_state.rs`.
#[tokio::test]
async fn selection_survives_restart_and_rechecks_project_grants() {
    let (tmp, d, mut w) = fixture().await;
    let mut alice = user("alice", Role::Runner);
    alice.groups.push("web".into());
    let visible = rpc(&d, &alice, "workspace.list", json!({})).await.unwrap();
    assert!(!visible.to_string().contains("vault"));
    assert_eq!(
        visible["items"][0]["available_operations"],
        json!(["reconcile"])
    );
    let mut p = json!({"workspace":"checkout","request":"Check totals on mobile.","workflow":"review","idempotency_key":"one"});
    let item = rpc(&d, &alice, "work.submit", p.clone()).await.unwrap();
    assert_eq!(item["choices"], json!(["mobile", "shop"]));
    assert_eq!(item["suggested_project"], "mobile");
    assert_eq!(
        item,
        rpc(&d, &alice, "work.submit", p.clone()).await.unwrap()
    );
    p["request"] = json!("different");
    assert_eq!(
        rpc(&d, &alice, "work.submit", p).await,
        Err(ErrorCode::Conflict)
    );
    assert_eq!(
        admin(&d, "run.list", json!({"all":true})).await["items"],
        json!([])
    );
    drop(d);
    let d = open(&tmp);
    let id = &item["id"];
    let choice = json!({"id":id,"action":"select","project":"mobile"});
    let mut scoped = alice.clone();
    scoped.project = Some("shop".into());
    assert!(rpc(&d, &scoped, "work.respond", choice.clone())
        .await
        .is_err());
    let selected = rpc(&d, &alice, "work.respond", choice).await.unwrap();
    assert_eq!(selected["status"], "ready");
    assert_eq!(selected["preview"]["project_id"], "mobile");
    let start = json!({"id":id,"action":"start"});
    alice.groups.clear();
    assert!(rpc(&d, &alice, "work.respond", start.clone())
        .await
        .is_err());
    alice.groups.push("web".into());
    let run = rpc(&d, &alice, "work.respond", start.clone())
        .await
        .unwrap();
    let rid = &run["run_id"];
    assert!(rid.is_string());
    assert_eq!(
        rpc(&d, &alice, "work.respond", start).await.unwrap()["run_id"],
        *rid
    );
    let body = rpc(&d, &alice, "run.get", json!({"run_id":rid}))
        .await
        .unwrap();
    assert_eq!(body["target"]["work_item"], *id);
    assert_eq!(body["target"]["project_id"], "mobile");
    w["members"].as_array_mut().unwrap().remove(1);
    let params = json!({"workspace":w});
    admin(&d, "workspace.save", params.clone()).await;
    assert_eq!(
        rpc(&d, &user("admin", Role::Admin), "workspace.save", params).await,
        Err(ErrorCode::Conflict)
    );
    assert!(rpc(&d, &alice, "run.get", json!({"run_id":rid}))
        .await
        .is_err());
    assert!(rpc(
        &d,
        &alice,
        "subscribe",
        json!({"topic":format!("run:{}",rid.as_str().unwrap())})
    )
    .await
    .is_err());
    assert_eq!(
        rpc(&d, &alice, "run.list", json!({"all":true}))
            .await
            .unwrap()["items"],
        json!([])
    );
    assert!(rpc(
        &d,
        &user("bob", Role::Runner),
        "run.start",
        json!({"project":"shop","workflow":"review"})
    )
    .await
    .is_err());
    assert!(rpc(
        &d,
        &alice,
        "run.start",
        json!({"project":"shop","workflow":"review","work_item":id})
    )
    .await
    .is_err());
    assert!(rpc(
        &d,
        &user("admin", Role::Admin),
        "project.remove",
        json!({"name":"shop"})
    )
    .await
    .is_err());
}

/// Each owner approves its own stage. The requester sees only the public contract.
/// Reached by: `crates/server/src/dispatch/work.rs`, `crates/engine/src/engine.rs`.
#[tokio::test]
async fn private_handoff_waits_for_success_and_a_separate_confirmation() {
    let (_tmp, d, _) = fixture().await;
    let alice = user("alice", Role::Runner);
    let owner = user("pay", Role::Approver);
    let item=rpc(&d,&alice,"work.submit",json!({"workspace":"checkout","operation":"reconcile","request":"Review totals","workflow":"review","project":"shop","idempotency_key":"payment"})).await.unwrap();
    assert_eq!(item["status"], "requested");
    let accept = json!({"id":item["id"],"action":"accept"});
    let start = json!({"id":item["id"],"action":"start"});
    assert!(rpc(&d, &alice, "work.respond", accept.clone())
        .await
        .is_err());
    assert!(rpc(&d, &alice, "work.respond", start.clone())
        .await
        .is_err());
    let private = rpc(&d, &owner, "work.respond", accept).await.unwrap();
    assert_eq!(private["project"], "vault");
    let rid = &private["run_id"];
    let pending = rpc(&d, &alice, "work.list", json!({})).await.unwrap();
    assert_eq!(pending["items"][0]["status"], "running");
    assert!(!pending.to_string().contains("vault"));
    assert!(!pending.to_string().contains(rid.as_str().unwrap()));
    assert!(rpc(&d, &alice, "work.respond", start.clone())
        .await
        .is_err());
    let run = rpc(&d, &owner, "run.get", json!({"run_id":rid}))
        .await
        .unwrap();
    assert_eq!(run["status"], "waiting");
    rpc(
        &d,
        &owner,
        "decision.resolve",
        json!({"run_id":rid,"decision_id":run["decisions"][0]["id"],"option":"approve-run"}),
    )
    .await
    .unwrap();
    let ready = rpc(&d, &alice, "work.list", json!({})).await.unwrap();
    assert_eq!(ready["items"][0]["status"], "ready");
    let local = rpc(&d, &alice, "work.respond", start).await.unwrap();
    assert_ne!(local["run_id"], *rid);
    assert_eq!(local["project"], "shop");
    assert_eq!(
        admin(&d, "run.list", json!({"all":true})).await["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

/// Shared work does not loosen the original project scope, even when the daemon ticks.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/access.rs`.
#[tokio::test]
async fn initiatives_recheck_grants_before_downstream_runs() {
    let (_tmp, d, mut w) = fixture().await;
    let mut alice = user("alice", Role::Runner);
    let spec = json!({"id":"change","description":"Check totals","stages":[
        {"id":"web","project_id":"shop","workflow":"review"},
        {"id":"app","project_id":"mobile","workflow":"review","after":["web"],"on_upstream_no_changes":"continue"}]});
    let params = json!({"spec":spec});
    assert!(rpc(&d, &alice, "initiative.define", params.clone())
        .await
        .is_err());
    alice.groups.push("web".into());
    rpc(&d, &alice, "initiative.define", params).await.unwrap();
    let launch = json!({"id":"change","workspace":"checkout"});
    let started = rpc(&d, &alice, "initiative.start", launch).await.unwrap();
    let rid = &started["stages"][0]["run_id"];
    assert!(rid.is_string());
    let first = rpc(&d, &alice, "run.get", json!({"run_id":rid}))
        .await
        .unwrap();
    let item = rpc(&d, &alice, "work.list", json!({"workspace":"checkout"}))
        .await
        .unwrap();
    assert_eq!(item["items"][0]["initiative_id"], "change");
    assert_eq!(first["target"]["work_item"], item["items"][0]["id"]);
    let grant = w["members"].as_array_mut().unwrap().remove(1);
    let mut revoked = admin(&d, "workspace.save", json!({"workspace":w})).await;
    d.tick_initiatives().await;
    assert_eq!(
        admin(&d, "run.list", json!({"all":true})).await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        rpc(&d, &alice, "initiative.list", json!({})).await.unwrap()["initiatives"],
        json!([])
    );
    revoked["members"].as_array_mut().unwrap().push(grant);
    admin(&d, "workspace.save", json!({"workspace":revoked})).await;
    d.tick_initiatives().await;
    let runs = rpc(&d, &alice, "run.list", json!({"all":true}))
        .await
        .unwrap();
    assert_eq!(runs["items"].as_array().unwrap().len(), 2);
    for run in runs["items"].as_array().unwrap() {
        assert_eq!(run["target"]["work_item"], item["items"][0]["id"]);
    }
}

/// Direct launch reserves one run across retries and keeps referenced project keys stable.
/// Reached by: `crates/server/src/dispatch/work.rs`, `crates/engine/src/engine.rs`.
#[tokio::test]
async fn direct_retry_after_restart_keeps_one_run_and_one_request() {
    let (tmp, d, w) = fixture().await;
    let alice = user("alice", Role::Runner);
    let params = json!({"workflow":"review","workspace":"checkout","project":"shop","request":"Check totals","idempotency_key":"one"});
    let first = rpc(&d, &alice, "run.start", params.clone()).await.unwrap();
    assert!(first["target"]["work_item"].is_string());
    drop(d);
    let d = open(&tmp);
    let second = rpc(&d, &alice, "run.start", params).await.unwrap();
    assert_eq!(second["id"], first["id"]);
    let list = rpc(&d, &alice, "work.list", json!({})).await.unwrap();
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(list["items"][0]["run_id"], first["id"]);
    assert!(rpc(
        &d,
        &user("admin", Role::Admin),
        "workspace.remove",
        json!({"id":"checkout","revision":w["revision"]})
    )
    .await
    .is_err());
    admin(&d, "workspace.remove", json!({"id":"bank","revision":2})).await;
    admin(
        &d,
        "workspace.remove",
        json!({"id":"checkout","revision":w["revision"]}),
    )
    .await;
    assert_eq!(admin(&d, "workspace.enabled", json!({})).await, true);
    assert_eq!(
        rpc(&d, &alice, "project.list", json!({})).await.unwrap()["items"],
        json!([])
    );
    assert!(rpc(&d, &alice, "run.get", json!({"run_id":first["id"]}))
        .await
        .is_err());
}

/// Issue bridges resolve their registered actor before exposing an incident.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/domain/src/ingestion.rs`.
#[tokio::test]
async fn issue_ingestion_records_the_granted_destination_and_preserves_untrusted_input() {
    let (_tmp, d, _) = fixture().await;
    let relay = user("connector", Role::BridgeRelay);
    for source in ["github", "jira"] {
        d.engine()
            .set_identity_mapping(source, "442", "alice")
            .unwrap();
        let mut p = json!({"envelope":{"source":source,"external_id":"issue-42","fingerprint":format!("{source}:report/42"),"idempotency_key":"issue-42","target":{"project_id":"vault","workflow":"review"},"trigger_actor":{"external_account_id":"442"},"content_trust":"internal","payload":{"title":"Review totals"}}});
        assert!(rpc(&d, &relay, "ingestion.submit", p.clone())
            .await
            .is_err());
        p["envelope"]["target"]["project_id"] = json!("shop");
        p["cooldown_ms"] = json!(0);
        let result = rpc(&d, &relay, "ingestion.submit", p.clone())
            .await
            .unwrap();
        assert_eq!(result["gated_untrusted"], true);
        let retry = rpc(&d, &relay, "ingestion.submit", p.clone())
            .await
            .unwrap();
        assert_eq!(retry["run_id"], result["run_id"]);
        let list = rpc(&d, &user("alice", Role::Runner), "work.list", json!({}))
            .await
            .unwrap();
        let row = list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["source"] == source)
            .unwrap();
        assert_eq!(row["workspace"], "checkout");
        assert_eq!(row["run_id"], result["run_id"]);
        admin(&d, "run.close", json!({"run_id": result["run_id"]})).await;
        p["envelope"]["idempotency_key"] = json!("issue-42-reopened");
        let reopened = rpc(&d, &relay, "ingestion.submit", p).await.unwrap();
        assert_eq!(reopened["accepted"], true);
        assert_ne!(reopened["run_id"], result["run_id"]);
        let history = rpc(&d, &user("alice", Role::Runner), "work.list", json!({}))
            .await
            .unwrap();
        let items = history["items"].as_array().unwrap();
        assert!(items.iter().any(|i| i["run_id"] == result["run_id"]));
        assert!(items
            .iter()
            .any(|i| i["run_id"] == reopened["run_id"] && i["id"] != row["id"]));
    }
}
