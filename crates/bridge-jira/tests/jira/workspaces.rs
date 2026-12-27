//! Signed Jira webhook integration tests verifying that the bridge transports
//! issue context while the server decides workspace, project, and workflow
//! centrally through declarative automation rules.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_bridge_jira::{sign_jira_webhook, JiraBridgeConfig, JiraBridgeServer};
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

#[tokio::test]
async fn signed_jira_issue_routes_via_server_workspace_automation_and_blocks_unauthorized_actors() {
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("person")).unwrap();
    init_git_project(&tmp.path().join("mobile"), &[("triage", TRIAGE_WF)]);
    init_git_project(&tmp.path().join("vault"), &[("triage", TRIAGE_WF)]);

    let data = tmp.path().join("data");
    let engine = Engine::open(
        tmp.path().join("mobile"),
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
    for name in ["mobile", "vault"] {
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
                        "id": "apps",
                        "name": "Apps",
                        "projects": ["mobile", "vault"],
                        "members": [
                            { "subject": "alice", "project": "mobile", "access": "run" }
                        ],
                        "automations": [
                            {
                                "id": "jira-mob-crash",
                                "source": "jira",
                                "pattern": "*crash*",
                                "project": "mobile",
                                "workflow": "triage",
                                "enabled": true,
                                "conditions": {
                                    "issue_key_prefix": "MOB-",
                                    "site_id": "acme",
                                    "labels": ["urgent"]
                                }
                            },
                            {
                                "id": "jira-vault-audit",
                                "source": "jira",
                                "pattern": "*vault*",
                                "project": "vault",
                                "workflow": "triage",
                                "enabled": true,
                                "conditions": { "issue_key_prefix": "SEC-" }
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
        .set_identity_mapping("jira", "jira-alice-1", "alice")
        .unwrap();

    let token = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "jira-relay".into(),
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
        "jira-workspace-routing",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();

    let secret = "jira-workspace-secret";
    let now_ms = 1_760_000_000_000i64;
    let bridge = JiraBridgeServer::bind_with_clock(
        JiraBridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            site_id: "acme".into(),
            webhook_secret: secret.into(),
            trigger_label: String::new(),
            trigger_status: None,
            default_project_id: String::new(),
            default_workflow: String::new(),
            poll_interval: Duration::from_millis(25),
            ..Default::default()
        },
        client,
        None,
        Arc::new(move || now_ms),
    )
    .await
    .unwrap();

    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let send_jira = async |payload: Value| {
        let body = serde_json::to_vec(&payload).unwrap();
        let sig = sign_jira_webhook(secret, &body);
        http.post(format!("http://{}/webhook", bridge.local_addr()))
            .header("content-type", "application/json")
            .header("x-hub-signature", sig)
            .body(body)
            .send()
            .await
            .unwrap()
    };

    let ok_resp = send_jira(json!({
        "webhook_event_id": "jira-ev-1",
        "issue_key": "MOB-99",
        "summary": "Startup crash on iOS 18",
        "description_markdown": "Crash log attached",
        "issue_type": "Bug",
        "labels": ["urgent"],
        "actor_account_id": "jira-alice-1",
        "actor_account_type": "atlassian",
        "reporter_account_type": "atlassian",
        "event_timestamp_ms": now_ms
    }))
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
        "jira-mob-crash"
    );
    assert_eq!(created["body"]["inputs"]["automation_source"], "jira");

    let denied_resp = send_jira(json!({
        "webhook_event_id": "jira-ev-2",
        "issue_key": "SEC-12",
        "summary": "Audit vault secret",
        "description_markdown": "",
        "issue_type": "Task",
        "labels": [],
        "actor_account_id": "jira-alice-1",
        "actor_account_type": "atlassian",
        "reporter_account_type": "atlassian",
        "event_timestamp_ms": now_ms
    }))
    .await;
    assert_eq!(denied_resp.status(), reqwest::StatusCode::FORBIDDEN);
    assert!(!denied_resp.text().await.unwrap().contains("vault"));

    bridge.stop().await;
    remote.stop().await;
}
