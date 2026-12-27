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
        yunta_testkit::host::host_paths(tmp.path().join("home")),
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
        Some(
            SlackApiClient::new(
                &api_url,
                "xoxb-private",
                &yunta_client::http::ClientCaBundle::default(),
            )
            .unwrap(),
        ),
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

const RECONCILE_OP_WF: &str = r#"version: 1
inputs:
  request: {type: text, required: false}
  order-id: {type: text, required: true}
  filter: {type: text, required: true}
  review: {type: bool, default: false}
outputs:
  ledger-ref: inputs.order-id
  filter-ref: inputs.filter
  internal-secret: "'vault-only-secret'"
nodes:
  approve:
    kind: gate
    when: inputs.review
    ask: always
    options: [{id: approve, label: Approve}]
"#;

struct SignedSlackClient<'a> {
    http: &'a reqwest::Client,
    addr: std::net::SocketAddr,
    secret: &'a str,
    now_secs: i64,
}

impl<'a> SignedSlackClient<'a> {
    async fn slash(
        &self,
        team: &str,
        channel: &str,
        user: &str,
        trigger: &str,
        thread_ts: &str,
        text: &str,
    ) -> String {
        let body = serde_urlencoded::to_string([
            ("team_id", team),
            ("channel_id", channel),
            ("user_id", user),
            ("trigger_id", trigger),
            ("thread_ts", thread_ts),
            ("text", text),
        ])
        .unwrap();
        let sig = sign_slack_request(self.secret, self.now_secs, body.as_bytes());
        let val: Value = self
            .http
            .post(format!("http://{}/slack/commands", self.addr))
            .header("content-type", "application/x-www-form-urlencoded")
            .header("x-slack-request-timestamp", self.now_secs.to_string())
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
        assert_eq!(val["response_type"], "ephemeral", "{val}");
        assert_eq!(val["mrkdwn"], false, "{val}");
        val["text"].as_str().unwrap().to_string()
    }

    async fn event(&self, payload: Value) {
        let body = serde_json::to_vec(&payload).unwrap();
        let sig = sign_slack_request(self.secret, self.now_secs, &body);
        let resp = self
            .http
            .post(format!("http://{}/slack/events", self.addr))
            .header("content-type", "application/json")
            .header("x-slack-request-timestamp", self.now_secs.to_string())
            .header("x-slack-signature", sig)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
    }
}

fn assert_contains_none(haystack: &str, forbidden: &[&str]) {
    for needle in forbidden {
        assert!(
            !haystack.contains(needle),
            "Slack reply leaked `{needle}`: {haystack}"
        );
    }
}

#[tokio::test]
async fn signed_slack_operation_inputs_execute_contract_and_redact_rejections() {
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("person")).unwrap();
    init_git_project(&tmp.path().join("default"), &[("review", REVIEW_WF)]);
    init_git_project(&tmp.path().join("billing"), &[("review", REVIEW_WF)]);
    init_git_project(
        &tmp.path().join("ledger"),
        &[("check-order", RECONCILE_OP_WF)],
    );

    let disp = open_dispatcher(&tmp);
    let admin = AuthContext::local_admin("admin".into());
    for (name, path) in [
        ("billing", tmp.path().join("billing")),
        ("ledger", tmp.path().join("ledger")),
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

    for workspace in [
        json!({
            "id": "checkout",
            "name": "Checkout",
            "projects": ["default", "billing"],
            "channels": [{ "team_id": "T1", "channel_id": "C1" }],
            "members": [
                { "subject": "alice", "slack_user_id": "U1", "project": "default", "access": "run" },
                { "subject": "alice", "slack_user_id": "U1", "project": "billing", "access": "run" },
                { "subject": "bob", "slack_user_id": "U2", "project": "default", "access": "run" }
            ]
        }),
        json!({
            "id": "finance",
            "name": "Finance",
            "projects": ["ledger"],
            "members": [
                { "subject": "treasurer", "project": "ledger", "access": "approve" }
            ],
            "operations": [
                {
                    "name": "reconcile",
                    "project": "ledger",
                    "workflow": "check-order",
                    "consumers": ["checkout"],
                    "inputs": ["order-id", "filter"],
                    "outputs": ["ledger-ref", "filter-ref"]
                }
            ]
        }),
    ] {
        let r = disp
            .handle_with_auth(
                RpcRequest::new(
                    RpcId::Number(1),
                    "workspace.save",
                    json!({ "workspace": workspace }),
                ),
                Surface::Cli,
                &admin,
            )
            .await;
        assert!(r.error.is_none(), "{:?}", r.error);
    }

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
        "slack-op-inputs",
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

    let secret = "slack-inputs-secret";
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
        Some(
            SlackApiClient::new(
                &api_url,
                "xoxb-private",
                &yunta_client::http::ClientCaBundle::default(),
            )
            .unwrap(),
        ),
        Arc::new(move || now_secs * 1_000),
    )
    .await
    .unwrap();

    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let slack = SignedSlackClient {
        http: &http,
        addr: bridge.local_addr(),
        secret,
        now_secs,
    };
    let private_markers = [
        "finance",
        "ledger",
        "check-order",
        "vault-only-secret",
        "treasurer",
    ];

    let invalid_cases = [
        (
            "bad-1",
            "request reconcile --input SECRET_NO_EQUALS Check totals",
            "--input KEY=VALUE",
            "SECRET_NO_EQUALS",
        ),
        (
            "bad-2",
            "request reconcile --input BAD_KEY=SECRET_KEYVAL Check totals",
            "--input KEY=VALUE",
            "SECRET_KEYVAL",
        ),
        (
            "bad-3",
            "request reconcile --input order-id= Check totals",
            "non-empty",
            "order-id",
        ),
        (
            "bad-4",
            r#"request reconcile --input "order-id=   " Check totals"#,
            "non-empty",
            "order-id",
        ),
        (
            "bad-5",
            "request reconcile --input =SECRET_BLANK_KEY Check totals",
            "non-empty",
            "SECRET_BLANK_KEY",
        ),
        (
            "bad-6",
            "request reconcile --input order-id=SECRET_ONE --input order-id=SECRET_TWO Check totals",
            "only once",
            "SECRET_ONE",
        ),
        (
            "bad-7",
            "run review --project default --input order-id=SECRET_NON_OP Check totals",
            "--operation",
            "SECRET_NON_OP",
        ),
        (
            "bad-8",
            r#"request reconcile --input order-id="SECRET_UNCLOSED Check totals"#,
            "quotation marks",
            "SECRET_UNCLOSED",
        ),
    ];
    for (trigger, cmd, expected_hint, secret_token) in invalid_cases {
        let reply = slack.slash("T1", "C1", "U1", trigger, "", cmd).await;
        assert!(
            reply.contains(expected_hint),
            "expected `{expected_hint}` in `{reply}` for `{cmd}`"
        );
        assert_contains_none(&reply, &[secret_token, "BAD_KEY"]);
        assert_contains_none(&reply, &private_markers);
    }

    let missing_reply = slack
        .slash(
            "T1",
            "C1",
            "U1",
            "missing-1",
            "",
            "request reconcile Check totals",
        )
        .await;
    assert!(
        missing_reply.contains("--input KEY=VALUE"),
        "{missing_reply}"
    );
    assert_contains_none(&missing_reply, &["order-id", "filter"]);
    assert_contains_none(&missing_reply, &private_markers);

    let extra_reply = slack
        .slash(
            "T1",
            "C1",
            "U1",
            "extra-1",
            "",
            "request reconcile --input order-id=SECRET_ORD --input filter=ok --input extra=SECRET_EXTRA Check totals",
        )
        .await;
    assert!(extra_reply.contains("--input KEY=VALUE"), "{extra_reply}");
    assert_contains_none(
        &extra_reply,
        &["SECRET_ORD", "SECRET_EXTRA", "extra", "order-id"],
    );
    assert_contains_none(&extra_reply, &private_markers);

    let outsider_reply = slack
        .slash(
            "T1",
            "C1",
            "U_OUTSIDER",
            "outsider-1",
            "",
            "request reconcile --input order-id=SECRET_OUTSIDER --input filter=a=b Check totals",
        )
        .await;
    assert!(outsider_reply.contains("unavailable"), "{outsider_reply}");
    assert_contains_none(
        &outsider_reply,
        &["SECRET_OUTSIDER", "checkout", "reconcile", "--input"],
    );
    assert_contains_none(&outsider_reply, &private_markers);

    let wrong_channel = slack
        .slash(
            "T1",
            "C_OTHER",
            "U1",
            "chan-1",
            "",
            "request reconcile --input order-id=SECRET_CHAN --input filter=a=b Check totals",
        )
        .await;
    assert!(wrong_channel.contains("unavailable"), "{wrong_channel}");
    assert_contains_none(&wrong_channel, &["SECRET_CHAN", "checkout", "reconcile"]);

    let unknown_op = slack
        .slash(
            "T1",
            "C1",
            "U1",
            "unknown-op-1",
            "",
            "request secret-op --input order-id=SECRET_UNKNOWN Check totals",
        )
        .await;
    assert!(unknown_op.contains("unavailable"), "{unknown_op}");
    assert_contains_none(&unknown_op, &["SECRET_UNKNOWN", "secret-op", "--input"]);

    let alice_auth = AuthContext::remote_principal("alice".into(), Role::Runner, None);
    let treasurer_auth = AuthContext::remote_principal("treasurer".into(), Role::Approver, None);
    let initial_work = disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), "work.list", json!({})),
            Surface::Web,
            &alice_auth,
        )
        .await;
    assert_eq!(initial_work.result.unwrap()["items"], json!([]));

    let req_thread = "1700000100.000100";
    let req_reply = slack
        .slash(
            "T1",
            "C1",
            "U1",
            "req-ok-1",
            req_thread,
            r#"request reconcile --input order-id="ORD 42" --input filter="a=b=c" Check totals"#,
        )
        .await;
    assert!(
        req_reply.contains("Workspace checkout · operation reconcile"),
        "{req_reply}"
    );
    assert!(req_reply.contains("owning team"), "{req_reply}");
    assert_contains_none(&req_reply, &["ORD 42", "a=b=c"]);
    assert_contains_none(&req_reply, &private_markers);
    let req_work_id = req_reply
        .split_once("/yunta status ")
        .unwrap()
        .1
        .trim()
        .to_string();

    let owner_detail = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "work.list",
                json!({ "target": req_work_id }),
            ),
            Surface::Web,
            &treasurer_auth,
        )
        .await
        .result
        .unwrap();
    assert_eq!(
        owner_detail["items"][0]["operation_inputs"],
        json!({ "order-id": "ORD 42", "filter": "a=b=c" })
    );
    let requester_pending = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "work.list",
                json!({ "target": req_work_id }),
            ),
            Surface::Web,
            &alice_auth,
        )
        .await
        .result
        .unwrap();
    assert!(
        requester_pending["items"][0]
            .get("operation_inputs")
            .is_none()
            || requester_pending["items"][0]["operation_inputs"] == json!({}),
        "requester must not see approver-only operation_inputs: {requester_pending}"
    );

    let accept_resp = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "work.respond",
                json!({ "id": req_work_id, "action": "accept" }),
            ),
            Surface::Web,
            &treasurer_auth,
        )
        .await;
    assert!(accept_resp.error.is_none(), "{:?}", accept_resp.error);
    let owner_run_id = accept_resp.result.unwrap()["run_id"]
        .as_str()
        .unwrap()
        .to_string();
    let owner_run = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "run.get",
                json!({ "run_id": owner_run_id }),
            ),
            Surface::Web,
            &treasurer_auth,
        )
        .await
        .result
        .unwrap();
    let decision_id = owner_run["decisions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let resolved = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "decision.resolve",
                json!({
                    "run_id": owner_run_id,
                    "decision_id": decision_id,
                    "option": "approve-run"
                }),
            ),
            Surface::Web,
            &treasurer_auth,
        )
        .await;
    assert!(resolved.error.is_none(), "{:?}", resolved.error);

    let finished_slash = slack
        .slash(
            "T1",
            "C1",
            "U1",
            "req-status-1",
            "",
            &format!("status {req_work_id}"),
        )
        .await;
    assert!(finished_slash.contains("Finished."), "{finished_slash}");
    assert_contains_none(&finished_slash, &["ORD 42", "a=b=c"]);
    assert_contains_none(&finished_slash, &private_markers);

    slack
        .event(json!({
            "type": "event_callback",
            "team_id": "T1",
            "event_id": "Ev-req-status-1",
            "event": {
                "type": "app_mention",
                "user": "U1",
                "channel": "C1",
                "thread_ts": req_thread,
                "ts": "1700000101.000100",
                "text": "<@U_BOT> status"
            }
        }))
        .await;
    let mention_status = ephemerals.lock().unwrap().last().cloned().unwrap();
    assert_eq!(mention_status["user"], "U1");
    assert_eq!(mention_status["thread_ts"], req_thread);
    let mention_text = mention_status["text"].as_str().unwrap();
    assert!(mention_text.contains("Finished."), "{mention_text}");
    assert_contains_none(mention_text, &["ORD 42", "a=b=c"]);
    assert_contains_none(mention_text, &private_markers);

    let direct_req = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "work.list",
                json!({ "target": req_work_id }),
            ),
            Surface::Web,
            &alice_auth,
        )
        .await
        .result
        .unwrap();
    assert_eq!(direct_req["items"][0]["status"], "finished");
    assert_eq!(
        direct_req["items"][0]["outputs"],
        json!({ "ledger-ref": "ORD 42", "filter-ref": "a=b=c" })
    );

    let bob_status = slack
        .slash(
            "T1",
            "C1",
            "U2",
            "bob-status-1",
            "",
            &format!("status {req_work_id}"),
        )
        .await;
    assert!(bob_status.contains("unavailable"), "{bob_status}");
    assert_contains_none(&bob_status, &["ORD 42", "a=b=c", "reconcile", "checkout"]);

    let dep_reply = slack
        .slash(
            "T1",
            "C1",
            "U1",
            "dep-ok-1",
            "",
            r#"run review --project default --operation reconcile --input 'order-id=ORD 99' --input=filter="currency=USD&region=eu-west" Check dependent order"#,
        )
        .await;
    assert!(
        dep_reply.contains("Workspace checkout · default · review · operation reconcile"),
        "{dep_reply}"
    );
    assert!(dep_reply.contains("owning team"), "{dep_reply}");
    assert_contains_none(&dep_reply, &["ORD 99", "currency=USD&region=eu-west"]);
    assert_contains_none(&dep_reply, &private_markers);
    let dep_work_id = dep_reply
        .split_once("/yunta status ")
        .unwrap()
        .1
        .trim()
        .to_string();

    let dep_accept = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "work.respond",
                json!({ "id": dep_work_id, "action": "accept" }),
            ),
            Surface::Web,
            &treasurer_auth,
        )
        .await;
    assert!(dep_accept.error.is_none(), "{:?}", dep_accept.error);
    let dep_owner_run_id = dep_accept.result.unwrap()["run_id"]
        .as_str()
        .unwrap()
        .to_string();
    let dep_owner_run = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "run.get",
                json!({ "run_id": dep_owner_run_id }),
            ),
            Surface::Web,
            &treasurer_auth,
        )
        .await
        .result
        .unwrap();
    let dep_decision_id = dep_owner_run["decisions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let dep_resolved = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "decision.resolve",
                json!({
                    "run_id": dep_owner_run_id,
                    "decision_id": dep_decision_id,
                    "option": "approve-run"
                }),
            ),
            Surface::Web,
            &treasurer_auth,
        )
        .await;
    assert!(dep_resolved.error.is_none(), "{:?}", dep_resolved.error);

    let dep_ready = slack
        .slash(
            "T1",
            "C1",
            "U1",
            "dep-ready-1",
            "",
            &format!("status {dep_work_id}"),
        )
        .await;
    assert!(
        dep_ready.contains(&format!("/yunta start {dep_work_id}")),
        "{dep_ready}"
    );
    assert_contains_none(&dep_ready, &["ORD 99", "currency=USD&region=eu-west"]);
    assert_contains_none(&dep_ready, &private_markers);

    let dep_started = slack
        .slash(
            "T1",
            "C1",
            "U1",
            "dep-start-1",
            "",
            &format!("start {dep_work_id}"),
        )
        .await;
    assert!(dep_started.contains("Run "), "{dep_started}");
    assert_contains_none(&dep_started, &["ORD 99", "currency=USD&region=eu-west"]);
    assert_contains_none(&dep_started, &private_markers);

    let direct_dep = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "work.list",
                json!({ "target": dep_work_id }),
            ),
            Surface::Web,
            &alice_auth,
        )
        .await
        .result
        .unwrap();
    assert_eq!(
        direct_dep["items"][0]["outputs"],
        json!({ "ledger-ref": "ORD 99", "filter-ref": "currency=USD&region=eu-west" })
    );

    let ordinary = slack
        .slash(
            "T1",
            "C1",
            "U1",
            "ord-1",
            "",
            "run review --project billing Check ordinary totals",
        )
        .await;
    assert!(
        ordinary.contains("billing") && ordinary.contains("/yunta start "),
        "{ordinary}"
    );

    assert_eq!(public_posts.load(Ordering::SeqCst), 0);

    bridge.stop().await;
    remote.stop().await;
    api_task.abort();
}

#[tokio::test]
async fn signed_slack_source_continuity_persists_across_initiative_promotion_and_restart() {
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("person")).unwrap();
    init_git_project(&tmp.path().join("default"), &[("review", REVIEW_WF)]);
    init_git_project(&tmp.path().join("mobile"), &[("review", REVIEW_WF)]);

    let disp = open_dispatcher(&tmp);
    let admin = AuthContext::local_admin("admin".into());
    let add_mobile = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "project.add",
                json!({ "name": "mobile", "path": tmp.path().join("mobile") }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(add_mobile.error.is_none(), "{:?}", add_mobile.error);

    let save = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "workspace.save",
                json!({
                    "workspace": {
                        "id": "checkout",
                        "name": "Checkout",
                        "projects": ["default", "mobile"],
                        "channels": [{ "team_id": "T1", "channel_id": "C1", "project": "default" }],
                        "members": [
                            { "subject": "alice", "slack_user_id": "U1", "project": "default", "access": "run" },
                            { "subject": "alice", "slack_user_id": "U1", "project": "mobile", "access": "run" },
                            { "subject": "bob", "slack_user_id": "U2", "project": "default", "access": "run" }
                        ],
                        "automations": [
                            {
                                "id": "slack-review",
                                "source": "slack",
                                "pattern": "*checkout*",
                                "project": "default",
                                "workflow": "review",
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

    let secret = "slack-continuity-secret";
    let now_secs = 1_700_000_000i64;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    let spawn_bridge = |dispatcher: Arc<Dispatcher>, api_url: String| async move {
        let token = dispatcher
            .tokens()
            .create(&TokenCreateParams {
                name: format!("slack-relay-{}", dispatcher.tokens().list().unwrap().len()),
                role: Role::BridgeRelay,
                project: None,
                purpose: TokenPurpose::Service,
                expires_at_ms: None,
            })
            .unwrap()
            .token;
        let remote = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), dispatcher)
            .await
            .unwrap();
        let client = HttpClient::connect(
            &remote.local_addr().to_string(),
            &token,
            "slack-continuity",
            "0.1.0",
            Surface::Bridge,
        )
        .await
        .unwrap();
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
            Some(
                SlackApiClient::new(
                    &api_url,
                    "xoxb-private",
                    &yunta_client::http::ClientCaBundle::default(),
                )
                .unwrap(),
            ),
            Arc::new(move || now_secs * 1_000),
        )
        .await
        .unwrap();
        (remote, bridge)
    };

    let (remote, bridge) = spawn_bridge(Arc::clone(&disp), api_url.clone()).await;
    let slack = SignedSlackClient {
        http: &http,
        addr: bridge.local_addr(),
        secret,
        now_secs,
    };
    let origin_thread = "1700000200.000100";

    slack
        .event(json!({
            "type": "event_callback",
            "team_id": "T1",
            "event_id": "Ev-init-submit",
            "event": {
                "type": "app_mention",
                "user": "U1",
                "channel": "C1",
                "ts": origin_thread,
                "text": "<@U_BOT> Review checkout totals"
            }
        }))
        .await;
    let submitted_msg = ephemerals.lock().unwrap().last().cloned().unwrap();
    let submitted_text = submitted_msg["text"].as_str().unwrap();
    assert!(
        submitted_text.contains("Workspace checkout · default · review"),
        "{submitted_text}"
    );
    let work_id = submitted_text
        .split_once("/yunta status ")
        .unwrap()
        .1
        .trim()
        .to_string();

    let alice_auth = AuthContext::remote_principal("alice".into(), Role::Runner, None);
    let def_resp = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "initiative.define",
                json!({
                    "spec": {
                        "id": "checkout-review",
                        "description": "Coordinate checkout review across default and mobile",
                        "stages": [
                            { "id": "web", "project_id": "default", "workflow": "review", "inputs": { "review": "true" } },
                            { "id": "app", "project_id": "mobile", "workflow": "review", "after": ["web"] }
                        ]
                    }
                }),
            ),
            Surface::Web,
            &alice_auth,
        )
        .await;
    assert!(def_resp.error.is_none(), "{:?}", def_resp.error);
    let start_resp = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "initiative.start",
                json!({
                    "id": "checkout-review",
                    "workspace": "checkout",
                    "work_item": work_id
                }),
            ),
            Surface::Web,
            &alice_auth,
        )
        .await;
    assert!(start_resp.error.is_none(), "{:?}", start_resp.error);

    slack
        .event(json!({
            "type": "event_callback",
            "team_id": "T1",
            "event_id": "Ev-init-status-before",
            "event": {
                "type": "app_mention",
                "user": "U1",
                "channel": "C1",
                "thread_ts": origin_thread,
                "ts": "1700000201.000100",
                "text": "<@U_BOT> status"
            }
        }))
        .await;
    let before_mention = ephemerals.lock().unwrap().last().cloned().unwrap();
    assert_eq!(before_mention["user"], "U1");
    assert_eq!(before_mention["thread_ts"], origin_thread);
    let before_mention_text = before_mention["text"].as_str().unwrap();
    assert!(
        before_mention_text.contains("Running. Initiative checkout-review."),
        "{before_mention_text}"
    );
    assert!(
        before_mention_text.contains(&format!("/yunta status {work_id}")),
        "{before_mention_text}"
    );

    let before_slash = slack
        .slash(
            "T1",
            "C1",
            "U1",
            "init-status-before",
            "",
            &format!("status {work_id}"),
        )
        .await;
    assert!(
        before_slash.contains("Running. Initiative checkout-review."),
        "{before_slash}"
    );
    assert!(
        before_slash.contains(&format!("/yunta status {work_id}")),
        "{before_slash}"
    );

    bridge.stop().await;
    remote.stop().await;
    drop(disp);

    let disp_restarted = open_dispatcher(&tmp);
    let (remote_restarted, bridge_restarted) =
        spawn_bridge(Arc::clone(&disp_restarted), api_url.clone()).await;
    let slack_restarted = SignedSlackClient {
        http: &http,
        addr: bridge_restarted.local_addr(),
        secret,
        now_secs,
    };

    slack_restarted
        .event(json!({
            "type": "event_callback",
            "team_id": "T1",
            "event_id": "Ev-init-status-after",
            "event": {
                "type": "app_mention",
                "user": "U1",
                "channel": "C1",
                "thread_ts": origin_thread,
                "ts": "1700000202.000100",
                "text": "<@U_BOT> status"
            }
        }))
        .await;
    let after_mention = ephemerals.lock().unwrap().last().cloned().unwrap();
    assert_eq!(after_mention["user"], "U1");
    assert_eq!(after_mention["thread_ts"], origin_thread);
    let after_mention_text = after_mention["text"].as_str().unwrap();
    assert!(
        after_mention_text.contains("Running. Initiative checkout-review."),
        "{after_mention_text}"
    );
    assert!(
        after_mention_text.contains(&format!("/yunta status {work_id}")),
        "{after_mention_text}"
    );

    let after_slash = slack_restarted
        .slash(
            "T1",
            "C1",
            "U1",
            "init-status-after",
            "",
            &format!("status {work_id}"),
        )
        .await;
    assert!(
        after_slash.contains("Running. Initiative checkout-review."),
        "{after_slash}"
    );

    let bob_slash = slack_restarted
        .slash(
            "T1",
            "C1",
            "U2",
            "init-status-bob",
            "",
            &format!("status {work_id}"),
        )
        .await;
    assert!(bob_slash.contains("unavailable"), "{bob_slash}");
    assert_contains_none(&bob_slash, &["checkout-review", "checkout", "mobile"]);

    slack_restarted
        .event(json!({
            "type": "event_callback",
            "team_id": "T1",
            "event_id": "Ev-init-status-outsider",
            "event": {
                "type": "app_mention",
                "user": "U_OUTSIDER",
                "channel": "C1",
                "thread_ts": origin_thread,
                "ts": "1700000203.000100",
                "text": "<@U_BOT> status"
            }
        }))
        .await;
    let outsider_mention = ephemerals.lock().unwrap().last().cloned().unwrap();
    assert_eq!(outsider_mention["user"], "U_OUTSIDER");
    assert_contains_none(
        outsider_mention["text"].as_str().unwrap(),
        &["checkout-review", "checkout", "mobile", &work_id],
    );

    assert_eq!(public_posts.load(Ordering::SeqCst), 0);

    bridge_restarted.stop().await;
    remote_restarted.stop().await;
    api_task.abort();
}
