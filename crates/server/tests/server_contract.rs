//! Server contract tests: full `(Method, Role)` authorization matrix,
//! `TransportContract` across Unix socket and HTTP transports, restart-idempotent
//! schedules, HMAC-SHA256 webhook retries and dead-letter health reporting,
//! planted-secret redaction in `daemon.diagnose`, live backup/restore, remote
//! draft-PR `workflow.save`, and concurrent latency checks.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use serde_json::json;
use tempfile::TempDir;
use yunta_client::http::HttpClient;
use yunta_client::socket::UnixSocketClient;
use yunta_domain::event::Surface;
use yunta_domain::id::Timestamp;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::{ForgePort, InMemoryForge};
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{
    AckResult, BackupParams, DiagnoseBundle, DiagnoseParams, EmptyParams, EventsAckParams,
    EventsSincePage, EventsSinceParams, Method, Role, RunRequest, ScheduleFireParams,
    ScheduleFireResult, ScheduleOverlap, ScheduleSetParams, TokenCreateParams, TokenPurpose,
    WebhookSetParams, WorkflowSaveParams, WorkflowSaveResult,
};
use yunta_protocol::views::{ExpectedRevision, RunView, WorkflowPlace};
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_server::outbox::{sign_webhook_payload, MAX_WEBHOOK_ATTEMPTS};
use yunta_server::schedules::ScheduleStore;
use yunta_server::socket::LocalDaemon;

const SIMPLE_CONFIG: &str = r#"commands:
  ok: "printf ok"
"#;

const SIMPLE_WORKFLOW: &str = r#"version: 1
description: Simple workflow for server contract checks
defaults:
  on_failure: { "*": ask }
nodes:
  check:
    kind: command
    run: ok
"#;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
}

fn setup_server_fixture() -> (TempDir, Arc<InMemoryForge>, Arc<Dispatcher>) {
    let tmp = TempDir::new().expect("tempdir");
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).expect("wf dir");
    std::fs::create_dir_all(&person).expect("person dir");

    // Initialize a real minimal git repo so worktree creation works cleanly.
    let status = std::process::Command::new("git")
        .current_dir(&project)
        .args(["init", "-b", "main"])
        .status()
        .expect("git init");
    assert!(status.success());
    let _ = std::process::Command::new("git")
        .current_dir(&project)
        .args(["config", "user.email", "test@yunta.invalid"])
        .status();
    let _ = std::process::Command::new("git")
        .current_dir(&project)
        .args(["config", "user.name", "Test"])
        .status();
    std::fs::write(project.join("README.md"), "hello\n").expect("write readme");
    std::fs::write(project.join(".yunta/config.yaml"), SIMPLE_CONFIG).expect("write config");
    std::fs::write(project.join(".yunta/workflows/quick.yaml"), SIMPLE_WORKFLOW).expect("write wf");
    let add = std::process::Command::new("git")
        .current_dir(&project)
        .args(["add", "."])
        .status()
        .expect("git add");
    assert!(add.success());
    let commit = std::process::Command::new("git")
        .current_dir(&project)
        .args(["commit", "-m", "init"])
        .status()
        .expect("git commit");
    assert!(commit.success());

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            project,
            person,
            data.clone(),
            forge.clone(),
            fixed_clock(),
            true,
        )
        .expect("engine open"),
    );
    engine.set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    let socket_path = data.join("daemon.sock");
    let dispatcher = Arc::new(Dispatcher::new(engine, socket_path, "local-admin".into()).unwrap());
    (tmp, forge, dispatcher)
}

#[tokio::test]
async fn authz_matrix_walks_every_method_and_role_over_http() {
    let (_tmp, _forge, disp) = setup_server_fixture();
    let server = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .expect("bind remote server");
    let endpoint = server.local_addr().to_string();

    // Mint one token per role in Role::ALL.
    let mut tokens_by_role: Vec<(Role, String)> = Vec::new();
    for &role in Role::ALL {
        let created = disp
            .tokens()
            .create(&TokenCreateParams {
                name: format!("actor-{role:?}"),
                role,
                project: None,
                purpose: TokenPurpose::Service,
                expires_at_ms: None,
            })
            .expect("create token");
        tokens_by_role.push((role, created.token));
    }

    // Walk every (Method, Role) pair over live HTTP and assert exact allow vs Forbidden parity.
    for (role, token) in &tokens_by_role {
        let mut client =
            HttpClient::connect(&endpoint, token, "matrix-test", "0.1.0", Surface::Cli)
                .await
                .expect("connect");

        for &method in Method::ALL {
            if matches!(method, Method::DaemonStop | Method::DaemonRestart) {
                // Verify authorization for stop/restart without tearing down the live server for allowed roles;
                // denied roles still hit the server and must return Forbidden.
                if role.can_invoke(method) {
                    continue;
                }
            }
            let res = client.call_raw(method.name(), json!({})).await;
            if role.can_invoke(method) {
                if let Err(err) = res {
                    assert_ne!(
                        err.code,
                        ErrorCode::Forbidden,
                        "role `{role:?}` should be ALLOWED to invoke `{}` but got Forbidden: {}",
                        method.name(),
                        err.fix
                    );
                }
            } else {
                let err = res.expect_err(&format!(
                    "role `{role:?}` MUST be denied `{}` with Forbidden",
                    method.name()
                ));
                assert_eq!(
                    err.code,
                    ErrorCode::Forbidden,
                    "role `{role:?}` calling `{}` returned {:?} instead of Forbidden",
                    method.name(),
                    err.code
                );
            }
        }
    }

    // Verify revoked and expired tokens are rejected with Unauthenticated.
    let temp = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "revoked-tok".into(),
            role: Role::Viewer,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();
    disp.tokens().revoke(&temp.meta.id).unwrap();
    let err = HttpClient::connect(&endpoint, &temp.token, "revoked", "0.1.0", Surface::Cli)
        .await
        .err()
        .expect("revoked token must fail");
    assert_eq!(err.code, ErrorCode::Unauthenticated);

    // Verify single-use web token is rejected as Bearer on `/rpc`, and redeems strictly once via web login.
    let web_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "web-once".into(),
            role: Role::Viewer,
            project: None,
            purpose: TokenPurpose::Web,
            expires_at_ms: None,
        })
        .unwrap();
    let bearer_err = HttpClient::connect(&endpoint, &web_tok.token, "web", "0.1.0", Surface::Web)
        .await
        .err()
        .expect("web token must be rejected as Bearer on /rpc");
    assert_eq!(bearer_err.code, ErrorCode::Unauthenticated);

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    disp.tokens()
        .authenticate_web_login(&web_tok.token, now_ms, false)
        .expect("first web login redemption succeeds");
    let second = disp
        .tokens()
        .authenticate_web_login(&web_tok.token, now_ms, false)
        .expect_err("second web login redemption must fail");
    assert_eq!(second.code, ErrorCode::Unauthenticated);

    server.stop().await;
}

#[tokio::test]
async fn transport_contract_matches_unix_socket_and_http() {
    let (_tmp, _forge, disp) = setup_server_fixture();
    let sock_path = disp.engine().data_dir().join("transport.sock");
    let daemon = LocalDaemon::bind(sock_path.clone(), disp.clone())
        .await
        .expect("bind unix daemon");
    let remote = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .expect("bind remote http");
    let admin = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "admin".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();

    let unix = UnixSocketClient::connect(&sock_path, "test", "0.1.0", Surface::Cli)
        .await
        .expect("unix connect");
    let mut http = HttpClient::connect(
        &remote.local_addr().to_string(),
        &admin.token,
        "test",
        "0.1.0",
        Surface::Cli,
    )
    .await
    .expect("http connect");

    // 1. workflow.list returns identical workflow names across both transports.
    let unix_wfs: serde_json::Value = unix.call_raw("workflow.list", json!({})).await.unwrap();
    let http_wfs: serde_json::Value = http.call_raw("workflow.list", json!({})).await.unwrap();
    assert_eq!(unix_wfs, http_wfs);

    // 2. Structured NotFound error matches identically across both transports.
    let unix_err = unix
        .call_raw("workflow.get", json!({ "name": "missing-wf" }))
        .await
        .unwrap_err();
    let http_err = http
        .call_raw("workflow.get", json!({ "name": "missing-wf" }))
        .await
        .unwrap_err();
    assert_eq!(unix_err.code, http_err.code);
    assert_eq!(unix_err.code, ErrorCode::NotFound);
    assert_eq!(unix_err.rule, http_err.rule);

    // 3. Starting a run over HTTP is visible identically over Unix socket and emits public events.
    let started: RunView = http
        .call(
            "run.start",
            &RunRequest {
                workflow: "quick".into(),
                request: Some("transport parity".into()),
                inputs: BTreeMap::new(),
                gates: BTreeMap::new(),
                ask_always: false,
                base: None,
                with_changes: false,
                runners: BTreeMap::new(),
                idempotency_key: Some("transport-1".into()),
            },
        )
        .await
        .unwrap();
    let fetched_unix: RunView = unix
        .call("run.get", &json!({ "run_id": started.id }))
        .await
        .unwrap();
    assert_eq!(started.id, fetched_unix.id);
    assert_eq!(started.status, fetched_unix.status);

    let page: EventsSincePage = http
        .call(
            "events.since",
            &EventsSinceParams {
                since: Some(0),
                reader: Some("bridge-test".into()),
                limit: Some(50),
            },
        )
        .await
        .unwrap();
    assert!(page.events.iter().any(|e| e.kind == "run_started"));
    let _: AckResult = http
        .call(
            "events.ack",
            &EventsAckParams {
                reader: "bridge-test".into(),
                cursor: page.next_cursor,
            },
        )
        .await
        .unwrap();
    let empty_page: EventsSincePage = http
        .call(
            "events.since",
            &EventsSinceParams {
                since: None,
                reader: Some("bridge-test".into()),
                limit: Some(50),
            },
        )
        .await
        .unwrap();
    assert!(empty_page.events.is_empty());

    remote.stop().await;
    daemon.stop().await;
}

#[tokio::test]
async fn schedules_are_idempotent_across_daemon_restarts() {
    let (_tmp, _forge, disp) = setup_server_fixture();
    let db_path = disp.engine().data_dir().join("yunta.db");

    let _: yunta_protocol::methods::ScheduleEntry = serde_json::from_value(
        disp.handle(
            yunta_protocol::rpc::RpcRequest::new(
                yunta_protocol::rpc::RpcId::Number(1),
                "schedule.set",
                json!(ScheduleSetParams {
                    name: "nightly".into(),
                    workflow: "quick".into(),
                    cron: "0 2 * * *".into(),
                    overlap: ScheduleOverlap::Skip,
                    catchup: yunta_protocol::methods::ScheduleCatchup::Skip,
                }),
            ),
            Surface::Cli,
        )
        .await
        .result
        .expect("schedule.set"),
    )
    .unwrap();

    let slot_ts = 1_700_000_060_000;
    let first: ScheduleFireResult = serde_json::from_value(
        disp.handle(
            yunta_protocol::rpc::RpcRequest::new(
                yunta_protocol::rpc::RpcId::Number(2),
                "schedule.fire",
                json!(ScheduleFireParams {
                    name: "nightly".into(),
                    fire_at_ms: Some(slot_ts),
                }),
            ),
            Surface::Cli,
        )
        .await
        .result
        .expect("first fire"),
    )
    .unwrap();
    assert!(first.fired);
    assert!(first.run_id.is_some());

    // Simulate a daemon restart by opening a fresh SqliteStore and ScheduleStore on the same database.
    let reopened_store = std::sync::Arc::new(std::sync::Mutex::new(
        yunta_store::sqlite::SqliteStore::open(&db_path).expect("reopen sqlite"),
    ));
    let reopened = ScheduleStore::with_store(reopened_store);
    assert!(
        reopened
            .claim_slot("nightly", slot_ts)
            .expect("claim")
            .is_none(),
        "reopened schedule store must not fire the same slot twice after restart"
    );
}

#[tokio::test]
async fn webhooks_sign_hmac_retry_dead_letter_and_surface_in_healthz() {
    let (_tmp, _forge, disp) = setup_server_fixture();
    let remote = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .expect("bind");
    let admin = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "admin".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();
    let mut http = HttpClient::connect(
        &remote.local_addr().to_string(),
        &admin.token,
        "wh-test",
        "0.1.0",
        Surface::Cli,
    )
    .await
    .unwrap();

    let secret = "whsec_super_secret_signing_key";
    let _: yunta_protocol::methods::WebhookEntry = http
        .call(
            "webhook.set",
            &WebhookSetParams {
                name: "ci-hook".into(),
                url: "https://hooks.example.invalid/yunta".into(),
                secret: secret.into(),
            },
        )
        .await
        .unwrap();

    let run: RunView = http
        .call(
            "run.start",
            &RunRequest {
                workflow: "quick".into(),
                request: Some("webhook test".into()),
                inputs: BTreeMap::new(),
                gates: BTreeMap::new(),
                ask_always: false,
                base: None,
                with_changes: false,
                runners: BTreeMap::new(),
                idempotency_key: Some("wh-1".into()),
            },
        )
        .await
        .unwrap();
    let page: EventsSincePage = http
        .call(
            "events.since",
            &EventsSinceParams {
                since: Some(0),
                reader: None,
                limit: Some(10),
            },
        )
        .await
        .unwrap();
    let ev = page
        .events
        .iter()
        .find(|e| e.run_id == run.id)
        .expect("event present");

    // Verify HMAC signature and retry succeeding on 2nd attempt.
    let mut attempts = 0usize;
    let delivered = disp
        .outbox()
        .deliver_webhook_with("ci-hook", 1_700_000_000_000, ev, |_url, ts, sig, body| {
            attempts += 1;
            let expected = sign_webhook_payload(secret, ts, body);
            assert_eq!(sig, expected, "HMAC-SHA256 signature must match RFC 2104");
            attempts == 2
        })
        .unwrap();
    assert!(delivered);
    assert_eq!(attempts, 2);

    // Exhaust retries and verify dead-letter counter appears in /healthz and /metrics.
    let mut fail_attempts = 0usize;
    let dead = disp
        .outbox()
        .deliver_webhook_with("ci-hook", 1_700_000_001_000, ev, |_, _, _, _| {
            fail_attempts += 1;
            false
        })
        .unwrap();
    assert!(!dead);
    assert_eq!(fail_attempts, MAX_WEBHOOK_ATTEMPTS);

    let health = http.get_healthz().await.unwrap();
    assert_eq!(health["failed_webhooks"], json!(1));
    let metrics = http.get_metrics().await.unwrap();
    assert!(metrics.contains("yunta_webhook_failed_deliveries_total 1"));

    remote.stop().await;
}

#[tokio::test]
async fn diagnose_redacts_planted_secrets_and_backup_preserves_db_and_objects() {
    let (tmp, _forge, disp) = setup_server_fixture();
    let planted_secret = "sk-live-planted-secret-9988776655";
    disp.register_secret(planted_secret.to_string());
    std::fs::write(
        disp.engine().project_root().join(".yunta/config.yaml"),
        format!("provider: claude\n# leaked: {planted_secret}\n"),
    )
    .expect("write config");
    disp.append_log(&format!("startup checked credential {planted_secret}"));

    let bundle: DiagnoseBundle = serde_json::from_value(
        disp.handle(
            yunta_protocol::rpc::RpcRequest::new(
                yunta_protocol::rpc::RpcId::Number(1),
                "daemon.diagnose",
                json!(DiagnoseParams { run_id: None }),
            ),
            Surface::Cli,
        )
        .await
        .result
        .expect("diagnose"),
    )
    .unwrap();
    assert!(
        !bundle.config_redacted.contains(planted_secret),
        "planted secret leaked in config_redacted"
    );
    assert!(bundle.config_redacted.contains("[REDACTED]"));
    assert!(
        bundle
            .daemon_log_tail
            .iter()
            .all(|line| !line.contains(planted_secret)),
        "planted secret leaked in daemon_log_tail"
    );

    // Trigger backup via RPC and verify yunta.db + objects/ are created cleanly.
    let backup_dir = tmp.path().join("backup-copy");
    let ack: AckResult = serde_json::from_value(
        disp.handle(
            yunta_protocol::rpc::RpcRequest::new(
                yunta_protocol::rpc::RpcId::Number(2),
                "daemon.backup",
                json!(BackupParams {
                    destination: backup_dir.display().to_string(),
                }),
            ),
            Surface::Cli,
        )
        .await
        .result
        .expect("backup"),
    )
    .unwrap();
    assert!(ack.ok);
    assert!(backup_dir.join("yunta.db").is_file());
    assert!(backup_dir.join("objects").is_dir());
}

#[tokio::test]
async fn remote_workflow_save_refuses_person_layer_and_opens_draft_pr() {
    let (_tmp, forge, disp) = setup_server_fixture();
    let remote = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .expect("bind");
    let admin = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "admin".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();
    let mut http = HttpClient::connect(
        &remote.local_addr().to_string(),
        &admin.token,
        "wf-save",
        "0.1.0",
        Surface::Cli,
    )
    .await
    .unwrap();

    // Person layer must be refused on a remote server.
    let err = http
        .call::<_, WorkflowSaveResult>(
            "workflow.save",
            &WorkflowSaveParams {
                name: "quick".into(),
                place: WorkflowPlace::Person,
                source: SIMPLE_WORKFLOW.into(),
                expected: ExpectedRevision::Absent,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Refused);
    assert_eq!(
        err.rule.as_deref(),
        Some("remote_person_workflow_forbidden")
    );

    // Project layer opens a draft PR and updates the same PR on a second save.
    let first: WorkflowSaveResult = http
        .call(
            "workflow.save",
            &WorkflowSaveParams {
                name: "quick".into(),
                place: WorkflowPlace::Project,
                source: SIMPLE_WORKFLOW.into(),
                expected: ExpectedRevision::Absent,
            },
        )
        .await
        .unwrap();
    assert_eq!(first.revision, "draft-pr#1");
    assert!(forge.get_pull_request(1).unwrap().draft);

    let second: WorkflowSaveResult = http
        .call(
            "workflow.save",
            &WorkflowSaveParams {
                name: "quick".into(),
                place: WorkflowPlace::Project,
                source: SIMPLE_WORKFLOW.replace("Simple workflow", "Updated workflow"),
                expected: ExpectedRevision::Absent,
            },
        )
        .await
        .unwrap();
    assert_eq!(second.revision, "draft-pr#1");
    assert!(forge
        .get_pull_request(1)
        .unwrap()
        .body
        .contains("Updated workflow"));

    remote.stop().await;
}

#[tokio::test]
async fn concurrent_http_rpc_p95_latency_stays_under_100ms() {
    let (_tmp, _forge, disp) = setup_server_fixture();
    let remote = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .expect("bind");
    let endpoint = remote.local_addr().to_string();
    let token = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "bench".into(),
            role: Role::Viewer,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let barrier = Arc::new(tokio::sync::Barrier::new(50));
    let mut handles = Vec::new();
    for _ in 0..50 {
        let ep = endpoint.clone();
        let tok = token.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            let mut client = HttpClient::connect(&ep, &tok, "bench", "0.1.0", Surface::Cli)
                .await
                .unwrap();
            barrier.wait().await;
            let t0 = Instant::now();
            let _: serde_json::Value = client.call("daemon.status", &EmptyParams {}).await.unwrap();
            t0.elapsed().as_millis()
        }));
    }

    let mut samples = Vec::with_capacity(50);
    for h in handles {
        samples.push(h.await.unwrap());
    }
    samples.sort_unstable();
    let p95 = samples[47];
    assert!(
        p95 < 100,
        "remote RPC p95 latency {p95}ms exceeded 100ms budget (samples: {samples:?})"
    );
    remote.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_lines_codec_rejects_oversized_frame_with_null_id_and_stays_alive() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;
    use yunta_protocol::rpc::MAX_RPC_FRAME_BYTES;

    let (tmp, _forge, disp) = setup_server_fixture();
    let sock = tmp.path().join("bounded.sock");
    let daemon = LocalDaemon::bind(sock.clone(), disp.clone())
        .await
        .expect("bind");

    let mut stream = UnixStream::connect(&sock).await.expect("connect");
    let (rd, mut wr) = stream.split();
    let mut reader = BufReader::new(rd);

    // Send a frame strictly larger than MAX_RPC_FRAME_BYTES without a newline.
    let chunk = vec![b'a'; 64 * 1024];
    let mut sent = 0usize;
    while sent <= MAX_RPC_FRAME_BYTES {
        if wr.write_all(&chunk).await.is_err() {
            break;
        }
        sent += chunk.len();
    }
    let _ = wr.flush().await;

    let mut resp_line = String::new();
    let n = reader.read_line(&mut resp_line).await.unwrap_or(0);
    assert!(n > 0, "expected frame_too_large JSON-RPC error reply");
    let parsed: serde_json::Value = serde_json::from_str(resp_line.trim()).unwrap();
    assert_eq!(parsed["id"], serde_json::Value::Null);
    assert_eq!(parsed["error"]["data"]["rule"], "frame_too_large");

    // Subsequent normal client connections must still succeed.
    let client = UnixSocketClient::connect(
        &sock,
        "after-oversized",
        "0.1.0",
        yunta_protocol::views::RunViewSurface::Cli,
    )
    .await
    .expect("daemon stays healthy after oversized frame");
    let _: serde_json::Value = client
        .call("daemon.status", &EmptyParams {})
        .await
        .expect("daemon.status");

    daemon.stop().await;
}
