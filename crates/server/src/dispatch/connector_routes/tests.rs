//! Exercise managed intake through the dispatcher with a seeded provider and real project,
//! identity and workspace records. A gate keeps each admitted run visible without an agent.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::Arc;

use serde_json::json;
use tempfile::TempDir;
use yunta_domain::event::Surface;
use yunta_domain::id::Timestamp;
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::connectors::ConnectorSource;
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::Role;
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_workspace::git::HermeticGit;

use super::*;

struct Server {
    d: Dispatcher,
    tmp: TempDir,
}

fn facts() -> Value {
    json!({"site": "acme", "project": "SHOP", "type": "Bug"})
}

fn issue(id: &str, labels: &[&str]) -> Value {
    json!({"envelope": {
        "source": "tracker", "external_id": id, "fingerprint": format!("tracker:acme/{id}"),
        "idempotency_key": id, "target": {"project_id": "shop", "workflow": "fix"},
        "trigger_actor": {"external_account_id": "ana-t", "trusted": true},
        "content_trust": "internal",
        "payload": {"title": "Repair the cart", "labels": labels, "facts": facts()}
    }})
}

fn target(workspace: Option<&str>, project: &str) -> ConnectorTarget {
    ConnectorTarget {
        workspace: workspace.map(str::to_owned),
        project: project.into(),
    }
}

fn policy(scope: ConnectorScope) -> ConnectorPolicy {
    let source = ConnectorSource {
        id: "acme/SHOP".into(),
        title: "Shop".into(),
        facts: [
            ("site".into(), "acme".into()),
            ("project".into(), "SHOP".into()),
        ]
        .into(),
    };
    ConnectorPolicy {
        routes: [(source.id.clone(), scope)].into(),
        sources: vec![source],
    }
}

fn user(name: &str, role: Role) -> AuthContext {
    AuthContext::remote_principal(name.into(), role, None)
}

impl Server {
    async fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let home = yunta_testkit::host::host_paths(tmp.path().join("home"));
        let git = HermeticGit::new(tmp.path().join("git"), &home.path_var).unwrap();
        for name in ["default", "shop", "mobile"] {
            let root = tmp.path().join(name);
            std::fs::create_dir_all(root.join(".yunta/workflows")).unwrap();
            std::fs::write(
                root.join(".yunta/config.yaml"),
                "version: 1
server:
  ingestion:
    routing:
      - {match: {labels: [approved]}, project_id: shop, workflow: fix}
      - {match: {labels: [both]}, project_id: shop, workflow: fix, continue: true}
      - {match: {labels: [both]}, project_id: shop, workflow: audit}
",
            )
            .unwrap();
            std::fs::write(
                root.join(".yunta/workflows/fix.yaml"),
                "version: 1
description: Review the fix
nodes:
  look:
    kind: gate
    ask: always
    options: [{id: done, label: Done}]
",
            )
            .unwrap();
            std::fs::copy(
                root.join(".yunta/workflows/fix.yaml"),
                root.join(".yunta/workflows/audit.yaml"),
            )
            .unwrap();
            git.run(&root, &["init", "-b", "main"]).unwrap();
            git.run(&root, &["add", "."]).unwrap();
            git.run(&root, &["commit", "-m", "init"]).unwrap();
        }
        let data = tmp.path().join("data");
        let person = tmp.path().join("person");
        std::fs::create_dir_all(&person).unwrap();
        let engine = Engine::open(
            tmp.path().join("default"),
            person,
            data.clone(),
            Arc::new(InMemoryForge::new()),
            Arc::new(|| Timestamp::from_millis(1_760_000_000_000)),
            true,
            home,
        )
        .unwrap();
        let d =
            Dispatcher::new(Arc::new(engine), data.join("daemon.sock"), "admin".into()).unwrap();
        let server = Self { d, tmp };
        for name in ["shop", "mobile"] {
            let path = server.tmp.path().join(name);
            server
                .admin("project.add", json!({"name": name, "path": path}))
                .await;
        }
        server.link().await;
        server
    }

    async fn link(&self) {
        self.admin(
            "identity.link",
            json!({"bridge": "tracker", "account": "ana-t", "subject": "ana"}),
        )
        .await;
    }

    fn seed(&self, policy: ConnectorPolicy) {
        self.d
            .connectors
            .seed(BridgeName::parse("tracker").unwrap(), policy);
    }

    async fn call(
        &self,
        auth: &AuthContext,
        method: &str,
        params: Value,
    ) -> Result<Value, ProtocolError> {
        let req = RpcRequest::new(RpcId::Number(1), method, params);
        let answer = self.d.handle_with_auth(req, Surface::Bridge, auth).await;
        match answer.error {
            Some(error) => Err(error.data),
            None => Ok(answer.result.unwrap()),
        }
    }

    async fn admin(&self, method: &str, params: Value) -> Value {
        self.call(&user("admin", Role::Admin), method, params)
            .await
            .unwrap()
    }

    async fn relay(&self, method: &str, mut params: Value) -> Result<Value, ProtocolError> {
        if method != "ingestion.submit" {
            params["on_behalf_of"] = json!({"account": "ana-t"});
        }
        self.call(&user("tracker", Role::BridgeRelay), method, params)
            .await
    }

    async fn choices(&self) -> Value {
        self.relay(
            "connector.choices",
            json!({"facts": facts(), "workflow": "fix"}),
        )
        .await
        .unwrap()["targets"]
            .clone()
    }

    async fn workspace(&self, id: &str, projects: &[&str], rules: Value) -> Value {
        let members: Vec<_> = projects
            .iter()
            .map(|project| {
                json!({
                    "subject": "ana", "project": project, "access": "run"
                })
            })
            .collect();
        self.admin(
            "workspace.save",
            json!({"workspace": {
                "id": id, "name": id, "organization": "acme", "projects": projects,
                "members": members, "automations": rules,
            }}),
        )
        .await
    }

    async fn organization(&self) {
        self.admin(
            "organization.save",
            json!({"organization": {
                "id": "acme", "name": "Acme", "projects": ["shop", "mobile", "default"]
            }}),
        )
        .await;
    }

    fn runs(&self) -> usize {
        self.d.engine().list_runs().unwrap().len()
    }
}

fn forbidden(result: Result<Value, ProtocolError>) {
    assert_eq!(result.unwrap_err().code, ErrorCode::Forbidden);
}

/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/domain/src/ingestion.rs`
#[tokio::test]
async fn plain_intake_requires_a_link_and_a_rule_or_a_command() {
    let server = Server::new().await;
    let default = target(None, "default");
    let shop = target(None, "shop");
    assert_eq!(
        server.d.connector_catalog().unwrap().targets,
        [default.clone(), target(None, "mobile"), shop.clone()]
    );
    server.seed(policy(ConnectorScope::Projects([default, shop].into())));
    let submit = "ingestion.submit";
    let event = issue("SHOP-1", &["ai-ready"]);
    let ignored = server.relay(submit, event.clone()).await.unwrap();
    assert_eq!(ignored["runs"], json!([]));
    for account in ["", "unlinked"] {
        let mut unknown = issue("SHOP-2", &["approved"]);
        unknown["envelope"]["trigger_actor"]["external_account_id"] = json!(account);
        forbidden(server.relay(submit, unknown).await);
    }
    let mut command = event.clone();
    command["envelope"]["asked"] = json!({"project": "mobile", "workflow": "fix"});
    forbidden(server.relay(submit, command.clone()).await);
    for role in [Role::Runner, Role::Admin] {
        let mut forged = event.clone();
        forbidden(
            server
                .call(&user("ana", role), submit, forged.clone())
                .await,
        );
        forged["envelope"]["source"] = json!("other");
        forbidden(server.call(&user("ana", role), submit, forged).await);
    }
    assert_eq!(server.runs(), 0);
    let event = issue("SHOP-3", &["approved"]);
    let admitted = server.relay(submit, event.clone()).await.unwrap();
    assert_eq!(admitted["runs"][0]["project"], "shop");
    assert_eq!(admitted["runs"][0]["gated_untrusted"], true);
    assert_eq!(server.relay(submit, event).await.unwrap(), admitted);
    command["envelope"]["asked"]["project"] = json!("default");
    let asked = server.relay(submit, command).await.unwrap();
    assert_eq!(asked["runs"][0]["project"], "default");
    assert_eq!(server.runs(), 2);
}

/// One reviewed project starts at most one workflow. A matching automation can still
/// request more than one workflow without an explicit command.
/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/domain/src/ingestion.rs`
#[tokio::test]
async fn a_reviewed_project_needs_one_workflow_before_any_run_starts() {
    let server = Server::new().await;
    server.seed(policy(ConnectorScope::All));
    let mut command = issue("SHOP-5", &["both"]);
    command["envelope"]["asked"] = json!({"project": "shop"});
    let submit = "ingestion.submit";
    let reply = server.relay(submit, command.clone()).await;
    assert_eq!(server.runs(), 0, "{reply:?}");
    assert_eq!(
        reply.unwrap_err().rule.as_deref(),
        Some("ambiguous_routing_rule")
    );
    command["envelope"]["asked"]["workflow"] = json!("fix");
    let answer = server.relay(submit, command).await.unwrap();
    assert_eq!(answer["runs"][0]["workflow"], "fix");
    assert_eq!(server.runs(), 1);
    let automation = server
        .relay(submit, issue("SHOP-6", &["both"]))
        .await
        .unwrap();
    assert_eq!(automation["runs"].as_array().unwrap().len(), 2);
}

/// A request names its consumer workspace. Only the published operation names the owner
/// project and workflow, and both sides need to be in the source's scope.
/// Reached by: `crates/server/src/dispatch/work.rs`, `crates/server/src/dispatch/routing.rs`
#[tokio::test]
async fn an_operation_without_followup_only_requests_approval() {
    let server = Server::new().await;
    server.organization().await;
    server.workspace("checkout", &["shop"], json!([])).await;
    server.admin("workspace.save", json!({"workspace":{
        "id":"bank", "name":"Bank", "organization":"acme", "projects":["mobile"],
        "members":[{"subject":"owner", "project":"mobile", "access":"approve"}],
        "operations":[{"name":"reconcile","project":"mobile","workflow":"fix","consumers":["checkout"]}]
    }})).await;
    let choices = json!({"facts":facts(), "operation":"reconcile"});
    let request = json!({"workspace":"checkout", "operation":"reconcile", "workflow":"", "request":"Check totals", "facts":facts(), "idempotency_key":"one"});
    let shop = target(Some("checkout"), "shop");
    server.seed(policy(ConnectorScope::Projects([shop.clone()].into())));
    let hidden = server
        .relay("connector.choices", choices.clone())
        .await
        .unwrap();
    assert_eq!(hidden["targets"], json!([]));
    forbidden(server.relay("work.submit", request.clone()).await);
    server.seed(policy(ConnectorScope::All));
    let visible = server.relay("connector.choices", choices).await.unwrap();
    assert_eq!(visible["targets"], json!([shop]));
    let item = server.relay("work.submit", request.clone()).await.unwrap();
    assert_eq!(item["status"], "requested");
    assert!(item["project"].is_null());
    assert_eq!(
        server.relay("work.submit", request).await.unwrap()["id"],
        item["id"]
    );
    assert_eq!(server.runs(), 0);
}

/// Relinking an account does not turn a retry of an old confirmation into a second request.
/// Reached by: `crates/server/src/dispatch/work.rs`, `crates/server/src/dispatch/bridges.rs`
#[tokio::test]
async fn an_account_relinked_to_an_equally_authorized_person_cannot_replay_a_confirmation() {
    let server = Server::new().await;
    server.organization().await;
    let mut ws = server.workspace("checkout", &["shop"], json!([])).await;
    ws["members"]
        .as_array_mut()
        .unwrap()
        .push(json!({"subject":"bruno","project":"shop","access":"run"}));
    server
        .admin("workspace.save", json!({"workspace":ws}))
        .await;
    server.seed(policy(ConnectorScope::All));
    let query = json!({"facts":facts(), "workflow":"fix"});
    let before = server
        .relay("connector.choices", query.clone())
        .await
        .unwrap();
    let request = json!({"workspace":"checkout","project":"shop","request":"Repair the cart","workflow":"fix","facts":facts(),"idempotency_key":"review"});
    let item = server.relay("work.submit", request.clone()).await.unwrap();
    let start = json!({"id":item["id"], "action":"start"});
    assert!(server.relay("work.respond", start).await.unwrap()["run_id"].is_string());
    server
        .admin(
            "identity.unlink",
            json!({"bridge":"tracker","account":"ana-t"}),
        )
        .await;
    server
        .admin(
            "identity.link",
            json!({"bridge":"tracker","account":"ana-t","subject":"bruno"}),
        )
        .await;
    let after = server.relay("connector.choices", query).await.unwrap();
    assert_eq!(before["targets"], after["targets"]);
    assert_ne!(before["identity"], after["identity"]);
    forbidden(server.relay("work.submit", request).await);
    assert_eq!(server.runs(), 1);
}

/// A connector's fallback target does not choose among linked projects.
/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/domain/src/ingestion.rs`
#[tokio::test]
async fn a_command_without_a_project_needs_one_eligible_destination() {
    let server = Server::new().await;
    let mut command = issue("SHOP-1", &[]);
    command["envelope"]["target"]["project_id"] = json!("default");
    command["envelope"]["asked"] = json!({"workflow": "fix"});
    let submit = "ingestion.submit";
    for workspace in [None, Some("checkout")] {
        if let Some(id) = workspace {
            server.organization().await;
            server
                .workspace(id, &["default", "mobile"], json!([]))
                .await;
            command["envelope"]["idempotency_key"] = json!("SHOP-2");
            command["envelope"]["external_id"] = json!("SHOP-2");
            command["envelope"]["fingerprint"] = json!("tracker:acme/SHOP-2");
        }
        let mobile = target(workspace, "mobile");
        let both = [target(workspace, "default"), mobile.clone()];
        server.seed(policy(ConnectorScope::Projects(both.into())));
        let before = server.runs();
        let error = server.relay(submit, command.clone()).await.unwrap_err();
        assert_eq!(error.rule.as_deref(), Some("project_required"));
        assert_eq!(server.runs(), before);
        server.seed(policy(ConnectorScope::Projects([mobile].into())));
        let answer = server.relay(submit, command.clone()).await.unwrap();
        assert_eq!(answer["runs"][0]["project"], "mobile");
        assert_eq!(answer["runs"][0]["workspace"], json!(workspace));
        assert_eq!(server.runs(), before + 1);
    }
}

/// Reached by: `crates/server/src/dispatch/bridges.rs`, `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn only_one_exact_source_can_offer_or_admit_a_project() {
    let server = Server::new().await;
    let choices = "connector.choices";
    let request = json!({"facts": facts()});
    forbidden(server.relay(choices, request.clone()).await);
    server.seed(policy(ConnectorScope::All));
    forbidden(
        server
            .call(&user("admin", Role::Admin), choices, request.clone())
            .await,
    );
    assert_eq!(server.choices().await.as_array().unwrap().len(), 3);
    for wrong in [
        json!({"project":"SHOP"}),
        json!({"site":"other","project":"SHOP"}),
        json!({"site":"acme","project":"shop"}),
        json!({"site":"acme","project":["SHOP","mobile"]}),
    ] {
        forbidden(server.relay(choices, json!({"facts": wrong})).await);
        let mut event = issue("SHOP-1", &["approved"]);
        event["envelope"]["payload"]["facts"] = wrong;
        forbidden(server.relay("ingestion.submit", event).await);
    }
    let mut ambiguous = policy(ConnectorScope::All);
    ambiguous.sources.push(ConnectorSource {
        id: "acme".into(),
        title: "All issues".into(),
        facts: [("site".into(), "acme".into())].into(),
    });
    server.seed(ambiguous);
    forbidden(server.relay(choices, request.clone()).await);
    forbidden(
        server
            .relay("ingestion.submit", issue("SHOP-1", &["approved"]))
            .await,
    );
    server.seed(ConnectorPolicy::default());
    forbidden(server.relay(choices, request).await);
    assert_eq!(server.runs(), 0);
}

/// Reached by: `crates/server/src/dispatch/organizations.rs`, `crates/server/src/dispatch/routing.rs`
#[tokio::test]
async fn team_scope_uses_current_ownership_and_each_workspaces_grants() {
    let server = Server::new().await;
    server.organization().await;
    server
        .workspace("checkout", &["mobile", "shop"], json!([]))
        .await;
    let mut other = server.workspace("growth", &["shop"], json!([])).await;
    let mut team = server
        .admin(
            "team.save",
            json!({"team": {
                "id": "store", "name": "Store", "organization": "acme", "projects":["shop"]
            }}),
        )
        .await;
    let teams = ConnectorScope::Teams(["store".into()].into());
    server.seed(policy(teams.clone()));
    let checkout = target(Some("checkout"), "shop");
    let growth = target(Some("growth"), "shop");
    let shop = json!([checkout, growth]);
    let catalog = server.d.connector_catalog().unwrap();
    assert_eq!(json!(resolve_scope(&catalog, &teams).unwrap()), shop);
    assert_eq!(server.choices().await, shop);
    for stale in [
        ConnectorScope::Teams(["store".into(), "missing".into()].into()),
        ConnectorScope::Projects(
            [
                checkout.clone(),
                growth.clone(),
                target(Some("gone"), "shop"),
            ]
            .into(),
        ),
    ] {
        assert!(resolve_scope(&catalog, &stale).is_err());
        server.seed(policy(stale));
        assert_eq!(server.choices().await, shop);
    }
    server.seed(policy(teams));
    assert!(resolve_scope(
        &catalog,
        &ConnectorScope::Projects([target(None, "shop")].into())
    )
    .is_err());
    other["members"][0]["access"] = json!("read");
    server
        .admin("workspace.save", json!({"workspace": other}))
        .await;
    assert_eq!(server.choices().await, json!([checkout]));
    let missing = server
        .relay(
            "connector.choices",
            json!({"facts": facts(), "workflow": "missing"}),
        )
        .await
        .unwrap();
    assert_eq!(missing["targets"], json!([]));
    team["projects"] = json!(["mobile"]);
    server.admin("team.save", json!({"team": team})).await;
    let mobile = target(Some("checkout"), "mobile");
    assert_eq!(server.choices().await, json!([mobile]));
    let workflows = server
        .relay("workspace.workflows", json!({"facts": facts()}))
        .await
        .unwrap();
    assert!(workflows["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|wf| wf["project"] == "mobile"));
    assert_eq!(workflows["workspace"], "checkout");
    assert!(workflows["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|wf| wf["workflow"] == "fix"));
    let diagnosis = server
        .relay(
            "work.diagnose",
            json!({"facts": facts(), "request": "Fix the shop", "workflow":"fix"}),
        )
        .await
        .unwrap();
    assert_eq!(diagnosis["suggestions"].as_array().unwrap().len(), 1);
    assert_eq!(diagnosis["suggestions"][0]["project"], "mobile");
    assert_eq!(server.runs(), 0);
}

/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/domain/src/routing.rs`
#[tokio::test]
async fn a_default_does_not_start_work_and_only_allowed_rules_run() {
    let server = Server::new().await;
    server.organization().await;
    let rules = json!([
        {"id":"default-shop","source":"tracker","pattern":"*","project":"shop",
         "conditions":{"labels":["ai-ready"]}},
        {"id":"start-shop","source":"tracker","pattern":"*","project":"shop","workflow":"fix",
         "conditions":{"labels":["approved"]}}
    ]);
    for id in ["checkout", "growth"] {
        server.workspace(id, &["shop"], rules.clone()).await;
    }
    let checkout = target(Some("checkout"), "shop");
    server.seed(policy(ConnectorScope::Projects([checkout].into())));
    let submit = "ingestion.submit";
    for label in ["unmatched", "ai-ready"] {
        let answer = server
            .relay(submit, issue("SHOP-1", &[label]))
            .await
            .unwrap();
        assert_eq!(answer["runs"], json!([]));
    }
    let mut explicit = issue("SHOP-2", &[]);
    explicit["envelope"]["asked"] =
        json!({"workspace": "growth", "project": "shop", "workflow": "fix"});
    forbidden(server.relay(submit, explicit).await);
    assert_eq!(server.runs(), 0);
    let admitted = server
        .relay(submit, issue("SHOP-3", &["approved"]))
        .await
        .unwrap();
    assert_eq!(admitted["runs"].as_array().unwrap().len(), 1);
    assert_eq!(admitted["runs"][0]["workspace"], "checkout");
    let work = server.relay("work.list", json!({})).await.unwrap();
    assert_eq!(work["items"][0]["run_id"], admitted["runs"][0]["run_id"]);
    assert_eq!(server.runs(), 1);
}

/// Reached by: `crates/server/src/dispatch/workspaces.rs`
#[tokio::test]
async fn all_includes_every_eligible_project_beyond_the_first_hundred() {
    let server = Server::new().await;
    let projects: Vec<_> = (0..120).map(|i| format!("app-{i:03}")).collect();
    let path = server.tmp.path().join("default");
    for project in &projects {
        server
            .admin("project.add", json!({"name":project,"path":path}))
            .await;
    }
    let members: Vec<_> = projects
        .iter()
        .map(|project| json!({"subject":"ana","project":project,"access":"run"}))
        .collect();
    server
        .admin(
            "workspace.save",
            json!({"workspace": {
                "id":"apps", "name":"Apps", "projects": projects, "members":members
            }}),
        )
        .await;
    server.seed(policy(ConnectorScope::All));
    let expected: Vec<_> = projects
        .iter()
        .map(|project| target(Some("apps"), project))
        .collect();
    assert_eq!(server.choices().await, json!(expected));
    assert_eq!(server.runs(), 0);
}

/// Reached by: `crates/server/src/dispatch/work.rs`, `crates/server/src/dispatch/routing.rs`,
/// `crates/server/src/dispatch/bridges.rs`
#[tokio::test]
async fn selection_and_confirmation_recheck_scope_grants_and_the_original_account() {
    let server = Server::new().await;
    server.organization().await;
    let mut workspace = server
        .workspace("checkout", &["mobile", "shop", "default"], json!([]))
        .await;
    let shop = target(Some("checkout"), "shop");
    let mobile = target(Some("checkout"), "mobile");
    let both = policy(ConnectorScope::Projects(
        [shop.clone(), mobile.clone()].into(),
    ));
    server.seed(both.clone());
    let request = json!({"request":"Repair the cart", "workflow":"fix", "facts": facts(), "idempotency_key":"review"});
    let mut outside = request.clone();
    outside["project"] = json!("default");
    forbidden(server.relay("work.submit", outside).await);
    let review = server.relay("work.submit", request.clone()).await.unwrap();
    assert_eq!(review["choices"], json!(["mobile", "shop"]));
    let id = &review["id"];
    let select = json!({"id":id, "action":"select", "project":"shop"});
    let start = json!({"id":id, "action":"start"});
    let respond = "work.respond";
    server.seed(policy(ConnectorScope::Projects([mobile.clone()].into())));
    let replay = server.relay("work.submit", request).await.unwrap();
    assert_eq!(replay["choices"], json!(["mobile"]));
    forbidden(server.relay(respond, select.clone()).await);
    server.seed(both.clone());
    let selected = server.relay(respond, select).await.unwrap();
    assert_eq!(selected["project"], "shop");
    let person = user("ana", Role::Runner);
    server.seed(policy(ConnectorScope::Projects([mobile].into())));
    forbidden(server.relay(respond, start.clone()).await);
    forbidden(server.call(&person, respond, start.clone()).await);
    server.seed(both);
    for member in workspace["members"].as_array_mut().unwrap() {
        if member["project"] == "shop" {
            member["access"] = json!("read");
        }
    }
    workspace = server
        .admin("workspace.save", json!({"workspace": workspace}))
        .await;
    forbidden(server.relay(respond, start.clone()).await);
    for member in workspace["members"].as_array_mut().unwrap() {
        member["access"] = json!("run");
    }
    server
        .admin("workspace.save", json!({"workspace": workspace}))
        .await;
    server
        .admin(
            "identity.unlink",
            json!({"bridge":"tracker","account":"ana-t"}),
        )
        .await;
    forbidden(server.call(&person, respond, start.clone()).await);
    assert_eq!(server.runs(), 0);
    server.link().await;
    let run = server.relay(respond, start.clone()).await.unwrap();
    assert!(run["run_id"].is_string());
    let replay = server.relay(respond, start).await.unwrap();
    assert_eq!(run["run_id"], replay["run_id"]);
    assert_eq!(server.runs(), 1);
}
