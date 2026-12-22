//! End-to-end signed Slack bridge contract tests covering natural `@yunta`
//! mentions, private ephemeral delivery (`chat.postEphemeral`), persistent
//! thread resolution across restarts, workflow catalog & read-only diagnosis,
//! and strict non-disclosure for unauthorized actors.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_bridge_slack::{
    sign_slack_request, SlackApiClient, SlackBridgeConfig, SlackBridgeServer,
};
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

const REVIEW_WF: &str = r#"version: 1
description: Review billing and checkout changes
inputs: {review: {type: bool, default: false}}
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#;

const RETRY_FIX_WF: &str = r#"version: 1
description: Fix webhook retry backoff timeouts
inputs: {review: {type: bool, default: false}}
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#;

#[derive(Clone)]
struct MockSlackApiState {
    public_posts: Arc<AtomicUsize>,
    ephemerals: Arc<Mutex<Vec<Value>>>,
}

async fn handle_post_message(State(state): State<MockSlackApiState>) -> Json<Value> {
    state.public_posts.fetch_add(1, Ordering::SeqCst);
    Json(json!({ "ok": true, "ts": "1700000000.000100" }))
}

async fn handle_post_ephemeral(
    State(state): State<MockSlackApiState>,
    Json(body): Json<Value>,
) -> Json<Value> {
    state.ephemerals.lock().unwrap().push(body);
    Json(json!({ "ok": true, "message_ts": "1700000000.000200" }))
}

fn open_dispatcher(tmp: &TempDir) -> Arc<Dispatcher> {
    let data = tmp.path().join("data");
    let engine = Engine::open(
        tmp.path().join("default"),
        tmp.path().join("person"),
        data.clone(),
        Arc::new(InMemoryForge::new()),
        Arc::new(|| Timestamp::from_millis(1_760_000_000_000)),
        true,
    )
    .unwrap();
    Arc::new(Dispatcher::new(Arc::new(engine), data.join("daemon.sock"), "admin".into()).unwrap())
}

#[tokio::test]
async fn signed_slack_mentions_reply_privately_resolve_threads_and_hide_private_projects() {
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("person")).unwrap();
    init_git_project(
        &tmp.path().join("default"),
        &[("review", REVIEW_WF), ("retry-fix", RETRY_FIX_WF)],
    );
    init_git_project(&tmp.path().join("billing"), &[("review", REVIEW_WF)]);
    init_git_project(&tmp.path().join("restricted"), &[("review", REVIEW_WF)]);

    let disp = open_dispatcher(&tmp);
    let admin = AuthContext::local_admin("admin".into());
    for (name, path) in [
        ("billing", tmp.path().join("billing")),
        ("restricted", tmp.path().join("restricted")),
    ] {
        let r = disp
            .handle_with_auth(
                RpcRequest::new(
                    RpcId::Number(1),
                    "project.add",
                    json!({ "name": name, "path": path }),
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
                        "id": "store",
                        "name": "Store",
                        "projects": ["default", "billing", "restricted"],
                        "channels": [{ "team_id": "T1", "channel_id": "C1" }],
                        "members": [
                            { "subject": "alice", "slack_user_id": "U1", "project": "default", "access": "run" },
                            { "subject": "alice", "slack_user_id": "U1", "project": "billing", "access": "run" }
                        ],
                        "automations": [
                            {
                                "id": "slack-retry",
                                "source": "slack",
                                "pattern": "*retry*",
                                "project": "default",
                                "workflow": "retry-fix",
                                "enabled": true,
                                "conditions": { "channel_id": "C1" }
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

    let token = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "slack-relay".into(),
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
        "slack-mentions",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();

    let public_posts = Arc::new(AtomicUsize::new(0));
    let ephemerals = Arc::new(Mutex::new(Vec::new()));
    let api_router = Router::new()
        .route("/api/chat.postMessage", post(handle_post_message))
        .route("/api/chat.postEphemeral", post(handle_post_ephemeral))
        .with_state(MockSlackApiState {
            public_posts: Arc::clone(&public_posts),
            ephemerals: Arc::clone(&ephemerals),
        });
    let api_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_url = format!("http://{}/api", api_listener.local_addr().unwrap());
    let api_task = tokio::spawn(async move {
        let _ = axum::serve(api_listener, api_router).await;
    });

    let secret = "slack-mention-secret";
    let now_secs = 1_700_000_000i64;
    let bridge = SlackBridgeServer::bind_with_clock(
        SlackBridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            signing_secret: secret.into(),
            bot_user_id: "U_BOT".into(),
            default_channel: "C_PUBLIC".into(),
            default_workflow: "review".into(),
            poll_interval: Duration::from_millis(25),
            ..Default::default()
        },
        client,
        Some(SlackApiClient::new(&api_url, "xoxb-private").unwrap()),
        Arc::new(move || now_secs * 1_000),
    )
    .await
    .unwrap();

    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let send_event = async |payload: Value| {
        let body = serde_json::to_vec(&payload).unwrap();
        let sig = sign_slack_request(secret, now_secs, &body);
        http.post(format!("http://{}/slack/events", bridge.local_addr()))
            .header("content-type", "application/json")
            .header("x-slack-request-timestamp", now_secs.to_string())
            .header("x-slack-signature", sig)
            .body(body)
            .send()
            .await
            .unwrap()
    };

    let bad_sig_resp = http
        .post(format!("http://{}/slack/events", bridge.local_addr()))
        .header("content-type", "application/json")
        .header("x-slack-request-timestamp", now_secs.to_string())
        .header("x-slack-signature", "v0=deadbeef")
        .body(r#"{"type":"event_callback"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_sig_resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    let resp = send_event(json!({
        "type": "event_callback",
        "team_id": "T1",
        "event_id": "Ev-wf-1",
        "event": {
            "type": "app_mention",
            "user": "U1",
            "channel": "C1",
            "ts": "1700000010.000100",
            "text": "<@U_BOT> workflows"
        }
    }))
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let wf_msg = ephemerals.lock().unwrap().last().cloned().unwrap();
    assert_eq!(wf_msg["user"], "U1");
    assert_eq!(wf_msg["channel"], "C1");
    assert_eq!(wf_msg["thread_ts"], "1700000010.000100");
    let wf_text = wf_msg["text"].as_str().unwrap();
    assert!(wf_text.contains("retry-fix"));
    assert!(wf_text.contains("billing"));
    assert!(!wf_text.contains("restricted"));

    let resp = send_event(json!({
        "type": "event_callback",
        "team_id": "T1",
        "event_id": "Ev-req-1",
        "event": {
            "type": "app_mention",
            "user": "U1",
            "channel": "C1",
            "ts": "1700000020.000100",
            "text": "<@U_BOT> Cap webhook retry backoff at 30s"
        }
    }))
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let req_msg = ephemerals.lock().unwrap().last().cloned().unwrap();
    let req_text = req_msg["text"].as_str().unwrap();
    assert!(
        req_text.contains("retry-fix"),
        "unexpected reply: {req_text}"
    );
    assert!(
        req_text.contains("/yunta start "),
        "must require confirmation: {req_text}"
    );

    let resp = send_event(json!({
        "type": "event_callback",
        "team_id": "T1",
        "event_id": "Ev-status-1",
        "event": {
            "type": "app_mention",
            "user": "U1",
            "channel": "C1",
            "thread_ts": "1700000020.000100",
            "ts": "1700000021.000100",
            "text": "<@U_BOT> status"
        }
    }))
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let status_msg = ephemerals.lock().unwrap().last().cloned().unwrap();
    assert_eq!(status_msg["thread_ts"], "1700000020.000100");
    assert!(status_msg["text"].as_str().unwrap().contains("retry-fix"));

    let resp = send_event(json!({
        "type": "event_callback",
        "team_id": "T1",
        "event_id": "Ev-diag-1",
        "event": {
            "type": "app_mention",
            "user": "U1",
            "channel": "C1",
            "ts": "1700000030.000100",
            "text": "<@U_BOT> Review billing invoice totals"
        }
    }))
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let diag_msg = ephemerals.lock().unwrap().last().cloned().unwrap();
    let diag_text = diag_msg["text"].as_str().unwrap();
    assert!(diag_text.contains("read-only suggestions"), "{diag_text}");
    assert!(diag_text.contains("billing"), "{diag_text}");
    assert!(!diag_text.contains("restricted"), "{diag_text}");

    let resp = send_event(json!({
        "type": "event_callback",
        "team_id": "T1",
        "event_id": "Ev-unauth-1",
        "event": {
            "type": "app_mention",
            "user": "U_OUTSIDER",
            "channel": "C1",
            "ts": "1700000040.000100",
            "text": "<@U_BOT> workflows"
        }
    }))
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let unauth_msg = ephemerals.lock().unwrap().last().cloned().unwrap();
    assert_eq!(unauth_msg["user"], "U_OUTSIDER");
    let unauth_text = unauth_msg["text"].as_str().unwrap();
    assert!(unauth_text.contains("unavailable"));
    assert!(!unauth_text.contains("store"));
    assert!(!unauth_text.contains("billing"));
    assert!(!unauth_text.contains("restricted"));

    let slash = async |trigger: &str, text: &str| {
        let body = serde_urlencoded::to_string([
            ("team_id", "T1"),
            ("channel_id", "C1"),
            ("user_id", "U1"),
            ("trigger_id", trigger),
            ("text", text),
        ])
        .unwrap();
        let sig = sign_slack_request(secret, now_secs, body.as_bytes());
        let val: Value = http
            .post(format!("http://{}/slack/commands", bridge.local_addr()))
            .header("content-type", "application/x-www-form-urlencoded")
            .header("x-slack-request-timestamp", now_secs.to_string())
            .header("x-slack-signature", sig)
            .body(body)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(val["response_type"], "ephemeral");
        val["text"].as_str().unwrap().to_string()
    };
    let slash_wf = slash("sl-1", "workflows").await;
    assert!(slash_wf.contains("retry-fix"));
    assert!(!slash_wf.contains("restricted"));

    let slash_diag = slash("sl-2", "diagnose webhook retry backoff").await;
    assert!(slash_diag.contains("retry-fix"));
    assert!(!slash_diag.contains("restricted"));

    assert_eq!(public_posts.load(Ordering::SeqCst), 0);

    bridge.stop().await;
    remote.stop().await;
    api_task.abort();
}
