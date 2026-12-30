//! The host runs the installed program with a private pipe. Both HTTP peers stay on loopback.

use std::net::SocketAddr;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::time::timeout;
use yunta_bridge::webhook::hmac_sha256_hex;
use yunta_domain::id::RunId;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::PROTOCOL_VERSION;
use yunta_protocol::rpc::{RpcRequest, RpcResponse};
use yunta_testkit::parity::until;

const SECRET: &str = "signing-secret";

#[derive(Default)]
pub struct Peers {
    pub identity: String,
    pub targets: Vec<Value>,
    pub calls: Vec<(String, Value)>,
    pub posts: Vec<(String, Value)>,
    pub interrupt: Option<String>,
    pub lose_start_reply: bool,
    pub operation_ready: bool,
    pub ingestion_error: Option<ProtocolError>,
    reserved: Option<TcpListener>,
}

type Shared = Arc<Mutex<Peers>>;

async fn rpc(State(peers): State<Shared>, Json(asked): Json<RpcRequest>) -> Json<RpcResponse> {
    let blocked = {
        let mut peers = peers.lock().unwrap();
        peers
            .calls
            .push((asked.method.clone(), asked.params.clone()));
        peers
            .interrupt
            .as_deref()
            .is_some_and(|name| match asked.method.as_str() {
                "ingestion.submit" => asked.params["envelope"]["asked"]["project"] == name,
                "work.submit" => asked.params["workspace"] == name,
                _ => false,
            })
    };
    if blocked {
        return std::future::pending().await;
    }
    let mut peers = peers.lock().unwrap();
    let params = asked.params;
    let method = asked.method.as_str();
    let result = match method {
        "initialize" => json!({
            "protocol_version": PROTOCOL_VERSION, "server_version": "0", "capabilities": [],
            "actor_id": "slack", "role": "bridge_relay",
        }),
        "bridge.register" => {
            peers.reserved = None;
            json!({"name": "slack", "title": "Slack", "version": "1"})
        }
        "events.since" => json!({"events": [], "next_cursor": 0}),
        "workspace.enabled" => json!(peers.targets.iter().any(|t| t["workspace"].is_string())),
        "connector.choices" => json!({"identity": peers.identity, "targets": peers.targets}),
        "work.submit" => {
            let id = &params["idempotency_key"];
            let started = peers
                .calls
                .iter()
                .any(|(name, p)| name == "work.respond" && &p["id"] == id);
            json!({
                "id": id, "workspace": params["workspace"], "project": params["project"],
                "workflow": params["workflow"], "request": params["request"],
                "operation": params["operation"],
                "status": if started { "running" } else if params["operation"].is_string() && !peers.operation_ready { "requested" } else { "ready" },
                "actor": "person", "choices": [], "can_respond": !started,
                "run_id": started.then(RunId::example),
            })
        }
        "work.respond" => {
            if std::mem::take(&mut peers.lose_start_reply) {
                return Json(RpcResponse::err(
                    asked.id,
                    ProtocolError::internal("private failure"),
                ));
            }
            let submitted = peers
                .calls
                .iter()
                .rev()
                .find(|(name, p)| name == "work.submit" && p["idempotency_key"] == params["id"])
                .unwrap();
            let work = &submitted.1;
            json!({
                "id": params["id"], "workspace": work["workspace"], "project": work["project"],
                "workflow": work["workflow"], "request": work["request"], "status": "running",
                "actor": "person", "choices": [], "can_respond": false, "run_id": RunId::example(),
            })
        }
        "ingestion.submit" => {
            if let Some(error) = peers.ingestion_error.take() {
                return Json(RpcResponse::err(asked.id, error));
            }
            let asked_for = &params["envelope"]["asked"];
            json!({"runs": [{
                "run_id": RunId::example(), "project": asked_for["project"],
                "workflow": "fix", "started": true, "occurrence_count": 1,
                "gated_untrusted": true, "effective_level": "full_evidence",
            }], "refused": []})
        }
        "run.list" | "work.list" => json!({"items": []}),
        _ => return Json(RpcResponse::err(asked.id, ProtocolError::internal(method))),
    };
    Json(RpcResponse::ok(asked.id, result))
}

async fn slack(
    State(peers): State<Shared>,
    Path(method): Path<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let mut peers = peers.lock().unwrap();
    peers.posts.push((method, body));
    let next = peers
        .posts
        .iter()
        .filter(|(name, _)| name == "views.open")
        .count();
    Json(json!({"ok": true, "message_ts": "123.456", "view": {"id": format!("VROOT{next}")}}))
}

pub struct Host {
    pub peers: Shared,
    pub data: tempfile::TempDir,
    address: SocketAddr,
    api: String,
    process: Child,
    http: reqwest::Client,
    oauth: bool,
}

impl Host {
    pub async fn start(targets: Vec<Value>) -> Self {
        Self::with_grant(targets, false).await
    }

    pub async fn with_grant(targets: Vec<Value>, oauth: bool) -> Self {
        let peers = Arc::new(Mutex::new(Peers {
            identity: "same-link".into(),
            targets,
            ..Peers::default()
        }));
        let routes = Router::new()
            .route("/rpc", post(rpc))
            .route("/api/{method}", post(slack))
            .with_state(peers.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let data = tempfile::tempdir().unwrap();
        let (address, process) = launch(&api, &data, &peers, oauth).await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        Self {
            peers,
            data,
            address,
            api,
            process,
            http,
            oauth,
        }
    }

    pub async fn restart(&mut self) {
        self.process.kill().await.unwrap();
        (self.address, self.process) = launch(&self.api, &self.data, &self.peers, self.oauth).await;
    }

    pub fn calls(&self, method: &str) -> Vec<Value> {
        self.peers
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(name, _)| name == method)
            .map(|(_, p)| p.clone())
            .collect()
    }

    pub fn posts(&self, method: &str) -> Vec<Value> {
        self.peers
            .lock()
            .unwrap()
            .posts
            .iter()
            .filter(|(name, _)| name == method)
            .map(|(_, p)| p.clone())
            .collect()
    }

    pub async fn posted(&self, method: &str, index: usize) -> Value {
        until(method, || self.posts(method).len() > index).await;
        self.posts(method)[index].clone()
    }

    pub async fn send(&self, endpoint: &str, body: String, secret: &str) -> (u16, Value) {
        let time = jiff::Timestamp::now().as_second();
        let signature = hmac_sha256_hex(secret, format!("v0:{time}:{body}").as_bytes());
        let response = self
            .http
            .post(format!("http://{}/slack/{endpoint}", self.address))
            .header("X-Slack-Request-Timestamp", time)
            .header("X-Slack-Signature", format!("v0={signature}"))
            .header(
                "content-type",
                if endpoint == "events" {
                    "application/json"
                } else {
                    "application/x-www-form-urlencoded"
                },
            )
            .body(body)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let body = response.bytes().await.unwrap();
        (
            status,
            if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body).unwrap()
            },
        )
    }

    pub async fn command(&self, trigger: &str, text: &str) -> Value {
        let form = [
            ("api_app_id", "A1"),
            ("team_id", "T1"),
            ("user_id", "U1"),
            ("channel_id", "C1"),
            ("trigger_id", trigger),
            ("text", text),
            ("command", "/yunta"),
        ];
        let (status, answer) = self
            .send(
                "commands",
                serde_urlencoded::to_string(form).unwrap(),
                SECRET,
            )
            .await;
        assert_eq!(status, 200, "{answer}");
        answer
    }

    pub async fn mention(&self, text: &str) -> Value {
        self.event("app_mention", text).await
    }

    pub async fn event(&self, kind: &str, text: &str) -> Value {
        let event = json!({
            "type": "event_callback", "api_app_id": "A1", "team_id": "T1", "event_id": "Ev1",
            "event": {"type": kind, "user": "U1", "channel": "C1",
                      "thread_ts": "100.001", "ts": "100.002", "text": format!("<@BOT> {text}")}
        });
        let (status, answer) = self.send("events", event.to_string(), SECRET).await;
        assert_eq!(status, 200, "{answer}");
        answer
    }

    pub async fn interact(&self, mut payload: Value) -> Value {
        if payload.get("api_app_id").is_none() {
            payload["api_app_id"] = json!("A1");
        }
        if payload.get("team").is_none() {
            payload["team"] = json!({"id": "T1"});
        }
        if payload.get("user").is_none() {
            payload["user"] = json!({"id": "U1", "team_id": "T1"});
        }
        let form = serde_urlencoded::to_string([("payload", payload.to_string())]).unwrap();
        let (status, answer) = self.send("interactions", form, SECRET).await;
        assert_eq!(status, 200, "{answer}");
        answer
    }
}

async fn launch(
    api: &str,
    data: &tempfile::TempDir,
    peers: &Shared,
    oauth: bool,
) -> (SocketAddr, Child) {
    static START: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _handoff = START.lock().await;
    let reserved = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = reserved.local_addr().unwrap();
    peers.lock().unwrap().reserved = Some(reserved);
    let mut process = Command::new(env!("CARGO_BIN_EXE_yunta-bridge-slack"))
        .env_clear()
        .env("TOKIO_WORKER_THREADS", "1")
        .env("YUNTA_CONNECTOR_MODE", "run")
        .env("YUNTA_SERVER", api)
        .env("YUNTA_CONNECTOR_ACCOUNT", "BOT")
        .env("YUNTA_SLACK_API_URL", format!("{api}/api"))
        .env("YUNTA_DATA_DIR", data.path())
        .args([
            "--listen",
            &address.to_string(),
            "--reader",
            "managed-slack",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut credentials = json!({
        "YUNTA_TOKEN": "relay", "YUNTA_SLACK_SIGNING_SECRET": SECRET, "YUNTA_SLACK_BOT_TOKEN": "xoxb-test",
    });
    if oauth {
        credentials["SLACK_APP_ID"] = json!("A1");
        credentials["SLACK_TEAM_ID"] = json!("T1");
        credentials["SLACK_BOT_USER_ID"] = json!("BOT");
    }
    process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(format!("{credentials}\n").as_bytes())
        .await
        .unwrap();
    let mut output = BufReader::new(process.stdout.take().unwrap()).lines();
    let ready = timeout(Duration::from_secs(15), output.next_line())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        ready.as_deref(),
        Some("ready"),
        "Bridge at {address} makes {} calls to {api} before startup stops",
        peers.lock().unwrap().calls.len()
    );
    (address, process)
}
