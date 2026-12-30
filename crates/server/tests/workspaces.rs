//! Exercise the workspace boundary through the dispatcher with separate Git histories.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use yunta_domain::{
    event::{Actor, EventBody, RunStatus, Surface},
    id::{Digest, RunId, Timestamp},
};
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::{
    error::ErrorCode,
    methods::Role,
    rpc::{RpcId, RpcRequest},
};
use yunta_server::{auth::AuthContext, dispatch::Dispatcher};
use yunta_store::traits::EventStore as _;
use yunta_testkit::agent_double::OpenHold;
use yunta_testkit::parity::until;

/// How long a test waits for a call to answer, a held agent to open its session or a run to settle
/// before it fails.
const WAIT_BOUND: Duration = Duration::from_secs(30);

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
    rpc_ok(d, &user("admin", Role::Admin), method, p).await
}

async fn rpc_ok(d: &Dispatcher, auth: &AuthContext, method: &str, p: Value) -> Value {
    rpc(d, auth, method, p).await.unwrap()
}

fn assert_no_leaks(payload: &str, secrets: &[&str]) {
    for secret in secrets {
        assert!(!payload.contains(secret), "leaked `{secret}`: {payload}");
    }
}

/// Waits until the runs the daemon drives by itself have ended or wait for a person.
async fn runs_settle(d: &Dispatcher) {
    until("every run settling", || {
        let runs = d.engine().list_runs().unwrap();
        runs.iter().all(|run| run.status != RunStatus::Running)
    })
    .await;
}

async fn registered_repos() -> (TempDir, Dispatcher) {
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
  internal-secret: "'vault-only-secret'"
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
            json!({"name":name,"path":tmp.path().join(name)}),
        )
        .await;
    }
    (tmp, d)
}

async fn fixture() -> (TempDir, Dispatcher, Value) {
    let (tmp, d) = registered_repos().await;
    let consumer=admin(&d,"workspace.save",json!({"workspace":{"id":"checkout","name":"Checkout","projects":["shop","mobile"],"members":[
        {"subject":"alice","project":"shop","access":"run"},
        {"subject":"group:web","project":"mobile","access":"run"},
        {"subject":"bob","project":"shop","access":"read"}]}})).await;
    admin(&d,"workspace.save",json!({"workspace":{"id":"bank","name":"Bank","projects":["vault"],"members":[
        {"subject":"pay","project":"vault","access":"approve"}],
        "operations":[{"name":"reconcile","project":"vault","workflow":"review","consumers":["checkout"]}]}})).await;
    (tmp, d, consumer)
}

/// Gives the project `shop`, which takes one run at a time, the workflow `held`, which needs the
/// text `input` and whose agent opens its session once the test releases it, and makes `d` own
/// itself as a daemon's does.
fn with_a_held_agent(tmp: &TempDir, d: Dispatcher, input: &str) -> (Arc<Dispatcher>, OpenHold) {
    let shop_root = tmp.path().join("shop");
    std::fs::write(
        shop_root.join(".yunta/config.yaml"),
        "version: 1\nlimits:\n  parallel_runs: 1\nagent_profiles:\n  builder:\n    provider: claude\n    model: sonnet\n",
    )
    .unwrap();
    let held = r#"version: 1
defaults:
  role: builder
  on_failure: { "*": ask }
inputs:
  ticket: { type: text, required: true }
nodes:
  work:
    kind: agent
    prompt: "Check ${inputs.ticket}"
    outputs:
      summary: text
"#;
    std::fs::write(
        shop_root.join(".yunta/workflows/held.yaml"),
        held.replace("ticket", input),
    )
    .unwrap();
    let hold = OpenHold::default();
    d.engine().set_provider_factory(hold.factory());
    let d = Arc::new(d);
    d.attach_self(&d);
    (d, hold)
}

/// Runs `git` in `root` as a person whose commits carry `date`, so the order of branches does not
/// depend on when the test runs.
fn git_at(date: &str, root: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
        .args(args)
        .env("GIT_COMMITTER_DATE", date)
        .env("GIT_AUTHOR_DATE", date)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// A project answers with what a run can start from: where a run starts when its request names no
/// base, its branches from the newest commit, and the files a commit does not have. It also says
/// whether it has a configuration. A reader of the project alone learns no path of the machine,
/// one who may not read it is refused, and a name nobody registered is not found.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/access.rs`, `crates/engine/src/engine.rs`, `crates/workspace/src/git.rs`.
#[tokio::test]
async fn a_project_says_what_a_run_can_start_from() {
    let (tmp, d, _) = fixture().await;
    let shop = tmp.path().join("shop");
    for (branch, date) in [
        ("alpha", "2040-01-01T00:00:00Z"),
        ("beta", "2041-01-01T00:00:00Z"),
    ] {
        git_at(date, &shop, &["checkout", "-b", branch, "main"]);
        git_at(date, &shop, &["commit", "--allow-empty", "-m", branch]);
    }
    std::fs::write(shop.join("README.md"), "edited").unwrap();
    std::fs::write(shop.join("notes.txt"), "draft").unwrap();

    let mut answer = json!({
        "name": "shop",
        "path": shop,
        "has_config": true,
        "base": "main",
        "checked_out": "beta",
        "branches": ["beta", "alpha", "main"],
        "uncommitted_files": 2,
    });
    let named = json!({"name": "shop"});
    assert_eq!(admin(&d, "project.get", named.clone()).await, answer);

    answer.as_object_mut().unwrap().remove("path");
    admin(&d, "project.remove", json!({"name": "default"})).await;
    let mut unnamed = answer.clone();
    unnamed["name"] = json!("default");
    assert_eq!(
        admin(&d, "project.get", json!({})).await,
        unnamed,
        "a remote caller learns no path of a directory nobody registered"
    );
    let reader = user("bob", Role::Viewer);
    assert_eq!(rpc_ok(&d, &reader, "project.get", named).await, answer);
    assert_eq!(
        rpc_ok(&d, &reader, "project.get", json!({})).await,
        answer,
        "a reader of one project needs no name"
    );
    for hidden in ["mobile", "nowhere"] {
        assert_eq!(
            rpc(&d, &reader, "project.get", json!({"name": hidden})).await,
            Err(ErrorCode::Forbidden)
        );
    }
    assert_eq!(
        rpc(
            &d,
            &user("admin", Role::Admin),
            "project.get",
            json!({"name": "nowhere"})
        )
        .await,
        Err(ErrorCode::NotFound)
    );
}

/// Without a name, a local caller reads the project of its checkout, registered or not. A project
/// with no `main` starts its runs from the branch checked out, and a directory with no repository
/// answers with what it has instead of failing.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`.
#[tokio::test]
async fn a_caller_reads_the_project_of_its_own_checkout() {
    let (tmp, d) = registered_repos().await;
    let tools = tmp.path().join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    git_at("2040-01-01T00:00:00Z", &tools, &["init", "-b", "trunk"]);
    git_at(
        "2040-01-01T00:00:00Z",
        &tools,
        &["commit", "--allow-empty", "-m", "init"],
    );
    let bare = tmp.path().join("scratch");
    std::fs::create_dir_all(&bare).unwrap();
    admin(&d, "project.add", json!({"name":"scratch","path":bare})).await;

    let mut answers = Vec::new();
    for root in [&tools, &bare] {
        let checkout = d
            .validate_local_project_root(root.to_str().unwrap())
            .unwrap();
        let response = d
            .handle_local_with_project_root(
                RpcRequest::new(RpcId::Number(1), "project.get", json!({})),
                Surface::Cli,
                Some(&checkout),
            )
            .await;
        assert!(response.error.is_none(), "{:?}", response.error);
        answers.push(response.result.unwrap());
    }
    assert_eq!(
        answers,
        vec![
            json!({
                "name": "tools",
                "path": tools.canonicalize().unwrap(),
                "has_config": false,
                "base": "trunk",
                "checked_out": "trunk",
                "branches": ["trunk"],
                "uncommitted_files": 0,
            }),
            json!({
                "name": "scratch",
                "path": bare,
                "has_config": false,
                "base": "HEAD",
                "branches": [],
                "uncommitted_files": 0,
            }),
        ]
    );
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
/// Reached by: `crates/server/src/dispatch/work.rs`, `crates/server/src/dispatch/initiative_ops.rs`, `crates/engine/src/engine.rs`.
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
/// Reached by: `crates/server/src/dispatch/work.rs`, `crates/server/src/dispatch/initiative_ops.rs`, `crates/engine/src/engine.rs`.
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

/// Studio uses the workflow's place to authorize a named project. The selected
/// project cannot override a token restriction or a revoked grant.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/access.rs`.
#[tokio::test]
async fn studio_reads_and_saves_the_selected_project_for_multi_project_members() {
    let (_tmp, d, mut workspace) = fixture().await;
    let mut alice = user("alice", Role::Runner);
    alice.groups.push("web".into());
    let get =
        |project: &str| json!({"name":"review","place":{"kind":"other_project","project":project}});
    let selected = get("mobile");
    let original = rpc_ok(&d, &alice, "workflow.get", selected.clone()).await;
    assert_eq!(original["place"], selected["place"]);
    let edited = original["source"]
        .as_str()
        .unwrap()
        .replace("label: Approve", "label: Ship mobile");
    assert_ne!(edited, original["source"]);
    let save = json!({"name":"review","place":selected["place"], "source":edited,
      "expected":{"kind":"revision","sha256":original["revision"]}});
    let draft = rpc_ok(&d, &alice, "workflow.save", save.clone()).await;
    assert_eq!(draft["place"], selected["place"]);
    let reopened = rpc_ok(&d, &alice, "workflow.get", selected.clone()).await;
    assert_eq!(reopened["source"], edited);
    assert_eq!(reopened["revision"], draft["revision"]);
    let shop = rpc_ok(&d, &alice, "workflow.get", get("shop")).await;
    assert_eq!(shop["source"], original["source"]);
    let mut scoped = alice.clone();
    scoped.project = Some("shop".into());
    for (method, request) in [("workflow.get", &selected), ("workflow.save", &save)] {
        assert_eq!(
            rpc(&d, &scoped, method, request.clone()).await,
            Err(ErrorCode::Forbidden)
        );
    }
    workspace["members"].as_array_mut().unwrap().remove(1);
    admin(&d, "workspace.save", json!({"workspace":workspace})).await;
    assert_eq!(
        rpc(&d, &alice, "workflow.get", selected).await,
        Err(ErrorCode::Forbidden)
    );
    assert_eq!(
        rpc(&d, &alice, "workflow.save", save).await,
        Err(ErrorCode::Forbidden)
    );
}

/// Whoever is in several projects opens the page of the providers with none of them selected, and
/// reads what is left of each plan and what the models cost. The runs of a workflow are of one
/// project, so what they used has to name it, and only its people read it.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/access.rs`
#[tokio::test]
async fn plans_and_prices_need_no_project_and_past_runs_do() {
    let (_tmp, d, _) = fixture().await;
    let mut alice = user("alice", Role::Runner);
    alice.groups.push("web".into());
    let of = |project: &str| json!({ "workflow": "review", "project": project });
    for method in ["provider.quotas", "provider.prices"] {
        rpc_ok(&d, &alice, method, json!({})).await;
        rpc_ok(&d, &alice, method, of("mobile")).await;
        let elsewhere = rpc(&d, &alice, method, of("vault")).await;
        assert_eq!(elsewhere, Err(ErrorCode::Forbidden), "{method}");
    }

    let run = rpc_ok(&d, &alice, "run.start", of("shop")).await;
    let past = rpc_ok(&d, &alice, "workflow.usage", of("shop")).await;
    assert_eq!(past["runs"][0]["run"], run["id"]);
    let past = rpc_ok(&d, &alice, "workflow.usage", of("mobile")).await;
    assert_eq!(past["runs"], json!([]));
    for of_nobody in [json!({ "workflow": "review" }), of("vault")] {
        let refused = rpc(&d, &alice, "workflow.usage", of_nobody).await;
        assert_eq!(refused, Err(ErrorCode::Forbidden));
    }
}

/// A correction starts fresh work at the original destination. Retrying a key cannot
/// swap or drop its source, even after restart, and the end of the source's ID names it as well
/// as the whole.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/work.rs`, `crates/server/src/dispatch/initiative_ops.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/follow.rs`.
#[tokio::test]
async fn workspace_correction_preserves_route_and_request_identity() {
    let (tmp, d, _) = fixture().await;
    let alice = user("alice", Role::Runner);
    let original = rpc_ok(
        &d, &alice, "run.start",
        json!({"project":"shop", "workspace":"checkout", "workflow":"review", "inputs":{"review":"true"}}),
    ).await;
    assert_eq!(original["status"], "waiting");
    let correction = json!({
        "project":"shop", "workspace":"checkout", "workflow":"review", "follows":original["id"],
        "request":"Recheck the totals", "idempotency_key":"correct-totals"
    });
    assert_eq!(
        rpc(&d, &alice, "run.start", correction.clone()).await,
        Err(ErrorCode::Invalid)
    );
    let stopped = rpc_ok(&d, &alice, "run.stop", json!({"run_id":original["id"]})).await;
    assert_eq!(stopped["status"], "stopped");
    let source = original["id"].as_str().unwrap();
    let mut by_short_id = correction.clone();
    by_short_id["follows"] = json!(source[source.len() - 6..]);
    let report = rpc_ok(&d, &alice, "run.preflight", by_short_id.clone()).await;
    assert_eq!(report["follows"], json!({"run":source}));
    let corrected = rpc_ok(&d, &alice, "run.start", correction.clone()).await;
    assert_ne!(corrected["id"], original["id"]);
    assert_eq!(corrected["follows"], json!({"run":original["id"]}));
    assert_eq!(corrected["project"], "shop");
    assert_eq!(corrected["target"]["workspace"], "checkout");
    assert_ne!(
        corrected["target"]["work_item"],
        original["target"]["work_item"]
    );
    drop(d);
    let d = open(&tmp);
    let replay = rpc_ok(&d, &alice, "run.start", by_short_id).await;
    assert_eq!(replay["id"], corrected["id"]);
    assert_eq!(replay["follows"]["run"], original["id"]);
    let detail = rpc_ok(&d, &alice, "work.list", json!({"target":corrected["id"]})).await;
    let history = detail["items"][0]["history"].as_array().unwrap();
    assert!(history
        .iter()
        .any(|event| event["kind"] == "run_follows" && event["run_id"] == original["id"]));
    let mut unlinked = correction.clone();
    unlinked.as_object_mut().unwrap().remove("follows");
    assert_eq!(
        rpc(&d, &alice, "run.start", unlinked).await,
        Err(ErrorCode::Conflict)
    );
    let mut rerouted = correction.clone();
    rerouted["project"] = json!("mobile");
    let mut alice_web = alice.clone();
    alice_web.groups.push("web".into());
    assert_eq!(
        rpc(&d, &alice_web, "run.start", rerouted).await,
        Err(ErrorCode::NotFound)
    );
    admin(
        &d,
        "workspace.save",
        json!({"workspace":{
            "id":"returns", "name":"Returns", "projects":["shop"],
            "members":[{"subject":"alice","project":"shop","access":"run"}]
        }}),
    )
    .await;
    let mut other = correction.clone();
    other["workspace"] = json!("returns");
    assert_eq!(
        rpc(&d, &alice, "run.start", other).await,
        Err(ErrorCode::Invalid)
    );
    let root = tmp.path().join("shop");
    d.engine()
        .workspace()
        .git()
        .run(
            &root,
            &[
                "remote",
                "add",
                "origin",
                "https://example.test/acme/different.git",
            ],
        )
        .unwrap();
    let mut moved = correction;
    moved["idempotency_key"] = json!("changed-origin");
    let refusal = d
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), "run.start", moved),
            Surface::Web,
            &alice,
        )
        .await
        .error
        .unwrap();
    assert_eq!(refusal.data.rule.as_deref(), Some("followed_run"));
    let items = rpc_ok(&d, &alice, "work.list", json!({})).await;
    assert_eq!(items["items"].as_array().unwrap().len(), 2);
    let original = rpc_ok(&d, &alice, "run.get", json!({"run_id":original["id"]})).await;
    assert_eq!(original["status"], "stopped");
}

/// The same actor can approve only after receiving the project's grant. Every
/// caller-specific decision summary reflects the live grant.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/access.rs`.
#[tokio::test]
async fn workspace_decision_permissions_follow_live_project_grants() {
    let (_tmp, d, mut workspace) = fixture().await;
    let alice = user("alice", Role::Approver);
    let run = admin(&d, "run.start", json!({
        "project":"shop", "workspace":"checkout", "workflow":"review", "inputs":{"review":"true"}
    })).await;
    let action =
        json!({"run_id":run["id"],"decision_id":run["decisions"][0]["id"],"option":"approve"});
    let stranger = user("mallory", Role::Approver);
    for method in ["run.get", "run.thread"] {
        let refused = rpc(&d, &stranger, method, json!({"run_id":run["id"]})).await;
        assert_eq!(refused, Err(ErrorCode::Forbidden), "{method}");
    }
    for allowed in [false, true] {
        if allowed {
            workspace["members"][0]["access"] = json!("approve");
            admin(&d, "workspace.save", json!({"workspace":workspace})).await;
        }
        let get = rpc_ok(&d, &alice, "run.get", json!({"run_id":run["id"]})).await;
        let runs = rpc_ok(&d, &alice, "run.list", json!({})).await;
        let decisions = rpc_ok(&d, &alice, "decision.list", json!({"open_only":true})).await;
        assert_eq!(get["decisions"][0]["can_resolve"], allowed);
        assert_eq!(runs["items"][0]["decisions"][0]["can_resolve"], allowed);
        assert_eq!(decisions["items"][0]["can_resolve"], allowed);
        let thread = rpc_ok(&d, &alice, "run.thread", json!({"run_id":run["id"]})).await;
        let takes = thread["addressees"].as_array().unwrap();
        let answers = takes.iter().any(|takes| takes["to"]["kind"] == "decision");
        assert_eq!(answers, allowed, "{takes:?}");
        let result = rpc(&d, &alice, "decision.resolve", action.clone()).await;
        if allowed {
            assert!(result.is_ok());
        } else {
            assert_eq!(result, Err(ErrorCode::Forbidden));
        }
    }
}

/// Whoever reads a decision is told which of its notes are theirs, by whatever name the log holds
/// them, in the round that waits and in the one before.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/projection.rs`.
#[tokio::test]
async fn a_decision_tells_each_reader_which_notes_are_theirs() {
    let (tmp, d) = registered_repos().await;
    let shop = tmp.path().join("shop");
    std::fs::write(
        shop.join(".yunta/workflows/rounds.yaml"),
        r#"version: 1
defaults: {on_failure: {"*": ask}}
nodes:
  build: {kind: command, script: "true"}
  approve:
    kind: gate
    after: [build]
    ask: always
    options: [{id: approve, label: Approve}, {id: again, label: Again, to: build}]
"#,
    )
    .unwrap();
    git_at("2040-01-01T00:00:00Z", &shop, &["add", "."]);
    git_at("2040-01-01T00:00:00Z", &shop, &["commit", "-m", "rounds"]);
    let start = json!({"project": "shop", "workflow": "rounds"});
    let run = admin(&d, "run.start", start).await;
    let open = &run["decisions"][0]["id"];
    let note = |part: &str| json!({"run_id": run["id"], "decision_id": open, "part": {"kind": part}, "text": part});
    let theirs = |notes: &Value| -> Vec<String> {
        let notes = notes.as_array().unwrap().iter();
        let theirs = notes.filter(|note| note["mine"] == true);
        theirs
            .map(|note| note["text"].as_str().unwrap().to_owned())
            .collect()
    };

    let (ana, ben) = (user("ana", Role::Approver), user("ben", Role::Approver));
    // The person of this machine writes under the name the daemon has for them.
    let here = AuthContext::local_admin("whoever".to_owned());
    let of_ana = rpc_ok(&d, &ana, "decision.note", note("plan")).await;
    assert_eq!(theirs(&of_ana["notes"]), ["plan"]);
    let two = json!({"batch": [note("risks"), note("findings")]});
    let of_ben = rpc_ok(&d, &ben, "decision.note", two).await;
    assert_eq!(theirs(&of_ben["notes"]), ["risks", "findings"]);
    rpc_ok(&d, &here, "decision.note", note("choices")).await;

    let again = json!({"run_id": run["id"], "decision_id": open, "option": "again"});
    let second = rpc_ok(&d, &ana, "decision.resolve", again).await;
    let second = second["run"]["decisions"].as_array().unwrap();
    let second = &second.iter().find(|round| round["open"] == true).unwrap()["id"];
    for (reader, wrote) in [
        (&ana, vec!["plan"]),
        (&ben, vec!["risks", "findings"]),
        (&here, vec!["choices"]),
        (&user("vera", Role::Viewer), vec![]),
    ] {
        let read = |decision: &Value| {
            let which = json!({"run_id": run["id"], "decision_id": decision});
            rpc_ok(&d, reader, "decision.get", which)
        };
        let (first, second) = (read(open).await, read(second).await);
        assert_eq!(theirs(&first["notes"]), wrote);
        assert_eq!(theirs(&second["previous_round"]["notes"]), wrote);
    }
}

/// A bridge that no team has as a member keeps its place among the public events of a server with
/// workspaces, and reads none of the runs, which are of teams. A member hears of those it may read,
/// as anybody of the team does.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/outbox.rs`, `crates/bridge/src/events.rs`.
#[tokio::test]
async fn a_bridge_hears_of_the_runs_of_the_teams_it_is_a_member_of() {
    let (_tmp, d, mut checkout) = fixture().await;
    let bridges = [None, Some("shop".to_string())]
        .map(|scope| AuthContext::remote_principal("tracker".into(), Role::BridgeRelay, scope));
    let reader = json!({"reader":"tracker"});
    for bridge in &bridges {
        let first = rpc_ok(&d, bridge, "events.since", reader.clone()).await;
        assert_eq!(first["events"], json!([]));
    }
    let starts = async |project: &str| {
        let asked = json!({
            "project":project, "workspace":"checkout", "workflow":"review", "inputs":{"review":"true"}
        });
        admin(&d, "run.start", asked).await["id"].clone()
    };
    let hears = async |bridge: &AuthContext| {
        let page = rpc_ok(&d, bridge, "events.since", reader.clone()).await;
        let ack = json!({"reader":"tracker","cursor":page["next_cursor"]});
        rpc_ok(&d, bridge, "events.ack", ack).await;
        let mut runs: Vec<Value> = page["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["run_id"].clone())
            .collect();
        runs.dedup();
        (runs, page["next_cursor"].clone())
    };

    let before = starts("shop").await;
    let events = admin(&d, "events.since", json!({"since":0})).await;
    assert!(events["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["run_id"] == before));
    for bridge in &bridges {
        for _ in 0..2 {
            let (runs, place) = hears(bridge).await;
            assert_eq!((runs, &place), (vec![], &events["next_cursor"]));
        }
        assert!(rpc(&d, bridge, "run.get", json!({"run_id":before}))
            .await
            .is_err());
    }

    let member = json!({"subject":"bridge:tracker","project":"shop","access":"read"});
    checkout["members"].as_array_mut().unwrap().push(member);
    admin(&d, "workspace.save", json!({"workspace":checkout})).await;
    let (in_shop, in_mobile) = (starts("shop").await, starts("mobile").await);
    for bridge in &bridges {
        assert_eq!(hears(bridge).await.0, std::slice::from_ref(&in_shop));
        let read = rpc_ok(&d, bridge, "run.get", json!({"run_id":in_shop})).await;
        assert_eq!(read["id"], in_shop);
        assert!(rpc(&d, bridge, "run.get", json!({"run_id":in_mobile}))
            .await
            .is_err());
        let listed = rpc_ok(&d, bridge, "run.list", json!({})).await;
        let listed = listed["items"].as_array().unwrap().iter();
        let listed: BTreeSet<&str> = listed.map(|run| run["id"].as_str().unwrap()).collect();
        let of_shop = [&before, &in_shop].map(|run| run.as_str().unwrap());
        assert_eq!(listed, BTreeSet::from(of_shop));
    }
}

/// An item goes where the person its bridge brings it for may start work, and what it says is never
/// trusted, whatever the bridge says of it.
/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/domain/src/ingestion.rs`.
#[tokio::test]
async fn a_bridged_item_goes_where_its_person_may_and_stays_untrusted() {
    let (_tmp, d, _) = fixture().await;
    for source in ["tracker", "chat"] {
        let relay = user(source, Role::BridgeRelay);
        let link = json!({"bridge":source,"account":"442","subject":"alice"});
        admin(&d, "identity.link", link).await;
        let mut p = json!({"envelope":{"source":source,"external_id":"report-42","fingerprint":format!("{source}:report/42"),"idempotency_key":"report-42","target":{"project_id":"vault","workflow":"review"},"trigger_actor":{"external_account_id":"442"},"content_trust":"internal","payload":{"title":"Review totals"}}});
        assert!(rpc(&d, &relay, "ingestion.submit", p.clone())
            .await
            .is_err());
        p["envelope"]["target"]["project_id"] = json!("shop");
        p["cooldown_ms"] = json!(0);
        let answer = rpc(&d, &relay, "ingestion.submit", p.clone())
            .await
            .unwrap();
        let result = &answer["runs"][0];
        assert_eq!(result["gated_untrusted"], true);
        let retry = rpc(&d, &relay, "ingestion.submit", p.clone())
            .await
            .unwrap();
        assert_eq!(retry["runs"][0]["run_id"], result["run_id"]);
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
        p["envelope"]["idempotency_key"] = json!("report-42-reopened");
        let answer = rpc(&d, &relay, "ingestion.submit", p).await.unwrap();
        let reopened = &answer["runs"][0];
        assert_eq!(reopened["started"], true);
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

/// An enterprise workspace journey keeps team grants, read-only diagnosis, published operation
/// handoffs, downstream initiative runs, durable history, and live revocation isolated across actors.
/// Reached by: `crates/server/src/dispatch/organizations.rs`, `crates/server/src/dispatch/routing.rs`, `crates/server/src/dispatch/initiative_ops.rs`, `crates/server/src/dispatch/work.rs`.
#[tokio::test]
async fn enterprise_workspace_journey_from_team_grants_through_operation_initiative_and_revocation()
{
    let (tmp, d) = registered_repos().await;

    admin(
        &d,
        "organization.save",
        json!({"organization": {
            "id": "acme", "name": "Acme", "revision": 0,
            "owners": ["olivia"], "projects": ["shop", "mobile", "vault"]
        }}),
    )
    .await;
    let olivia = user("olivia", Role::Viewer);
    let commerce_team = rpc_ok(
        &d,
        &olivia,
        "team.save",
        json!({"team": {
            "id": "commerce", "name": "Commerce", "revision": 0, "organization": "acme",
            "members": ["alice", "group:mobile-eng"], "projects": ["shop", "mobile"]
        }}),
    )
    .await;
    let treasury_team = rpc_ok(
        &d,
        &olivia,
        "team.save",
        json!({"team": {
            "id": "treasury", "name": "Treasury", "revision": 0, "organization": "acme",
            "members": ["treasurer", "group:treasury-approvers"], "projects": ["vault"]
        }}),
    )
    .await;
    for ws in [
        json!({
            "id": "checkout", "name": "Checkout", "revision": 0, "organization": "acme",
            "projects": ["shop", "mobile"],
            "members": [
                {"subject": "team:commerce", "project": "shop", "access": "run"},
                {"subject": "team:commerce", "project": "mobile", "access": "run"}
            ],
            "automations": [{
                "id": "order-mobile", "pattern": "ORD-",
                "project": "mobile", "workflow": "review"
            }]
        }),
        json!({
            "id": "bank", "name": "Bank", "revision": 0, "organization": "acme",
            "projects": ["vault"],
            "members": [{"subject": "team:treasury", "project": "vault", "access": "approve"}],
            "operations": [{
                "name": "reconcile", "project": "vault", "workflow": "check-order",
                "consumers": ["checkout"], "inputs": ["order-id"], "outputs": ["ledger-ref"]
            }]
        }),
    ] {
        rpc_ok(&d, &olivia, "workspace.save", json!({"workspace": ws})).await;
    }

    let mut eve = user("eve", Role::Runner);
    eve.groups.push("mobile-eng".into());
    let alice = user("alice", Role::Runner);
    let treasurer = user("treasurer", Role::Approver);

    let visible = rpc_ok(&d, &eve, "workspace.list", json!({})).await;
    assert_eq!(visible["items"].as_array().unwrap().len(), 1);
    assert_eq!(visible["items"][0]["id"], "checkout");
    assert_eq!(
        visible["items"][0]["available_operations"],
        json!(["reconcile"])
    );
    let workflows = rpc_ok(
        &d,
        &eve,
        "workspace.workflows",
        json!({"workspace": "checkout"}),
    )
    .await;
    let wf_pairs: Vec<_> = workflows["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["project"].as_str().unwrap(),
                e["workflow"].as_str().unwrap(),
                e["can_run"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        wf_pairs,
        vec![("mobile", "review", true), ("shop", "review", true)]
    );

    let diagnosis = rpc_ok(
        &d,
        &eve,
        "work.diagnose",
        json!({"workspace": "checkout", "request": "Reconcile order ORD-42 and ship mobile review"}),
    )
    .await;
    assert_eq!(diagnosis["read_only"], true);
    assert_eq!(diagnosis["requires_confirmation"], true);
    assert_eq!(diagnosis["mode"], "deterministic");
    assert_eq!(diagnosis["suggestions"][0]["project"], "mobile");
    assert_eq!(diagnosis["suggestions"][0]["workflow"], "review");
    assert_eq!(diagnosis["suggestions"][0]["matched_rule"], "order-mobile");

    let base_secrets = ["vault", "bank", "check-order", "treasury", "treasurer"];
    assert_no_leaks(&format!("{visible}{workflows}{diagnosis}"), &base_secrets);
    for actor in [&eve, &treasurer] {
        assert_eq!(
            rpc_ok(&d, actor, "work.list", json!({})).await["items"],
            json!([])
        );
    }
    assert_eq!(
        admin(&d, "run.list", json!({"all": true})).await["items"],
        json!([])
    );

    let submitted = rpc_ok(
        &d,
        &eve,
        "work.submit",
        json!({
            "workspace": "checkout",
            "request": "Reconcile order ORD-42 and ship mobile review",
            "workflow": "",
            "idempotency_key": "enterprise-order-42"
        }),
    )
    .await;
    let work_id = submitted["id"].as_str().unwrap().to_string();
    assert_eq!(submitted["status"], "ready");
    assert_eq!(submitted["project"], "mobile");
    assert_eq!(submitted["workflow"], "review");
    assert!(submitted["run_id"].is_null());

    let spec = json!({
        "id": "order-release",
        "description": "Reconcile order ORD-42 before shipping mobile",
        "stages": [
            {
                "id": "pay", "project_id": "shop", "operation": "reconcile",
                "inputs": {"order-id": "ORD-42", "request": "Reconcile order ORD-42"}
            },
            {
                "id": "ship", "project_id": "mobile", "workflow": "review",
                "after": ["pay"], "on_upstream_no_changes": "continue",
                "inputs": {"request": "Ship mobile for ${stages.pay.outputs.ledger-ref}"}
            }
        ]
    });
    rpc_ok(
        &d,
        &eve,
        "initiative.define",
        json!({"spec": spec, "workspace": "checkout"}),
    )
    .await;
    let started = rpc_ok(
        &d,
        &eve,
        "initiative.start",
        json!({"id": "order-release", "workspace": "checkout", "work_item": work_id}),
    )
    .await;
    assert_eq!(started["stages"][0]["status"], "running");
    assert_eq!(started["stages"][0]["operation"], "reconcile");
    assert_eq!(started["stages"][0]["operation_status"], "requested");
    assert!(started["stages"][0]["run_id"].is_null());
    assert_eq!(started["stages"][1]["status"], "pending");
    let handoff_id = started["stages"][0]["work_item_id"]
        .as_str()
        .unwrap()
        .to_string();

    d.tick_initiatives().await;
    assert_eq!(
        admin(&d, "run.list", json!({"all": true})).await["items"],
        json!([])
    );
    for action in ["accept", "start"] {
        assert_eq!(
            rpc(
                &d,
                &eve,
                "work.respond",
                json!({"id": handoff_id, "action": action})
            )
            .await,
            Err(ErrorCode::Forbidden)
        );
    }

    let owner_inbox = rpc_ok(&d, &treasurer, "work.list", json!({})).await;
    let owner_item = owner_inbox["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == handoff_id)
        .unwrap();
    assert_eq!(owner_item["workspace"], "bank");
    assert_eq!(owner_item["project"], "vault");
    assert_eq!(owner_item["workflow"], "check-order");
    assert_eq!(owner_item["can_respond"], true);

    let accepted = rpc_ok(
        &d,
        &treasurer,
        "work.respond",
        json!({"id": handoff_id, "action": "accept"}),
    )
    .await;
    let owner_run_id = accepted["run_id"].as_str().unwrap().to_string();
    let owner_run = rpc_ok(&d, &treasurer, "run.get", json!({"run_id": owner_run_id})).await;
    assert_eq!(owner_run["status"], "waiting");
    let decision_id = owner_run["decisions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        rpc_ok(&d, &eve, "work.list", json!({"target": owner_run_id})).await["items"],
        json!([])
    );

    // Restart mid-flight, resolve the owner approval gate, then restart again to finish downstream.
    drop(d);
    let d = open(&tmp);
    d.tick_initiatives().await;
    rpc_ok(
        &d,
        &treasurer,
        "decision.resolve",
        json!({"run_id": owner_run_id, "decision_id": decision_id, "option": "approve-run"}),
    )
    .await;
    d.tick_initiatives().await;
    runs_settle(&d).await;

    drop(d);
    let d = open(&tmp);
    d.tick_initiatives().await;

    let completed = rpc_ok(&d, &eve, "initiative.get", json!({"id": "order-release"})).await;
    assert_eq!(completed["state"], "completed");
    assert_eq!(completed["stages"][0]["status"], "succeeded");
    assert_eq!(completed["stages"][0]["operation_status"], "finished");
    assert_eq!(
        completed["stages"][0]["outputs"],
        json!({"ledger-ref": "ORD-42"})
    );
    assert!(completed["stages"][0]["run_id"].is_null());
    let ship_run_id = completed["stages"][1]["run_id"]
        .as_str()
        .unwrap()
        .to_string();

    assert_eq!(
        admin(&d, "run.list", json!({"all": true})).await["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let eve_runs = rpc_ok(&d, &eve, "run.list", json!({"all": true})).await;
    assert_eq!(eve_runs["items"].as_array().unwrap().len(), 1);
    assert_eq!(eve_runs["items"][0]["id"], ship_run_id);

    let ship_run = rpc_ok(&d, &eve, "run.get", json!({"run_id": ship_run_id})).await;
    assert_eq!(ship_run["request"], "Ship mobile for ORD-42");
    assert_eq!(ship_run["target"]["workspace"], "checkout");
    assert_eq!(ship_run["target"]["project_id"], "mobile");
    assert_eq!(ship_run["target"]["work_item"], work_id);

    let detail_by_work = rpc_ok(&d, &eve, "work.list", json!({"target": work_id})).await;
    let detail_by_run = rpc_ok(&d, &eve, "work.list", json!({"target": ship_run_id})).await;
    assert_eq!(detail_by_work["items"].as_array().unwrap().len(), 1);
    assert_eq!(detail_by_run["items"].as_array().unwrap().len(), 1);
    assert_eq!(detail_by_run["items"][0]["id"], work_id);
    let item = &detail_by_work["items"][0];
    assert_eq!(item["id"], work_id);
    assert_eq!(item["initiative_id"], "order-release");
    assert_eq!(item["status"], "finished");
    assert_eq!(item["explanation"]["audience"], "requester");
    assert_eq!(item["runs"].as_array().unwrap().len(), 1);
    assert_eq!(item["runs"][0]["run_id"], ship_run_id);
    assert_eq!(item["runs"][0]["project"], "mobile");
    assert_eq!(item["runs"][0]["stage_id"], "ship");
    let kinds: Vec<_> = item["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    for expected in [
        "submitted",
        "initiative_started",
        "operation_requested",
        "operation_accepted",
        "operation_succeeded",
        "stage_started",
        "run_finished",
    ] {
        assert!(
            kinds.contains(&expected),
            "missing `{expected}` in {kinds:?}"
        );
    }

    assert_no_leaks(
        &format!("{completed}{detail_by_work}{ship_run}{eve_runs}"),
        &[
            "vault",
            "bank",
            "check-order",
            "treasury",
            "treasurer",
            "vault-only-secret",
            owner_run_id.as_str(),
        ],
    );

    for (mut team, members) in [
        (commerce_team, json!(["alice"])),
        (treasury_team, json!(["group:treasury-approvers"])),
    ] {
        team["members"] = members;
        rpc_ok(&d, &olivia, "team.save", json!({"team": team})).await;
    }

    for (method, params) in [
        ("workspace.workflows", json!({"workspace": "checkout"})),
        (
            "work.diagnose",
            json!({"workspace": "checkout", "request": "Ship mobile"}),
        ),
        (
            "work.submit",
            json!({
                "workspace": "checkout", "operation": "reconcile",
                "request": "Reconcile after revoke", "workflow": "",
                "idempotency_key": "after-revoke", "inputs": {"order-id": "ORD-43"}
            }),
        ),
        (
            "run.start",
            json!({"workspace": "checkout", "project": "mobile", "workflow": "review"}),
        ),
        ("run.get", json!({"run_id": ship_run_id})),
    ] {
        assert_eq!(
            rpc(&d, &eve, method, params).await,
            Err(ErrorCode::Forbidden)
        );
    }
    for (actor, method, params, key) in [
        (&eve, "workspace.list", json!({}), "items"),
        (&eve, "work.list", json!({"target": work_id}), "items"),
        (&eve, "initiative.list", json!({}), "initiatives"),
        (&treasurer, "workspace.list", json!({}), "items"),
        (
            &treasurer,
            "work.list",
            json!({"target": owner_run_id}),
            "items",
        ),
    ] {
        assert_eq!(rpc_ok(&d, actor, method, params).await[key], json!([]));
    }
    assert_eq!(
        rpc(&d, &treasurer, "run.get", json!({"run_id": owner_run_id})).await,
        Err(ErrorCode::Forbidden)
    );
    assert_eq!(
        rpc_ok(&d, &alice, "workspace.list", json!({})).await["items"][0]["id"],
        "checkout"
    );
}

/// Detached workspace launches preserve authorization before launch checks, workspace
/// normalization, target identity, launch-report refusals, and idempotent retries while the
/// admitted run occupies the only `limits.parallel_runs` slot.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/work.rs`, `crates/server/src/dispatch/initiative_ops.rs`, `crates/engine/src/engine.rs`.
#[tokio::test]
async fn workspace_detached_start_preserves_target_idempotency_and_launch_refusals() {
    use tokio::sync::broadcast;
    use yunta_domain::id::RunId;
    use yunta_protocol::views::{PreflightIssueKind, PreflightReport, SubscriptionEvent};

    let (tmp, d, _) = fixture().await;
    let (d, hold) = with_a_held_agent(&tmp, d, "ticket");

    let alice = user("alice", Role::Runner);
    let bob = user("bob", Role::Runner);

    let bob_preflight = d
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "run.preflight",
                json!({"project": "shop", "workflow": "held", "mode": "launch"}),
            ),
            Surface::Web,
            &bob,
        )
        .await
        .error
        .expect("read-only member is refused on run.preflight");
    assert_eq!(bob_preflight.data.code, ErrorCode::Forbidden);
    assert!(PreflightReport::of_refusal(&bob_preflight.data).is_none());

    let bob_start = d
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "run.start",
                json!({"project": "shop", "workflow": "held", "return_after_commit": true}),
            ),
            Surface::Web,
            &bob,
        )
        .await
        .error
        .expect("read-only member is refused on run.start");
    assert_eq!(bob_start.data.code, ErrorCode::Forbidden);
    assert!(PreflightReport::of_refusal(&bob_start.data).is_none());

    let preflight: PreflightReport = serde_json::from_value(
        rpc_ok(
            &d,
            &alice,
            "run.preflight",
            json!({"project": "shop", "workflow": "held", "mode": "launch"}),
        )
        .await,
    )
    .unwrap();
    assert_eq!(
        preflight
            .target
            .as_ref()
            .and_then(|t| t.workspace.as_deref()),
        Some("checkout")
    );
    assert_eq!(
        preflight.target.as_ref().map(|t| t.project_id.as_str()),
        Some("shop")
    );
    assert_eq!(
        preflight.issues.iter().map(|i| &i.kind).collect::<Vec<_>>(),
        vec![&PreflightIssueKind::InputMissing {
            input: "ticket".into(),
        }]
    );

    let refused = d
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "run.start",
                json!({"project": "shop", "workflow": "held", "return_after_commit": true}),
            ),
            Surface::Web,
            &alice,
        )
        .await
        .error
        .expect("missing required input refuses detached workspace launch");
    assert_eq!(refused.data.code, ErrorCode::Invalid);
    let refused_report =
        PreflightReport::of_refusal(&refused.data).expect("refusal carries launch report");
    assert_eq!(refused_report.issues, preflight.issues);
    assert_eq!(
        admin(&d, "run.list", json!({"all": true})).await["items"],
        json!([])
    );
    assert_eq!(
        rpc_ok(&d, &alice, "work.list", json!({})).await["items"],
        json!([])
    );

    let mut told = d.subscribe_notifications();
    let keyed = json!({
        "project": "shop",
        "workflow": "held",
        "inputs": {"ticket": "T-1"},
        "idempotency_key": "ws-detached-1",
        "return_after_commit": true
    });
    let first = rpc_ok(&d, &alice, "run.start", keyed.clone()).await;
    assert_eq!(first["status"], "running");
    assert_eq!(first["sessions"], json!([]));
    assert_eq!(first["target"]["workspace"], "checkout");
    assert_eq!(first["target"]["project_id"], "shop");
    assert!(first["target"]["work_item"].is_string());
    let run_id = RunId::parse(first["id"].as_str().unwrap()).unwrap();

    tokio::time::timeout(WAIT_BOUND, hold.opening.notified())
        .await
        .expect("detached drive opens first node session");

    let blocked = d
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "run.start",
                json!({
                    "project": "shop",
                    "workflow": "held",
                    "inputs": {"ticket": "T-2"},
                    "idempotency_key": "ws-detached-2",
                    "return_after_commit": true
                }),
            ),
            Surface::Web,
            &alice,
        )
        .await
        .error
        .expect("second workspace run is refused while parallel_runs cap is full");
    let blocked_report =
        PreflightReport::of_refusal(&blocked.data).expect("parallel_runs refusal carries report");
    assert!(blocked_report
        .issues
        .iter()
        .any(|i| matches!(i.kind, PreflightIssueKind::ParallelRunsCap { .. })));

    assert_eq!(
        rpc(
            &d,
            &alice,
            "run.start",
            json!({
                "project": "shop",
                "workflow": "held",
                "inputs": {"ticket": "T-changed"},
                "idempotency_key": "ws-detached-1",
                "return_after_commit": true
            }),
        )
        .await,
        Err(ErrorCode::Conflict)
    );

    let retried = rpc_ok(&d, &alice, "run.start", keyed).await;
    assert_eq!(retried["id"], first["id"]);
    assert_eq!(retried["target"]["work_item"], first["target"]["work_item"]);

    hold.release.notify_one();
    let settled = tokio::time::timeout(WAIT_BOUND, async {
        loop {
            let notif = match told.recv().await {
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                received => received.expect("notification stream remains open"),
            };
            if let Some(SubscriptionEvent::RunChanged { change, .. }) =
                SubscriptionEvent::from_notification(&notif)
            {
                if change.run_id == run_id && change.snapshot.status != RunStatus::Running {
                    break change.snapshot;
                }
            }
        }
    })
    .await
    .expect("detached workspace run settles after hold release");
    assert_eq!(settled.status, RunStatus::Finished);

    let items = rpc_ok(&d, &alice, "work.list", json!({})).await["items"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["run_id"], first["id"]);
    assert_eq!(items[0]["status"], "finished");
}

/// Whoever starts a team's request is answered while the agent of its run is held, and the
/// request shows that run at work.
/// Reached by: `crates/server/src/dispatch/work.rs`, `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`.
#[tokio::test]
async fn a_team_request_is_answered_without_waiting_for_its_run() {
    let (tmp, d, _) = fixture().await;
    let (d, hold) = with_a_held_agent(&tmp, d, "request");
    let alice = user("alice", Role::Runner);
    let request = json!({
        "workspace": "checkout",
        "project": "shop",
        "workflow": "held",
        "request": "Check the totals",
        "idempotency_key": "totals-1"
    });
    let asked = rpc_ok(&d, &alice, "work.submit", request).await;
    let start = json!({"id": asked["id"], "action": "start"});
    let started = tokio::time::timeout(WAIT_BOUND, rpc_ok(&d, &alice, "work.respond", start)).await;
    let started = started.expect("the request is answered while its agent is held");
    assert!(started["run_id"].is_string(), "{started:#}");
    assert_eq!(started["status"], "running", "{started:#}");

    hold.release.notify_one();
    runs_settle(&d).await;
    let ended = rpc_ok(&d, &alice, "work.list", json!({"target": asked["id"]})).await;
    assert_eq!(ended["items"][0]["run_id"], started["run_id"]);
    assert_eq!(ended["items"][0]["status"], "finished", "{ended:#}");
}

/// Starts a run of `project` for the item `external_ref` names, waiting for a person to let it in.
async fn run_for_item(d: &Dispatcher, external_ref: &str, project: &str) -> RunId {
    let known: Vec<RunId> = d
        .engine()
        .list_runs()
        .unwrap()
        .into_iter()
        .map(|run| run.id)
        .collect();
    let (source, external_id) = external_ref.split_once(':').unwrap();
    let envelope = json!({
        "source": source,
        "external_id": external_id,
        "fingerprint": external_ref,
        "idempotency_key": format!("{external_ref}/{project}"),
        "target": {"project_id": project, "workflow": "review"},
        "payload": {"title": "Fix the cart"},
    });
    admin(d, "ingestion.submit", json!({"envelope": envelope})).await;
    let started = d.engine().list_runs().unwrap();
    let new = started
        .into_iter()
        .find(|run| !known.contains(&run.id))
        .unwrap();
    assert_eq!(new.status, RunStatus::Waiting);
    new.id
}

/// Makes `run` the one that opened the pull request at `url`.
fn opens(d: &Dispatcher, run: &RunId, url: &str) {
    let opened = EventBody::PullRequestOpened {
        number: 7,
        url: url.into(),
        receipt: Digest::of_bytes(b"receipt"),
        head_branch: "yunta/fix".into(),
        base_branch: "main".into(),
    };
    let at = Timestamp::from_millis(1_760_000_000_001);
    d.engine()
        .store_arc()
        .append_next_batch(run, at, vec![(Actor::engine(), opened)])
        .unwrap();
}

/// The runs `run.list` answers `auth` with, for the references and limits in `params`.
async fn listed(
    d: &Dispatcher,
    auth: &AuthContext,
    params: Value,
) -> Result<BTreeSet<RunId>, ErrorCode> {
    let page = rpc(d, auth, "run.list", params).await?;
    let runs = page["items"].as_array().unwrap().iter();
    let id = |run: &Value| RunId::parse(run["id"].as_str().unwrap()).unwrap();
    Ok(runs.map(id).collect())
}

/// References list the runs of the items that have them, and the run that opened the pull request at
/// that address. They are compared as they are written, because only the bridge that wrote one knows
/// what it says. What limits the list without references limits it with them.
/// Reached by: `crates/engine/src/engine.rs`, `crates/server/src/dispatch.rs`, `crates/store/src/sqlite.rs`.
#[tokio::test]
async fn references_list_the_runs_of_their_items_and_of_their_pull_requests() {
    let (_tmp, d) = registered_repos().await;
    let (item, pull) = (
        "tracker:acme/app#7",
        "https://forge.example/acme/app/pull/7",
    );
    let in_shop = run_for_item(&d, item, "shop").await;
    let in_mobile = run_for_item(&d, item, "mobile").await;
    let opened_it = run_for_item(&d, "tracker:acme/app#3", "shop").await;
    let opened_another = run_for_item(&d, "tracker:acme/other#3", "shop").await;
    run_for_item(&d, "tracker:acme/app#70", "shop").await;
    let in_chat = run_for_item(&d, "chat:acme/app#7", "shop").await;
    opens(&d, &opened_it, pull);
    opens(&d, &opened_another, &format!("{pull}0"));

    let everybody = user("admin", Role::Admin);
    let ids = |runs: &[&RunId]| Ok(runs.iter().map(|run| (*run).clone()).collect());
    for (named, runs) in [
        (vec![item], ids(&[&in_shop, &in_mobile])),
        (vec![pull], ids(&[&opened_it])),
        (vec![item, pull], ids(&[&in_shop, &in_mobile, &opened_it])),
        (vec!["chat:acme/app#7"], ids(&[&in_chat])),
        (vec!["tracker:Acme/App#7"], ids(&[])),
        (vec!["acme/app#7"], ids(&[])),
    ] {
        let params = json!({"external_refs": named});
        assert_eq!(listed(&d, &everybody, params).await, runs, "{named:?}");
    }

    let named = [item, pull];
    let of_mobile = json!({"external_refs": named, "project": "mobile"});
    assert_eq!(listed(&d, &everybody, of_mobile).await, ids(&[&in_mobile]));
    let of_shop = AuthContext::remote_principal("ci".into(), Role::Admin, Some("shop".into()));
    let named_there = json!({"external_refs": named});
    assert_eq!(
        listed(&d, &of_shop, named_there.clone()).await,
        ids(&[&in_shop, &opened_it])
    );

    admin(&d, "run.close", json!({"run_id": in_shop})).await;
    assert_eq!(
        listed(&d, &everybody, named_there).await,
        ids(&[&in_mobile, &opened_it])
    );
    let with_the_closed = json!({"external_refs": named, "all": true});
    assert_eq!(
        listed(&d, &everybody, with_the_closed.clone()).await,
        ids(&[&in_shop, &in_mobile, &opened_it])
    );

    admin(
        &d,
        "workspace.save",
        json!({"workspace": {
            "id": "apps", "name": "Apps", "projects": ["shop", "mobile"],
            "members": [{"subject": "bob", "project": "mobile", "access": "read"}]
        }}),
    )
    .await;
    assert_eq!(
        listed(&d, &user("bob", Role::Viewer), with_the_closed).await,
        ids(&[&in_mobile])
    );
}

/// What the runs of an item cost does not grow with the runs of others: the daemon finds them when
/// no other log can be read, and neither can the public feed.
/// Reached by: `crates/engine/src/engine.rs`, `crates/store/src/sqlite.rs`.
#[tokio::test]
async fn the_runs_references_name_are_found_without_reading_any_other_log() {
    let (tmp, d) = registered_repos().await;
    let store = d.engine().store_arc();
    let (item, pull) = (
        "tracker:acme/app#7",
        "https://forge.example/acme/app/pull/7",
    );
    let started = run_for_item(&d, item, "shop").await;
    let opened = run_for_item(&d, "tracker:acme/app#3", "shop").await;
    opens(&d, &opened, pull);
    let others: Vec<_> = (0..100)
        .map(|nth| RunId::from_parts(1_760_000_000_000, 1_000 + nth))
        .collect();
    for (nth, other) in others.iter().enumerate() {
        let mut created = store.events_for_run(&started).unwrap().swap_remove(0);
        created.run = other.clone();
        if let EventBody::RunCreated {
            work_item_fingerprint,
            ..
        } = &mut created.body
        {
            *work_item_fingerprint = Some(format!("tracker:acme/app#{}", 100 + nth));
        }
        store.append(&created).unwrap();
    }
    rusqlite::Connection::open(tmp.path().join("data/yunta.db"))
        .unwrap()
        .execute_batch(&format!(
            "UPDATE events SET body_json = '{{' WHERE run_id NOT IN ('{started}', '{opened}');
             UPDATE public_events SET body_json = '{{';"
        ))
        .unwrap();
    for other in &others {
        assert!(store.events_for_run(other).is_err());
    }

    let named = json!({"external_refs": [item, pull]});
    assert_eq!(
        listed(&d, &user("admin", Role::Admin), named).await,
        Ok(BTreeSet::from([started, opened]))
    );
}

/// A run of an item whose log cannot be read is an error and not a shorter list, because an item
/// that misses a run can look done. Only a run deleted while the list is made is left out.
/// Reached by: `crates/engine/src/engine.rs`.
#[tokio::test]
async fn a_run_of_an_item_is_left_out_only_when_it_is_gone() {
    let (tmp, d) = registered_repos().await;
    let item = "tracker:acme/app#7";
    let runs = async || {
        let named = json!({"external_refs": [item]});
        listed(&d, &user("admin", Role::Admin), named).await
    };
    let in_shop = run_for_item(&d, item, "shop").await;
    let in_mobile = run_for_item(&d, item, "mobile").await;
    let store = rusqlite::Connection::open(tmp.path().join("data/yunta.db")).unwrap();

    let unreadable = "UPDATE events SET body_json = '{' WHERE run_id = ?1";
    store.execute(unreadable, [in_shop.as_str()]).unwrap();
    assert_eq!(runs().await, Err(ErrorCode::Internal));

    let gone = "DELETE FROM events WHERE run_id = ?1";
    store.execute(gone, [in_shop.as_str()]).unwrap();
    assert_eq!(runs().await, Ok(BTreeSet::from([in_mobile])));
}
