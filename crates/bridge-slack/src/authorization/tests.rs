//! Loopback providers confirm the identity and credentials used for each request.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use axum::http::HeaderMap;
use yunta_protocol::error::ErrorCode;

use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::net::TcpListener;

use super::*;
use reqwest::StatusCode;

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

fn slack_fields() -> Fields {
    [
        ("SLACK_CLIENT_ID".into(), "client".into()),
        ("SLACK_CLIENT_SECRET".into(), "client-secret".into()),
        ("YUNTA_SLACK_SIGNING_SECRET".into(), "signing-secret".into()),
        ("OAUTH_CODE".into(), "one-use-code".into()),
        (
            "OAUTH_REDIRECT_URI".into(),
            "https://local.invalid/callback".into(),
        ),
    ]
    .into()
}

fn slack_access(n: usize) -> Value {
    json!({
        "ok":true, "token_type":"bot","access_token":format!("access-{n}"),
        "refresh_token":format!("refresh-{n}"),"expires_in":43200,
        "scope":"commands,groups:read,channels:read,app_mentions:read,chat:write",
        "app_id":"A01","team":{"id":"T01"},"bot_user_id":"U02",
    })
}

/// Reached by: `crates/bridge-slack/connector.json`, `crates/protocol/src/connectors/exchange.rs`
#[tokio::test]
async fn slack_rotates_the_whole_pair_and_revokes_the_current_bot() {
    let routes = Router::new()
        .route(
            "/oauth.v2.access",
            post(|body: String| async move {
                let form = form_fields(&body);
                assert_eq!(form["client_id"], "client");
                assert_eq!(form["client_secret"], "client-secret");
                assert_eq!(form.len(), 4);
                let n = match form.get("refresh_token") {
                    Some(token) => {
                        assert_eq!(form["grant_type"], "refresh_token");
                        token
                            .strip_prefix("refresh-")
                            .unwrap()
                            .parse::<usize>()
                            .unwrap()
                            + 1
                    }
                    None => {
                        assert_eq!(form["code"], "one-use-code");
                        assert_eq!(form["redirect_uri"], "https://local.invalid/callback");
                        1
                    }
                };
                Json(slack_access(n))
            }),
        )
        .route(
            "/auth.test",
            post(|headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer access-1");
                Json(json!({"ok":true,"team_id":"T01","user_id":"U02","bot_id":"B03"}))
            }),
        )
        .route(
            "/auth.revoke",
            post(|headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer access-3");
                Json(json!({"ok":true,"revoked":true}))
            }),
        );
    FIXTURE
        .scope(serve(routes).await, async {
            let http = client();
            let mut grant = issue(&http, slack_fields(), 500, None).await.unwrap();
            assert_eq!(grant.identity, "T01");
            assert_eq!(grant.expires_at_ms, 43_200_500);
            assert_eq!(grant.fields["SLACK_CLIENT_SECRET"], "client-secret");
            for n in 1..=3 {
                assert_eq!(
                    grant.runtime["YUNTA_SLACK_BOT_TOKEN"],
                    format!("access-{n}")
                );
                assert_eq!(
                    grant.runtime["YUNTA_SLACK_SIGNING_SECRET"],
                    "signing-secret"
                );
                assert_eq!(grant.runtime["SLACK_TEAM_ID"], "T01");
                assert_eq!(grant.runtime["SLACK_APP_ID"], "A01");
                assert_eq!(grant.runtime["SLACK_BOT_USER_ID"], "U02");
                assert_eq!(grant.runtime.len(), 5);
                let stored = serde_json::to_string(&grant).unwrap();
                assert!(!stored.contains("one-use-code") && !stored.contains("callback"));
                let restored: Grant = serde_json::from_str(&stored).unwrap();
                if n < 3 {
                    grant = issue(
                        &http,
                        restored.fields.clone(),
                        1_000,
                        restored.refresh_token.as_deref(),
                    )
                    .await
                    .unwrap();
                }
            }
            revoke(&http, &grant.runtime["YUNTA_SLACK_BOT_TOKEN"])
                .await
                .unwrap();
        })
        .await;
}

/// Reached by: `crates/bridge-slack/connector.json`, `crates/bridge/src/managed/exchange.rs`
#[tokio::test]
async fn slack_never_activates_an_unconfirmed_bot() {
    let http = client();
    for (field, value) in [
        ("team", json!({"id":"T99"})),
        ("bot_user_id", json!("U99")),
        ("token_type", json!("user")),
        ("refresh_token", Value::Null),
        ("scope", json!("chat:write")),
        ("ok", json!(false)),
        ("expires_in", json!(0)),
        ("is_enterprise_install", json!(true)),
    ] {
        let mut response = slack_access(1);
        response[field] = value;
        let routes = Router::new()
            .route(
                "/oauth.v2.access",
                post(move || async move { Json(response) }),
            )
            .route(
                "/auth.test",
                post(|| async {
                    Json(json!({"ok":true,"team_id":"T01","user_id":"U02","bot_id":"B03"}))
                }),
            );
        FIXTURE
            .scope(serve(routes).await, async {
                let error = issue(&http, slack_fields(), 0, None).await.err().unwrap();
                assert_eq!(error.code, ErrorCode::Refused, "{field}");
            })
            .await;
    }
}

/// Reached by: `crates/protocol/src/connectors/exchange.rs`
#[tokio::test]
async fn slack_renewal_keeps_the_same_app_bot_and_team() {
    for (field, replacement) in [
        ("app_id", json!("A99")),
        ("bot_user_id", json!("U99")),
        ("team", json!({"id":"T99"})),
    ] {
        let routes = Router::new()
            .route(
                "/oauth.v2.access",
                post(move |body: String| async move {
                    let form = form_fields(&body);
                    if form.contains_key("code") {
                        return Json(slack_access(1));
                    }
                    let mut response = slack_access(2);
                    response[field] = replacement;
                    Json(response)
                }),
            )
            .route(
                "/auth.test",
                post(|| async {
                    Json(json!({"ok":true,"team_id":"T01","user_id":"U02","bot_id":"B03"}))
                }),
            );
        FIXTURE
            .scope(serve(routes).await, async {
                let http = client();
                let grant = issue(&http, slack_fields(), 0, None).await.unwrap();
                let changed = issue(
                    &http,
                    grant.fields.clone(),
                    1_000,
                    grant.refresh_token.as_deref(),
                )
                .await
                .unwrap();
                assert!(!grant.same_account(&changed), "{field}");
            })
            .await;
    }
}

/// Reached by: `crates/bridge/src/managed.rs`, `crates/bridge/src/managed/exchange.rs`
#[tokio::test]
async fn a_grant_never_follows_a_redirect_or_returns_provider_errors() {
    use axum::response::Redirect;
    let http = client();
    for address in [
        "https://untrusted.invalid",
        "http://example.invalid",
        "http://127.0.0.1@untrusted.invalid",
        "http://user:pw@127.0.0.1",
        "http://127.0.0.1?secret",
        "http://127.0.0.1#secret",
    ] {
        FIXTURE
            .scope(address.into(), async {
                let error = issue(&http, slack_fields(), 0, None).await.err().unwrap();
                assert_eq!(error.code, ErrorCode::Unavailable);
                assert!(!error.problem.contains(address));
            })
            .await;
    }
    let redirected = Router::new()
        .route(
            "/oauth.v2.access",
            post(|| async { Redirect::temporary("/other") }),
        )
        .route("/other", post(|| async { Json(slack_access(1)) }))
        .route(
            "/auth.test",
            post(|| async {
                Json(json!({"ok":true,"team_id":"T01","user_id":"U02","bot_id":"B03"}))
            }),
        );
    let rejected = Router::new().route(
        "/oauth.v2.access",
        post(|| async { (StatusCode::BAD_REQUEST, "client-secret or one-use-code") }),
    );
    for routes in [redirected, rejected] {
        FIXTURE
            .scope(serve(routes).await, async {
                let error = issue(&http, slack_fields(), 0, None).await.err().unwrap();
                let text = serde_json::to_string(&error).unwrap();
                assert_eq!(error.code, ErrorCode::Refused);
                assert!(!text.contains("client-secret") && !text.contains("one-use-code"));
            })
            .await;
    }
}
