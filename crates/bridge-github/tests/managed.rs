//! The host checks credentials through a pipe. The listener uses that pipe for its lifetime.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::process::{Output, Stdio};
use std::time::Duration;

use axum::extract::Query;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Redirect;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::time::timeout;

fn program(mode: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_yunta-bridge-github"));
    command
        .env_clear()
        .env("YUNTA_CONNECTOR_MODE", mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// The installer can identify a managed program before any credentials exist.
///
/// Reached by: `crates/bridge/src/managed.rs`, `crates/bridge-github/src/main.rs`
#[tokio::test]
async fn support_identifies_the_program_and_release_without_credentials() {
    let result = program("support")
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        result.stdout,
        concat!(
            "managed yunta-bridge-github ",
            env!("CARGO_PKG_VERSION"),
            "\n"
        )
        .as_bytes()
    );
    assert!(result.stderr.is_empty());
}

async fn probe(routes: Router) -> Output {
    probe_with(routes, json!({})).await
}

/// The private grant names one repository. A matching name alone cannot authorize a write.
/// A provider refusal and malformed input both leave the private request out of diagnostics.
///
/// Reached by: `crates/bridge-github/src/forge.rs`, `crates/bridge-github/src/main.rs`, `crates/forge/src/program.rs`, `crates/connector-github/src/github.rs`
#[tokio::test]
async fn the_forge_checks_the_repository_before_using_the_token_from_the_pipe() {
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let lookup = sent.clone();
    let routes = Router::new()
        .route(
            "/repos/acme/shop",
            get(move |headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer pipe-value");
                lookup.send("lookup").unwrap();
                Json(json!({"id":123, "full_name":"acme/shop", "default_branch":"trunk"}))
            }),
        )
        .route(
            "/repos/acme/shop/issues/9/comments",
            post(
                move |headers: HeaderMap, Json(body): Json<Value>| async move {
                    assert_eq!(headers["authorization"], "Bearer pipe-value");
                    sent.send("comment").unwrap();
                    if body["body"] == "message" {
                        (StatusCode::CREATED, "")
                    } else {
                        (StatusCode::UNAUTHORIZED, "rejected pipe-value")
                    }
                },
            ),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let send = async |input: Value| {
        let mut child = program("forge")
            .env("GITHUB_API_URL", &api)
            .env("GITHUB_TOKEN", "process-value")
            .spawn()
            .unwrap();
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(format!("{input}\n").as_bytes())
            .await
            .unwrap();
        let output = timeout(Duration::from_secs(15), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(output.status.success() && output.stderr.is_empty());
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(!text.contains("pipe-value") && !text.contains("process-value"));
        serde_json::from_str::<Value>(&text).unwrap()
    };
    let request = json!({
        "source":"123", "repository":"Acme/Shop", "token":"pipe-value",
        "operation":{"action":"post_comment", "number":9, "body":"message"}
    });
    for (field, value) in [
        ("token", ""),
        ("token", "invalid token"),
        ("source", "0123"),
        ("repository", "../shop"),
        ("repository", "https://github.com/acme/shop"),
    ] {
        let mut invalid = request.clone();
        invalid[field] = json!(value);
        assert_eq!(send(invalid).await, json!({"kind":"auth_refused"}));
    }
    let mut malformed = request.clone();
    malformed["api_url"] = json!(&api);
    assert_eq!(send(malformed).await, json!({"kind":"transport"}));
    assert!(received.try_recv().is_err());
    let mut moved = request.clone();
    moved["source"] = json!("124");
    assert_eq!(send(moved).await, json!({"kind":"auth_refused"}));
    assert_eq!(received.try_recv().unwrap(), "lookup");
    assert!(received.try_recv().is_err());
    let mut read = request.clone();
    read["operation"] = json!({"action":"default_branch"});
    assert_eq!(
        send(read).await,
        json!({"kind":"default_branch","branch":"trunk"})
    );
    let mut refused = request.clone();
    refused["operation"]["body"] = json!("different");
    assert_eq!(send(refused).await, json!({"kind":"auth_refused"}));
    assert_eq!(
        send(request).await,
        json!({"kind":"comment_posted","number":9})
    );
    for expected in ["lookup", "lookup", "lookup", "comment", "lookup", "comment"] {
        assert_eq!(received.try_recv().unwrap(), expected);
    }
    assert!(received.try_recv().is_err());
}

fn installation() -> Value {
    json!({
        "GITHUB_INSTALLATION_ID":"73",
        "GITHUB_INSTALLATION_ACCOUNT":"Acme",
        "GITHUB_BOT_LOGIN":"yunta-sandbox[bot]",
    })
}

async fn probe_with(routes: Router, mut input: Value) -> Output {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let mut child = program("discover")
        .env("GITHUB_API_URL", api)
        .spawn()
        .unwrap();
    input["GITHUB_TOKEN"] = json!("token-value");
    input["YUNTA_GITHUB_WEBHOOK_SECRET"] = json!("secret-value");
    let mut pipe = child.stdin.take().unwrap();
    pipe.write_all(format!("{input}\n").as_bytes())
        .await
        .unwrap();
    let output = timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    for output in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(output);
        assert!(!text.contains("token-value") && !text.contains("secret-value"));
    }
    output
}

/// An app installation lists only its repositories. Their numeric IDs survive a rename.
///
/// Reached by: `crates/bridge/src/managed.rs`, `crates/bridge-github/src/discover.rs`
#[tokio::test]
async fn an_installation_lists_repositories_by_id_and_checks_their_owner() {
    let routes = |repo: Value| {
        Router::new().route(
            "/installation/repositories",
            get(move |headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer token-value");
                Json(json!({"repositories":[repo]}))
            }),
        )
    };
    let result = probe_with(
        routes(json!({"id":123,"full_name":"Acme/Shop"})),
        installation(),
    )
    .await;
    assert!(result.status.success(), "{result:?}");
    let found: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(
        found,
        json!({
            "account":"yunta-sandbox[bot]",
            "account_label":"Acme (yunta-sandbox[bot])",
            "sources":[{"id":"123","title":"Acme/Shop","repository_host":"github.com","repository_case_insensitive":true,"facts":{"repository":"acme/shop"}}]
        })
    );
    for repo in [
        json!({"full_name":"Acme/Shop"}),
        json!({"id":123,"full_name":"Other/Shop"}),
    ] {
        let result = probe_with(routes(repo), installation()).await;
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
    }
}

/// An enterprise API can send absolute pagination links. The token stays on the configured host
/// and the names in the result match the lowercase names carried by incoming issues.
///
/// Reached by: `crates/bridge/src/managed.rs`, `crates/bridge-github/src/main.rs`, `crates/bridge-github/src/discover.rs`
#[tokio::test]
async fn discovery_reads_every_page_without_following_links() {
    let routes = Router::new()
        .route(
            "/user",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer token-value");
                assert!(headers.contains_key("user-agent"));
                Json(json!({"login":"YuntaBot"}))
            }),
        )
        .route(
            "/user/repos",
            get(
                |headers: HeaderMap,
                 Query(query): Query<std::collections::BTreeMap<String, String>>| async move {
                    assert_eq!(headers["authorization"], "Bearer token-value");
                    assert_eq!(query["per_page"], "100");
                    if query["page"] == "1" {
                        let link = r#"<http://127.0.0.1:1/untrusted>; rel="next""#;
                        let mut headers = HeaderMap::new();
                        headers.insert("link", HeaderValue::from_static(link));
                        (headers, Json(json!([{"full_name":"Acme/Shop"}])))
                    } else {
                        assert_eq!(query["page"], "2");
                        (HeaderMap::new(), Json(json!([{"full_name":"Acme/Tools"}])))
                    }
                },
            ),
        );
    let result = probe(routes).await;
    assert!(result.status.success(), "{result:?}");
    let found: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(
        found,
        json!({"account":"yuntabot","sources":[
            {"id":"acme/shop","title":"Acme/Shop","facts":{"repository":"acme/shop"}},
            {"id":"acme/tools","title":"Acme/Tools","facts":{"repository":"acme/tools"}}
        ]})
    );
}

/// A failed or redirected check returns no partial catalog, echoed token or provider response.
#[tokio::test]
async fn failed_checks_leak_nothing() {
    let rejected = Router::new()
        .route("/user", get(|| async { Json(json!({"login":"bot"})) }))
        .route(
            "/user/repos",
            get(|| async { (StatusCode::FORBIDDEN, "secret-value") }),
        );
    let moved = Router::new()
        .route("/user", get(|| async { Redirect::temporary("/other") }))
        .route("/other", get(|| async { Json(json!({"login":"bot"})) }))
        .route("/user/repos", get(|| async { Json(json!([])) }));
    for api in [rejected, moved] {
        let result = probe(api).await;
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
    }
}

async fn relay(headers: HeaderMap, Json(request): Json<Value>) -> Json<Value> {
    assert_eq!(headers["authorization"], "Bearer relay-token");
    let result = match request["method"].as_str().unwrap() {
        "initialize" => json!({
            "protocol_version": yunta_protocol::methods::PROTOCOL_VERSION,
            "server_version": env!("CARGO_PKG_VERSION"),
            "capabilities": [],
            "actor_id": "github",
            "role": "bridge_relay",
        }),
        "bridge.register" => {
            let mut bridge = request["params"].clone();
            bridge["name"] = json!("github");
            bridge
        }
        "events.since" => {
            assert_eq!(request["params"]["reader"], "managed-shop");
            json!({"events":[], "next_cursor":1})
        }
        "events.ack" | "delivery.claim" => json!({"ok":true}),
        "workspace.enabled" => json!(false),
        "connector.pull_request_changed" => {
            assert_eq!(
                request["params"],
                json!({"pull_requests":{"https://github.com/acme/shop/pull/9":9}})
            );
            json!({"ok":true})
        }
        "ingestion.submit" => {
            let item = &request["params"]["envelope"];
            assert!(item["asked"].is_null());
            assert_eq!(item["payload"]["facts"]["repository"], "acme/shop");
            assert_eq!(item["trigger_actor"]["external_account_id"], "alice");
            json!({"runs":[], "refused":[]})
        }
        _ => Value::Null,
    };
    Json(json!({"jsonrpc":"2.0", "id":request["id"], "result":result}))
}

async fn app_listener(
    server: &str,
    data: &std::path::Path,
    purpose: &str,
) -> (tokio::process::Child, std::net::SocketAddr) {
    let address = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let mut child = program("run")
        .env("YUNTA_CONNECTOR_LISTENER", purpose)
        .args(["--listen", &address.to_string(), "--reader", "managed-shop"])
        .env("YUNTA_DATA_DIR", data)
        .env("YUNTA_SERVER", server)
        .env("GITHUB_API_URL", server)
        .env("YUNTA_CONNECTOR_ACCOUNT", "yunta-sandbox[bot]")
        .env("YUNTA_CONNECTOR_SOURCE", "123")
        .env("YUNTA_GITHUB_REPOSITORY", "acme/shop")
        .spawn()
        .unwrap();
    let mut input = installation();
    if purpose != "pull_requests" {
        input["GITHUB_TOKEN"] = json!("token-value");
    }
    input["YUNTA_GITHUB_WEBHOOK_SECRET"] = json!("secret-value");
    input["YUNTA_TOKEN"] = json!("relay-token");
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
    (child, address)
}

async fn signed_event(
    address: std::net::SocketAddr,
    secret: &str,
    kind: &str,
    event: Value,
) -> reqwest::Response {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let body = event.to_string();
    let signature = yunta_bridge::webhook::hmac_sha256_hex(secret, body.as_bytes());
    client
        .post(format!("http://{address}/github/webhook"))
        .header("x-github-event", kind)
        .header("x-github-delivery", format!("event-{kind}"))
        .header("x-hub-signature-256", format!("sha256={signature}"))
        .body(body)
        .send()
        .await
        .unwrap()
}

/// GitHub signs all installations of the app with one secret. Both IDs have to match
/// before the bridge records a delivery, and the reply rechecks the repository name.
/// The host alone looks up runs for a signed PR change, even when this listener accepts work.
///
/// Reached by: `crates/bridge-github/src/discover.rs`, `crates/bridge-github/src/webhook.rs`, `crates/bridge-github/src/lib.rs`, `crates/bridge-github/src/main.rs`
#[tokio::test]
async fn only_the_bound_installation_and_repository_can_get_a_reply() {
    let rpc = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", rpc.local_addr().unwrap());
    let (sent, mut received) = tokio::sync::mpsc::channel(2);
    let lookup = sent.clone();
    let router = Router::new()
        .route("/rpc", post(relay))
        .route(
            "/repos/acme/shop",
            get(move |headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer token-value");
                lookup.send("lookup").await.unwrap();
                Json(json!({"id":123}))
            }),
        )
        .route(
            "/repos/acme/shop/issues/12/comments",
            post(
                move |headers: HeaderMap, Json(body): Json<Value>| async move {
                    assert_eq!(headers["authorization"], "Bearer token-value");
                    assert!(!body["body"].as_str().unwrap().is_empty());
                    sent.send("reply").await.unwrap();
                    Json(json!({"id":8}))
                },
            ),
        );
    tokio::spawn(async move { axum::serve(rpc, router).await.unwrap() });
    let data = tempfile::tempdir().unwrap();
    let (_child, address) = app_listener(&server, data.path(), "both").await;
    let signed = |kind, event| signed_event(address, "secret-value", kind, event);
    let send = async |installation: Value, id: u64, name: &str| {
        signed("issue_comment", json!({
            "action":"created", "sender":{"login":"alice"},
            "installation":installation, "repository":{"id":id,"full_name":name},
            "issue":{"number":12}, "comment":{"id":7,"body":"/yunta status","user":{"login":"alice"}}
        })).await
    };
    for (installation, id, name) in [
        (Value::Null, 123, "Acme/Shop"),
        (json!({"id":74}), 123, "Acme/Shop"),
        (json!({"id":73}), 124, "Acme/Shop"),
        (json!({"id":73}), 123, "Acme/Tools"),
    ] {
        assert_eq!(
            send(installation, id, name).await.status(),
            StatusCode::FORBIDDEN
        );
    }
    let verified = data.path().join("signed-delivery");
    assert!(!verified.exists());
    assert_eq!(
        send(json!({"id":73}), 123, "Acme/Shop").await.status(),
        StatusCode::OK
    );
    for expected in ["lookup", "reply"] {
        assert_eq!(
            timeout(Duration::from_secs(10), received.recv())
                .await
                .unwrap(),
            Some(expected)
        );
    }
    assert!(verified.exists());
    let event = json!({
        "installation":{"id":73}, "repository":{"id":123,"full_name":"Acme/Shop"},
        "pull_request":{"number":9,"html_url":"https://github.com/acme/shop/pull/9",
            "head":{"repo":{"full_name":"Acme/Shop"}}}
    });
    let answer = signed("pull_request", event)
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(answer, json!({"ok":true, "notified":true}));
    let branch = json!({"repo":{"id":123}});
    let check = json!({
        "installation":{"id":73},
        "repository":{"id":123,"full_name":"Acme/Shop","html_url":"https://github.com/acme/shop"},
        "check_run":{"pull_requests":[{"number":9,"head":branch,"base":branch}]}
    });
    let answer = signed("check_run", check.clone())
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(answer, json!({"ok":true, "notified":true}));
    let data = tempfile::tempdir().unwrap();
    let (_work, address) = app_listener(&server, data.path(), "work").await;
    let reply = signed_event(address, "secret-value", "check_run", check).await;
    assert_eq!(
        reply.json::<Value>().await.unwrap()["ignored"],
        "untracked_pr"
    );
}

/// A project can follow an existing PR without granting incoming work or GitHub API access.
/// Reached by: `crates/bridge/src/managed.rs`, `crates/bridge-github/src/main.rs`, `crates/bridge-github/src/discover.rs`, `crates/bridge-github/src/webhook.rs`, `crates/bridge-github/src/lib.rs`
#[tokio::test]
async fn a_pull_request_listener_only_forwards_signed_notices_for_its_repository() {
    let rpc = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", rpc.local_addr().unwrap());
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().route(
        "/rpc",
        post(move |headers: HeaderMap, request: Json<Value>| {
            sent.send(request.0["method"].as_str().unwrap().to_owned())
                .unwrap();
            relay(headers, request)
        }),
    );
    tokio::spawn(async move { axum::serve(rpc, router).await.unwrap() });

    let data = tempfile::tempdir().unwrap();
    let (_child, address) = app_listener(&server, data.path(), "pull_requests").await;
    let signed = |kind, event| signed_event(address, "secret-value", kind, event);
    let mut event = json!({
        "installation":{"id":73}, "repository":{"id":123,"full_name":"Acme/Shop","html_url":"https://github.com/acme/shop"},
        "action":"opened", "sender":{"login":"alice"}, "issue":{"number":9},
    });
    assert_eq!(
        signed_event(address, "wrong", "issues", event.clone())
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    for (key, id) in [("installation", 74), ("repository", 124)] {
        let mut other = event.clone();
        other[key]["id"] = json!(id);
        assert_eq!(
            signed("issues", other).await.status(),
            StatusCode::FORBIDDEN
        );
    }
    assert!(!data.path().join("signed-delivery").exists());
    let ignored = async |kind: &str, event: Value| {
        let reply = signed_event(address, "secret-value", kind, event).await;
        assert_eq!(reply.status(), StatusCode::OK);
        assert!(reply.json::<Value>().await.unwrap()["ignored"].is_string());
    };
    ignored("issues", event.clone()).await;
    event["action"] = json!("created");
    event["issue"]["pull_request"] = json!({"html_url":"https://github.com/acme/shop/pull/9"});
    event["comment"] = json!({"id":7,"body":"/yunta run"});
    ignored("issue_comment", event.clone()).await;
    event["comment"] = json!({"id":8,"body":"Please check this."});
    let notified = async |kind: &str, event: Value| {
        let reply = signed_event(address, "secret-value", kind, event).await;
        assert_eq!(
            reply.json::<Value>().await.unwrap(),
            json!({"ok":true,"notified":true})
        );
    };
    notified("issue_comment", event.clone()).await;
    event["pull_request"] = json!({"number":9,"html_url":"https://github.com/acme/shop/pull/9",
        "head":{"repo":{"id":123,"full_name":"Acme/Shop"}}});
    notified("pull_request_review", event.clone()).await;
    let branch = json!({"repo":{"id":123}});
    event["check_run"] = json!({"pull_requests":[{"number":9,"head":branch,"base":branch}]});
    notified("check_run", event).await;
    assert!(data.path().join("signed-delivery").is_file());
    assert_eq!(received.try_recv().unwrap(), "initialize");
    assert_eq!(received.try_recv().unwrap(), "bridge.register");
    for _ in 0..3 {
        assert_eq!(
            received.try_recv().unwrap(),
            "connector.pull_request_changed"
        );
    }
    assert!(received.try_recv().is_err());
}

/// A plain server gets a signed issue for its own rules, without an explicit work request.
/// The bot cannot answer itself and a lost host releases the listener without a shutdown signal.
///
/// Reached by: `crates/bridge/src/managed.rs`, `crates/bridge/src/program.rs`, `crates/bridge-github/src/discover.rs`, `crates/bridge-github/src/webhook.rs`
#[tokio::test]
async fn the_listener_lives_with_its_pipe_and_only_records_signed_deliveries() {
    let rpc = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", rpc.local_addr().unwrap());
    let router = Router::new().route("/rpc", axum::routing::post(relay));
    tokio::spawn(async move { axum::serve(rpc, router).await.unwrap() });
    let reader = tempfile::tempdir().unwrap();
    let verified = reader.path().join("signed-delivery");
    let address = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let input = json!({
        "GITHUB_TOKEN":"token-value",
        "YUNTA_GITHUB_WEBHOOK_SECRET":"secret-value",
        "YUNTA_TOKEN":"relay-token",
    });
    let launch = async || {
        let mut child = program("run")
            .args(["--listen", &address.to_string(), "--reader", "managed-shop"])
            .env("YUNTA_DATA_DIR", reader.path())
            .env("YUNTA_SERVER", &server)
            .env("GITHUB_API_URL", &server)
            .env("YUNTA_CONNECTOR_ACCOUNT", "bot")
            .env("YUNTA_CONNECTOR_SOURCE", "acme/shop")
            .spawn()
            .unwrap();
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(format!("{input}\n").as_bytes())
            .await
            .unwrap();
        (child, pipe)
    };
    let (mut child, pipe) = launch().await;
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut ready = String::new();
    timeout(Duration::from_secs(15), output.read_line(&mut ready))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ready, "ready\n");
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let health = format!("http://{address}/healthz");
    assert!(client
        .get(&health)
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    let (blocked, _open) = launch().await;
    let denied = timeout(Duration::from_secs(15), blocked.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!denied.status.success());
    assert!(denied.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&denied.stderr).contains("relay-token"));
    let send = async |secret: &str, sender: &str| {
        let body = json!({
            "action":"opened", "repository":{"full_name":"Acme/Shop"},
            "sender":{"login": sender},
            "issue":{"number":12,"title":"Check","labels":[{"name":"billing"}]}
        })
        .to_string();
        let signature = yunta_bridge::webhook::hmac_sha256_hex(secret, body.as_bytes());
        client
            .post(format!("http://{address}/github/webhook"))
            .header("x-github-event", "issues")
            .header("x-github-delivery", sender)
            .header("x-hub-signature-256", format!("sha256={signature}"))
            .body(body)
            .send()
            .await
            .unwrap()
    };
    assert_eq!(
        send("wrong", "alice").await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(!verified.exists());
    let answer = send("secret-value", "alice")
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(answer["ingested"], json!({"runs":[], "refused":[]}));
    assert!(verified.is_file());
    assert!(std::fs::read(verified).unwrap().is_empty());
    let bot = send("secret-value", "bot")
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(bot["ignored"], "bot_sender");
    drop(pipe);
    let result = timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(result.status.success());
    assert_eq!(output.read_line(&mut ready).await.unwrap(), 0);
    assert!(result.stderr.is_empty());
    assert!(client.get(&health).send().await.is_err());
}
