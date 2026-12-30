//! Exercise managed intake through the dispatcher with a seeded provider and real project,
//! identity and workspace records. A gate keeps each admitted run visible without an agent.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::Arc;

use serde_json::json;
use tempfile::TempDir;
use yunta_domain::event::Surface;
use yunta_domain::id::{RunId, Timestamp};
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::connectors::ConnectorSource;
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::Role;
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_workspace::git::HermeticGit;

use super::*;
use crate::connectors::Routing;

const SHOP: &str = "yc-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MOBILE: &str = "yc-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const OTHER_SHOP: &str = "yc-cccccccccccccccccccccccccccccccc";

struct Server {
    d: Dispatcher,
    tmp: TempDir,
}

fn facts() -> Value {
    json!({"site": "acme", "project": "SHOP", "type": "Bug"})
}

fn issue(id: &str, labels: &[&str]) -> Value {
    issue_from("tracker", id, labels)
}

fn issue_from(bridge: &str, id: &str, labels: &[&str]) -> Value {
    json!({"envelope": {
        "source": bridge, "external_id": id, "fingerprint": format!("{bridge}:acme/{id}"),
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
        repository_host: None,
        repository_case_insensitive: false,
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
      - {match: {source: tracker, labels: [approved]}, project_id: shop, workflow: fix}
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
        let server = Self::open(tmp);
        for name in ["shop", "mobile"] {
            let path = server.tmp.path().join(name);
            server
                .admin("project.add", json!({"name": name, "path": path}))
                .await;
        }
        server.link().await;
        server
    }

    fn open(tmp: TempDir) -> Self {
        let home = yunta_testkit::host::host_paths(tmp.path().join("home"));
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
        Self { d, tmp }
    }

    async fn link(&self) {
        self.link_as("tracker").await;
    }

    async fn link_as(&self, bridge: &str) {
        self.admin(
            "identity.link",
            json!({"bridge": bridge, "account": "ana-t", "subject": "ana"}),
        )
        .await;
    }

    fn seed(&self, policy: ConnectorPolicy) {
        self.d
            .connectors
            .seed(BridgeName::parse("tracker").unwrap(), policy);
    }

    fn connect(
        &self,
        bridge: &str,
        organization: Option<&str>,
        policy: ConnectorPolicy,
        users: Option<&[&str]>,
    ) {
        self.d.connectors.seed_routing(
            BridgeName::parse(bridge).unwrap(),
            Routing {
                provider: BridgeName::parse("tracker").unwrap(),
                organization: organization.map(str::to_owned),
                policy,
                users: users.map(|ids| ids.iter().map(|id| (*id).to_owned()).collect()),
            },
        );
    }

    fn seed_acme(&self, policy: ConnectorPolicy) {
        self.connect("tracker", Some("acme"), policy, None);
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

    async fn relay(&self, method: &str, params: Value) -> Result<Value, ProtocolError> {
        self.relay_as("tracker", method, params).await
    }

    async fn relay_as(
        &self,
        bridge: &str,
        method: &str,
        mut params: Value,
    ) -> Result<Value, ProtocolError> {
        if method != "ingestion.submit" {
            params["on_behalf_of"] = json!({"account": "ana-t"});
        }
        self.call(&user(bridge, Role::BridgeRelay), method, params)
            .await
    }

    async fn choices(&self) -> Value {
        self.choices_for("fix").await
    }

    async fn choices_for(&self, workflow: &str) -> Value {
        self.relay(
            "connector.choices",
            json!({"facts": facts(), "workflow": workflow}),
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

    async fn publish_operation(&self) {
        self.organization().await;
        self.workspace("checkout", &["shop"], json!([])).await;
        self.admin("workspace.save", json!({"workspace":{
            "id":"bank", "name":"Bank", "organization":"acme", "projects":["mobile"],
            "members":[{"subject":"owner", "project":"mobile", "access":"approve"}],
            "operations":[{"name":"reconcile","project":"mobile","workflow":"fix","consumers":["checkout"]}]
        }})).await;
    }

    async fn tenants(&self) {
        for (org, workspace, project, bridge) in [
            ("acme", "checkout", "shop", SHOP),
            ("elsewhere", "apps", "mobile", MOBILE),
        ] {
            self.admin(
                "organization.save",
                json!({"organization":{"id":org,"name":"Company","projects":[project]}}),
            )
            .await;
            self.admin(
                "team.save",
                json!({"team":{"id":workspace,"organization":org,"name":"Developers","members":["ana"],"projects":[project]}}),
            )
            .await;
            self.admin(
                "workspace.save",
                json!({"workspace":{
                    "id":workspace,"name":"Shop","organization":org,"projects":[project],
                    "members":[{"subject":"ana","project":project,"access":"run"}],
                    "automations":[{"id":"approved","source":"tracker","pattern":"*",
                        "project":project,"workflow":"fix","conditions":{"labels":["approved"]}}]
                }}),
            )
            .await;
            self.connect(bridge, Some(org), policy(ConnectorScope::All), None);
            self.link_as(bridge).await;
        }
        self.connect(OTHER_SHOP, Some("acme"), policy(ConnectorScope::All), None);
        self.link_as(OTHER_SHOP).await;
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
        server.d.connector_catalog(None).unwrap().targets,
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
    server.publish_operation().await;
    let choices = json!({"facts":facts(), "operation":"reconcile"});
    let request = json!({"workspace":"checkout", "operation":"reconcile", "workflow":"", "request":"Check totals", "facts":facts(), "idempotency_key":"one"});
    let shop = target(Some("checkout"), "shop");
    server.seed_acme(policy(ConnectorScope::Projects([shop.clone()].into())));
    let hidden = server
        .relay("connector.choices", choices.clone())
        .await
        .unwrap();
    assert_eq!(hidden["targets"], json!([]));
    forbidden(server.relay("work.submit", request.clone()).await);
    server.seed_acme(policy(ConnectorScope::All));
    let visible = server.relay("connector.choices", choices).await.unwrap();
    assert_eq!(visible["targets"], json!([shop]));
    let item = server.relay("work.submit", request.clone()).await.unwrap();
    assert_eq!(item["status"], "requested");
    assert!(item["project"].is_null());
    assert_eq!(
        server.relay("work.submit", request).await.unwrap()["id"],
        item["id"]
    );
    let accept = json!({"id":item["id"], "action":"accept"});
    let owner = user("owner", Role::Approver);
    server.seed_acme(policy(ConnectorScope::Projects([shop].into())));
    forbidden(server.call(&owner, "work.respond", accept.clone()).await);
    server.connect(
        "tracker",
        Some("acme"),
        policy(ConnectorScope::All),
        Some(&[]),
    );
    forbidden(server.call(&owner, "work.respond", accept.clone()).await);
    assert_eq!(server.runs(), 0);
    server.seed_acme(policy(ConnectorScope::All));
    let accepted = server.call(&owner, "work.respond", accept).await.unwrap();
    let get = json!({"run_id":accepted["run_id"]});
    server.call(&owner, "run.get", get.clone()).await.unwrap();
    forbidden(server.relay("run.get", get.clone()).await);
    forbidden(
        server
            .call(&user("tracker", Role::BridgeRelay), "run.get", get)
            .await,
    );
    assert_eq!(server.runs(), 1);
}

/// Reached by: `crates/server/src/dispatch/initiative_ops.rs`, `crates/server/src/dispatch/work.rs`
#[tokio::test]
async fn a_recovered_operation_cannot_drop_its_initiatives_connection() {
    let server = Server::new().await;
    server.publish_operation().await;
    server.seed_acme(policy(ConnectorScope::All));
    let item = server.relay("work.submit", json!({
        "request":"Review totals","workflow":"fix","facts":facts(),"idempotency_key":"totals"
    })).await.unwrap();
    let person = user("ana", Role::Runner);
    server
        .call(
            &person,
            "initiative.define",
            json!({
                "spec":{"id":"totals","description":"Review totals","stages":[
                    {"id":"review","project_id":"shop","operation":"reconcile"}
                ]},
                "workspace":"checkout"
            }),
        )
        .await
        .unwrap();
    let started = server
        .call(
            &person,
            "initiative.start",
            json!({
                "id":"totals","workspace":"checkout","work_item":item["id"]
            }),
        )
        .await
        .unwrap();
    let id = started["stages"][0]["work_item_id"].as_str().unwrap();
    let mut child = server.d.record(id).unwrap().unwrap();
    assert_eq!(child.connector_account.as_deref(), Some("ana-t"));
    child.connector_account = None;
    child.item.source = Some(WorkItemSource::Workspace);
    child.submitted.facts.clear();
    child.save(&server.d).unwrap();
    let Server { d, tmp } = server;
    drop(d);
    let server = Server::open(tmp);
    server.connect(
        "tracker",
        Some("acme"),
        policy(ConnectorScope::All),
        Some(&[]),
    );
    let owner = user("owner", Role::Approver);
    let accept = json!({"id":id,"action":"accept"});
    forbidden(server.call(&owner, "work.respond", accept.clone()).await);
    let mut parent = server
        .d
        .record(item["id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    parent.connector_account = None;
    parent.save(&server.d).unwrap();
    forbidden(server.call(&owner, "work.respond", accept).await);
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
    server.seed_acme(policy(ConnectorScope::All));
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
        let seed = |targets| {
            server.connect(
                "tracker",
                workspace.map(|_| "acme"),
                policy(ConnectorScope::Projects(targets)),
                None,
            )
        };
        seed(both.into());
        let before = server.runs();
        let error = server.relay(submit, command.clone()).await.unwrap_err();
        assert_eq!(error.rule.as_deref(), Some("project_required"));
        assert_eq!(server.runs(), before);
        seed([mobile].into());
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
        repository_host: None,
        repository_case_insensitive: false,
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
    server.seed_acme(policy(teams.clone()));
    let checkout = target(Some("checkout"), "shop");
    let growth = target(Some("growth"), "shop");
    let shop = json!([checkout, growth]);
    let catalog = server.d.connector_catalog(Some("acme")).unwrap();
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
        server.seed_acme(policy(stale));
        assert_eq!(server.choices().await, shop);
    }
    server.seed_acme(policy(teams));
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
    server.seed_acme(policy(ConnectorScope::Projects([checkout].into())));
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

/// Listing choices must not inspect every repository's forge credentials and Git remote.
/// Reached by: `crates/server/src/dispatch/workspaces.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn all_includes_every_eligible_project_beyond_the_first_hundred() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use yunta_forge::port::{ForgeFactory, ForgePort};

    struct Forges(AtomicUsize);
    impl ForgeFactory for Forges {
        fn build_for_project(&self, _: &str, _: &std::path::Path) -> Arc<dyn ForgePort> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Arc::new(InMemoryForge::new())
        }
    }

    let server = Server::new().await;
    let projects: Vec<_> = (0..120).map(|i| format!("app-{i:03}")).collect();
    let workflow = server.tmp.path().join("default/.yunta/workflows/fix.yaml");
    for project in &projects {
        let path = server.tmp.path().join(project);
        std::fs::create_dir_all(path.join(".yunta/workflows")).unwrap();
        std::fs::copy(&workflow, path.join(".yunta/workflows/fix.yaml")).unwrap();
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
    let forges = Arc::new(Forges(AtomicUsize::new(0)));
    server.d.engine.set_forge_factory(forges.clone());
    assert_eq!(server.choices().await, json!(expected));
    assert_eq!(server.runs(), 0);
    assert_eq!(forges.0.load(Ordering::Relaxed), 0);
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
    server.seed_acme(both.clone());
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
    server.seed_acme(policy(ConnectorScope::Projects([mobile.clone()].into())));
    let replay = server.relay("work.submit", request).await.unwrap();
    assert_eq!(replay["choices"], json!(["mobile"]));
    let detail = server
        .relay("work.list", json!({"target":id}))
        .await
        .unwrap();
    assert_eq!(
        detail["items"][0]["explanation"]["granted_projects"],
        json!(["mobile"])
    );
    forbidden(server.relay(respond, select.clone()).await);
    server.seed_acme(both.clone());
    let selected = server.relay(respond, select).await.unwrap();
    assert_eq!(selected["project"], "shop");
    let person = user("ana", Role::Runner);
    server.seed_acme(policy(ConnectorScope::Projects([mobile].into())));
    forbidden(server.relay(respond, start.clone()).await);
    forbidden(server.call(&person, respond, start.clone()).await);
    server.seed_acme(both);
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

/// The daemon still serves its own project if the control store omits its row.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/workspaces.rs`
#[tokio::test]
async fn a_plain_host_offers_default_once_with_or_without_a_registration() {
    let server = Server::new().await;
    server.seed(policy(ConnectorScope::All));
    let expected = json!([
        target(None, "default"),
        target(None, "mobile"),
        target(None, "shop")
    ]);
    assert_eq!(server.choices().await, expected);
    let store = server.d.engine.store_arc();
    assert!(store.remove_project("default").unwrap());
    assert_eq!(server.choices().await, expected);
    assert!(store.remove_project("mobile").unwrap());
    assert_eq!(
        server.choices().await,
        json!([target(None, "default"), target(None, "shop")])
    );
    let missing = server.tmp.path().join("missing");
    for name in ["default", "shop"] {
        store
            .upsert_project(name, missing.to_str().unwrap())
            .unwrap();
    }
    assert_eq!(server.choices().await, json!([target(None, "default")]));
}

/// A project name can point at a different folder between two requests.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/workspaces.rs`
#[tokio::test]
async fn choices_follow_the_current_folder_and_never_offer_the_hosts_home() {
    let server = Server::new().await;
    let base = server.tmp.path();
    let alias = base.join("alias");
    std::os::unix::fs::symlink(base.join("shop"), &alias).unwrap();
    server
        .admin("project.add", json!({"name":"alias","path":alias}))
        .await;
    let project = target(None, "alias");
    server.seed(policy(ConnectorScope::Projects([project.clone()].into())));
    assert_eq!(server.choices().await, json!([project]));
    let home = base.join("home/.yunta/workflows");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::copy(
        base.join("shop/.yunta/workflows/fix.yaml"),
        home.join("fix.yaml"),
    )
    .unwrap();
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(base.join("home"), &alias).unwrap();
    assert_eq!(server.choices().await, json!([]));
}

/// Reached by: `crates/server/src/dispatch/workspaces.rs`, `crates/engine/src/workflows.rs`
#[tokio::test]
async fn choices_require_a_readable_project_workflow_by_its_listed_name() {
    let server = Server::new().await;
    server.seed(policy(ConnectorScope::All));
    let base = server.tmp.path();
    let pack = base.join("shop/.yunta/packs/tools");
    let workflow = pack.join("workflows/ship.yaml");
    std::fs::create_dir_all(pack.join("workflows")).unwrap();
    std::fs::write(
        pack.join("pack.yaml"),
        "name: tools
publisher: acme
version: 1.0.0
description: Tools
license: Apache-2.0
contents:
  workflows: [workflows/ship.yaml]
",
    )
    .unwrap();
    let source = base.join("shop/.yunta/workflows/fix.yaml");
    std::fs::copy(&source, &workflow).unwrap();
    std::fs::create_dir_all(base.join("person/workflows")).unwrap();
    std::fs::copy(&source, base.join("person/workflows/ship.yaml")).unwrap();
    assert_eq!(server.choices_for("ship").await, json!([]));
    assert_eq!(server.choices_for("tools/ship").await, json!([]));
    assert_eq!(
        server.choices_for("acme/ship").await,
        json!([target(None, "shop")])
    );
    std::fs::write(&workflow, "nodes: [").unwrap();
    assert_eq!(server.choices_for("acme/ship").await, json!([]));
    std::fs::copy(&source, &workflow).unwrap();
    std::fs::create_dir_all(base.join("person/packs")).unwrap();
    std::fs::rename(pack, base.join("person/packs/tools")).unwrap();
    assert_eq!(server.choices_for("acme/ship").await, json!([]));
}

/// A user with grants in both organizations still sees only this connection's catalog.
/// Reached by: `crates/server/src/dispatch/organizations.rs`, `crates/server/src/dispatch/routing.rs`
#[tokio::test]
async fn each_connection_resolves_only_its_owners_registered_destinations() {
    let server = Server::new().await;
    server.tenants().await;
    server
        .admin(
            "workspace.save",
            json!({"workspace":{
                "id":"plain","name":"Shop","projects":["default"],
                "members":[{"subject":"ana","project":"default","access":"run"}]
            }}),
        )
        .await;

    let shop = target(Some("checkout"), "shop");
    let mobile = target(Some("apps"), "mobile");
    let plain = target(Some("plain"), "default");
    let acme = server.d.connector_catalog(Some("acme")).unwrap();
    assert_eq!(acme.targets, std::slice::from_ref(&shop));
    assert_eq!(acme.teams.len(), 1);
    assert_eq!(acme.teams[0].id, "checkout");
    assert!(server.d.connector_catalog(Some("missing")).is_err());
    assert!(resolve_scope(&acme, &ConnectorScope::Teams(["apps".into()].into())).is_err());
    let standalone = server.d.connector_catalog(None).unwrap();
    assert_eq!(standalone.targets, std::slice::from_ref(&plain));
    assert!(standalone.teams.is_empty());
    server.seed(policy(ConnectorScope::All));
    assert_eq!(server.choices().await, json!([plain]));
    let ask = json!({"facts":facts()});
    let choices = "connector.choices";
    let a = server.relay_as(SHOP, choices, ask.clone()).await.unwrap();
    let b = server.relay_as(MOBILE, choices, ask.clone()).await.unwrap();
    assert_eq!(a["targets"], json!([shop]));
    assert_eq!(b["targets"], json!([mobile]));
    assert_ne!(a["identity"], b["identity"]);

    for scope in [
        ConnectorScope::Teams(["apps".into()].into()),
        ConnectorScope::Projects([mobile, plain].into()),
    ] {
        server.connect(SHOP, Some("acme"), policy(scope), None);
        let offered = server.relay_as(SHOP, choices, ask.clone()).await.unwrap();
        assert_eq!(offered["targets"], json!([]));
    }
    server.connect(SHOP, Some("missing"), policy(ConnectorScope::All), None);
    forbidden(server.relay_as(SHOP, choices, ask).await);
}

/// A provider rule applies to every installation. The account, the work and each reader's
/// cursor belong to the individual connection even within one organization.
/// Reached by: `crates/server/src/dispatch/access.rs`, `crates/server/src/dispatch/ingestion.rs`, `crates/server/src/dispatch/bridges.rs`, `crates/server/src/outbox.rs`
#[tokio::test]
async fn deliveries_with_the_same_provider_ids_keep_their_own_runs_and_readers() {
    let server = Server::new().await;
    server.tenants().await;
    let reader = json!({"reader":"updates"});
    let bridges = [SHOP, MOBILE, OTHER_SHOP].map(|name| user(name, Role::BridgeRelay));
    for bridge in &bridges {
        let page = server
            .call(bridge, "events.since", reader.clone())
            .await
            .unwrap();
        assert_eq!(page["events"], json!([]));
    }
    let mut runs = Vec::new();
    for (bridge, project) in bridges.iter().zip(["shop", "mobile", "shop"]) {
        let name = &bridge.actor_id;
        let event = issue_from(name, "SHOP-1", &["approved"]);
        let result = server
            .call(bridge, "ingestion.submit", event.clone())
            .await
            .unwrap();
        assert_eq!(result["runs"].as_array().unwrap().len(), 1);
        assert_eq!(result["runs"][0]["project"], project);
        assert_eq!(
            server
                .call(bridge, "ingestion.submit", event)
                .await
                .unwrap(),
            result
        );
        let id = result["runs"][0]["run_id"].clone();
        let item = server.relay_as(name, "work.list", json!({})).await.unwrap();
        assert_eq!(item["items"].as_array().unwrap().len(), 1);
        assert_eq!(item["items"][0]["source"], name.as_str());
        assert_eq!(item["items"][0]["run_id"], id);
        runs.push(id);
    }
    assert_eq!(server.runs(), 3);
    let catalog = server.d.catalog().unwrap();
    for (bridge, id) in bridges.iter().zip(&runs) {
        let name = &bridge.actor_id;
        let run_id = RunId::parse(id.as_str().unwrap()).unwrap();
        for (source, visible) in [("acme/SHOP", true), ("other", false)] {
            let mut listener = bridge.clone();
            listener.transport = Transport::Connector {
                revision: 1,
                source: Some(source.into()),
            };
            assert_eq!(server.d.run_visible(&catalog, &listener, &run_id), visible);
        }
        let own = json!({"run_id":id});
        let run = server.call(bridge, "run.get", own.clone()).await.unwrap();
        assert_eq!(run["external_refs"], json!([format!("{name}:acme/SHOP-1")]));
        let listed = server
            .call(bridge, "run.list", json!({"all":true}))
            .await
            .unwrap();
        assert_eq!(listed["items"].as_array().unwrap().len(), 1);
        assert_eq!(listed["items"][0]["id"], *id);
        let other = runs.iter().find(|other| *other != id).unwrap();
        let foreign = json!({"run_id":other});
        for method in ["run.get", "decision.list", "run.stop"] {
            forbidden(server.call(bridge, method, foreign.clone()).await);
        }
        forbidden(server.relay_as(name, "run.get", foreign.clone()).await);
        forbidden(
            server
                .call(
                    bridge,
                    "run.link",
                    json!({"run_id":other,"external_ref":format!("{name}:alias")}),
                )
                .await,
        );
        let page = server
            .call(bridge, "events.since", reader.clone())
            .await
            .unwrap();
        let events = page["events"].as_array().unwrap();
        assert!(!events.is_empty());
        assert!(events.iter().all(|event| event["run_id"] == *id));
        server
            .call(
                bridge,
                "events.ack",
                json!({"reader":"updates","cursor":page["next_cursor"]}),
            )
            .await
            .unwrap();
        assert_eq!(
            server
                .call(bridge, "events.since", reader.clone())
                .await
                .unwrap()["events"],
            json!([])
        );
    }
    server.connect(SHOP, Some("acme"), policy(ConnectorScope::All), Some(&[]));
    forbidden(
        server
            .call(&bridges[0], "run.get", json!({"run_id":runs[0]}))
            .await,
    );
    assert_eq!(
        server
            .call(&bridges[0], "events.since", json!({"since":0}))
            .await
            .unwrap()["events"],
        json!([])
    );
}

/// Revoking use or membership prevents confirmation in Yunta and through the original
/// connection. A grant on another team or another connection cannot replace the original.
/// Reached by: `crates/server/src/dispatch/work.rs`, `crates/server/src/dispatch/organizations.rs`
#[tokio::test]
async fn pending_work_rechecks_the_connections_own_users_and_teams() {
    let server = Server::new().await;
    server.tenants().await;
    let request =
        json!({"request":"Fix totals","workflow":"fix","facts":facts(),"idempotency_key":"one"});
    let user_access =
        |ids: &[&str]| server.connect(SHOP, Some("acme"), policy(ConnectorScope::All), Some(ids));
    user_access(&["team:checkout"]);
    let item = server
        .relay_as(SHOP, "work.submit", request.clone())
        .await
        .unwrap();
    assert_eq!(item["source"], SHOP);
    let second = server
        .relay_as(OTHER_SHOP, "work.submit", request.clone())
        .await
        .unwrap();
    assert_ne!(item["id"], second["id"]);
    let start = json!({"action":"start","id":item["id"]});
    let person = user("ana", Role::Runner);
    forbidden(
        server
            .relay_as(OTHER_SHOP, "work.respond", start.clone())
            .await,
    );
    for users in [&[][..], &["team:apps"], &["bruno"]] {
        user_access(users);
        forbidden(server.relay_as(SHOP, "work.submit", request.clone()).await);
        forbidden(server.relay_as(SHOP, "work.respond", start.clone()).await);
        forbidden(server.call(&person, "work.respond", start.clone()).await);
        forbidden(
            server
                .relay_as(
                    SHOP,
                    "ingestion.submit",
                    issue_from(SHOP, "SHOP-1", &["approved"]),
                )
                .await,
        );
    }
    user_access(&["team:checkout"]);
    let teams = server
        .admin("team.list", json!({"organization":"acme"}))
        .await;
    let mut team = teams["items"][0].clone();
    team["members"] = json!([]);
    server.admin("team.save", json!({"team":team})).await;
    forbidden(server.call(&person, "work.respond", start.clone()).await);
    assert_eq!(server.runs(), 0);
    user_access(&["ana"]);
    let launched = server
        .call(&person, "work.respond", start.clone())
        .await
        .unwrap();
    assert!(launched["run_id"].is_string());
    let get = json!({"run_id":launched["run_id"]});
    server.relay_as(SHOP, "run.get", get.clone()).await.unwrap();
    forbidden(server.relay_as(OTHER_SHOP, "run.get", get.clone()).await);
    user_access(&[]);
    forbidden(server.call(&person, "work.respond", start).await);
    forbidden(server.relay_as(SHOP, "run.get", get).await);
    assert_eq!(server.runs(), 1);
}

/// The provider selects a default from two eligible projects. A later promotion in
/// Yunta still needs the connection's current route to every stage.
/// Reached by: `crates/server/src/dispatch/routing.rs`, `crates/server/src/dispatch/work.rs`
#[tokio::test]
async fn promotion_rechecks_the_route_of_the_original_request() {
    let server = Server::new().await;
    server.organization().await;
    server
        .workspace(
            "checkout",
            &["shop", "mobile"],
            json!([{"id":"default","source":"tracker","pattern":"*","project":"shop"}]),
        )
        .await;
    server.link_as(SHOP).await;
    let set_scope = |scope| server.connect(SHOP, Some("acme"), policy(scope), None);
    set_scope(ConnectorScope::All);
    let item = server.relay_as(
        SHOP, "work.submit",
        json!({"request":"Repair cart","workflow":"fix","facts":facts(),"idempotency_key":"cart"}),
    ).await.unwrap();
    assert_eq!(item["project"], "shop");
    assert_eq!(item["source"], SHOP);
    let person = user("ana", Role::Runner);
    server
        .call(
            &person,
            "initiative.define",
            json!({
                "spec":{"id":"cart","description":"Repair both carts","stages":[
                    {"id":"web","project_id":"shop","workflow":"fix"},
                    {"id":"phone","project_id":"mobile","workflow":"fix","after":["web"]}
                ]},
                "workspace":"checkout"
            }),
        )
        .await
        .unwrap();
    let start = json!({"id":"cart","workspace":"checkout","work_item":item["id"]});
    set_scope(ConnectorScope::Projects(
        [target(Some("checkout"), "shop")].into(),
    ));
    forbidden(
        server
            .call(&person, "initiative.start", start.clone())
            .await,
    );
    assert_eq!(server.runs(), 0);
    set_scope(ConnectorScope::All);
    let started = server
        .call(&person, "initiative.start", start)
        .await
        .unwrap();
    let get = json!({"run_id":started["stages"][0]["run_id"]});
    server.relay_as(SHOP, "run.get", get.clone()).await.unwrap();
    set_scope(ConnectorScope::Projects(
        [target(Some("checkout"), "shop")].into(),
    ));
    forbidden(server.relay_as(SHOP, "run.get", get).await);
}

/// No workspace exists to supply the origin. The daemon must still recheck the exact
/// account, source and mapping for run reads and events.
/// Reached by: `crates/server/src/dispatch/access.rs`, `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn plain_connections_follow_provider_rules_without_sharing_run_access() {
    let server = Server::new().await;
    for name in [SHOP, OTHER_SHOP] {
        server.connect(name, None, policy(ConnectorScope::All), None);
        server.link_as(name).await;
    }
    let issue = issue_from(SHOP, "SHOP-1", &["approved"]);
    let run = server
        .relay_as(SHOP, "ingestion.submit", issue.clone())
        .await
        .unwrap();
    assert_eq!(run["runs"][0]["project"], "shop");
    let get = json!({"run_id":run["runs"][0]["run_id"]});
    let Server { d, tmp } = server;
    drop(d);
    let server = Server::open(tmp);
    for name in [SHOP, OTHER_SHOP] {
        server.connect(name, None, policy(ConnectorScope::All), None);
    }
    let bridge = user(SHOP, Role::BridgeRelay);
    let events = json!({"since":0});
    let own = server
        .call(&bridge, "events.since", events.clone())
        .await
        .unwrap();
    assert!(!own["events"].as_array().unwrap().is_empty());
    server.call(&bridge, "run.get", get.clone()).await.unwrap();
    for name in [OTHER_SHOP, "external"] {
        let other = user(name, Role::BridgeRelay);
        forbidden(server.call(&other, "run.get", get.clone()).await);
        let listed = server.call(&other, "run.list", json!({})).await.unwrap();
        assert_eq!(listed["items"], json!([]));
        assert_eq!(
            server
                .call(&other, "events.since", events.clone())
                .await
                .unwrap()["events"],
            json!([])
        );
    }
    server.connect(
        SHOP,
        None,
        policy(ConnectorScope::Projects([target(None, "mobile")].into())),
        None,
    );
    forbidden(server.call(&bridge, "run.get", get.clone()).await);
    server.connect(SHOP, None, policy(ConnectorScope::All), None);
    server
        .admin("identity.unlink", json!({"bridge":SHOP,"account":"ana-t"}))
        .await;
    forbidden(server.call(&bridge, "run.get", get).await);
    assert_eq!(
        server.call(&bridge, "events.since", events).await.unwrap()["events"],
        json!([])
    );
    forbidden(server.relay_as(SHOP, "ingestion.submit", issue).await);
}
