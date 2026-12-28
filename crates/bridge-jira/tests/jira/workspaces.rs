//! A server with workspaces, whose rules send each issue to a team.

use std::sync::Arc;

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_bridge_jira::{start, JiraBridgeConfig};
use yunta_domain::event::Surface;
use yunta_domain::id::{RunId, Timestamp};
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::Role;
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_testkit::parity::until;

use crate::support::{
    comment, commit_project, config, connect, hears_all, inputs_in, labeled, link, token, Jira,
    Who, CUSTOMER,
};

const TRIAGE_WF: &str = r#"version: 1
description: Triage mobile crash tickets
inputs: {review: {type: bool, default: false}}
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#;

const ALICE: Who = ("acct-alice", "atlassian");

/// The bridge says what an issue is, and the rules of the server say which team it is for. Whoever
/// brings it starts only what they may, and somebody that Yunta does not know starts nothing. Runs
/// belong to teams there and people of no team read the issue. So nothing is told of them on the
/// issue, which moves nowhere, also when the team lets the bridge read them, and no command reaches
/// one.
///
/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/server/src/dispatch/bridges.rs`, `crates/domain/src/workspaces.rs`, `crates/bridge/src/refusal.rs`
#[tokio::test]
async fn signed_jira_issue_routes_via_server_workspace_automation_and_blocks_unauthorized_actors() {
    let folder = TempDir::new().unwrap();
    std::fs::create_dir_all(folder.path().join("person")).unwrap();
    for project in ["mobile", "vault"] {
        let files = [
            (".yunta/config.yaml", "version: 1\n"),
            (".yunta/workflows/triage.yaml", TRIAGE_WF),
        ];
        commit_project(&folder.path().join(project), &files);
    }
    let data = folder.path().join("data");
    let engine = Engine::open(
        folder.path().join("mobile"),
        folder.path().join("person"),
        data.clone(),
        Arc::new(InMemoryForge::new()),
        Arc::new(|| Timestamp::from_millis(1_760_000_000_000)),
        true,
        yunta_testkit::host::host_paths(folder.path().join("home")),
    )
    .unwrap();
    let server =
        Dispatcher::new(Arc::new(engine), data.join("daemon.sock"), "admin".into()).unwrap();
    let server = Arc::new(server);
    let admin = async |method: &str, params: Value| {
        let request = RpcRequest::new(RpcId::Number(1), method, params);
        let admin = AuthContext::local_admin("admin".into());
        let answer = server.handle_with_auth(request, Surface::Cli, &admin).await;
        assert!(answer.error.is_none(), "{method}: {:?}", answer.error);
    };
    for name in ["mobile", "vault"] {
        let project = json!({"name": name, "path": folder.path().join(name)});
        admin("project.add", project).await;
    }
    let rule = |id: &str, pattern: &str, project: &str, conditions: Value| {
        json!({
            "id": id, "source": "jira", "pattern": pattern, "project": project,
            "workflow": "triage", "conditions": conditions,
        })
    };
    let urgent_mobile = json!({
        "facts": {"project": "MOB", "site": "acme", "type": "Bug"}, "labels": ["urgent"],
    });
    let workspace = json!({
        "id": "apps",
        "name": "Apps",
        "projects": ["mobile", "vault"],
        "members": [
            {"subject": "alice", "project": "mobile", "access": "run"},
            {"subject": "bridge:jira", "project": "mobile", "access": "read"},
        ],
        "automations": [
            rule("crashes", "*crash*", "mobile", urgent_mobile),
            rule("audits", "SEC-*", "vault", json!({"facts": {"project": "SEC"}})),
        ],
    });
    admin("workspace.save", json!({"workspace": workspace})).await;
    link(&server, ALICE.0, "alice");

    let relay = token(&server, "jira", Role::BridgeRelay);
    let remote = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&server));
    let remote = remote.await.unwrap();
    let every_issue = JiraBridgeConfig {
        trigger_label: String::new(),
        ..config()
    };
    let jira = Jira::start().await;
    let bridge = connect(&remote.local_addr().to_string(), &relay).await;
    let bridge = start(every_issue, bridge, Some(jira.api())).await.unwrap();
    let brings = async |delivery: &str, key: &str, (title, label): (&str, &str), who: Who| {
        let mut event = labeled(delivery, key, who, ALICE);
        let fields = &mut event["issue"]["fields"];
        fields["summary"] = json!(title);
        fields["labels"] = json!([label]);
        jira.sends(&bridge, &event).await
    };
    let crash = ("Startup crash on iOS 18", "urgent");
    let (status, answer) = brings("crash", "MOB-99", crash, ALICE).await;
    assert_eq!(status, 200, "{answer}");
    let started = &answer["ingested"]["runs"][0];
    assert_eq!(started["started"], json!(true), "{answer}");
    assert_eq!(started["gated_untrusted"], json!(true), "{answer}");
    let run: RunId = serde_json::from_value(started["run_id"].clone()).unwrap();
    let log = server.engine().events_for_run(&run).unwrap();
    let of_rule = |name: &str| inputs_in(&log).get(name).map(String::as_str);
    assert_eq!(of_rule("automation_rule"), Some("crashes"));
    assert_eq!(of_rule("automation_source"), Some("jira"));

    let audit = ("Audit the ledger", "later");
    let (status, answer) = brings("audit", "SEC-12", audit, ALICE).await;
    assert_eq!(status, 403, "{answer}");
    let told = answer["error"].to_string();
    assert!(!told.contains("vault") && !told.contains("Apps"), "{told}");
    let (status, answer) = brings("stranger", "MOB-99", crash, CUSTOMER).await;
    assert_eq!(status, 403, "{answer}");

    let commands = async |id: u64, body: &str, who: Who| {
        let mut event = comment("MOB-99", id, body, who);
        let fields = &mut event["issue"]["fields"];
        fields["summary"] = json!(crash.0);
        fields["labels"] = json!([crash.1]);
        fields["issuetype"] = json!({"name": "Bug"});
        jira.sends(&bridge, &event).await
    };
    let (status, answer) = commands(1, "/yunta run", ALICE).await;
    assert_eq!(status, 200, "{answer}");
    let joined = &answer["ingested"]["runs"][0];
    assert_eq!(
        (&joined["run_id"], &joined["started"]),
        (&json!(run), &json!(false))
    );
    let asks = || {
        let run = server.engine().get_run(&run).unwrap();
        run.decisions.iter().any(|decision| decision.open)
    };
    until("the run asking about its issue", asks).await;
    hears_all(&server).await;
    let told = || jira.comments_that_say("MOB-99", "");
    assert_eq!(told(), [""; 0]);
    let moves = jira.issue("MOB-99", |issue| issue.moves.clone());
    assert_eq!(moves, [""; 0]);

    // Somebody of a team reads why, and learns nothing of the runs. Nobody else reads anything.
    let teams = json!("runs_of_teams");
    let colleague = ("acct-carol", "atlassian");
    let (status, answer) = commands(2, "/yunta stop", colleague).await;
    assert_eq!(status, 403, "{answer}");
    assert_eq!(answer["error"]["rule"], "account_not_linked");
    let (status, answer) = commands(3, "/yunta stop", ALICE).await;
    assert_eq!((status, &answer["refused"]["rule"]), (200, &teams));
    until("the answer on the issue", || !told().is_empty()).await;
    let told = told();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("Open the run in Yunta"), "{told:?}");
    assert!(!told[0].contains(run.short_id()), "{told:?}");

    bridge.stop().await;
    remote.stop().await;
}
