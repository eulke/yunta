//! A server with workspaces, whose rules send each issue to a team.

use std::sync::Arc;

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_bridge::DefaultPlace;
use yunta_bridge_github::{start, GitHubBridgeConfig};
use yunta_domain::event::{EventBody, Surface};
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
    comment, commit_project, config, connect, hears_all, knows, link, token, GitHub, Who,
};

const FIX_WF: &str = r#"version: 1
description: Fix checkout webhook retries
inputs: {review: {type: bool, default: false}}
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#;

/// The person `alice` has an account there of another name.
const OCTO_ALICE: Who = (10, "Octo-Alice", "MEMBER");

/// The bridge says what an issue is, and the rules of the server say which team it is for. Whoever
/// brings it starts only what they may, and somebody that Yunta does not know starts nothing. Runs
/// belong to teams there and an issue can be public. So nothing is told of them on the issue, also
/// when the team lets the bridge read them, and no command reaches one.
///
/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/server/src/dispatch/bridges.rs`, `crates/domain/src/workspaces.rs`, `crates/bridge/src/refusal.rs`
#[tokio::test]
async fn signed_github_issue_routes_via_server_workspace_automation_and_blocks_unauthorized_actors()
{
    let folder = TempDir::new().unwrap();
    std::fs::create_dir_all(folder.path().join("person")).unwrap();
    for project in ["shop", "vault"] {
        let files = [
            (".yunta/config.yaml", "version: 1\n"),
            (".yunta/workflows/fix.yaml", FIX_WF),
        ];
        commit_project(&folder.path().join(project), &files);
    }
    let data = folder.path().join("data");
    let engine = Engine::open(
        folder.path().join("shop"),
        folder.path().join("person"),
        data.clone(),
        Arc::new(InMemoryForge::new()),
        Arc::new(|| Timestamp::from_millis(1_760_000_000_000)),
        true,
        yunta_testkit::host::host_paths(folder.path().join("home")),
    )
    .unwrap();
    let daemon =
        Dispatcher::new(Arc::new(engine), data.join("daemon.sock"), "admin".into()).unwrap();
    let daemon = Arc::new(daemon);
    let admin = async |method: &str, params: Value| {
        let request = RpcRequest::new(RpcId::Number(1), method, params);
        let admin = AuthContext::local_admin("admin".into());
        let answer = daemon.handle_with_auth(request, Surface::Cli, &admin).await;
        assert!(answer.error.is_none(), "{method}: {:?}", answer.error);
    };
    for name in ["shop", "vault"] {
        let project = json!({"name": name, "path": folder.path().join(name)});
        admin("project.add", project).await;
    }
    let rule = |id: &str, pattern: &str, project: &str, conditions: Value| {
        json!({
            "id": id, "source": "github", "pattern": pattern, "project": project,
            "workflow": "fix", "conditions": conditions,
        })
    };
    let of = |repository: &str| json!({"facts": {"repository": repository}});
    let mut bugs_of_shop = of("acme/shop");
    bugs_of_shop["labels"] = json!(["bug"]);
    let workspace = json!({
        "id": "commerce",
        "name": "Commerce",
        "projects": ["shop", "vault"],
        "members": [
            {"subject": "alice", "project": "shop", "access": "run"},
            {"subject": "bridge:github", "project": "shop", "access": "read"},
        ],
        "automations": [
            rule("retries", "*retry*", "shop", bugs_of_shop),
            rule("secrets", "*secret*", "vault", of("acme/vault")),
        ],
    });
    admin("workspace.save", json!({"workspace": workspace})).await;
    link(&daemon, "octo-alice", "alice");

    let relay = token(&daemon, "github", Role::BridgeRelay);
    let remote = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&daemon));
    let remote = remote.await.unwrap();
    let forge = Arc::new(InMemoryForge::new());
    knows(&forge, 42);
    let every_issue = GitHubBridgeConfig {
        trigger_label: String::new(),
        place: DefaultPlace::default(),
        ..config()
    };
    let bridge = connect(&remote.local_addr().to_string(), &relay).await;
    let bridge = start(every_issue, bridge, forge.clone()).await.unwrap();
    let github = GitHub::new();
    let opened = async |repository: &str, issue: &Value, (id, login, _): Who| {
        let event = json!({
            "action": "opened",
            "repository": {"full_name": repository},
            "sender": {"id": id, "login": login, "type": "User"},
            "issue": issue,
        });
        let delivery = format!("{login} opened {}", issue["title"]);
        github.sends(&bridge, "issues", &delivery, &event).await
    };
    let stalls = json!({
        "number": 42, "title": "Webhook retry loop stalls", "body": "Repro steps",
        "author_association": "MEMBER", "labels": [{"name": "bug"}],
    });
    let (status, answer) = opened("acme/shop", &stalls, OCTO_ALICE).await;
    assert_eq!(status, 200, "{answer}");
    let started = &answer["ingested"]["runs"][0];
    assert_eq!(started["started"], json!(true), "{answer}");
    assert_eq!(started["gated_untrusted"], json!(true), "{answer}");
    let run: RunId = serde_json::from_value(started["run_id"].clone()).unwrap();
    let log = daemon.engine().events_for_run(&run).unwrap();
    let inputs = log.iter().find_map(|event| match &event.body {
        EventBody::RunCreated { inputs, .. } => Some(inputs),
        _ => None,
    });
    let of_rule = |name: &str| inputs.unwrap().get(name).map(String::as_str);
    assert_eq!(of_rule("automation_rule"), Some("retries"));
    assert_eq!(of_rule("automation_source"), Some("github"));

    let secret = json!({
        "number": 7, "title": "Leak secret ledger", "author_association": "MEMBER", "labels": [],
    });
    let (status, answer) = opened("acme/vault", &secret, OCTO_ALICE).await;
    assert_eq!(status, 403, "{answer}");
    let told = answer["error"].to_string();
    assert!(
        !told.contains("vault") && !told.contains("commerce"),
        "{told}"
    );
    let stranger = (77, "stranger", "NONE");
    let (status, answer) = opened("acme/shop", &stalls, stranger).await;
    assert_eq!(status, 403, "{answer}");

    let commands = async |id: u64, body: &str, who: Who| {
        let event = comment("acme/shop", &stalls, id, body, who);
        let delivery = format!("comment-{id}");
        github
            .sends(&bridge, "issue_comment", &delivery, &event)
            .await
    };
    let (status, answer) = commands(1, "/yunta run", OCTO_ALICE).await;
    assert_eq!(status, 200, "{answer}");
    let joined = &answer["ingested"]["runs"][0];
    assert_eq!(
        (&joined["run_id"], &joined["started"]),
        (&json!(run), &json!(false))
    );
    let asks = || {
        let run = daemon.engine().get_run(&run).unwrap();
        run.decisions.iter().any(|decision| decision.open)
    };
    until("the run asking about its issue", asks).await;
    hears_all(&daemon).await;
    assert_eq!(forge.comments_for(42), [""; 0]);

    // Somebody of a team reads why, and learns nothing of the runs. Nobody else reads anything.
    let teams = json!("runs_of_teams");
    let member = (78, "carol", "MEMBER");
    let (status, answer) = commands(2, "/yunta stop", member).await;
    assert_eq!(status, 403, "{answer}");
    assert_eq!(answer["error"]["rule"], "account_not_linked");
    let (status, answer) = commands(3, "/yunta stop", OCTO_ALICE).await;
    assert_eq!((status, &answer["refused"]["rule"]), (200, &teams));
    until("the answer on the issue", || {
        !forge.comments_for(42).is_empty()
    })
    .await;
    let told = forge.comments_for(42);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("Open the run in Yunta"), "{told:?}");
    assert!(!told[0].contains(run.short_id()), "{told:?}");

    bridge.stop().await;
    remote.stop().await;
}
