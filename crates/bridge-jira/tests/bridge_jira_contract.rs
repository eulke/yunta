//! `BridgeJiraContract`: end-to-end Jira webhook signature/JWT authentication,
//! anti-loop immunity, `ingestion.submit` deduplication, `ExternalUntrusted`
//! gating, delegated `/yunta decide` via `identity_mappings` & anti-replay,
//! and ADF + Markdown status comments with configured Jira transitions.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use tempfile::TempDir;
use yunta_bridge_jira::{
    compute_jira_qsh, sign_jira_jwt, sign_jira_webhook, JiraApiClient, JiraApiConfig,
    JiraBridgeConfig, JiraBridgeServer, JiraJwtClaims, JiraWebhookEvent, DEFAULT_JIRA_WEBHOOK_URI,
    JIRA_BRIDGE_MARKER, JIRA_BRIDGE_PROPERTY_KEY,
};
use yunta_client::http::HttpClient;
use yunta_domain::event::{EventBody, Surface};
use yunta_domain::id::{RunId, Timestamp};
use yunta_domain::policy::OrgPolicy;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{Role, TokenCreateParams, TokenPurpose};
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;

const JIRA_CFG: &str = r#"version: 1
runners:
  builder:
    provider: codex
    model: gpt-5.3-codex
commands:
  ok:
    cmd: "true"
"#;

const JIRA_WF: &str = r#"version: 1
description: Jira bridge contract workflow
defaults:
  on_failure: { "*": ask }
nodes:
  check-it:
    kind: command
    run: ok
"#;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
}

async fn setup_jira_server() -> (TempDir, Arc<Dispatcher>, RemoteServer, String, String) {
    let tmp = TempDir::new().expect("tempdir");
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(project.join("README.md"), "jira contract\n").unwrap();
    std::fs::write(project.join(".yunta/config.yaml"), JIRA_CFG).unwrap();
    std::fs::write(project.join(".yunta/workflows/ship.yaml"), JIRA_WF).unwrap();

    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@yunta.invalid"][..],
        &["config", "user.name", "Test"][..],
        &["add", "."][..],
        &["commit", "-m", "init"][..],
    ] {
        let st = std::process::Command::new("git")
            .current_dir(&project)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success());
    }

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            project,
            person,
            data.clone(),
            forge,
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .expect("engine"),
    );
    engine.set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    let dispatcher =
        Arc::new(Dispatcher::new(engine, data.join("daemon.sock"), "admin".into()).unwrap());

    // Enable trusted_identity_mapping + no_self_approval in org policy.
    let policy = OrgPolicy {
        trusted_identity_mapping: true,
        no_self_approval: true,
        ..Default::default()
    };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0);
    dispatcher
        .policy()
        .save_policy(policy, now_ms, None, false)
        .unwrap();
    dispatcher
        .engine()
        .set_active_policy(dispatcher.policy().active_policy());

    // Map external Jira account -> OIDC subject.
    dispatcher
        .engine()
        .set_identity_mapping("jira", "acct-bob", "oidc:bob@acme.test")
        .unwrap();

    let bridge_tok = dispatcher
        .tokens()
        .create(&TokenCreateParams {
            name: "jira-bridge-relay".into(),
            role: Role::BridgeRelay,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let server = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&dispatcher))
        .await
        .expect("bind");
    let endpoint = server.local_addr().to_string();
    (tmp, dispatcher, server, endpoint, bridge_tok)
}

#[tokio::test]
async fn bridge_jira_contract_end_to_end_auth_dedup_delegated_approval_and_adf_sync() {
    use std::time::Duration;
    use tokio::sync::Mutex;

    let (tmp, dispatcher, server, endpoint, bridge_tok) = setup_jira_server().await;

    let posted_comments = Arc::new(Mutex::new(Vec::<(String, serde_json::Value)>::new()));
    let posted_transitions = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let comments_srv = Arc::clone(&posted_comments);
    let comments_get = Arc::clone(&posted_comments);
    let transitions_srv = Arc::clone(&posted_transitions);
    let jira_api_app = axum::Router::new()
        .route(
            "/rest/api/3/issue/{key}/comment",
            axum::routing::post(
                move |axum::extract::Path(key): axum::extract::Path<String>,
                      axum::Json(body): axum::Json<serde_json::Value>| {
                    let store = Arc::clone(&comments_srv);
                    async move {
                        store.lock().await.push((key, body));
                        (
                            axum::http::StatusCode::CREATED,
                            axum::Json(serde_json::json!({ "id": "10001" })),
                        )
                    }
                },
            )
            .get(
                move |axum::extract::Path(key): axum::extract::Path<String>| {
                    let store = Arc::clone(&comments_get);
                    async move {
                        let items: Vec<serde_json::Value> = store
                            .lock()
                            .await
                            .iter()
                            .filter(|(k, _)| k == &key)
                            .map(|(_, body)| body.clone())
                            .collect();
                        let total = items.len();
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(serde_json::json!({ "comments": items, "total": total })),
                        )
                    }
                },
            ),
        )
        .route(
            "/rest/api/3/issue/{key}/transitions",
            axum::routing::post(
                move |axum::extract::Path(key): axum::extract::Path<String>,
                      axum::Json(body): axum::Json<serde_json::Value>| {
                    let store = Arc::clone(&transitions_srv);
                    async move {
                        let tid = body["transition"]["id"].as_str().unwrap_or("").to_string();
                        store.lock().await.push((key, tid));
                        axum::http::StatusCode::NO_CONTENT
                    }
                },
            ),
        );
    let jira_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let jira_addr = jira_listener.local_addr().unwrap();
    let jira_task = tokio::spawn(async move {
        let _ = axum::serve(jira_listener, jira_api_app).await;
    });

    let client = HttpClient::connect(
        &endpoint,
        &bridge_tok,
        "bridge-jira",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();
    let secret = "jira-webhook-secret-123";
    let api = JiraApiClient::new(
        JiraApiConfig {
            base_url: format!("http://{jira_addr}"),
            email: Some("bot@acme.test".into()),
            api_token: "jira-api-tok".into(),
        },
        &yunta_client::http::ClientCaBundle::default(),
    )
    .unwrap();
    let bridge = JiraBridgeServer::bind(
        JiraBridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            webhook_secret: secret.into(),
            bot_account_id: "yunta-bot-acct".into(),
            default_workflow: "ship".into(),
            poll_interval: Duration::from_millis(40),
            replay_store_path: Some(tmp.path().join("jira-replay.log")),
            ..Default::default()
        },
        client,
        Some(api),
    )
    .await
    .unwrap();
    let bridge_url = format!("http://{}", bridge.local_addr());
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. Invalid signature / JWT must be rejected 401.
    let bad_body = br#"{"webhook_event_id":"ev-0"}"#;
    let unauth = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-hub-signature", "sha256=deadbeef")
        .body(bad_body.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status().as_u16(), 401);

    // 2. Anti-loop: bot-authored webhook or comment containing marker is ignored cleanly.
    let bot_ev = JiraWebhookEvent {
        webhook_event_id: "ev-bot".into(),
        issue_key: "PAY-100".into(),
        summary: "Bot update".into(),
        description_markdown: "Details".into(),
        issue_type: Some("Bug".into()),
        labels: vec!["ai-ready".into()],
        status_name: None,
        actor_account_id: "yunta-bot-acct".into(),
        actor_account_type: "app".into(),
        actor_groups: Vec::new(),
        reporter_account_type: None,
        reporter_groups: Vec::new(),
        creator_account_type: None,
        creator_groups: Vec::new(),
        comment_body: None,
        has_bridge_property: false,
        run_id: None,
        decision_id: None,
        event_timestamp_ms: None,
    };
    let bot_raw = serde_json::to_vec(&bot_ev).unwrap();
    let bot_sig = sign_jira_webhook(secret, &bot_raw);
    let bot_resp: serde_json::Value = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-hub-signature", bot_sig)
        .body(bot_raw)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bot_resp["ignored"], serde_json::json!("loop"));

    let marker_ev = JiraWebhookEvent {
        webhook_event_id: "ev-marker".into(),
        actor_account_id: "acct-bob".into(),
        comment_body: Some(format!("Status update\n{JIRA_BRIDGE_MARKER}")),
        ..bot_ev.clone()
    };
    let marker_raw = serde_json::to_vec(&marker_ev).unwrap();
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(1_700_000_000);
    // A Jira Connect JWT omitting `sub` MUST fail closed (403 missing_jira_jwt_sub) so actors cannot be spoofed.
    let no_sub_jwt = sign_jira_jwt(
        secret,
        &JiraJwtClaims {
            iss: Some("jira".into()),
            aud: None,
            sub: None,
            qsh: Some(compute_jira_qsh("POST", DEFAULT_JIRA_WEBHOOK_URI)),
            iat: Some(now_secs),
            nbf: None,
            exp: now_secs + 300,
        },
    )
    .unwrap();
    let no_sub_resp = http
        .post(format!("{bridge_url}/webhook"))
        .header("authorization", format!("JWT {no_sub_jwt}"))
        .body(marker_raw.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(no_sub_resp.status().as_u16(), 403);
    let no_sub_json: serde_json::Value = no_sub_resp.json().await.unwrap();
    assert_eq!(
        no_sub_json["error"]["rule"],
        serde_json::json!("missing_jira_jwt_sub")
    );

    // Matching `sub` binds actor cleanly and lets anti-loop marker handling succeed.
    let marker_jwt = sign_jira_jwt(
        secret,
        &JiraJwtClaims {
            iss: Some("jira".into()),
            aud: None,
            sub: Some("acct-bob".into()),
            qsh: Some(compute_jira_qsh("POST", DEFAULT_JIRA_WEBHOOK_URI)),
            iat: Some(now_secs),
            nbf: None,
            exp: now_secs + 300,
        },
    )
    .unwrap();
    let marker_resp: serde_json::Value = http
        .post(format!("{bridge_url}/webhook"))
        .header("authorization", format!("JWT {marker_jwt}"))
        .body(marker_raw)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(marker_resp["ignored"], serde_json::json!("loop"));

    // Non-command human discussion comment on a labeled issue MUST be ignored (`no_trigger`) and never ingest.
    let discussion_ev = JiraWebhookEvent {
        webhook_event_id: "ev-plain-comment".into(),
        actor_account_id: "acct-bob".into(),
        actor_account_type: "atlassian".into(),
        comment_body: Some("Just checking in on this ticket.".into()),
        ..bot_ev.clone()
    };
    let discussion_raw = serde_json::to_vec(&discussion_ev).unwrap();
    let discussion_sig = sign_jira_webhook(secret, &discussion_raw);
    let discussion_resp: serde_json::Value = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-hub-signature", discussion_sig)
        .body(discussion_raw)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(discussion_resp["ignored"], serde_json::json!("no_trigger"));

    // Long decision summary must reserve bookmarkable review link footer length before truncating body.
    let mut long_dec = yunta_render::stories::sample_plan_review_decision();
    long_dec.question = "X".repeat(yunta_bridge_jira::JIRA_COMMENT_LIMIT + 500);
    let long_md = yunta_bridge_jira::format_jira_decision_markdown(
        &long_dec,
        Some("https://yunta.example/runs/r1/decisions/d1?place=overview"),
    );
    assert!(long_md.len() <= yunta_bridge_jira::JIRA_COMMENT_LIMIT);
    assert!(
        long_md.contains("[Review and decide in Yunta](https://yunta.example/runs/r1/decisions/d1?place=overview)"),
        "review link footer must survive body truncation"
    );

    // 3. External untrusted customer labels `ai-ready` -> creates 1 gated run;
    //    replaying exact webhook_event_id returns 409 Conflict; fresh event for same issue deduplicates!
    let ext_ev = JiraWebhookEvent {
        webhook_event_id: "ev-1".into(),
        issue_key: "PAY-100".into(),
        summary: "Fix invoice rounding".into(),
        description_markdown: "Totals differ by 1 cent.".into(),
        issue_type: Some("Bug".into()),
        labels: vec!["ai-ready".into()],
        status_name: None,
        actor_account_id: "acct-external".into(),
        actor_account_type: "customer".into(),
        actor_groups: Vec::new(),
        reporter_account_type: Some("customer".into()),
        reporter_groups: Vec::new(),
        creator_account_type: None,
        creator_groups: Vec::new(),
        comment_body: None,
        has_bridge_property: false,
        run_id: None,
        decision_id: None,
        event_timestamp_ms: None,
    };
    let ext_raw = serde_json::to_vec(&ext_ev).unwrap();
    let ext_sig = sign_jira_webhook(secret, &ext_raw);
    let first: serde_json::Value = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-hub-signature", ext_sig.clone())
        .body(ext_raw.clone())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(first["ingested"]["accepted"], true);
    assert_eq!(first["ingested"]["deduplicated"], false);
    assert_eq!(first["ingested"]["gated_untrusted"], true);
    let run_id = RunId::parse(first["ingested"]["run_id"].as_str().expect("run id")).unwrap();

    // Exact HMAC replay of `ev-1` is rejected 409 Conflict by durable replay cache!
    let replay_ingest = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-hub-signature", ext_sig)
        .body(ext_raw)
        .send()
        .await
        .unwrap();
    assert_eq!(replay_ingest.status().as_u16(), 409);

    // Distinct webhook delivery (`ev-2`) for the same issue deduplicates at ingestion.submit (`occurrence_count == 2`).
    let ext_ev_2 = JiraWebhookEvent {
        webhook_event_id: "ev-2".into(),
        ..ext_ev.clone()
    };
    let ext_raw_2 = serde_json::to_vec(&ext_ev_2).unwrap();
    let ext_sig_2 = sign_jira_webhook(secret, &ext_raw_2);
    let dup: serde_json::Value = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-hub-signature", ext_sig_2)
        .body(ext_raw_2)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(dup["ingested"]["accepted"], false);
    assert_eq!(dup["ingested"]["deduplicated"], true);
    assert_eq!(dup["ingested"]["occurrence_count"], 2);
    assert_eq!(dup["ingested"]["run_id"].as_str(), Some(run_id.as_str()));

    // 4. Unmapped Jira user attempting `/yunta decide approve-run` is rejected (`403 Forbidden`).
    let unmapped_cmd = JiraWebhookEvent {
        webhook_event_id: "ev-unmapped".into(),
        actor_account_id: "acct-stranger".into(),
        actor_account_type: "atlassian".into(),
        comment_body: Some("/yunta decide approve-run".into()),
        run_id: Some(run_id.clone()),
        decision_id: None,
        ..ext_ev.clone()
    };
    let unmapped_raw = serde_json::to_vec(&unmapped_cmd).unwrap();
    let unmapped_sig = sign_jira_webhook(secret, &unmapped_raw);
    let unmapped_resp = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-hub-signature", unmapped_sig)
        .body(unmapped_raw)
        .send()
        .await
        .unwrap();
    assert_eq!(unmapped_resp.status().as_u16(), 403);

    // 5. Mapped Jira user (`acct-bob` -> `oidc:bob@acme.test`) resolves gate -> records `relayed_by`!
    let open_dec_id = dispatcher
        .engine()
        .get_run(&run_id)
        .unwrap()
        .decisions
        .iter()
        .find(|d| d.open)
        .expect("open decision")
        .id
        .clone();
    let bob_cmd = JiraWebhookEvent {
        webhook_event_id: "ev-bob-approve".into(),
        actor_account_id: "acct-bob".into(),
        actor_account_type: "atlassian".into(),
        comment_body: Some("/yunta decide approve-run".into()),
        run_id: Some(run_id.clone()),
        decision_id: Some(open_dec_id),
        ..ext_ev.clone()
    };
    let bob_raw = serde_json::to_vec(&bob_cmd).unwrap();
    let bob_sig = sign_jira_webhook(secret, &bob_raw);
    let bob_resp: serde_json::Value = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-hub-signature", bob_sig.clone())
        .body(bob_raw.clone())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bob_resp["relayed"], serde_json::json!("decide"));

    // Verify `Actor.relayed_by` was recorded in the event log!
    let events = dispatcher.engine().events_for_run(&run_id).unwrap();
    let resolved_ev = events
        .iter()
        .find(|e| matches!(e.body, EventBody::DecisionResolved { .. }))
        .expect("decision_resolved event");
    assert_eq!(resolved_ev.actor.id, "oidc:bob@acme.test");
    assert_eq!(resolved_ev.actor.via, Surface::Bridge);
    assert_eq!(
        resolved_ev.actor.relayed_by.as_deref(),
        Some("jira-bridge-relay")
    );

    // Replay of the exact same `webhook_event_id` must be rejected with `409 Conflict`.
    let replay_resp = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-hub-signature", bob_sig)
        .body(bob_raw)
        .send()
        .await
        .unwrap();
    assert_eq!(replay_resp.status().as_u16(), 409);

    // 6. Outbound poller delivers real `pulldown-cmark` ADF without leaking raw HTML comments.
    let first_adf = tokio::time::timeout(Duration::from_secs(5), async {
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        loop {
            tick.tick().await;
            let guard = posted_comments.lock().await;
            if let Some((_, body)) = guard.first() {
                return body.clone();
            }
        }
    })
    .await
    .expect("timed out waiting for outbound Jira ADF comment");
    assert_eq!(
        first_adf["body"]["type"].as_str(),
        Some("doc"),
        "Jira outbound comment must be valid ADF doc: {first_adf}"
    );
    let adf_json = serde_json::to_string(&first_adf["body"]).unwrap();
    assert!(
        !adf_json.contains("<!--") && !adf_json.contains("yunta:bridge-jira"),
        "Jira ADF must never show raw HTML comments to users: {adf_json}"
    );

    bridge.stop().await;
    jira_task.abort();
    server.stop().await;
}

#[tokio::test]
async fn jira_bridge_http_server_validates_jwt_qsh_delivers_adf_and_transitions_on_wire_double() {
    use std::time::Duration;
    use tokio::sync::Mutex;

    let (_tmp, dispatcher, server, endpoint, bridge_tok) = setup_jira_server().await;

    // Wire-fidelity Jira REST API v3 double capturing comments, transitions, and remote links.
    let comments = Arc::new(Mutex::new(Vec::<(String, serde_json::Value)>::new()));
    let transitions = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let links = Arc::new(Mutex::new(Vec::<(String, serde_json::Value)>::new()));
    let comments_srv = Arc::clone(&comments);
    let comments_get = Arc::clone(&comments);
    let transitions_srv = Arc::clone(&transitions);
    let links_srv = Arc::clone(&links);

    let jira_api_app = axum::Router::new()
        .route(
            "/rest/api/3/issue/{key}/comment",
            axum::routing::post(
                move |axum::extract::Path(key): axum::extract::Path<String>,
                      axum::Json(body): axum::Json<serde_json::Value>| {
                    let store = Arc::clone(&comments_srv);
                    async move {
                        store.lock().await.push((key, body));
                        (
                            axum::http::StatusCode::CREATED,
                            axum::Json(serde_json::json!({ "id": "10001" })),
                        )
                    }
                },
            )
            .get(
                move |axum::extract::Path(key): axum::extract::Path<String>| {
                    let store = Arc::clone(&comments_get);
                    async move {
                        let items: Vec<serde_json::Value> = store
                            .lock()
                            .await
                            .iter()
                            .filter(|(k, _)| k == &key)
                            .map(|(_, body)| body.clone())
                            .collect();
                        let total = items.len();
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(serde_json::json!({ "comments": items, "total": total })),
                        )
                    }
                },
            ),
        )
        .route(
            "/rest/api/3/issue/{key}/transitions",
            axum::routing::post(
                move |axum::extract::Path(key): axum::extract::Path<String>,
                      axum::Json(body): axum::Json<serde_json::Value>| {
                    let store = Arc::clone(&transitions_srv);
                    async move {
                        let tid = body["transition"]["id"].as_str().unwrap_or("").to_string();
                        let denied = tid == "21";
                        store.lock().await.push((key, tid));
                        if denied {
                            axum::http::StatusCode::FORBIDDEN
                        } else {
                            axum::http::StatusCode::NO_CONTENT
                        }
                    }
                },
            ),
        )
        .route(
            "/rest/api/3/issue/{key}/remotelink",
            axum::routing::post(
                move |axum::extract::Path(key): axum::extract::Path<String>,
                      axum::Json(body): axum::Json<serde_json::Value>| {
                    let store = Arc::clone(&links_srv);
                    async move {
                        store.lock().await.push((key, body));
                        (
                            axum::http::StatusCode::CREATED,
                            axum::Json(serde_json::json!({ "id": 20001 })),
                        )
                    }
                },
            ),
        );
    let jira_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let jira_addr = jira_listener.local_addr().unwrap();
    let jira_task = tokio::spawn(async move {
        let _ = axum::serve(jira_listener, jira_api_app).await;
    });

    let secret = "jira-connect-shared-secret";
    let client = HttpClient::connect(
        &endpoint,
        &bridge_tok,
        "bridge-jira-wire",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();
    let api = JiraApiClient::new(
        JiraApiConfig {
            base_url: format!("http://{jira_addr}"),
            email: Some("bot@acme.test".into()),
            api_token: "jira-api-tok".into(),
        },
        &yunta_client::http::ClientCaBundle::default(),
    )
    .unwrap();
    let bridge_srv = JiraBridgeServer::bind(
        JiraBridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            reader_name: "bridge-jira-wire".into(),
            public_url: Some("https://review.example/?t=temporary".into()),
            site_id: "acme".into(),
            bot_account_id: "yunta-bot".into(),
            webhook_secret: secret.into(),
            expected_jwt_iss: Some("jira-cloud".into()),
            expected_jwt_aud: Some("yunta-bridge".into()),
            default_workflow: "ship".into(),
            poll_interval: Duration::from_millis(40),
            ..Default::default()
        },
        client,
        Some(api),
    )
    .await
    .unwrap();
    let bridge_url = format!("http://{}", bridge_srv.local_addr());
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(1_700_000_000);

    // 1. Wrong qsh JWT must be rejected 401.
    let bad_qsh_jwt = sign_jira_jwt(
        secret,
        &JiraJwtClaims {
            iss: Some("jira-cloud".into()),
            aud: Some("yunta-bridge".into()),
            sub: None,
            qsh: Some(compute_jira_qsh("POST", "/wrong-path")),
            iat: Some(now),
            nbf: None,
            exp: now + 300,
        },
    )
    .unwrap();
    let bad_resp = http
        .post(format!("{bridge_url}/webhook"))
        .header("authorization", format!("JWT {bad_qsh_jwt}"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status().as_u16(), 401);

    // 2. Valid Connect JWT + native Jira Cloud JSON ingests issue, poller posts ADF comment + transition.
    let good_jwt = sign_jira_jwt(
        secret,
        &JiraJwtClaims {
            iss: Some("jira-cloud".into()),
            aud: Some("yunta-bridge".into()),
            sub: Some("acct-ext".into()),
            qsh: Some(compute_jira_qsh("POST", "/webhook?issue=PAY-77")),
            iat: Some(now),
            nbf: Some(now.saturating_sub(5)),
            exp: now + 300,
        },
    )
    .unwrap();
    let jira_cloud_payload = serde_json::json!({
        "webhookEvent": "jira:issue_updated",
        "timestamp": 1700000001u64,
        "user": { "accountId": "acct-ext", "accountType": "customer" },
        "issue": {
            "key": "PAY-77",
            "fields": {
                "summary": "Fix tax line",
                "description": {
                    "type": "doc",
                    "version": 1,
                    "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "Rounding mismatch." }] }]
                },
                "issuetype": { "name": "Bug" },
                "labels": ["ai-ready"],
                "status": { "name": "To Do" }
            }
        }
    });
    let ingest_resp = http
        .post(format!("{bridge_url}/webhook?issue=PAY-77"))
        .header("authorization", format!("JWT {good_jwt}"))
        .json(&jira_cloud_payload)
        .send()
        .await
        .unwrap();
    assert_eq!(ingest_resp.status().as_u16(), 200);

    // Wait reactively for outbound ADF comment + needs_human transition ("21").
    let (posted_key, posted_body) = tokio::time::timeout(Duration::from_secs(5), async {
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        loop {
            tick.tick().await;
            let has_transition = transitions
                .lock()
                .await
                .iter()
                .any(|(k, t)| k == "PAY-77" && t == "21");
            if !has_transition {
                continue;
            }
            let guard = comments.lock().await;
            if let Some(first) = guard.first() {
                return first.clone();
            }
        }
    })
    .await
    .expect("timed out waiting for outbound Jira ADF comment and needs_human transition (21)");
    assert_eq!(posted_key, "PAY-77");
    assert_eq!(posted_body["body"]["type"], "doc");
    assert!(
        !posted_body["body"].to_string().contains("<!--"),
        "Jira ADF body must not contain raw HTML comments: {posted_body}"
    );
    assert_eq!(
        posted_body["properties"][0]["key"],
        JIRA_BRIDGE_PROPERTY_KEY
    );

    let review = posted_body["body"].to_string();
    assert!(
        review.contains("https://review.example/runs/")
            && review.contains("/decisions/")
            && !review.contains("temporary"),
        "{review}"
    );
    assert_eq!(comments.lock().await.len(), 1);

    // 3. Echoed comment with `yunta.bridge` property is ignored as anti-loop.
    let loop_body = serde_json::to_vec(&serde_json::json!({
        "webhookEvent": "comment_created",
        "issue": { "key": "PAY-77", "fields": { "summary": "Fix tax line" } },
        "comment": {
            "id": "900",
            "body": "/yunta stop",
            "author": { "accountId": "acct-bob", "accountType": "atlassian" },
            "properties": [{ "key": JIRA_BRIDGE_PROPERTY_KEY, "value": { "origin": "bridge-jira" } }]
        }
    }))
    .unwrap();
    let loop_sig = sign_jira_webhook(secret, &loop_body);
    let loop_json: serde_json::Value = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-hub-signature", loop_sig)
        .body(loop_body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(loop_json["ignored"], "loop");

    // 4. Mapped Jira user approves via ADF comment `/yunta decide approve-run` -> run finishes & transitions to done ("41")!
    let approve_body = serde_json::to_vec(&serde_json::json!({
        "webhookEvent": "comment_created",
        "issue": { "key": "PAY-77", "fields": { "summary": "Fix tax line" } },
        "comment": {
            "id": "901",
            "body": {
                "type": "doc",
                "version": 1,
                "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "/yunta decide approve-run" }] }]
            },
            "author": { "accountId": "acct-bob", "accountType": "atlassian" }
        }
    }))
    .unwrap();
    let approve_sig = sign_jira_webhook(secret, &approve_body);
    let approve_resp = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-hub-signature", approve_sig)
        .body(approve_body)
        .send()
        .await
        .unwrap();
    assert_eq!(approve_resp.status().as_u16(), 200);
    let approve_json: serde_json::Value = approve_resp.json().await.unwrap();
    assert_eq!(approve_json["relayed"], "decide");

    let done_wait = tokio::time::timeout(Duration::from_secs(5), async {
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        loop {
            tick.tick().await;
            if transitions
                .lock()
                .await
                .iter()
                .any(|(k, t)| k == "PAY-77" && t == "41")
            {
                return;
            }
        }
    })
    .await;
    if done_wait.is_err() {
        let recorded_transitions = transitions.lock().await.clone();
        let recorded_comments = comments.lock().await.len();
        let runs = dispatcher.engine().list_runs().unwrap_or_default();
        let pub_evs = dispatcher
            .outbox()
            .since(&yunta_protocol::methods::EventsSinceParams {
                since: Some(0),
                reader: None,
                limit: Some(50),
            })
            .ok();
        panic!(
            "timed out waiting for Jira done transition (41) after approval; transitions={recorded_transitions:?}, comments_len={recorded_comments}, runs={runs:?}, pub_evs={pub_evs:?}"
        );
    }

    let receipts = comments
        .lock()
        .await
        .iter()
        .filter(|(issue, body)| {
            issue == "PAY-77" && body["body"].to_string().contains("?tab=receipt")
        })
        .count();
    assert_eq!(
        receipts, 1,
        "the next successful transition has one linked receipt"
    );

    // 5. Internal Atlassian employee labeling an externally reported (`customer`) issue must remain gated_untrusted!
    let mixed_trust_jwt = sign_jira_jwt(
        secret,
        &JiraJwtClaims {
            iss: Some("jira-cloud".into()),
            aud: Some("yunta-bridge".into()),
            sub: Some("acct-bob".into()),
            qsh: Some(compute_jira_qsh("POST", "/webhook?issue=PAY-78")),
            iat: Some(now),
            nbf: Some(now.saturating_sub(5)),
            exp: now + 300,
        },
    )
    .unwrap();
    let mixed_trust_payload = serde_json::json!({
        "webhookEvent": "jira:issue_updated",
        "timestamp": 1700000099u64,
        "user": { "accountId": "acct-bob", "accountType": "atlassian" },
        "issue": {
            "key": "PAY-78",
            "fields": {
                "summary": "External customer bug labeled by internal triager",
                "description": "Attacker controlled body",
                "reporter": { "accountId": "acct-ext-customer", "accountType": "customer" },
                "labels": ["ai-ready"],
                "status": { "name": "To Do" }
            }
        }
    });
    let mixed_resp = http
        .post(format!("{bridge_url}/webhook?issue=PAY-78"))
        .header("authorization", format!("JWT {mixed_trust_jwt}"))
        .json(&mixed_trust_payload)
        .send()
        .await
        .unwrap();
    assert_eq!(mixed_resp.status().as_u16(), 200);
    let mixed_json: serde_json::Value = mixed_resp.json().await.unwrap();
    assert_eq!(
        mixed_json["ingested"]["gated_untrusted"],
        serde_json::json!(true),
        "internal actor labeling customer-reported issue must stay external_untrusted: {mixed_json}"
    );

    // 6. JiraApiClient remote link delivery hits `/rest/api/3/issue/<key>/remotelink`.
    let link_api = JiraApiClient::new(
        JiraApiConfig {
            base_url: format!("http://{jira_addr}"),
            email: Some("bot@acme.test".into()),
            api_token: "jira-api-tok".into(),
        },
        &yunta_client::http::ClientCaBundle::default(),
    )
    .unwrap();
    link_api
        .add_remote_link(
            "PAY-77",
            "https://github.com/acme/app/pull/55",
            "Yunta PR #55",
        )
        .await
        .unwrap();
    assert!(links.lock().await.iter().any(|(k, b)| {
        k == "PAY-77" && b["object"]["url"] == "https://github.com/acme/app/pull/55"
    }));

    // 7. Atlassian Connect JWT subject mismatch (`sub` != payload `actor_account_id`) is rejected 403 Forbidden!
    let spoof_jwt = sign_jira_jwt(
        secret,
        &JiraJwtClaims {
            iss: Some("jira-cloud".into()),
            aud: Some("yunta-bridge".into()),
            sub: Some("acct-attacker".into()),
            qsh: Some(compute_jira_qsh("POST", "/webhook?issue=PAY-79")),
            iat: Some(now),
            nbf: Some(now.saturating_sub(5)),
            exp: now + 300,
        },
    )
    .unwrap();
    let spoof_payload = serde_json::json!({
        "webhookEvent": "jira:issue_updated",
        "timestamp": 1700000105u64,
        "user": { "accountId": "acct-bob", "accountType": "atlassian" },
        "issue": {
            "key": "PAY-79",
            "fields": {
                "summary": "Impersonated Jira actor",
                "labels": ["ai-ready"]
            }
        }
    });
    let spoof_resp = http
        .post(format!("{bridge_url}/webhook?issue=PAY-79"))
        .header("authorization", format!("JWT {spoof_jwt}"))
        .json(&spoof_payload)
        .send()
        .await
        .unwrap();
    assert_eq!(
        spoof_resp.status().as_u16(),
        403,
        "Jira Connect JWT subject mismatch must fail closed with 403 Forbidden"
    );

    let _ = dispatcher;
    bridge_srv.stop().await;
    jira_task.abort();
    server.stop().await;
}

#[test]
fn jira_truncation_closes_open_code_fence_so_adf_preserves_clickable_gatelink() {
    use std::collections::BTreeMap;
    use yunta_bridge_jira::{format_jira_decision_markdown, markdown_to_adf, JIRA_COMMENT_LIMIT};
    use yunta_domain::event::DecisionKind;
    use yunta_domain::id::{DecisionId, NodePath, OptionId, RunId};
    use yunta_protocol::views::{DecisionMenuEntry, DecisionView};

    let huge_code_block = format!("```rust\n{}\n```", "let x = 1;\n".repeat(4_000));
    let dec = DecisionView {
        id: DecisionId::example(),
        run: RunId::example(),
        revision: 1,
        kind: DecisionKind::Gate,
        node: NodePath::parse("approve").unwrap(),
        open: true,
        question: huge_code_block,
        menu: vec![DecisionMenuEntry {
            option: OptionId::parse("approve").unwrap(),
            offered: true,
            not_offered_reason: None,
            to_node: None,
            next_round: None,
            max_rounds: None,
            next_nodes: Vec::new(),
            next_task_count: None,
            settles_findings: BTreeMap::new(),
            note_routing: Vec::new(),
            recommended: false,
            label: "Approve".to_string(),
            grant: None,
        }],
        recommendation: None,
        plan: None,
        questions: None,
        document_deliverers: BTreeMap::new(),
        base_criteria: Vec::new(),
        proof_files: BTreeMap::new(),
        diff_files: BTreeMap::new(),
        findings: Vec::new(),
        notes: Vec::new(),
        previous_round: None,
        resolved_option: None,
        resolved_text: None,
        operation_inputs: BTreeMap::new(),
        about_the_checks: false,
        launch_issues: Vec::new(),
        config_drift: None,
        stopped_on: None,
    };
    let gate_url = "https://yunta.example/runs/run-01/decisions/dec-01?t=secret123&place=overview";
    let md = format_jira_decision_markdown(&dec, Some(gate_url));
    assert!(md.len() <= JIRA_COMMENT_LIMIT);
    let adf = markdown_to_adf(&md);
    let adf_json = serde_json::to_string(&adf).unwrap();
    assert!(
        adf_json.contains("\"type\":\"link\"") && adf_json.contains(gate_url),
        "ADF output must preserve GateLink as a clickable link node after code-fence truncation: {adf_json}"
    );
}

#[test]
fn jira_creator_untrusted_and_missing_reporter_fail_closed() {
    use yunta_bridge_jira::{classify_jira_trust, parse_jira_webhook_payload, JiraBridgeConfig};
    use yunta_domain::ingestion::ContentTrust;

    // Missing `reporter` in native Jira Cloud payload defaults to untrusted `customer`,
    // even when the triggering `user` is an internal Atlassian user in an allowed org group.
    let native_missing_reporter = serde_json::to_vec(&serde_json::json!({
        "webhookEvent": "jira:issue_updated",
        "user": { "accountId": "acct-staff", "accountType": "atlassian", "groups": ["eng"] },
        "issue": {
            "key": "SEC-10",
            "fields": {
                "summary": "Check",
                "labels": ["ai-ready"]
            }
        }
    }))
    .unwrap();
    let cfg_with_group = JiraBridgeConfig {
        allowed_org_groups: vec!["eng".to_string()],
        ..Default::default()
    };
    let parsed = parse_jira_webhook_payload(&native_missing_reporter).unwrap();
    assert_eq!(parsed.reporter_account_type.as_deref(), Some("customer"));
    assert_eq!(
        classify_jira_trust(&cfg_with_group, &parsed),
        ContentTrust::ExternalUntrusted
    );

    // Normalized webhook omitting `reporter_account_type` also fails closed.
    let mut normalized_missing_reporter = parsed.clone();
    normalized_missing_reporter.reporter_account_type = None;
    assert_eq!(
        classify_jira_trust(&cfg_with_group, &normalized_missing_reporter),
        ContentTrust::ExternalUntrusted
    );

    // Untrusted `creator` fails closed even when `reporter` is an internal Atlassian user.
    let native_untrusted_creator = serde_json::to_vec(&serde_json::json!({
        "webhookEvent": "jira:issue_updated",
        "user": { "accountId": "acct-staff", "accountType": "atlassian" },
        "issue": {
            "key": "SEC-11",
            "fields": {
                "summary": "Check creator",
                "reporter": { "accountId": "acct-staff", "accountType": "atlassian" },
                "creator": { "accountId": "acct-ext", "accountType": "customer" },
                "labels": ["ai-ready"]
            }
        }
    }))
    .unwrap();
    let parsed_creator = parse_jira_webhook_payload(&native_untrusted_creator).unwrap();
    assert_eq!(
        parsed_creator.creator_account_type.as_deref(),
        Some("customer")
    );
    assert_eq!(
        classify_jira_trust(&JiraBridgeConfig::default(), &parsed_creator),
        ContentTrust::ExternalUntrusted
    );
}

#[tokio::test]
async fn jira_bridge_recovers_issue_mappings_including_finished_runs_across_restart() {
    use std::time::Duration;
    use tokio::sync::Mutex;

    let (_tmp, dispatcher, server, endpoint, relay_tok) = setup_jira_server().await;
    let secret = "jira-restart-secret";
    let base_cfg = JiraBridgeConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        reader_name: "bridge-jira-restart".into(),
        site_id: "acme".into(),
        webhook_secret: secret.into(),
        default_workflow: "ship".into(),
        poll_interval: Duration::from_secs(60),
        ..Default::default()
    };
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    // Bridge instance 1 ingests untrusted PAY-55 and opens a waiting run (`approve-run` gate).
    let client1 = HttpClient::connect(&endpoint, &relay_tok, "jira-1", "0.1.0", Surface::Bridge)
        .await
        .unwrap();
    let bridge1 = JiraBridgeServer::bind(base_cfg.clone(), client1, None)
        .await
        .unwrap();
    let ingest_body = serde_json::to_vec(&serde_json::json!({
        "webhookEvent": "jira:issue_updated",
        "user": { "accountId": "acct-ext", "accountType": "customer" },
        "issue": {
            "key": "PAY-55",
            "fields": {
                "summary": "Restart recovery test",
                "reporter": { "accountId": "acct-ext", "accountType": "customer" },
                "labels": ["ai-ready"]
            }
        }
    }))
    .unwrap();
    let ingest_sig = sign_jira_webhook(secret, &ingest_body);
    let ingest_resp = http
        .post(format!("http://{}/webhook", bridge1.local_addr()))
        .header("x-hub-signature", ingest_sig)
        .body(ingest_body)
        .send()
        .await
        .unwrap();
    assert_eq!(ingest_resp.status().as_u16(), 200);
    let ingest_json: serde_json::Value = ingest_resp.json().await.unwrap();
    assert!(ingest_json.get("ingested").is_some());
    bridge1.stop().await;

    // Bridge instance 2 starts with empty in-memory maps and relays `/yunta decide approve-run`
    // purely by recovering PAY-55 -> run_id from `run.list` (`work_item_fingerprint`).
    let client2 = HttpClient::connect(&endpoint, &relay_tok, "jira-2", "0.1.0", Surface::Bridge)
        .await
        .unwrap();
    let bridge2 = JiraBridgeServer::bind(base_cfg.clone(), client2, None)
        .await
        .unwrap();
    let approve_body = serde_json::to_vec(&serde_json::json!({
        "webhookEvent": "comment_created",
        "issue": { "key": "PAY-55", "fields": { "summary": "Restart recovery test" } },
        "comment": {
            "id": "c-55",
            "body": "/yunta decide approve-run",
            "author": { "accountId": "acct-bob", "accountType": "atlassian" }
        }
    }))
    .unwrap();
    let approve_sig = sign_jira_webhook(secret, &approve_body);
    let relay_resp = http
        .post(format!("http://{}/webhook", bridge2.local_addr()))
        .header("x-hub-signature", approve_sig)
        .body(approve_body)
        .send()
        .await
        .unwrap();
    assert_eq!(relay_resp.status().as_u16(), 200);
    let relay_json: serde_json::Value = relay_resp.json().await.unwrap();
    assert_eq!(relay_json["relayed"], serde_json::json!("decide"));
    let run_id = dispatcher.engine().list_runs().unwrap()[0].id.clone();
    until(dispatcher.engine(), &run_id, "the run finishing", |run| {
        run.status == yunta_domain::event::RunStatus::Finished
    })
    .await;
    bridge2.stop().await;

    // Bridge instance 3 starts AFTER the run is already `Finished` with a fresh reader cursor and
    // STILL recovers `run_to_issue` via `run.list { all: true }` so the poller emits the terminal
    // `Done` ("41") transition for PAY-55!
    let transitions = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let transitions_srv = Arc::clone(&transitions);
    let jira_api_app = axum::Router::new()
        .route(
            "/rest/api/3/issue/{key}/comment",
            axum::routing::post(|| async {
                (
                    axum::http::StatusCode::CREATED,
                    axum::Json(serde_json::json!({ "id": "10002" })),
                )
            })
            .get(|| async {
                (
                    axum::http::StatusCode::OK,
                    axum::Json(serde_json::json!({ "comments": [], "total": 0 })),
                )
            }),
        )
        .route(
            "/rest/api/3/issue/{key}/transitions",
            axum::routing::post(
                move |axum::extract::Path(key): axum::extract::Path<String>,
                      axum::Json(body): axum::Json<serde_json::Value>| {
                    let store = Arc::clone(&transitions_srv);
                    async move {
                        let tid = body["transition"]["id"].as_str().unwrap_or("").to_string();
                        store.lock().await.push((key, tid));
                        axum::http::StatusCode::NO_CONTENT
                    }
                },
            ),
        );
    let jira_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let jira_addr = jira_listener.local_addr().unwrap();
    let jira_task = tokio::spawn(async move {
        let _ = axum::serve(jira_listener, jira_api_app).await;
    });
    let api3 = JiraApiClient::new(
        JiraApiConfig {
            base_url: format!("http://{jira_addr}"),
            email: Some("bot@acme.test".into()),
            api_token: "jira-api-tok".into(),
        },
        &yunta_client::http::ClientCaBundle::default(),
    )
    .unwrap();
    let client3 = HttpClient::connect(&endpoint, &relay_tok, "jira-3", "0.1.0", Surface::Bridge)
        .await
        .unwrap();
    let bridge3 = JiraBridgeServer::bind(
        JiraBridgeConfig {
            reader_name: "bridge-jira-restart-poll".into(),
            poll_interval: Duration::from_millis(40),
            ..base_cfg
        },
        client3,
        Some(api3),
    )
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        loop {
            tick.tick().await;
            let guard = transitions.lock().await;
            if guard.iter().any(|(k, tid)| k == "PAY-55" && tid == "41") {
                break;
            }
        }
    })
    .await
    .expect("restarted Jira bridge must recover finished run mapping via all:true and emit Done transition");

    bridge3.stop().await;
    jira_task.abort();
    let _ = dispatcher;
    server.stop().await;
}

#[tokio::test]
async fn jira_bridge_delegated_note_and_decide_match_cli_canonical_event_log_and_gatelink_lands_on_web(
) {
    use yunta_domain::document::Part;
    use yunta_domain::id::OptionId;
    use yunta_protocol::methods::{
        DecisionNoteParams, DecisionResolveParams, DecisionResolveResult, RunRequest,
    };
    use yunta_protocol::views::{DecisionView, ExpectedRevision, RunView, WorkflowPlace};
    use yunta_testkit::parity::{assert_canonical_event_logs_match, until, CanonicalizeOptions};

    const GATED_PARITY_WF: &str = r#"version: 1
description: Jira bridge canonical parity workflow
defaults:
  on_failure: { "*": ask }
nodes:
  review:
    kind: gate
    ask: always
    options:
      - { id: approve, label: Approve }
      - { id: stop, label: Stop }
  apply:
    kind: command
    after: [review]
    run: ok
"#;

    let (_tmp_a, disp_a, srv_a, ep_a, _relay_a) = setup_jira_server().await;
    let (_tmp_b, disp_b, srv_b, ep_b, relay_b) = setup_jira_server().await;
    for disp in [&disp_a, &disp_b] {
        disp.engine()
            .workflows()
            .save(
                "jira-parity",
                &WorkflowPlace::Project,
                GATED_PARITY_WF,
                &ExpectedRevision::Absent,
            )
            .unwrap();
    }

    let cli_starter_tok_a = disp_a
        .tokens()
        .create(&TokenCreateParams {
            name: "oidc:alice@acme.test".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let cli_approver_tok_a = disp_a
        .tokens()
        .create(&TokenCreateParams {
            name: "oidc:bob@acme.test".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let admin_tok_b = disp_b
        .tokens()
        .create(&TokenCreateParams {
            name: "oidc:alice@acme.test".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let start_req = RunRequest {
        workspace: None,
        work_item: None,
        workflow: "jira-parity".into(),
        request: Some("Jira canonical parity".into()),
        inputs: BTreeMap::new(),
        gates: BTreeMap::new(),
        ask_always: false,
        base: None,
        with_changes: false,
        runners: BTreeMap::new(),
        models: Vec::new(),
        idempotency_key: Some("jira-canonical-1".into()),
        project: None,
    };

    // Run A: CLI start (alice) + note & resolve (bob, satisfying `no_self_approval`).
    let cli_starter_a =
        HttpClient::connect(&ep_a, &cli_starter_tok_a, "cli", "0.1.0", Surface::Cli)
            .await
            .unwrap();
    let run_a: RunView = cli_starter_a.call("run.start", &start_req).await.unwrap();
    let dec_a = run_a.decisions.iter().find(|d| d.open).unwrap().id.clone();
    let cli_a = HttpClient::connect(&ep_a, &cli_approver_tok_a, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    let _: DecisionView = cli_a
        .call(
            "decision.note",
            &DecisionNoteParams {
                run_id: run_a.id.clone(),
                decision_id: dec_a.clone(),
                part: Part::Plan,
                passage: None,
                text: "Looks good from Jira.".into(),
                delegated_actor: None,
            },
        )
        .await
        .unwrap();
    let _: DecisionResolveResult = cli_a
        .call(
            "decision.resolve",
            &DecisionResolveParams {
                run_id: run_a.id.clone(),
                decision_id: dec_a,
                option: OptionId::parse("approve").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                model: None,
                expected_revision: None,
                notes: Vec::new(),
                delegated_actor: None,
            },
        )
        .await
        .unwrap();

    // Run B: started under Surface::Bridge, then Jira bridge relays delegated `/yunta note` + `/yunta decide approve`
    // and generates an ADF comment whose deep GateLink lands cleanly on Web `/runs/:id/decisions/:decId?place=overview`.
    let starter_b = HttpClient::connect(
        &ep_b,
        &admin_tok_b,
        "jira-starter",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .unwrap();
    let run_b: RunView = starter_b.call("run.start", &start_req).await.unwrap();
    let dec_b = run_b.decisions.iter().find(|d| d.open).unwrap().id.clone();

    // Mint a real GateLink token for bob, format Jira ADF decision card, and verify HTTP 303 deep landing.
    let gate_tok = disp_b
        .tokens()
        .create(&TokenCreateParams {
            name: "oidc:bob@acme.test".into(),
            role: Role::Approver,
            project: None,
            purpose: TokenPurpose::GateLink,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let gate_url = format!(
        "http://{ep_b}/runs/{}/decisions/{}?t={gate_tok}&place=overview",
        run_b.id, dec_b
    );
    let dec_view_b: DecisionView = starter_b
        .call(
            "decision.get",
            &yunta_protocol::methods::DecisionGetParams {
                run_id: run_b.id.clone(),
                decision_id: dec_b.clone(),
                text: None,
                notes: Vec::new(),
            },
        )
        .await
        .unwrap();
    let jira_md = yunta_bridge_jira::format_jira_decision_markdown(&dec_view_b, Some(&gate_url));
    let adf_json = serde_json::to_string(&yunta_bridge_jira::markdown_to_adf(&jira_md)).unwrap();
    assert!(adf_json.contains(&gate_url));

    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let redeem = http.get(&gate_url).send().await.unwrap();
    assert_eq!(redeem.status().as_u16(), 303);
    assert_eq!(
        redeem
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok()),
        Some(format!("/runs/{}/decisions/{}?place=overview", run_b.id, dec_b).as_str()),
        "Jira GateLink must strip token and land on exact decision route + place"
    );

    let secret = "jira-parity-secret";
    let bridge_client =
        HttpClient::connect(&ep_b, &relay_b, "jira-bridge", "0.1.0", Surface::Bridge)
            .await
            .unwrap();
    let bridge = JiraBridgeServer::bind(
        JiraBridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            webhook_secret: secret.into(),
            default_workflow: "jira-parity".into(),
            poll_interval: std::time::Duration::from_secs(60),
            ..Default::default()
        },
        bridge_client,
        None,
    )
    .await
    .unwrap();
    let bridge_url = format!("http://{}", bridge.local_addr());

    let note_ev = JiraWebhookEvent {
        webhook_event_id: "ev-jira-parity-note".into(),
        issue_key: "PAR-1".into(),
        summary: "Jira canonical parity".into(),
        description_markdown: String::new(),
        issue_type: Some("Task".into()),
        labels: Vec::new(),
        status_name: None,
        actor_account_id: "acct-bob".into(),
        actor_account_type: "atlassian".into(),
        actor_groups: Vec::new(),
        reporter_account_type: Some("atlassian".into()),
        reporter_groups: Vec::new(),
        creator_account_type: None,
        creator_groups: Vec::new(),
        comment_body: Some("/yunta note plan Looks good from Jira.".into()),
        has_bridge_property: false,
        run_id: Some(run_b.id.clone()),
        decision_id: Some(dec_b.clone()),
        event_timestamp_ms: None,
    };
    let note_raw = serde_json::to_vec(&note_ev).unwrap();
    let note_sig = sign_jira_webhook(secret, &note_raw);
    let note_resp: serde_json::Value = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-hub-signature", note_sig)
        .body(note_raw)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(note_resp["relayed"], serde_json::json!("note"));

    let decide_ev = JiraWebhookEvent {
        webhook_event_id: "ev-jira-parity-decide".into(),
        comment_body: Some("/yunta decide approve".into()),
        ..note_ev
    };
    let decide_raw = serde_json::to_vec(&decide_ev).unwrap();
    let decide_sig = sign_jira_webhook(secret, &decide_raw);
    let decide_resp: serde_json::Value = http
        .post(format!("{bridge_url}/webhook"))
        .header("x-hub-signature", decide_sig)
        .body(decide_raw)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(decide_resp["relayed"], serde_json::json!("decide"));
    bridge.stop().await;
    let of_the_bridge = || disp_b.engine().get_run(&run_b.id).unwrap();
    until("the approved run finishing", || {
        of_the_bridge().status.is_final()
    })
    .await;

    let evs_a = disp_a.engine().events_for_run(&run_a.id).unwrap();
    let evs_b = disp_b.engine().events_for_run(&run_b.id).unwrap();
    let jira_noted = evs_b
        .iter()
        .find(|e| matches!(e.body, EventBody::DecisionNoted { .. }))
        .expect("Jira DecisionNoted");
    assert_eq!(jira_noted.actor.via, Surface::Bridge);
    assert_eq!(jira_noted.actor.id, "oidc:bob@acme.test");
    assert!(
        jira_noted.actor.relayed_by.is_some(),
        "delegated Jira `/yunta note` must record relayed_by"
    );
    let jira_resolved = evs_b
        .iter()
        .find(|e| matches!(e.body, EventBody::DecisionResolved { .. }))
        .expect("Jira DecisionResolved");
    assert_eq!(jira_resolved.actor.via, Surface::Bridge);
    assert_eq!(jira_resolved.actor.id, "oidc:bob@acme.test");
    assert!(
        jira_resolved.actor.relayed_by.is_some(),
        "delegated Jira resolve must record relayed_by"
    );

    assert_canonical_event_logs_match(
        "cli",
        &evs_a,
        Surface::Cli,
        "jira_bridge",
        &evs_b,
        Surface::Bridge,
        CanonicalizeOptions {
            normalize_timestamps: false,
            normalize_relayed_by: true,
        },
    );

    srv_a.stop().await;
    srv_b.stop().await;
}

/// How long a test waits for an answer, a comment or a run before it fails. Each comes in well
/// under a second, so only one that never comes reaches it on a loaded machine.
const WAIT_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

/// What `wait` gives, failing the test with `what` when it gives nothing within [`WAIT_BOUND`].
async fn within<T>(what: &str, wait: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(WAIT_BOUND, wait)
        .await
        .unwrap_or_else(|_| panic!("{what} did not happen within {WAIT_BOUND:?}"))
}

/// Waits until `run` is as `wanted` says.
async fn until(
    engine: &Engine,
    run: &RunId,
    what: &str,
    wanted: impl Fn(&yunta_protocol::views::RunView) -> bool,
) {
    yunta_testkit::parity::until(what, || wanted(&engine.get_run(run).unwrap())).await;
}

/// A run whose first step waits for an answer because its account is out of quota, and the bridge
/// of the issue it belongs to, `PAY-7`. From here on every session works only once a person
/// interrupts it. The provider of Claude Code lists Haiku 5.5 alone.
struct RunInJira {
    _tmp: TempDir,
    engine: Arc<Engine>,
    run: RunId,
    server: RemoteServer,
    bridge: JiraBridgeServer,
}

impl RunInJira {
    const SECRET: &'static str = "jira-run-secret";

    const WORKFLOW: &'static str = r#"version: 1
description: Plan and its gate
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    prompt: Draft implementation plan.
    outputs: { tasks: tasks }
  approve:
    kind: gate
    after: [plan]
    shows: [nodes.plan.tasks]
    ask: always
    options:
      - { id: approve, label: Approve }
"#;

    /// The bridge posts its comments to the route `comments`.
    async fn with(comments: axum::routing::MethodRouter) -> Self {
        use yunta_domain::config::{HostConfig, KnownCli};
        use yunta_domain::event::{Actor, RunStatus};
        use yunta_domain::id::ProviderId;
        use yunta_domain::model::{models, ListedModel, ProviderModels};
        use yunta_protocol::methods::RunRequest;
        use yunta_protocol::views::{ExpectedRevision, WorkflowPlace};
        use yunta_testkit::agent_double::{
            ProtocolTestMode, ProtocolTestProvider, TestProviderTrace,
        };

        let (tmp, dispatcher, server, endpoint, relay) = setup_jira_server().await;
        let engine = Arc::clone(dispatcher.engine());
        let from_here_on = |mode| {
            engine.set_provider_factory(ProtocolTestProvider::factory(
                mode,
                TestProviderTrace::new(),
            ));
        };
        from_here_on(ProtocolTestMode::AlwaysQuotaExhausted);
        let haiku = ListedModel {
            id: "claude-haiku-5-5".into(),
            ..ListedModel::default()
        };
        let claude = ProviderModels {
            cli: Some(KnownCli::Claude),
            default_model: None,
            models: models(Some(KnownCli::Claude), vec![haiku]),
        };
        let provider = ProviderId::parse("claude").unwrap();
        engine.record_models(&HostConfig::default(), &provider, claude);
        engine
            .workflows()
            .save(
                "plan",
                &WorkflowPlace::Project,
                Self::WORKFLOW,
                &ExpectedRevision::Absent,
            )
            .unwrap();
        let request = RunRequest {
            workflow: "plan".into(),
            ..RunRequest::default()
        };
        let alice = Actor::person("oidc:alice@acme.test", Surface::Cli);
        let run = engine.start_run(&request, alice).await.unwrap();
        assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
        from_here_on(ProtocolTestMode::WaitForSteerOrInterrupt);

        let jira = axum::Router::new().route("/rest/api/3/issue/{key}/comment", comments);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let jira_at = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, jira).await });
        let api = JiraApiClient::new(
            JiraApiConfig {
                base_url: jira_at,
                email: None,
                api_token: "jira-token".into(),
            },
            &yunta_client::http::ClientCaBundle::default(),
        );
        let relay = HttpClient::connect(&endpoint, &relay, "jira", "0.1.0", Surface::Bridge);
        let bridge = JiraBridgeServer::bind(
            JiraBridgeConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                webhook_secret: Self::SECRET.into(),
                poll_interval: std::time::Duration::from_secs(60),
                ..Default::default()
            },
            relay.await.unwrap(),
            Some(api.unwrap()),
        )
        .await
        .unwrap();
        Self {
            _tmp: tmp,
            engine,
            run: run.id,
            server,
            bridge,
        }
    }

    /// The status the bridge answers Jira with once the person comments `text` on the issue. The
    /// same `event` is the same delivery.
    async fn comments(&self, event: &str, text: &str) -> u16 {
        self.comments_as("acct-bob", event, text).await
    }

    /// As [`Self::comments`], from the Jira account `person`. The bridge knows only `acct-bob`.
    async fn comments_as(&self, person: &str, event: &str, text: &str) -> u16 {
        let event = JiraWebhookEvent {
            webhook_event_id: event.into(),
            issue_key: "PAY-7".into(),
            summary: "Add feature".into(),
            description_markdown: String::new(),
            issue_type: None,
            labels: Vec::new(),
            status_name: None,
            actor_account_id: person.into(),
            actor_account_type: "atlassian".into(),
            actor_groups: Vec::new(),
            reporter_account_type: None,
            reporter_groups: Vec::new(),
            creator_account_type: None,
            creator_groups: Vec::new(),
            comment_body: Some(text.into()),
            has_bridge_property: false,
            run_id: Some(self.run.clone()),
            decision_id: None,
            event_timestamp_ms: None,
        };
        let body = serde_json::to_vec(&event).unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let sent = http
            .post(format!("http://{}/webhook", self.bridge.local_addr()))
            .header("x-hub-signature", sign_jira_webhook(Self::SECRET, &body))
            .body(body)
            .send();
        let answer = within("the bridge answering", sent).await.unwrap();
        answer.status().as_u16()
    }

    /// The comment that tells `lines` as the answer to the command of `event`, each line as code,
    /// with the mark that keeps the bridge from reading its own comment.
    fn comment(&self, event: &str, lines: &[&str]) -> serde_json::Value {
        let items = lines.iter().map(|line| {
            let line = serde_json::json!({
                "type": "text",
                "text": line,
                "marks": [{ "type": "code" }],
            });
            serde_json::json!({
                "type": "listItem",
                "content": [{ "type": "paragraph", "content": [line] }],
            })
        });
        let items: Vec<_> = items.collect();
        serde_json::json!({
            "body": {
                "version": 1,
                "type": "doc",
                "content": [{ "type": "bulletList", "content": items }],
            },
            "properties": [{
                "key": JIRA_BRIDGE_PROPERTY_KEY,
                "value": {
                    "origin": "bridge-jira",
                    "webhook_event_id": event,
                },
            }],
        })
    }

    /// Waits until a session works on the run's step, which it does until a person interrupts it.
    async fn works(&self) {
        until(&self.engine, &self.run, "a session working", |run| {
            run.sessions.iter().any(|session| session.active)
        })
        .await;
    }

    async fn stop(self) {
        self.bridge.stop().await;
        self.server.stop().await;
    }
}

/// Whether `comment` tells an event of the run, which the bridge posts by itself.
fn tells_an_event(comment: &serde_json::Value) -> bool {
    comment["properties"][0]["value"]["event_position"].is_u64()
}

/// A person who gives a command in a comment reads on the same issue, in one comment, what the
/// engine applied and what it warns about. A command that applies nothing leaves no comment, and
/// neither does the same delivery again. No answer waits for the run: its step works the whole
/// time, until a person interrupts it.
///
/// Reached by: `crates/client/src/bridge.rs`, `crates/bridge-jira/src/lib.rs`, `crates/bridge-jira/src/api.rs`, `crates/render/src/plan.rs`
#[tokio::test]
async fn a_command_in_jira_leaves_one_comment_with_what_it_applied() {
    use yunta_domain::event::RunStatus;

    let (sent, mut said) = tokio::sync::mpsc::unbounded_channel();
    let jira = RunInJira::with(axum::routing::post(
        move |axum::extract::Path(issue): axum::extract::Path<String>,
              axum::Json(comment): axum::Json<serde_json::Value>| async move {
            if !tells_an_event(&comment) {
                sent.send((issue, comment)).unwrap();
            }
            axum::http::StatusCode::CREATED
        },
    ))
    .await;
    let on_the_issue = |comment| Some(("PAY-7".to_owned(), comment));

    let retry = "/yunta decide retry --model claude/claude-haiku-9-9";
    assert_eq!(jira.comments("ev-retry", retry).await, 200);
    let comment = jira.comment(
        "ev-retry",
        &[
            "Goes on with Haiku 9.9",
            "warning: Claude Code does not list 'claude-haiku-9-9'. Yunta passes it as you wrote \
             it.",
        ],
    );
    assert_eq!(
        within("Jira getting what the retry applied", said.recv()).await,
        on_the_issue(comment)
    );
    jira.works().await;
    assert_eq!(jira.comments("ev-retry", retry).await, 409);

    assert_eq!(jira.comments("ev-stop", "/yunta stop").await, 200);
    let resume = "/yunta resume --model claude/claude-haiku-9-9";
    assert_eq!(jira.comments("ev-resume", resume).await, 200);
    let comment = jira.comment(
        "ev-resume",
        &[
            "Goes on with Haiku 9.9",
            "warning: Claude Code does not list 'claude-haiku-9-9'. Yunta passes it as you wrote \
             it.",
        ],
    );
    assert_eq!(
        within("Jira getting what the resume applied", said.recv()).await,
        on_the_issue(comment)
    );
    jira.works().await;
    assert_eq!(jira.comments("ev-resume", resume).await, 409);

    let goes_on = "/yunta say --interrupt go on";
    assert_eq!(jira.comments("ev-say", goes_on).await, 200);
    until(
        &jira.engine,
        &jira.run,
        "the run asking at its gate",
        |run| run.status == RunStatus::Waiting,
    )
    .await;
    let note = "/yunta note plan Tighter scope.";
    assert_eq!(jira.comments("ev-note", note).await, 200);
    let grant = "/yunta grant 5 --cap visits";
    assert_eq!(jira.comments("ev-grant", grant).await, 200);
    let comment = jira.comment("ev-grant", &["Granted the run 5 more visits"]);
    assert_eq!(
        within("Jira getting what the grant applied", said.recv()).await,
        on_the_issue(comment)
    );
    assert!(said.try_recv().is_err(), "nothing else is said");
    jira.stop().await;
}

/// A person whose command is refused reads why on the same issue, in one comment that names the
/// command: one nobody can read, a model that is not there or that the organization forbids, a
/// step that is not there. The words are the ones the shell prints, and the delivery counts as
/// handled, so Jira does not send it again. The run keeps its log, and the same delivery again
/// says nothing and runs nothing, even when the command would be taken by then. A person the
/// bridge does not know is told nothing.
///
/// Reached by: `crates/client/src/bridge.rs`, `crates/bridge-jira/src/lib.rs`, `crates/bridge-jira/src/api.rs`, `crates/render/src/plan.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_command_refused_in_jira_is_answered_there_once() {
    let (sent, mut said) = tokio::sync::mpsc::unbounded_channel();
    let jira = RunInJira::with(axum::routing::post(
        move |axum::extract::Path(issue): axum::extract::Path<String>,
              axum::Json(comment): axum::Json<serde_json::Value>| async move {
            if !tells_an_event(&comment) {
                sent.send((issue, comment)).unwrap();
            }
            axum::http::StatusCode::CREATED
        },
    ))
    .await;
    let on_the_issue = |comment| Some(("PAY-7".to_owned(), comment));
    let log = || jira.engine.events_for_run(&jira.run).unwrap().len();
    // The organization allows one model from here on.
    jira.engine
        .set_active_policy(Some(yunta_domain::policy::OrgPolicy {
            trusted_identity_mapping: true,
            models_allow: vec!["haiku".into()],
            ..Default::default()
        }));
    let before = log();

    let early = "/yunta resume --model claude/claude-haiku-5-5";
    let no_node = format!(
        "fix: run '{}' has no node 'nowhere'; name a node of its workflow",
        jira.run
    );
    let refused = [
        (
            "ev-typo",
            "/yunta stopp",
            vec![
                "invalid [invalid_bridge_command]: /yunta stopp",
                "fix: error: unrecognized subcommand 'stopp'",
                "tip: a similar subcommand exists: 'stop'",
                "Usage: /yunta [OPTIONS] <COMMAND>",
            ],
        ),
        (
            "ev-model",
            "/yunta decide retry --model acme/haiku",
            vec![
                "invalid [unknown_provider]: /yunta decide retry --model acme/haiku",
                "fix: There is no provider 'acme'. Use one of: claude, codex, antigravity.",
            ],
        ),
        (
            "ev-policy",
            "/yunta decide retry --model claude/claude-opus-5-6",
            vec![
                "refused [policy_model_denied]: /yunta decide retry --model claude/claude-opus-5-6",
                "fix: model 'claude-opus-5-6' is not allowed by organization policy (allowed: \
                 haiku)",
            ],
        ),
        (
            "ev-step",
            "/yunta grant 5 --cap visits --node nowhere",
            vec![
                "invalid [unknown_node]: /yunta grant 5 --cap visits --node nowhere",
                &no_node,
            ],
        ),
        (
            "ev-early",
            early,
            vec![
                "invalid [failure_waits]: /yunta resume --model claude/claude-haiku-5-5",
                "fix: plan failed and waits for an answer. Answer it with retry and the model.",
            ],
        ),
    ];
    for (delivery, command, lines) in refused {
        assert_eq!(jira.comments(delivery, command).await, 200, "{command}");
        let comment = jira.comment(delivery, &lines);
        assert_eq!(
            within("Jira getting why a command is refused", said.recv()).await,
            on_the_issue(comment)
        );
        assert_eq!(jira.comments(delivery, command).await, 409, "{command}");
    }
    let stranger = "acct-stranger";
    let typo = jira.comments_as(stranger, "ev-stranger-1", "/yunta stopp");
    assert_eq!(typo.await, 400);
    let stop = jira.comments_as(stranger, "ev-stranger-2", "/yunta stop");
    assert_eq!(stop.await, 403);
    assert_eq!(log(), before, "a refused command changes nothing");

    let retry = "/yunta decide retry --model claude/claude-haiku-5-5";
    assert_eq!(jira.comments("ev-retry", retry).await, 200);
    let comment = jira.comment("ev-retry", &["Goes on with Haiku 5.5"]);
    assert_eq!(
        within("Jira getting what the retry applied", said.recv()).await,
        on_the_issue(comment),
        "nothing was said of a delivery sent again, or to a person the bridge does not know"
    );
    jira.works().await;
    assert_eq!(jira.comments("ev-stop", "/yunta stop").await, 200);
    let stopped = log();
    assert_eq!(jira.comments("ev-early", early).await, 409);
    assert_eq!(log(), stopped, "a refused command does not run later");
    assert!(said.try_recv().is_err(), "nothing else is said");
    jira.stop().await;
}

/// Jira that is slow to take the comment on what a command applied, and then refuses it, changes
/// nothing: the bridge answers the delivery at once, and the same delivery again neither runs the
/// command nor comments a second time. The same holds for a command that is refused.
///
/// Reached by: `crates/bridge-jira/src/lib.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_comment_jira_refuses_changes_nothing_of_its_command() {
    let (sent, mut tried) = tokio::sync::mpsc::unbounded_channel();
    let refuses = Arc::new(tokio::sync::Notify::new());
    let refused = Arc::clone(&refuses);
    let jira = RunInJira::with(axum::routing::post(
        move |axum::Json(comment): axum::Json<serde_json::Value>| async move {
            if !tells_an_event(&comment) {
                sent.send(comment).unwrap();
                refused.notified().await;
            }
            axum::http::StatusCode::FORBIDDEN
        },
    ))
    .await;

    let grant = "/yunta grant 5 --cap visits";
    assert_eq!(jira.comments("ev-grant", grant).await, 200);
    let said = within("the bridge saying what the grant applied", tried.recv()).await;
    let comment = jira.comment("ev-grant", &["Granted the run 5 more visits"]);
    assert_eq!(said, Some(comment));
    assert_eq!(jira.comments("ev-grant", grant).await, 409);
    refuses.notify_one();
    assert_eq!(jira.comments("ev-grant", grant).await, 409);
    let events = jira.engine.events_for_run(&jira.run).unwrap();
    let granted = events
        .iter()
        .filter(|event| matches!(event.body, EventBody::GrantRecorded { .. }));
    assert_eq!(granted.count(), 1);

    let another = "/yunta grant 7 --cap visits";
    assert_eq!(jira.comments("ev-again", another).await, 200);
    let said = within(
        "the bridge saying what the second grant applied",
        tried.recv(),
    )
    .await;
    let comment = jira.comment("ev-again", &["Granted the run 7 more visits"]);
    assert_eq!(said, Some(comment));

    let refused = "/yunta grant 5 --cap bananas";
    let log = jira.engine.events_for_run(&jira.run).unwrap().len();
    assert_eq!(jira.comments("ev-refused", refused).await, 200);
    let said = within("the bridge saying why the grant is refused", tried.recv()).await;
    let lines = [
        "invalid [invalid_cap]: /yunta grant 5 --cap bananas",
        "fix: unknown cap 'bananas'; expected one of tokens, session_tokens, wall_time, visits, \
         memory, processes, disk",
    ];
    assert_eq!(said, Some(jira.comment("ev-refused", &lines)));
    assert_eq!(jira.comments("ev-refused", refused).await, 409);
    refuses.notify_waiters();
    assert_eq!(jira.comments("ev-refused", refused).await, 409);
    let after = jira.engine.events_for_run(&jira.run).unwrap().len();
    assert_eq!(after, log, "a refused command changes nothing");
    assert!(tried.try_recv().is_err(), "nothing else is said");
    jira.stop().await;
}
