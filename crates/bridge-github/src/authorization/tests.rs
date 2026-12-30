//! Loopback providers confirm the identity and credentials used for each request.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use axum::http::HeaderMap;
use yunta_protocol::error::ErrorCode;

use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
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

use aws_lc_rs::encoding::{AsDer, Pkcs8V1Der};
use aws_lc_rs::rsa::{KeyPair, KeySize};
use aws_lc_rs::signature::KeyPair as _;
use axum::routing::delete;
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use tokio::sync::mpsc;

/// The provider's fixture expiry is one hour after this instant.
const NOW_MS: u64 = 1_700_000_000_000;

fn github_fields(pem: String) -> Fields {
    [
        ("GITHUB_APP_ID".into(), "42".into()),
        ("GITHUB_INSTALLATION_ID".into(), "73".into()),
        ("GITHUB_PRIVATE_KEY".into(), pem),
        ("YUNTA_GITHUB_WEBHOOK_SECRET".into(), "hook-secret".into()),
    ]
    .into()
}

fn pem(label: &str, der: &[u8]) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let encoded = STANDARD.encode(der);
    format!("-----BEGIN {label}-----\n{encoded}\n-----END {label}-----\n")
}

fn installation() -> Value {
    json!({
        "id":73,"app_id":42,"target_type":"Organization",
        "account":{"login":"Acme","type":"Organization"},"suspended_at":null,
        "permissions":{"issues":"write","pull_requests":"write","metadata":"read","contents":"read"},
    })
}

fn discovery() -> Value {
    json!({"token":"discover","expires_at":"2023-11-14T23:13:20Z","permissions":{"metadata":"read"}})
}

fn repository(id: u64) -> Value {
    json!({
        "token":format!("reply-{id}"),"expires_at":"2023-11-14T23:13:20Z",
        "permissions":{"issues":"write","pull_requests":"write","metadata":"read"},
        "repository_selection":"selected","repositories":[{"id":id}],
    })
}

fn check_jwt(headers: &HeaderMap, verify: &DecodingKey) {
    let jwt = headers["authorization"]
        .to_str()
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap();
    let mut validation = Validation::new(Algorithm::RS256);
    validation.validate_exp = false;
    let claims = decode::<Value>(jwt, verify, &validation).unwrap().claims;
    assert_eq!(claims["iss"], "42");
    assert_eq!(claims["iat"], 1_699_999_940);
    assert_eq!(claims["exp"], 1_700_000_540);
}

fn provider(installation: Value) -> Router {
    Router::new()
        .route(
            "/app",
            get(|| async { Json(json!({"id":42,"slug":"acme-bot"})) }),
        )
        .route(
            "/app/installations/73",
            get(move || async move { Json(installation) }),
        )
}

/// Reached by: `crates/bridge/src/managed/exchange.rs`, `crates/protocol/src/connectors/exchange.rs`
#[tokio::test]
async fn discovery_and_listener_tokens_have_separate_permissions_and_revocation() {
    let key = KeyPair::generate(KeySize::Rsa2048).unwrap();
    let pkcs8: Pkcs8V1Der = key.as_der().unwrap();
    let pkcs1 = pkcs8::PrivateKeyInfo::try_from(pkcs8.as_ref())
        .unwrap()
        .private_key;
    let verify = DecodingKey::from_rsa_der(key.public_key().as_ref());
    let (revoked, mut tokens) = mpsc::unbounded_channel();
    let routes = provider(installation())
        .route("/app/installations/73/access_tokens", post(move |headers: HeaderMap, Json(request): Json<Value>| async move {
            check_jwt(&headers, &verify);
            if request == json!({"permissions":{"metadata":"read"}}) {
                return Json(discovery());
            }
            let id = request["repository_ids"][0].as_u64().unwrap();
            assert_eq!(request, json!({"repository_ids":[id],"permissions":{"issues":"write","pull_requests":"write"}}));
            let mut response = repository(id);
            if id == 124 {
                response["permissions"].as_object_mut().unwrap().remove("metadata");
                response.as_object_mut().unwrap().remove("repository_selection");
            }
            Json(response)
        }))
        .route("/installation/token",delete(move |headers: HeaderMap| async move {
            revoked.send(headers["authorization"].clone()).unwrap();
            StatusCode::NO_CONTENT
        }));
    let http = client();
    FIXTURE
        .scope(serve(routes).await, async {
            for input in [
                pem("PRIVATE KEY", pkcs8.as_ref()),
                pem("RSA PRIVATE KEY", pkcs1),
            ] {
                let grant = issue(&http, github_fields(input), NOW_MS).await.unwrap();
                assert_eq!(grant.identity, "73");
                assert_eq!(grant.expires_at_ms, 1_700_003_600_000);
                assert_eq!(grant.runtime["GITHUB_BOT_LOGIN"], "acme-bot[bot]");
                assert_eq!(grant.runtime["GITHUB_INSTALLATION_ACCOUNT"], "Acme");
                assert_eq!(grant.runtime["GITHUB_TOKEN"], "discover");
                assert!(!grant.runtime.contains_key("GITHUB_PRIVATE_KEY"));
                let renewed = issue(&http, grant.fields.clone(), NOW_MS).await.unwrap();
                assert_eq!(renewed.runtime["GITHUB_TOKEN"], "discover");
                for id in ["123", "124"] {
                    let token = repository_token(&http, &renewed.fields, id, None, NOW_MS)
                        .await
                        .unwrap();
                    assert_eq!(*token, format!("reply-{id}"));
                    revoke(&http, &token).await.unwrap();
                    assert_eq!(tokens.try_recv().unwrap(), format!("Bearer reply-{id}"));
                }
                assert!(!serde_json::to_string(&renewed).unwrap().contains("reply-"));
                revoke(&http, &renewed.runtime["GITHUB_TOKEN"])
                    .await
                    .unwrap();
                assert_eq!(tokens.try_recv().unwrap(), "Bearer discover");
            }
        })
        .await;
}

#[tokio::test]
async fn only_supported_installations_can_issue_tokens() {
    let key = KeyPair::generate(KeySize::Rsa2048).unwrap();
    let pkcs8: Pkcs8V1Der = key.as_der().unwrap();
    let fields = github_fields(pem("PRIVATE KEY", pkcs8.as_ref()));
    let http = client();
    for (field, value, rule) in [
        ("app_id", json!(43), "connector_identity"),
        ("id", json!(74), "connector_identity"),
        (
            "suspended_at",
            json!("2023-11-14T22:00:00Z"),
            "connector_identity",
        ),
        (
            "target_type",
            json!("Enterprise"),
            "connector_authorization",
        ),
        ("target_type", json!("Unknown"), "connector_authorization"),
        (
            "permissions",
            json!({"issues":"write","pull_requests":"read"}),
            "connector_authorization",
        ),
        (
            "permissions",
            json!({"pull_requests":"write"}),
            "connector_authorization",
        ),
    ] {
        let mut data = installation();
        data[field] = value;
        let (requested, mut requests) = mpsc::unbounded_channel();
        let routes = provider(data).route(
            "/app/installations/73/access_tokens",
            post(move || async move {
                requested.send(()).unwrap();
                Json(discovery())
            }),
        );
        let error = FIXTURE
            .scope(serve(routes).await, issue(&http, fields.clone(), NOW_MS))
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, ErrorCode::Refused, "{field}");
        assert_eq!(error.rule.as_deref(), Some(rule), "{field}");
        assert!(requests.try_recv().is_err(), "{field}");
    }
}

#[tokio::test]
async fn grants_must_confirm_the_exact_permissions_and_repository() {
    let key = KeyPair::generate(KeySize::Rsa2048).unwrap();
    let pkcs8: Pkcs8V1Der = key.as_der().unwrap();
    let fields = github_fields(pem("PRIVATE KEY", pkcs8.as_ref()));
    let http = client();
    let mut user = installation();
    user["target_type"] = json!("User");
    user["account"]["type"] = json!("User");
    let routes = provider(user).route(
        "/app/installations/73/access_tokens",
        post(|| async { Json(discovery()) }),
    );
    let grant = FIXTURE
        .scope(serve(routes).await, issue(&http, fields, NOW_MS))
        .await
        .unwrap();
    let (posted, mut attempts) = mpsc::unbounded_channel();
    let routes = Router::new().route(
        "/app/installations/73/access_tokens",
        post(move || async move {
            posted.send(()).unwrap();
            Json(repository(123))
        }),
    );
    FIXTURE
        .scope(serve(routes).await, async {
            for id in [
                "",
                "0",
                "-1",
                "+123",
                "0123",
                "123 ",
                "Acme/Shop",
                "123,124",
                "18446744073709551616",
            ] {
                let error = repository_token(&http, &grant.fields, id, None, NOW_MS)
                    .await
                    .unwrap_err();
                assert_eq!(error.code, ErrorCode::Invalid, "{id}");
            }
            assert!(repository_token(&http, &Fields::new(), "123", None, NOW_MS)
                .await
                .is_err());
            assert!(attempts.try_recv().is_err());
        })
        .await;

    let routes = provider(installation()).route(
        "/app/installations/73/access_tokens",
        post(|| async { Json(repository(123)) }),
    );
    let error = FIXTURE
        .scope(
            serve(routes).await,
            issue(&http, grant.fields.clone(), NOW_MS),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, ErrorCode::Refused);
    for (field, value) in [
        ("repositories", json!([])),
        ("repositories", json!([{"id":124}])),
        ("repositories", json!([{"id":123},{"id":124}])),
        ("repositories", Value::Null),
        ("permissions", Value::Null),
        ("expires_at", Value::Null),
        ("repository_selection", json!("all")),
        (
            "permissions",
            json!({"issues":"write","pull_requests":"read"}),
        ),
        (
            "permissions",
            json!({"issues":"write","pull_requests":"write","contents":"read"}),
        ),
        (
            "permissions",
            json!({"issues":"write","pull_requests":"write","metadata":"write"}),
        ),
        ("expires_at", json!("2023-11-14T22:13:20Z")),
        ("expires_at", json!("2023-11-15T22:13:20Z")),
    ] {
        let mut response = repository(123);
        if value.is_null() {
            response.as_object_mut().unwrap().remove(field);
        } else {
            response[field] = value;
        }
        let (revoked, mut tokens) = mpsc::unbounded_channel();
        let routes = Router::new()
            .route(
                "/app/installations/73/access_tokens",
                post(move || async move { Json(response) }),
            )
            .route(
                "/installation/token",
                delete(move |headers: HeaderMap| async move {
                    revoked.send(headers["authorization"].clone()).unwrap();
                    StatusCode::NO_CONTENT
                }),
            );
        let error = FIXTURE
            .scope(
                serve(routes).await,
                repository_token(&http, &grant.fields, "123", None, NOW_MS),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Refused, "{field}");
        assert!(!serde_json::to_string(&error).unwrap().contains("reply-123"));
        assert_eq!(tokens.try_recv().unwrap(), "Bearer reply-123", "{field}");
    }
}

#[tokio::test]
async fn a_token_without_embedded_repositories_must_prove_its_scope_with_its_own_access() {
    let key = KeyPair::generate(KeySize::Rsa2048).unwrap();
    let pkcs8: Pkcs8V1Der = key.as_der().unwrap();
    let fields = github_fields(pem("PRIVATE KEY", pkcs8.as_ref()));
    let http = client();
    for (count, id, allowed) in [(1, 123, true), (2, 123, false), (1, 124, false)] {
        let mut access = repository(123);
        access.as_object_mut().unwrap().remove("repositories");
        let (revoked, mut tokens) = mpsc::unbounded_channel();
        let routes = Router::new()
            .route(
                "/app/installations/73/access_tokens",
                post(move || async move { Json(access) }),
            )
            .route(
                "/installation/repositories",
                get(move |headers: HeaderMap| async move {
                    assert_eq!(headers["authorization"], "Bearer reply-123");
                    Json(json!({"total_count":count,"repositories":[{"id":id}]}))
                }),
            )
            .route(
                "/installation/token",
                delete(move |headers: HeaderMap| async move {
                    revoked.send(headers["authorization"].clone()).unwrap();
                    StatusCode::NO_CONTENT
                }),
            );
        let result = FIXTURE
            .scope(
                serve(routes).await,
                repository_token(&http, &fields, "123", None, NOW_MS),
            )
            .await;
        assert_eq!(result.is_ok(), allowed);
        if allowed {
            assert!(tokens.try_recv().is_err());
        } else {
            assert_eq!(tokens.try_recv().unwrap(), "Bearer reply-123");
        }
    }
}

/// A single forge operation gets only its own permissions, on the selected repository.
/// A broader grant or a grant that omits required evidence is revoked.
///
/// Reached by: `crates/bridge/src/managed/exchange.rs`, `crates/protocol/src/connectors/exchange.rs`
#[tokio::test]
async fn the_forge_token_matches_the_operation_and_one_repository() {
    use ForgeAccess::{Edit, Merge, Observe, PublishCheck, Read};

    let key = KeyPair::generate(KeySize::Rsa2048).unwrap();
    let pkcs8: Pkcs8V1Der = key.as_der().unwrap();
    let fields = github_fields(pem("PRIVATE KEY", pkcs8.as_ref()));
    let http = client();
    let (posted, mut requests) = mpsc::unbounded_channel();
    let (revoked, mut tokens) = mpsc::unbounded_channel();
    let routes = Router::new()
        .route(
            "/app/installations/73/access_tokens",
            post(move |Json(request): Json<Value>| async move {
                let id = request["repository_ids"][0].as_u64().unwrap();
                let mut grant = repository(id);
                grant["permissions"] = request["permissions"].clone();
                grant["permissions"]["metadata"] = json!("read");
                match id {
                    124 => grant["permissions"]["issues"] = json!("write"),
                    125 => grant["permissions"]["pull_requests"] = json!("write"),
                    126 => grant["permissions"] = json!({"metadata":"read"}),
                    127 => grant["repositories"] = json!([{"id":123}]),
                    _ => {}
                }
                posted.send(request).unwrap();
                Json(grant)
            }),
        )
        .route(
            "/installation/token",
            delete(move |headers: HeaderMap| async move {
                revoked.send(headers["authorization"].clone()).unwrap();
                StatusCode::NO_CONTENT
            }),
        );
    FIXTURE
        .scope(serve(routes).await, async {
            let scoped = |id: &str, forge| Request::Scope {
                fields: fields.clone(),
                source: id.into(),
                forge: Some(forge),
                now_ms: NOW_MS,
            };
            let ci =
                json!({"pull_requests":"read","contents":"read","checks":"read","statuses":"read"});
            for (access, expected) in [
                (Read, json!({"pull_requests":"read"})),
                (
                    Observe {
                        ci: false,
                        mergeability: false,
                    },
                    json!({"pull_requests":"read"}),
                ),
                (
                    Observe {
                        ci: false,
                        mergeability: true,
                    },
                    json!({"pull_requests":"read","contents":"read"}),
                ),
                (
                    Observe {
                        ci: true,
                        mergeability: false,
                    },
                    ci.clone(),
                ),
                (
                    Observe {
                        ci: true,
                        mergeability: true,
                    },
                    ci,
                ),
                (Edit, json!({"pull_requests":"write"})),
                (PublishCheck, json!({"checks":"write"})),
                (Merge, json!({"pull_requests":"write","contents":"write"})),
            ] {
                let granted = exchange(&http, scoped("123", access)).await.unwrap();
                assert!(matches!(granted, Reply::Scoped { token } if token == "reply-123"));
                assert_eq!(
                    requests.try_recv().unwrap(),
                    json!({"repository_ids":[123], "permissions":expected})
                );
            }
            assert!(tokens.try_recv().is_err());
            for id in ["124", "125", "126", "127"] {
                let error = exchange(&http, scoped(id, Read)).await.err().unwrap();
                assert_eq!(
                    error.rule.as_deref() == Some("connector_permissions"),
                    id == "126"
                );
                assert_eq!(tokens.try_recv().unwrap(), format!("Bearer reply-{id}"));
            }
        })
        .await;
}

/// The host can omit a CI read only when the installation confirms it lacks permission.
/// A rejected credential, a different installation or an outage cannot authorize a retry.
///
/// Reached by: `crates/bridge/src/managed/exchange.rs`, `crates/server/src/connectors/forge.rs`
#[tokio::test]
async fn only_a_confirmed_permission_gap_can_reduce_a_forge_read() {
    let key = KeyPair::generate(KeySize::Rsa2048).unwrap();
    let pkcs8: Pkcs8V1Der = key.as_der().unwrap();
    let fields = github_fields(pem("PRIVATE KEY", pkcs8.as_ref()));
    let http = client();
    let mut sufficient = installation();
    sufficient["permissions"]["checks"] = json!("write");
    sufficient["permissions"]["statuses"] = json!("read");
    let mut other = installation();
    other["id"] = json!(74);
    let denied = StatusCode::UNPROCESSABLE_ENTITY;
    for (details, status, rule) in [
        (Some(installation()), denied, "connector_permissions"),
        (Some(sufficient), denied, "connector_authorization"),
        (Some(other), denied, "connector_identity"),
        (None, StatusCode::UNAUTHORIZED, "connector_authorization"),
        (
            Some(installation()),
            StatusCode::SERVICE_UNAVAILABLE,
            "connector_provider",
        ),
    ] {
        let routes = match details {
            Some(data) => provider(data),
            None => Router::new().route(
                "/app/installations/73",
                get(|| async { StatusCode::UNAUTHORIZED }),
            ),
        }
        .route(
            "/app/installations/73/access_tokens",
            post(move || async move { status }),
        );
        let request = Request::Scope {
            fields: fields.clone(),
            source: "123".into(),
            now_ms: NOW_MS,
            forge: Some(ForgeAccess::Observe {
                ci: true,
                mergeability: false,
            }),
        };
        let error = FIXTURE
            .scope(serve(routes).await, exchange(&http, request))
            .await
            .err()
            .unwrap();
        assert_eq!(error.rule.as_deref(), Some(rule));
    }
}
