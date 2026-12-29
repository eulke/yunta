//! The managed Jira program accepts only a Jira Cloud tenant and keeps it in every project.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::process::{Output, Stdio};
use std::time::Duration;

use axum::extract::Query;
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt as _;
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
    let input = json!({
        "YUNTA_JIRA_URL":site,
        "YUNTA_JIRA_EMAIL":"robot@acme.test",
        "YUNTA_JIRA_API_TOKEN":"token-value",
        "YUNTA_JIRA_WEBHOOK_SECRET":"secret-value",
    });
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
