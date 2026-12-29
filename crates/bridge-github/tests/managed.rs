//! The host checks credentials through a pipe. The listener uses that pipe for its lifetime.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::process::{Output, Stdio};
use std::time::Duration;

use axum::extract::Query;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Redirect;
use axum::routing::get;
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
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let mut child = program("discover")
        .env("GITHUB_API_URL", api)
        .spawn()
        .unwrap();
    let input = json!({"GITHUB_TOKEN":"token-value", "YUNTA_GITHUB_WEBHOOK_SECRET":"secret-value"});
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
        "events.ack" => json!({"ok":true}),
        "workspace.enabled" => json!(false),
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
