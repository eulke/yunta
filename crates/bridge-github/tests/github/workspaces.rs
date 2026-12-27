//! Signed GitHub webhook integration tests verifying that the bridge transports
//! issue context while the server decides workspace, project, and workflow
//! centrally through declarative automation rules.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_bridge_github::{sign_github_webhook, GitHubBridgeConfig, GitHubBridgeServer};
use yunta_client::http::HttpClient;
use yunta_domain::event::Surface;
use yunta_domain::id::Timestamp;
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{Role, TokenCreateParams, TokenPurpose};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;

fn init_git_project(root: &std::path::Path, workflows: &[(&str, &str)]) {
    std::fs::create_dir_all(root.join(".yunta/workflows")).unwrap();
    std::fs::write(root.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    std::fs::write(root.join("README.md"), "# Service\n").unwrap();
    for (name, yaml) in workflows {
        std::fs::write(root.join(format!(".yunta/workflows/{name}.yaml")), yaml).unwrap();
    }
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
        assert!(out.status.success());
    }
}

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

#[tokio::test]
async fn signed_github_issue_routes_via_server_workspace_automation_and_blocks_unauthorized_actors()
{
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("person")).unwrap();
    init_git_project(&tmp.path().join("shop"), &[("fix", FIX_WF)]);
    init_git_project(&tmp.path().join("vault"), &[("fix", FIX_WF)]);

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
    let disp = Arc::new(
        Dispatcher::new(Arc::new(engine), data.join("daemon.sock"), "admin".into()).unwrap(),
    );
    let admin = AuthContext::local_admin("admin".into());
    for name in ["shop", "vault"] {
        let r = disp
            .handle_with_auth(
                RpcRequest::new(
                    RpcId::Number(1),
                    "project.add",
                    json!({ "name": name, "path": tmp.path().join(name) }),
                ),
                Surface::Cli,
                &admin,
            )
            .await;
        assert!(r.error.is_none(), "{:?}", r.error);
    }

    let save = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "workspace.save",
                json!({
                    "workspace": {
                        "id": "commerce",
                        "name": "Commerce",
                        "projects": ["shop", "vault"],
                        "members": [
                            { "subject": "alice", "project": "shop", "access": "run" }
                        ],
                        "automations": [
                            {
                                "id": "gh-shop-retries",
                                "source": "github",
                                "pattern": "*retry*",
                                "project": "shop",
                                "workflow": "fix",
                                "enabled": true,
                                "conditions": {
                                    "repository": "acme/shop",
                                    "labels": ["bug"]
                                }
                            },
                            {
                                "id": "gh-vault-secret",
                                "source": "github",
                                "pattern": "*secret*",
                                "project": "vault",
                                "workflow": "fix",
                                "enabled": true,
                                "conditions": { "repository": "acme/vault" }
                            }
                        ]
                    }
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(save.error.is_none(), "{:?}", save.error);

    disp.engine()
        .set_identity_mapping("github", "octo-alice", "alice")
        .unwrap();

    let token = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "gh-relay".into(),
            role: Role::BridgeRelay,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let remote = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&disp))
        .await
        .unwrap();
    let client = HttpClient::connect(
        &remote.local_addr().to_string(),
        &token,
        "gh-workspace-routing",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();

    let secret = "gh-workspace-secret";
    let forge = Arc::new(InMemoryForge::new());
    let issue = json!({
        "number": 42, "url": "https://github.com/acme/shop/issues/42", "title": "", "body": "",
        "state": "open", "draft": false, "head_branch": "", "base_branch": "main", "head_sha": "",
    });
    forge.seed_pull_request(serde_json::from_value(issue).unwrap());
    let bridge = GitHubBridgeServer::bind(
        GitHubBridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            webhook_secret: secret.into(),
            trigger_label: String::new(),
            default_project_id: String::new(),
            default_workflow: String::new(),
            poll_interval: Duration::from_millis(25),
            ..Default::default()
        },
        client,
        forge.clone(),
    )
    .await
    .unwrap();

    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let post_webhook = async |event: &str, delivery: &str, payload: Value| {
        let body = serde_json::to_vec(&payload).unwrap();
        let sig = sign_github_webhook(secret, &body);
        http.post(format!("http://{}/webhook", bridge.local_addr()))
            .header("content-type", "application/json")
            .header("x-github-event", event)
            .header("x-github-delivery", delivery)
            .header("x-hub-signature-256", sig)
            .body(body)
            .send()
            .await
            .unwrap()
    };

    let ok_resp = post_webhook(
        "issues",
        "deliv-1",
        json!({
            "action": "opened",
            "repository": { "full_name": "acme/shop" },
            "sender": { "login": "octo-alice" },
            "issue": {
                "number": 42,
                "title": "Webhook retry loop stalls",
                "body": "Repro steps",
                "author_association": "MEMBER",
                "labels": [{ "name": "bug" }]
            }
        }),
    )
    .await;
    assert_eq!(ok_resp.status(), reqwest::StatusCode::OK);
    let body: Value = ok_resp.json().await.unwrap();
    assert_eq!(body["ingested"]["runs"][0]["started"], true);
    assert_eq!(body["ingested"]["runs"][0]["gated_untrusted"], true);
    let run_id = body["ingested"]["runs"][0]["run_id"].as_str().unwrap();

    let events = disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), "run.events", json!({ "run_id": run_id })),
            Surface::Cli,
            &admin,
        )
        .await
        .result
        .unwrap();
    let created = events["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["body"]["kind"] == "run_created")
        .unwrap();
    assert_eq!(
        created["body"]["inputs"]["automation_rule"],
        "gh-shop-retries"
    );
    assert_eq!(created["body"]["inputs"]["automation_source"], "github");

    let denied_resp = post_webhook(
        "issues",
        "deliv-2",
        json!({
            "action": "opened",
            "repository": { "full_name": "acme/vault" },
            "sender": { "login": "octo-alice" },
            "issue": {
                "number": 7,
                "title": "Leak secret ledger",
                "body": "",
                "author_association": "MEMBER",
                "labels": []
            }
        }),
    )
    .await;
    assert_eq!(denied_resp.status(), reqwest::StatusCode::FORBIDDEN);
    let denied_text = denied_resp.text().await.unwrap();
    assert!(!denied_text.contains("vault"));

    let outsider_resp = post_webhook(
        "issues",
        "deliv-3",
        json!({
            "action": "opened",
            "repository": { "full_name": "acme/shop" },
            "sender": { "login": "unmapped-stranger" },
            "issue": {
                "number": 43,
                "title": "Webhook retry attempt",
                "body": "",
                "author_association": "NONE",
                "labels": [{ "name": "bug" }]
            }
        }),
    )
    .await;
    assert_eq!(outsider_resp.status(), reqwest::StatusCode::FORBIDDEN);

    // An issue can be public and its runs belong to teams, so a command whose work a run already has
    // is not answered there.
    let joined_resp = post_webhook(
        "issue_comment",
        "deliv-4",
        json!({
            "action": "created",
            "repository": { "full_name": "acme/shop" },
            "sender": { "login": "octo-alice" },
            "issue": {
                "number": 42,
                "title": "Webhook retry loop stalls",
                "body": "Repro steps",
                "author_association": "MEMBER",
                "labels": [{ "name": "bug" }]
            },
            "comment": {
                "id": 1,
                "body": "/yunta run",
                "author_association": "MEMBER",
                "user": { "login": "octo-alice" }
            }
        }),
    )
    .await;
    assert_eq!(joined_resp.status(), reqwest::StatusCode::OK);
    let joined: Value = joined_resp.json().await.unwrap();
    assert_eq!(joined["ingested"]["runs"][0]["run_id"], run_id);
    assert_eq!(joined["ingested"]["runs"][0]["started"], false);
    assert_eq!(forge.comments_for(42), [""; 0]);

    bridge.stop().await;
    remote.stop().await;
}
