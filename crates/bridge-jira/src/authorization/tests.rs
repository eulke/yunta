//! Loopback providers confirm the identity and credentials used for each request.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use axum::http::HeaderMap;
use yunta_protocol::error::ErrorCode;

use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use tokio::net::TcpListener;

use super::*;

tokio::task_local! { static FIXTURE: String; }

pub(super) fn api(_variable: &str, default: &str) -> Result<String, ProtocolError> {
    FIXTURE.with(|base| {
        yunta_bridge::managed::provider_origin(base, default)
            .map_err(|_| yunta_bridge::managed::exchange::unavailable())
    })
}

fn client() -> Client {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

async fn serve(routes: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    base
}

fn form_fields(body: &str) -> Fields {
    url::form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect()
}

fn jira_fields(site: &str) -> Fields {
    [
        ("JIRA_CLIENT_ID".into(), "client".into()),
        ("JIRA_CLIENT_SECRET".into(), "client-secret".into()),
        (
            "JIRA_CLOUD_ID".into(),
            "6afa240e-f601-4ec7-ac03-b61915568ea3".into(),
        ),
        ("YUNTA_JIRA_URL".into(), site.into()),
        ("YUNTA_JIRA_WEBHOOK_SECRET".into(), "hook-secret".into()),
    ]
    .into()
}

/// Reached by: `crates/bridge/src/managed/exchange.rs`, `crates/protocol/src/connectors/exchange.rs`
#[tokio::test]
async fn jira_confirms_the_site_and_renews_with_service_credentials() {
    let routes = Router::new()
        .route(
            "/oauth/token",
            post(|body: String| async move {
                let form = form_fields(&body);
                assert_eq!(form["client_id"], "client");
                assert_eq!(form["client_secret"], "client-secret");
                assert_eq!(form["grant_type"], "client_credentials");
                assert_eq!(form.len(), 3);
                Json(
                    json!({"access_token":"access-token","expires_in":3600,"token_type":"Bearer",
                "scope":"read:jira-work write:jira-work read:jira-user"}),
                )
            }),
        )
        .route(
            "/ex/jira/6afa240e-f601-4ec7-ac03-b61915568ea3/rest/api/3/serverInfo",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer access-token");
                Json(json!({"baseUrl":"https://acme.atlassian.net"}))
            }),
        );
    FIXTURE
        .scope(serve(routes).await, async {
            let http = client();
            let grant = issue(&http, jira_fields("https://ACME.atlassian.net/"), 10)
                .await
                .unwrap();
            assert_eq!(grant.identity, "6afa240e-f601-4ec7-ac03-b61915568ea3");
            assert_eq!(grant.expires_at_ms, 3_600_010);
            assert_eq!(
                grant.runtime["YUNTA_JIRA_URL"],
                "https://acme.atlassian.net"
            );
            assert_eq!(grant.runtime["YUNTA_JIRA_API_TOKEN"], "access-token");
            assert!(!grant.runtime.contains_key("JIRA_CLIENT_SECRET"));
            let renewed = issue(&http, grant.fields.clone(), 800).await.unwrap();
            assert_eq!(renewed.expires_at_ms, 3_600_800);
            assert!(grant.same_account(&renewed));
            for address in [
                "https://other.atlassian.net",
                "https://acme.atlassian.net/path/..",
                "https://acme.atlassian.net@other.test",
                "http://acme.atlassian.net",
            ] {
                assert!(issue(&http, jira_fields(address), 0).await.is_err());
            }
            let mut fields = jira_fields("https://acme.atlassian.net");
            fields.insert("JIRA_CLOUD_ID".into(), "../site".into());
            let error = issue(&http, fields, 0).await.err().unwrap();
            assert_eq!(error.code, ErrorCode::Invalid);
        })
        .await;
}
