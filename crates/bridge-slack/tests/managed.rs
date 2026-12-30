//! The bot account and workspace come from Slack, never from the channel name.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::process::{Output, Stdio};
use std::time::Duration;

use axum::extract::Query;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::time::timeout;

async fn probe(routes: Router) -> Output {
    probe_with(routes, json!({})).await
}

async fn probe_with(routes: Router, mut input: Value) -> Output {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}/api", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let mut child = Command::new(env!("CARGO_BIN_EXE_yunta-bridge-slack"))
        .env_clear()
        .env("YUNTA_CONNECTOR_MODE", "discover")
        .env("YUNTA_SLACK_API_URL", api)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    input["YUNTA_SLACK_BOT_TOKEN"] = json!("xoxb-token-value");
    input["YUNTA_SLACK_SIGNING_SECRET"] = json!("secret-value");
    let mut pipe = child.stdin.take().unwrap();
    pipe.write_all(format!("{input}\n").as_bytes())
        .await
        .unwrap();
    timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .unwrap()
        .unwrap()
}

/// Slack can filter a page down to no channels and still give a cursor for the next page.
///
/// Reached by: `crates/bridge/src/managed.rs`, `crates/bridge-slack/src/main.rs`, `crates/bridge-slack/src/discover.rs`
#[tokio::test]
async fn discovery_scopes_channels_to_the_bot_workspace_and_follows_cursors() {
    let routes = Router::new()
        .route("/api/auth.test", post(|headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer xoxb-token-value");
            Json(json!({"ok":true,"team_id":"T1","team":"Acme","user_id":"U2","user":"yunta","bot_id":"B3"}))
        }))
        .route("/api/conversations.list", get(|headers: HeaderMap, Query(query): Query<BTreeMap<String,String>>| async move {
            assert_eq!(headers["authorization"], "Bearer xoxb-token-value");
            assert_eq!(query["types"], "public_channel,private_channel");
            assert_eq!(query["exclude_archived"], "true");
            if let Some(cursor) = query.get("cursor") {
                assert_eq!(cursor, "after+C1==");
                Json(json!({"ok":true,"channels":[{"id":"C2","name":"payments"}],"response_metadata":{"next_cursor":""}}))
            } else {
                Json(json!({"ok":true,"channels":[],"response_metadata":{"next_cursor":"after+C1=="}}))
            }
        }));
    let result = probe(routes).await;
    assert!(result.status.success(), "{result:?}");
    let found: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(
        found,
        json!({"account":"U2","account_label":"Acme (yunta)","sources":[
            {"id":"T1/C2","title":"#payments","facts":{"channel":"T1/C2"}}
        ]})
    );
}

/// Workspace and bot names are optional. An email address stays out of the label.
///
/// Reached by: `crates/bridge/src/managed.rs`, `crates/bridge-slack/src/discover.rs`
#[tokio::test]
async fn discovery_keeps_the_bot_id_without_display_names() {
    for (mut auth, label) in [
        (json!({}), None),
        (json!({"team":" Acme "}), Some("Acme")),
        (json!({"team":"Acme","user":"bot@acme.test"}), Some("Acme")),
        (json!({"team":" ","user":"yunta"}), None),
    ] {
        auth["ok"] = json!(true);
        auth["team_id"] = json!("T1");
        auth["user_id"] = json!("U2");
        auth["bot_id"] = json!("B3");
        let routes = Router::new()
            .route("/api/auth.test", post(move || async move { Json(auth) }))
            .route(
                "/api/conversations.list",
                get(|| async { Json(json!({"ok":true,"channels":[]})) }),
            );
        let result = probe(routes).await;
        assert!(result.status.success(), "{result:?}");
        let found: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(found["account"], "U2");
        assert_eq!(found.get("account_label"), label.map(Value::from).as_ref());
    }
}

/// Slack also reports authentication and permission failures in HTTP success responses.
#[tokio::test]
async fn refused_permissions_leave_no_catalog_or_diagnostic_payload() {
    let routes = Router::new()
        .route("/api/auth.test", post(|| async {Json(json!({"ok":true,"team_id":"T1","user_id":"U2","bot_id":"B3"}))}))
        .route("/api/conversations.list", get(|| async {Json(json!({"ok":false,"channels":[],"error":"missing_scope","details":"secret-value"}))}));
    let result = probe(routes).await;
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    let text = String::from_utf8_lossy(&result.stderr);
    assert!(!text.contains("token-value") && !text.contains("secret-value"));
}

/// A foreign or incomplete OAuth identity never returns the workspace's channels.
///
/// Reached by: `crates/bridge-slack/src/discover.rs`
#[tokio::test]
async fn oauth_discovery_requires_the_granted_workspace_and_bot() {
    let routes = Router::new()
        .route(
            "/api/auth.test",
            post(|| async { Json(json!({"ok":true,"bot_id":"B1","user_id":"U1","team_id":"T1"})) }),
        )
        .route(
            "/api/conversations.list",
            get(|| async { Json(json!({"ok":true,"channels":[{"id":"C1","name":"private"}]})) }),
        );
    let mut grant = json!({"SLACK_APP_ID":"A1","SLACK_TEAM_ID":"T1","SLACK_BOT_USER_ID":"U1"});
    let success = probe_with(routes.clone(), grant.clone()).await;
    assert!(success.status.success(), "{success:?}");
    for (key, wrong) in [("SLACK_TEAM_ID", "T2"), ("SLACK_BOT_USER_ID", "U2")] {
        let mut changed = grant.clone();
        changed[key] = json!(wrong);
        let result = probe_with(routes.clone(), changed).await;
        assert!(!result.status.success() && result.stdout.is_empty());
    }
    grant.as_object_mut().unwrap().remove("SLACK_APP_ID");
    assert!(!probe_with(routes, grant).await.status.success());
}
