//! The managed Jira program accepts only a Jira Cloud tenant and keeps it in every project.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::process::{Output, Stdio};
use std::time::Duration;

use axum::extract::Query;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::time::timeout;

async fn serve(routes: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    api
}

async fn probe(api: &str, site: &str) -> Output {
    probe_with(
        api,
        json!({
            "YUNTA_JIRA_URL":site,
            "YUNTA_JIRA_EMAIL":"robot@acme.test",
            "YUNTA_JIRA_API_TOKEN":"token-value",
            "YUNTA_JIRA_WEBHOOK_SECRET":"secret-value",
        }),
    )
    .await
}

async fn probe_with(api: &str, input: Value) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_yunta-bridge-jira"))
        .env_clear()
        .env("YUNTA_CONNECTOR_MODE", "discover")
        .env("YUNTA_JIRA_API_URL", api)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    pipe.write_all(format!("{input}\n").as_bytes())
        .await
        .unwrap();
    timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .unwrap()
        .unwrap()
}

/// A project key is local to a site. Never let the nextPage URL choose the recipient of the token.
///
/// Reached by: `crates/bridge/src/managed.rs`, `crates/bridge-jira/src/main.rs`, `crates/bridge-jira/src/discover.rs`
#[tokio::test]
async fn discovery_pins_the_site_and_reads_every_project() {
    let auth = "Basic cm9ib3RAYWNtZS50ZXN0OnRva2VuLXZhbHVl";
    let routes = Router::new()
        .route("/rest/api/3/myself", get(move |headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], auth);
            Json(json!({"accountId":"account-10","displayName":"Yunta Bot","emailAddress":"robot@acme.test"}))
        }))
        .route("/rest/api/3/project/search", get(move |headers: HeaderMap, Query(query): Query<BTreeMap<String,String>>| async move {
            assert_eq!(headers["authorization"], auth);
            if query["startAt"] == "0" {
                Json(json!({"isLast":false,"startAt":0,"nextPage":"http://127.0.0.1:1/",
                    "values":[{"key":"APP","name":"Mobile app"}]}))
            } else {
                assert_eq!(query["startAt"], "1");
                Json(json!({"isLast":true,"startAt":1,"values":[{"key":"PAY","name":"Payments"}]}))
            }
        }));
    let api = serve(routes).await;
    let output = probe(&api, "https://ACME.atlassian.net/").await;
    assert!(output.status.success(), "{output:?}");
    let found: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        found,
        json!({"account":"account-10","account_label":"acme.atlassian.net (Yunta Bot)","sources":[
            {"id":"acme.atlassian.net/APP","title":"Mobile app (APP)","facts":{"site":"acme.atlassian.net","project":"APP"}},
            {"id":"acme.atlassian.net/PAY","title":"Payments (PAY)","facts":{"site":"acme.atlassian.net","project":"PAY"}}
        ]})
    );

    for site in [
        "http://acme.atlassian.net",
        "https://acme.atlassian.net:8443",
        "https://acme.atlassian.net/path/..",
        "https://wrong.test@acme.atlassian.net",
        "https://acme.atlassian.net.other.test",
        "https://one.two.atlassian.net",
        "https://acme.atlassian.net/?token-value",
        "https://127.0.0.1",
    ] {
        let output = probe(&api, site).await;
        assert!(!output.status.success(), "{site}");
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("token-value"));
    }
}

/// The hostname identifies the site even when Jira omits the name or uses an email address.
///
/// Reached by: `crates/bridge/src/managed.rs`, `crates/bridge-jira/src/discover.rs`
#[tokio::test]
async fn discovery_falls_back_to_the_site_without_a_display_name() {
    for user in [
        json!({"accountId":"account-10"}),
        json!({"accountId":"account-10","displayName":"robot@acme.test"}),
    ] {
        let routes = Router::new()
            .route("/rest/api/3/myself", get(move || async move { Json(user) }))
            .route(
                "/rest/api/3/project/search",
                get(|| async { Json(json!({"isLast":true,"values":[]})) }),
            );
        let api = serve(routes).await;
        let output = probe(&api, "https://acme.atlassian.net").await;
        assert!(output.status.success(), "{output:?}");
        let found: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            found,
            json!({"account":"account-10","account_label":"acme.atlassian.net","sources":[]})
        );
    }
}

const CLOUD_ID: &str = "6afa240e-f601-4ec7-ac03-b61915568ea3";

fn service() -> Value {
    json!({
        "YUNTA_JIRA_URL":"https://acme.atlassian.net",
        "JIRA_CLOUD_ID":CLOUD_ID,
        "YUNTA_JIRA_API_TOKEN":"token-value",
        "YUNTA_JIRA_WEBHOOK_SECRET":"secret-value",
    })
}

/// Service tokens only reach the configured gateway. Discovery needs no linked projects.
///
/// Reached by: `crates/bridge/src/managed.rs`, `crates/bridge-jira/src/discover.rs`
#[tokio::test]
async fn service_credentials_discover_only_the_selected_cloud_site() {
    let root = format!("/ex/jira/{CLOUD_ID}/rest/api/3");
    let api = serve(
        Router::new()
            .route(
                &format!("{root}/myself"),
                get(|headers: HeaderMap| async move {
                    assert_eq!(headers["authorization"], "Bearer token-value");
                    Json(json!({"accountId":"account-10","displayName":"Yunta Bot"}))
                }),
            )
            .route(
                &format!("{root}/project/search"),
                get(|headers: HeaderMap| async move {
                    assert_eq!(headers["authorization"], "Bearer token-value");
                    Json(json!({"isLast":true,"values":[{"key":"PAY","name":"Payments"}]}))
                }),
            ),
    )
    .await;
    let result = probe_with(&api, service()).await;
    assert!(result.status.success(), "{result:?}");
    let found: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(found["sources"][0]["id"], "acme.atlassian.net/PAY");
    assert_eq!(found["account"], "account-10");
    for (key, value) in [
        ("YUNTA_JIRA_EMAIL", "another@example.invalid"),
        ("JIRA_CLOUD_ID", "../acme"),
    ] {
        let mut invalid = service();
        invalid[key] = json!(value);
        let result = probe_with(&api, invalid).await;
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
    }
}

/// A signed event from a different site or an unlinked project cannot claim the delivery.
/// The reply to an allowed command uses the service account and the site's gateway.
///
/// Reached by: `crates/bridge-jira/src/discover.rs`, `crates/bridge-jira/src/event.rs`, `crates/bridge-jira/src/webhook.rs`, `crates/bridge-jira/src/api.rs`
#[tokio::test]
async fn a_service_listener_checks_the_signed_site_and_project_before_replying() {
    let comment = format!("/ex/jira/{CLOUD_ID}/rest/api/3/issue/PAY-1/comment");
    let (sent, mut received) = tokio::sync::mpsc::channel(1);
    let relay = post(
        |headers: HeaderMap, Json(request): Json<Value>| async move {
            assert_eq!(headers["authorization"], "Bearer relay");
            let result = match request["method"].as_str().unwrap() {
                "initialize" => json!({
                    "protocol_version": yunta_protocol::methods::PROTOCOL_VERSION,
                    "server_version":"0","capabilities":[],"actor_id":"yc-one","role":"bridge_relay"
                }),
                "bridge.register" => json!({"name":"yc-one","title":"Jira","version":"1"}),
                "events.since" => json!({"events":[], "next_cursor":0}),
                "events.ack" | "delivery.claim" => json!({"ok":true}),
                _ => Value::Null,
            };
            Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
        },
    );
    let reply = post(
        move |headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["authorization"], "Bearer token-value");
            sent.send(body).await.unwrap();
            Json(json!({"id":"100"}))
        },
    );
    let api = serve(Router::new().route("/rpc", relay).route(&comment, reply)).await;
    let data = tempfile::tempdir().unwrap();
    let address = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_yunta-bridge-jira"))
        .env_clear()
        .env("YUNTA_CONNECTOR_MODE", "run")
        .env("YUNTA_JIRA_API_URL", &api)
        .env("YUNTA_JIRA_PROJECTS", r#"["PAY"]"#)
        .env("YUNTA_SERVER", &api)
        .env("YUNTA_DATA_DIR", data.path())
        .env("YUNTA_CONNECTOR_ACCOUNT", "account-10")
        .args(["--listen", &address.to_string(), "--reader", "managed-pay"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = service();
    input["YUNTA_TOKEN"] = json!("relay");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(format!("{input}\n").as_bytes())
        .await
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    assert_eq!(
        timeout(Duration::from_secs(15), output.next_line())
            .await
            .unwrap()
            .unwrap()
            .as_deref(),
        Some("ready")
    );
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let send = async |site: &str, project: &str, key: &str| {
        let body = json!({
            "issue":{"self":format!("https://{site}/rest/api/2/issue/10001"),"key":key,"fields":{"project":{"key":project}}},
            "comment":{"id":"7","body":"/yunta status","author":{"accountId":"user"}},
        }).to_string();
        let signature = yunta_bridge::webhook::hmac_sha256_hex("secret-value", body.as_bytes());
        client
            .post(format!("http://{address}/jira/webhook"))
            .header("x-hub-signature", format!("sha256={signature}"))
            .body(body)
            .send()
            .await
            .unwrap()
    };
    for (site, project, key) in [
        ("other.atlassian.net", "PAY", "PAY-1"),
        ("acme.atlassian.net", "OPS", "OPS-1"),
        ("acme.atlassian.net", "OPS", "PAY-1"),
    ] {
        assert_eq!(send(site, project, key).await.status(), 403);
    }
    let verified = data.path().join("signed-delivery");
    assert!(!verified.exists());
    assert_eq!(
        send("acme.atlassian.net", "PAY", "PAY-1").await.status(),
        200
    );
    let body = timeout(Duration::from_secs(10), received.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        body["properties"][0]["value"]["webhook_event_id"],
        "jira-comment-7"
    );
    assert!(verified.exists());
}
