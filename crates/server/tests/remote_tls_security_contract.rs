//! End-to-end TLS 1.3 (`https://` + `wss://` + mTLS), remote reverse-proxy `Host`
//! handling, CSPRNG bearer tokens, persistent `0600` Ed25519 signing keys,
//! `bridge_relay` privilege separation, RFC 7515 EdDSA gateway JWTs, `max_tokens`
//! cap enforcement, and zero-buffering SSE streaming contract tests.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::CertificateDer;
use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::Connector;
use yunta_client::http::HttpClient;
use yunta_domain::event::Surface;
use yunta_domain::id::Timestamp;
use yunta_domain::policy::{verify_ed25519_raw, PolicyKeyPair};
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{DecisionResolveResult, Role, TokenCreateParams, TokenPurpose};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_server::gateway::{GatewayConfig, GatewayState, RunTokenClaims};
use yunta_server::http::RemoteServer;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
}

fn setup_git_project(dir: &std::path::Path) {
    std::fs::create_dir_all(dir.join(".yunta")).unwrap();
    std::fs::write(dir.join("README.md"), "tls-test\n").unwrap();
    std::fs::write(dir.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@yunta.invalid"][..],
        &["config", "user.name", "Test"][..],
        &["add", "."][..],
        &["commit", "-m", "init"][..],
    ] {
        let st = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success());
    }
}

fn setup_dispatcher() -> (TempDir, Arc<Dispatcher>) {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    setup_git_project(&project);
    std::fs::create_dir_all(&person).unwrap();

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            project,
            person,
            data.clone(),
            forge,
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp = Arc::new(Dispatcher::new(engine, data.join("daemon.sock"), "admin".into()).unwrap());
    (tmp, disp)
}

struct TestPki {
    ca_pem: String,
    server_cert_pem: String,
    server_key_pem: String,
    client_identity_pem: String,
}

fn generate_test_pki() -> TestPki {
    let mut ca_params = rcgen::CertificateParams::default();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
    ];
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);

    let mut srv_params =
        rcgen::CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .unwrap();
    srv_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let srv_key = rcgen::KeyPair::generate().unwrap();
    let srv_cert = srv_params.signed_by(&srv_key, &issuer).unwrap();

    let mut cli_params = rcgen::CertificateParams::new(vec!["bridge-client".to_string()]).unwrap();
    cli_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
    let cli_key = rcgen::KeyPair::generate().unwrap();
    let cli_cert = cli_params.signed_by(&cli_key, &issuer).unwrap();

    let client_identity_pem = format!("{}\n{}", cli_cert.pem(), cli_key.serialize_pem());
    TestPki {
        ca_pem: ca_cert.pem(),
        server_cert_pem: srv_cert.pem(),
        server_key_pem: srv_key.serialize_pem(),
        client_identity_pem,
    }
}

#[tokio::test]
async fn tls_https_wss_and_mtls_enforce_real_encryption_without_downgrade() {
    let (_tmp, disp) = setup_dispatcher();
    let pki = generate_test_pki();

    let tls_srv = RemoteServer::bind_tls_pem(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        Arc::clone(&disp),
        pki.server_cert_pem.as_bytes(),
        pki.server_key_pem.as_bytes(),
        None,
    )
    .await
    .expect("bind TLS 1.3 server");
    assert!(tls_srv.is_tls());
    let tls_addr = tls_srv.local_addr();
    let https_url = format!("https://127.0.0.1:{}", tls_addr.port());

    let admin_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "tls-admin".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    // 1. Connecting with `https://` WITHOUT trusting the custom CA MUST fail (no cleartext fallback, no skip-verify).
    let untrusted = HttpClient::connect(&https_url, &admin_tok, "cli", "0.1.0", Surface::Cli).await;
    assert!(
        untrusted.is_err(),
        "https:// against untrusted self-signed cert must fail"
    );

    // 2. Connecting with `https://` + trusted CA succeeds over real TLS 1.3.
    let client = HttpClient::connect_with_ca_pem(
        &https_url,
        &admin_tok,
        pki.ca_pem.as_bytes(),
        "cli",
        "0.1.0",
        Surface::Cli,
    )
    .await
    .expect("HTTPS connect with custom CA");
    let health = client.get_healthz().await.expect("HTTPS GET /healthz");
    assert_eq!(health["ok"], json!(true));
    let status = client
        .call_raw("daemon.status", json!({}))
        .await
        .expect("HTTPS POST /rpc daemon.status");
    assert!(status.get("version").is_some());

    // 3. `https://` against a plain-HTTP listener MUST fail (never silently strips `https://`).
    let plain_srv = RemoteServer::bind(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        Arc::clone(&disp),
    )
    .await
    .unwrap();
    let plain_as_https = format!("https://127.0.0.1:{}", plain_srv.local_addr().port());
    let downgrade_err = HttpClient::connect_with_ca_pem(
        &plain_as_https,
        &admin_tok,
        pki.ca_pem.as_bytes(),
        "cli",
        "0.1.0",
        Surface::Cli,
    )
    .await;
    assert!(
        downgrade_err.is_err(),
        "https:// must never silently fall back to cleartext HTTP"
    );
    plain_srv.stop().await;

    // 4. Real `wss://` subscription receives live push frames over TLS 1.3.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(pki.ca_pem.as_bytes()) {
        roots.add(cert.unwrap()).unwrap();
    }
    let client_tls_cfg = Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth(),
    );
    let mut ws_req = format!("wss://127.0.0.1:{}/ws", tls_addr.port())
        .into_client_request()
        .unwrap();
    ws_req.headers_mut().insert(
        "Authorization",
        format!("Bearer {admin_tok}").parse().unwrap(),
    );
    let (mut ws_stream, _) = tokio_tungstenite::connect_async_tls_with_config(
        ws_req,
        None,
        false,
        Some(Connector::Rustls(client_tls_cfg)),
    )
    .await
    .expect("connect wss://");

    ws_stream
        .send(WsMessage::Text(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "subscribe",
                "params": { "topic": "runs" }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let sub_ack = ws_stream.next().await.unwrap().unwrap();
    assert!(sub_ack.into_text().unwrap().contains("\"runs\""));

    let wf_yaml = "version: 1\ndescription: wss test\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  g:\n    kind: gate\n    options:\n      - id: ok\n        label: ok\n";
    let save = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(1),
                "workflow.save",
                json!({
                    "name": "wss-wf",
                    "place": yunta_protocol::views::WorkflowPlace::Project,
                    "source": wf_yaml,
                    "expected": yunta_protocol::views::ExpectedRevision::Absent
                }),
            ),
            Surface::Cli,
        )
        .await;
    assert!(save.error.is_none());
    let started = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(2),
                "run.start",
                json!({ "workflow": "wss-wf" }),
            ),
            Surface::Cli,
        )
        .await;
    assert!(started.error.is_none());

    let pushed = tokio::time::timeout(Duration::from_secs(3), ws_stream.next())
        .await
        .expect("timed out waiting for wss:// live push")
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    assert!(
        pushed.contains("subscription.event"),
        "expected live push over wss://, got {pushed}"
    );
    drop(ws_stream);
    tls_srv.stop().await;

    // 5. Mutual TLS (mTLS) rejects clients without a CA-signed certificate and accepts clients with one.
    let mtls_srv = RemoteServer::bind_tls_pem(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        Arc::clone(&disp),
        pki.server_cert_pem.as_bytes(),
        pki.server_key_pem.as_bytes(),
        Some(pki.ca_pem.as_bytes()),
    )
    .await
    .expect("bind mTLS server");
    let mtls_url = format!("https://127.0.0.1:{}", mtls_srv.local_addr().port());

    let no_cert = HttpClient::connect_with_ca_pem(
        &mtls_url,
        &admin_tok,
        pki.ca_pem.as_bytes(),
        "cli",
        "0.1.0",
        Surface::Cli,
    )
    .await;
    assert!(
        no_cert.is_err(),
        "mTLS server must reject client without a client certificate"
    );

    let with_cert = HttpClient::connect_with_tls_pem(
        &mtls_url,
        &admin_tok,
        Some(pki.ca_pem.as_bytes()),
        Some(pki.client_identity_pem.as_bytes()),
        "bridge",
        "0.1.0",
        Surface::Bridge,
    )
    .await
    .expect("mTLS connect with valid client identity");
    let mtls_status = with_cert
        .call_raw("daemon.status", json!({}))
        .await
        .unwrap();
    assert!(mtls_status.get("version").is_some());
    mtls_srv.stop().await;
}

#[tokio::test]
async fn remote_mode_allows_reverse_proxy_host_on_loopback_while_blocking_foreign_origin() {
    let (_tmp, disp) = setup_dispatcher();
    let srv = RemoteServer::bind(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        Arc::clone(&disp),
    )
    .await
    .unwrap();
    let addr = srv.local_addr();

    let tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "proxy-client".into(),
            role: Role::Viewer,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let rpc_body = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "daemon.status",
        "params": {}
    }))
    .unwrap();

    // Authenticated POST /rpc with reverse-proxy Host header MUST succeed even on 127.0.0.1 bind.
    let (st_ok, _, body_ok) = raw_send(
        addr,
        &format!(
            "POST /rpc HTTP/1.1\r\nHost: yunta.corp.example\r\nAuthorization: Bearer {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{rpc_body}",
            rpc_body.len()
        ),
    )
    .await;
    assert_eq!(st_ok, 200);
    assert!(String::from_utf8_lossy(&body_ok).contains("\"result\""));

    // Reverse-proxy X-Forwarded-Proto: https advertises wss://yunta.corp.example in CSP.
    let (st_spa, hdr_spa, _) = raw_send(
        addr,
        "GET / HTTP/1.1\r\nHost: yunta.corp.example\r\nX-Forwarded-Proto: https\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(st_spa, 200);
    assert!(
        hdr_spa
            .to_ascii_lowercase()
            .contains("connect-src 'self' wss://yunta.corp.example"),
        "expected wss:// CSP for proxied HTTPS host, got:\n{hdr_spa}"
    );

    // Mismatched Origin MUST still be refused 403.
    let (st_origin, _, _) = raw_send(
        addr,
        &format!(
            "POST /rpc HTTP/1.1\r\nHost: yunta.corp.example\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{rpc_body}",
            rpc_body.len()
        ),
    )
    .await;
    assert_eq!(st_origin, 403);

    srv.stop().await;
}

#[tokio::test]
async fn security_hardening_csprng_tokens_persistent_signing_key_and_bridge_relay_rbac() {
    let (tmp1, disp1) = setup_dispatcher();
    let data1 = tmp1.path().join("data");

    // 1. CSPRNG tokens: identical inputs produce unpredictable distinct secrets without leaking name.
    let t1 = disp1
        .tokens()
        .create(&TokenCreateParams {
            name: "secret-service-name".into(),
            role: Role::Viewer,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();
    let t2 = disp1
        .tokens()
        .create(&TokenCreateParams {
            name: "secret-service-name".into(),
            role: Role::Viewer,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();
    assert_ne!(t1.token, t2.token);
    assert!(
        !t1.token.contains("secret-service-name"),
        "token secret should carry pure random entropy rather than token name"
    );
    assert!(
        t1.token.len() >= 70,
        "expected 256-bit hex entropy in token"
    );

    // 2. Persistent OS-random Ed25519 signing key (0600 on Unix, never hardcoded [0x59; 32], survives restart).
    let key_file = data1.join("signing.key");
    assert!(key_file.is_file(), "signing.key must be persisted on disk");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "signing.key must have 0600 permissions");
    }
    let fixed_seed_pk = PolicyKeyPair::from_seed("fixed-seed", [0x59; 32]).public_key_bytes();
    let pk1 = disp1.policy().keypair().public_key_bytes();
    let kid1 = disp1.policy().keypair().key_id().to_string();
    assert_ne!(
        pk1, fixed_seed_pk,
        "server key must never use a hardcoded seed"
    );

    // Reloading a second Dispatcher over the same data_dir loads the exact same signing key.
    let engine_reload = Arc::new(
        Engine::open(
            tmp1.path().join("project"),
            tmp1.path().join("person"),
            data1.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp1.path().join("home")),
        )
        .unwrap(),
    );
    let disp_reload =
        Dispatcher::new(engine_reload, data1.join("daemon.sock"), "admin".into()).unwrap();
    assert_eq!(disp_reload.policy().keypair().public_key_bytes(), pk1);
    assert_eq!(disp_reload.policy().keypair().key_id(), kid1);

    // A separate data_dir generates a distinct random keypair.
    let (_tmp2, disp2) = setup_dispatcher();
    assert_ne!(disp2.policy().keypair().public_key_bytes(), pk1);

    // 3. BridgeRelay privilege separation on `token.create`.
    let bridge_auth = AuthContext::remote_principal(
        "github-bridge".into(),
        Role::BridgeRelay,
        Some("default".into()),
    );

    // BridgeRelay MUST NOT mint Service Admin or Service Viewer tokens.
    for target_role in ["admin", "viewer"] {
        let resp = disp1
            .handle_with_auth(
                RpcRequest::new(
                    RpcId::Number(1),
                    "token.create",
                    json!({ "name": "escalate", "role": target_role, "purpose": "service" }),
                ),
                Surface::Bridge,
                &bridge_auth,
            )
            .await;
        assert_eq!(
            resp.error.as_ref().map(|e| e.code),
            Some(ErrorCode::Forbidden.json_rpc_code()),
            "bridge_relay creating service token ({target_role}) must be Forbidden: {resp:?}"
        );
    }

    // BridgeRelay MUST NOT mint Web tokens.
    let web_resp = disp1
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(2),
                "token.create",
                json!({ "name": "web-esc", "role": "viewer", "purpose": "web" }),
            ),
            Surface::Bridge,
            &bridge_auth,
        )
        .await;
    assert_eq!(
        web_resp.error.as_ref().map(|e| e.code),
        Some(ErrorCode::Forbidden.json_rpc_code())
    );

    // BridgeRelay MUST NOT escalate role on GateLink tokens.
    let gate_admin = disp1
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(3),
                "token.create",
                json!({ "name": "gate-esc", "role": "admin", "purpose": "gate_link" }),
            ),
            Surface::Bridge,
            &bridge_auth,
        )
        .await;
    assert_eq!(
        gate_admin.error.as_ref().map(|e| e.code),
        Some(ErrorCode::Forbidden.json_rpc_code())
    );

    // BridgeRelay CAN mint viewer-scoped GateLink tokens (single-use, rejected as Bearer on /rpc).
    let gate_ok = disp1
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(4),
                "token.create",
                json!({ "name": "gate-pr-42", "role": "viewer", "purpose": "gate_link" }),
            ),
            Surface::Bridge,
            &bridge_auth,
        )
        .await;
    assert!(
        gate_ok.error.is_none(),
        "bridge_relay viewer gate_link should succeed: {gate_ok:?}"
    );
    let gate_token = gate_ok.result.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    assert_eq!(
        disp1
            .tokens()
            .authenticate(&gate_token, now_ms)
            .err()
            .map(|e| e.code),
        Some(ErrorCode::Unauthenticated),
        "gate_link token must not authenticate as persistent Bearer API token"
    );
    disp1
        .tokens()
        .authenticate_gate_link(&gate_token, now_ms)
        .expect("first gate_link redemption succeeds");
    assert_eq!(
        disp1
            .tokens()
            .authenticate_gate_link(&gate_token, now_ms)
            .err()
            .map(|e| e.code),
        Some(ErrorCode::Unauthenticated),
        "second gate_link redemption must fail (single-use)"
    );
}

#[tokio::test]
async fn gateway_issues_rfc7515_eddsa_jwt_enforces_max_tokens_and_streams_sse_live() {
    let (_tmp, disp) = setup_dispatcher();
    let release_chunk2 = Arc::new(Notify::new());
    let release_for_srv = Arc::clone(&release_chunk2);

    // Upstream server supporting both JSON usage responses and a synchronized 2-chunk SSE stream.
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    let upstream_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = upstream_listener.accept().await else {
                break;
            };
            let gate = Arc::clone(&release_for_srv);
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty()
                    {
                        break;
                    }
                    if let Some((k, v)) = line.trim().split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 && reader.read_exact(&mut body).await.is_err() {
                    return;
                }
                let parsed: serde_json::Value =
                    serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
                if parsed.get("stream").and_then(|v| v.as_bool()) == Some(true) {
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                    let _ = w.write_all(head.as_bytes()).await;
                    let chunk1 = b"data: {\"type\":\"delta\",\"text\":\"first-chunk\"}\n\n";
                    let _ = w
                        .write_all(format!("{:x}\r\n", chunk1.len()).as_bytes())
                        .await;
                    let _ = w.write_all(chunk1).await;
                    let _ = w.write_all(b"\r\n").await;
                    let _ = w.flush().await;

                    // Hold chunk 2 until the client proves it already received chunk 1 live!
                    gate.notified().await;

                    let chunk2 =
                        b"data: {\"type\":\"message_delta\",\"usage\":{\"input_tokens\":10,\"output_tokens\":20}}\n\n";
                    let _ = w
                        .write_all(format!("{:x}\r\n", chunk2.len()).as_bytes())
                        .await;
                    let _ = w.write_all(chunk2).await;
                    let _ = w.write_all(b"\r\n0\r\n\r\n").await;
                    let _ = w.flush().await;
                } else {
                    let resp = br#"{"ok":true,"usage":{"input_tokens":400,"output_tokens":200}}"#;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp.len()
                    );
                    let _ = w.write_all(head.as_bytes()).await;
                    let _ = w.write_all(resp).await;
                    let _ = w.flush().await;
                }
            });
        }
    });

    disp.gateway()
        .configure(
            GatewayConfig {
                enabled: true,
                upstream_endpoint: upstream_addr.to_string(),
                upstream_path: "/messages".into(),
                provider_api_key: "sk-upstream-secret".into(),
                provider_header: "x-api-key".into(),
            },
            &yunta_sandbox::ca_bundle::CaBundle::default(),
        )
        .unwrap();

    let srv = RemoteServer::bind(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        Arc::clone(&disp),
    )
    .await
    .unwrap();
    let gw_base = format!("http://{}", srv.local_addr());
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. Verify RFC 7515 EdDSA JWT format and cryptographic verification against published JWKS `x`.
    let jwks: serde_json::Value = http
        .get(format!("{gw_base}/.well-known/jwks.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let jwk_x = jwks["keys"][0]["x"].as_str().unwrap();
    let pk_vec = URL_SAFE_NO_PAD.decode(jwk_x).unwrap();
    let pk: [u8; 32] = pk_vec.try_into().unwrap();

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let run_jwt_cap = seed_live_run(&disp, 1);
    let run_jwt = GatewayState::issue_run_token(
        disp.policy().keypair(),
        &RunTokenClaims {
            run_id: run_jwt_cap.clone(),
            actor_id: "alice".into(),
            project: "default".into(),
            allowed_models: vec!["claude-sonnet-4-6".into()],
            max_tokens: Some(1_000),
            expires_at_ms: now_ms + 60_000,
            key_id: disp.policy().keypair().key_id().into(),
        },
    );
    let segments: Vec<&str> = run_jwt.split('.').collect();
    assert_eq!(
        segments.len(),
        3,
        "RFC 7515 JWT must have 3 dot-separated segments"
    );
    let hdr_val: serde_json::Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(segments[0]).unwrap()).unwrap();
    assert_eq!(hdr_val["alg"], json!("EdDSA"));
    assert_eq!(hdr_val["typ"], json!("JWT"));
    let sig_raw = URL_SAFE_NO_PAD.decode(segments[2]).unwrap();
    assert_eq!(sig_raw.len(), 64);
    let signing_input = format!("{}.{}", segments[0], segments[1]);
    assert!(verify_ed25519_raw(signing_input.as_bytes(), &sig_raw, &pk).unwrap());

    // Forged `alg: none` JWT MUST be rejected with 401.
    let none_hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
    let forged = format!("{none_hdr}.{}.{}", segments[1], segments[2]);
    let forged_status = http
        .post(format!("{gw_base}/gateway/messages"))
        .bearer_auth(&forged)
        .json(&json!({"model": "claude-sonnet-4-6"}))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(forged_status.as_u16(), 401);

    // 2. Request declaring `max_tokens > claims.max_tokens` MUST be refused 403.
    let over_cap = http
        .post(format!("{gw_base}/gateway/messages"))
        .bearer_auth(&run_jwt)
        .json(&json!({"model": "claude-sonnet-4-6", "max_tokens": 5_000}))
        .send()
        .await
        .unwrap();
    assert_eq!(over_cap.status().as_u16(), 403);

    // 3. Cumulative usage tracking blocks requests once `claims.max_tokens` (1000) is exhausted.
    let r1 = http
        .post(format!("{gw_base}/gateway/messages"))
        .bearer_auth(&run_jwt)
        .json(&json!({"model": "claude-sonnet-4-6", "max_tokens": 500}))
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status().as_u16(), 200);
    assert_eq!(disp.gateway().recorded_tokens(&run_jwt_cap), 600);

    // Second request asking for 500 more exceeds remaining 400 -> refused 403!
    let r2_over = http
        .post(format!("{gw_base}/gateway/messages"))
        .bearer_auth(&run_jwt)
        .json(&json!({"model": "claude-sonnet-4-6", "max_tokens": 500}))
        .send()
        .await
        .unwrap();
    assert_eq!(r2_over.status().as_u16(), 403);

    // Request within remaining budget (400) succeeds and brings cumulative usage to 1200 >= 1000.
    let r2_ok = http
        .post(format!("{gw_base}/gateway/messages"))
        .bearer_auth(&run_jwt)
        .json(&json!({"model": "claude-sonnet-4-6", "max_tokens": 400}))
        .send()
        .await
        .unwrap();
    assert_eq!(r2_ok.status().as_u16(), 200);
    assert_eq!(disp.gateway().recorded_tokens(&run_jwt_cap), 1_200);

    // Subsequent request is refused even without explicit `max_tokens`.
    let r3_exhausted = http
        .post(format!("{gw_base}/gateway/messages"))
        .bearer_auth(&run_jwt)
        .json(&json!({"model": "claude-sonnet-4-6"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r3_exhausted.status().as_u16(), 403);

    // 4. Zero-buffering SSE streaming: chunk 1 arrives BEFORE upstream is unlocked to emit chunk 2!
    let run_sse = seed_live_run(&disp, 2);
    let sse_jwt = GatewayState::issue_run_token(
        disp.policy().keypair(),
        &RunTokenClaims {
            run_id: run_sse.clone(),
            actor_id: "alice".into(),
            project: "default".into(),
            allowed_models: vec!["claude-sonnet-4-6".into()],
            max_tokens: Some(10_000),
            expires_at_ms: now_ms + 60_000,
            key_id: disp.policy().keypair().key_id().into(),
        },
    );
    let sse_resp = http
        .post(format!("{gw_base}/gateway/messages"))
        .bearer_auth(&sse_jwt)
        .json(&json!({"model": "claude-sonnet-4-6", "stream": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status().as_u16(), 200);
    assert!(sse_resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .starts_with("text/event-stream"));

    let mut sse_stream = sse_resp.bytes_stream();
    let first = tokio::time::timeout(Duration::from_secs(3), sse_stream.next())
        .await
        .expect("timed out waiting for live SSE chunk 1 (gateway must not buffer SSE)")
        .unwrap()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&first).contains("first-chunk"),
        "unexpected first SSE chunk: {}",
        String::from_utf8_lossy(&first)
    );

    // Only now unlock chunk 2 on the upstream server!
    release_chunk2.notify_one();
    let mut rest = Vec::new();
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(3), sse_stream.next())
        .await
        .expect("timed out waiting for SSE chunk 2")
    {
        rest.extend_from_slice(&chunk.unwrap());
    }
    assert!(String::from_utf8_lossy(&rest).contains("message_delta"));
    assert_eq!(disp.gateway().recorded_tokens(&run_sse), 30);

    srv.stop().await;
    upstream_task.abort();
}

fn seed_live_run(disp: &Arc<Dispatcher>, nonce: u128) -> String {
    use yunta_store::traits::EventStore as _;
    let rid = yunta_domain::id::RunId::from_parts(1_700_000_000_000, nonce);
    disp.engine()
        .store_arc()
        .append(&yunta_domain::event::Event {
            run: rid.clone(),
            seq: yunta_domain::id::Seq::FIRST,
            at: yunta_domain::id::Timestamp::from_millis(1_700_000_000_000),
            actor: yunta_domain::event::Actor::engine(),
            body: yunta_domain::event::EventBody::RunCreated {
                target: None,
                project: yunta_domain::id::ProjectId::example(),
                workflow: yunta_domain::id::WorkflowName::parse("ship").unwrap(),
                workflow_digest: yunta_domain::id::Digest::of_bytes(b"ship"),
                config: Box::default(),
                base_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                inputs: std::collections::BTreeMap::new(),
                given_gates: std::collections::BTreeMap::new(),
                work_item_fingerprint: None,
                effective_level: None,
                spend_project: None,
                ask_always: false,
                runner_overrides: std::collections::BTreeMap::new(),
                models: Default::default(),
                merge_repair_item_id: None,
                workflow_pack: None,
                workflow_pack_digest: None,
                project_config_blob: None,
                remote_caller: false,
            },
        })
        .unwrap();
    rid.as_str().to_string()
}

async fn raw_send(addr: SocketAddr, raw: &str) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(raw.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).await.unwrap();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let mut headers = String::new();
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap() == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.trim().split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
        headers.push_str(&line);
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        let _ = reader.read_exact(&mut body).await;
    }
    (status, headers, body)
}

#[tokio::test]
async fn gateway_hardening_chunked_json_cap_fail_closed_claims_concurrent_burst_and_no_redirect() {
    let (_tmp, disp) = setup_dispatcher();
    let burst_gate = Arc::new(Notify::new());
    let burst_entered = Arc::new(Notify::new());
    let burst_gate_srv = Arc::clone(&burst_gate);
    let burst_entered_srv = Arc::clone(&burst_entered);

    // Trap listener verifying the gateway NEVER follows a 307 redirect carrying `x-api-key`.
    let trap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trap_addr = trap_listener.local_addr().unwrap();
    let trap_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let trap_hits_srv = Arc::clone(&trap_hits);
    let trap_task = tokio::spawn(async move {
        while let Ok((_stream, _)) = trap_listener.accept().await {
            trap_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });

    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    let upstream_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = upstream_listener.accept().await else {
                break;
            };
            let gate = Arc::clone(&burst_gate_srv);
            let entered = Arc::clone(&burst_entered_srv);
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty()
                    {
                        break;
                    }
                    if let Some((k, v)) = line.trim().split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 && reader.read_exact(&mut body).await.is_err() {
                    return;
                }
                let parsed: serde_json::Value =
                    serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
                let mode = parsed
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("chunked_json");
                match mode {
                    "redirect" => {
                        let resp = format!(
                            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{trap_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = w.write_all(resp.as_bytes()).await;
                        let _ = w.flush().await;
                    }
                    "hold" => {
                        entered.notify_one();
                        gate.notified().await;
                        let resp =
                            br#"{"ok":true,"usage":{"input_tokens":100,"output_tokens":50}}"#;
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            resp.len()
                        );
                        let _ = w.write_all(head.as_bytes()).await;
                        let _ = w.write_all(resp).await;
                        let _ = w.flush().await;
                    }
                    _ => {
                        // Chunked JSON response with NO Content-Length header!
                        let chunk =
                            br#"{"ok":true,"usage":{"input_tokens":700,"output_tokens":400}}"#;
                        let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                        let _ = w.write_all(head.as_bytes()).await;
                        let _ = w
                            .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                            .await;
                        let _ = w.write_all(chunk).await;
                        let _ = w.write_all(b"\r\n0\r\n\r\n").await;
                        let _ = w.flush().await;
                    }
                }
            });
        }
    });

    disp.gateway()
        .configure(
            GatewayConfig {
                enabled: true,
                upstream_endpoint: upstream_addr.to_string(),
                upstream_path: "/messages".into(),
                provider_api_key: "sk-must-never-leak-on-redirect".into(),
                provider_header: "x-api-key".into(),
            },
            &yunta_sandbox::ca_bundle::CaBundle::default(),
        )
        .unwrap();

    let srv = RemoteServer::bind(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        Arc::clone(&disp),
    )
    .await
    .unwrap();
    let gw_base = format!("http://{}", srv.local_addr());
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .unwrap();

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let make_jwt = |nonce: u128, cap: Option<u64>| {
        let rid = seed_live_run(&disp, nonce);
        let tok = GatewayState::issue_run_token(
            disp.policy().keypair(),
            &RunTokenClaims {
                run_id: rid.clone(),
                actor_id: "alice".into(),
                project: "default".into(),
                allowed_models: vec!["claude-sonnet-4-6".into()],
                max_tokens: cap,
                expires_at_ms: now_ms + 60_000,
                key_id: disp.policy().keypair().key_id().into(),
            },
        );
        (rid, tok)
    };

    // 1. Fail-closed validation: non-JSON, missing model, float max_tokens, and multi-field max_tokens.
    let (_val_run, val_jwt) = make_jwt(10, Some(1_000));
    let non_json = http
        .post(format!("{gw_base}/gateway/messages"))
        .bearer_auth(&val_jwt)
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(non_json.status().as_u16(), 400);

    let missing_model = http
        .post(format!("{gw_base}/gateway/messages"))
        .bearer_auth(&val_jwt)
        .json(&json!({"messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_model.status().as_u16(), 403);

    let float_cap = http
        .post(format!("{gw_base}/gateway/messages"))
        .bearer_auth(&val_jwt)
        .json(&json!({"model": "claude-sonnet-4-6", "max_tokens": 5000.0}))
        .send()
        .await
        .unwrap();
    assert_eq!(float_cap.status().as_u16(), 400);

    let zero_cap = http
        .post(format!("{gw_base}/gateway/messages"))
        .bearer_auth(&val_jwt)
        .json(&json!({"model": "claude-sonnet-4-6", "max_tokens": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(zero_cap.status().as_u16(), 400);

    let multi_field_bypass = http
        .post(format!("{gw_base}/gateway/messages"))
        .bearer_auth(&val_jwt)
        .json(&json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1,
            "max_completion_tokens": 99_999
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(multi_field_bypass.status().as_u16(), 403);

    // 2. Chunked JSON response (no Content-Length) still records usage and blocks subsequent calls.
    let (chunk_run, chunk_jwt) = make_jwt(11, Some(1_000));
    let r_chunked = http
        .post(format!("{gw_base}/gateway/messages"))
        .bearer_auth(&chunk_jwt)
        .json(&json!({"model": "claude-sonnet-4-6", "mode": "chunked_json", "max_tokens": 500}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_chunked.status().as_u16(), 200);
    assert_eq!(disp.gateway().recorded_tokens(&chunk_run), 1_100);
    let r_after_chunked = http
        .post(format!("{gw_base}/gateway/messages"))
        .bearer_auth(&chunk_jwt)
        .json(&json!({"model": "claude-sonnet-4-6", "max_tokens": 10}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_after_chunked.status().as_u16(), 403);

    // 3. Concurrent burst reservation blocks a parallel request exceeding remaining cap.
    let (burst_run, burst_jwt) = make_jwt(12, Some(1_000));
    let http_bg = http.clone();
    let gw_url = format!("{gw_base}/gateway/messages");
    let jwt_bg = burst_jwt.clone();
    let req1 = tokio::spawn(async move {
        http_bg
            .post(&gw_url)
            .bearer_auth(&jwt_bg)
            .json(&json!({"model": "claude-sonnet-4-6", "mode": "hold", "max_tokens": 700}))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    });
    tokio::time::timeout(Duration::from_secs(3), burst_entered.notified())
        .await
        .expect("request 1 did not reach upstream");

    // While request 1 holds 700 tokens in-flight, a concurrent request asking 700 MUST fail 403.
    let req2_status = http
        .post(format!("{gw_base}/gateway/messages"))
        .bearer_auth(&burst_jwt)
        .json(&json!({"model": "claude-sonnet-4-6", "max_tokens": 700}))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16();
    assert_eq!(req2_status, 403);

    burst_gate.notify_one();
    assert_eq!(req1.await.unwrap(), 200);
    assert_eq!(disp.gateway().recorded_tokens(&burst_run), 150);

    // 4. Upstream 307 redirect is NEVER followed (real provider API key never hits redirect target).
    let (_redir_run, redir_jwt) = make_jwt(13, Some(1_000));
    let redir_resp = http
        .post(format!("{gw_base}/gateway/messages"))
        .bearer_auth(&redir_jwt)
        .json(&json!({"model": "claude-sonnet-4-6", "mode": "redirect"}))
        .send()
        .await
        .unwrap();
    assert_eq!(redir_resp.status().as_u16(), 307);
    assert_eq!(
        trap_hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "gateway must never follow redirects carrying provider_api_key"
    );

    // 5. A run with no limit in tokens is refused nothing and still counted: 1,100 tokens a call.
    let (free_run, free_jwt) = make_jwt(14, None);
    for calls in 1..=3 {
        let answered = http
            .post(format!("{gw_base}/gateway/messages"))
            .bearer_auth(&free_jwt)
            .json(&json!({"model": "claude-sonnet-4-6", "max_tokens": 64_000}))
            .send()
            .await
            .unwrap();
        assert_eq!(answered.status().as_u16(), 200);
        assert_eq!(disp.gateway().recorded_tokens(&free_run), 1_100 * calls);
    }

    // 6. A cap taken off a token, or raised, breaks its signature: nothing reaches the upstream.
    let (altered_run, capped_jwt) = make_jwt(15, Some(1_000));
    for cap in [json!(null), json!(9_000_000)] {
        let mut parts: Vec<String> = capped_jwt.split('.').map(str::to_owned).collect();
        let mut claims: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(&parts[1]).unwrap()).unwrap();
        assert_eq!(claims["max_tokens"], json!(1_000));
        claims["max_tokens"] = cap;
        parts[1] = URL_SAFE_NO_PAD.encode(claims.to_string());
        let refused = http
            .post(format!("{gw_base}/gateway/messages"))
            .bearer_auth(parts.join("."))
            .json(&json!({"model": "claude-sonnet-4-6", "max_tokens": 10}))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status().as_u16(), 401);
        let refused: serde_json::Value = refused.json().await.unwrap();
        assert_eq!(refused["rule"], json!("invalid_run_token_signature"));
    }
    assert_eq!(disp.gateway().recorded_tokens(&altered_run), 0);

    srv.stop().await;
    upstream_task.abort();
    trap_task.abort();
}

#[tokio::test]
async fn ws_topic_rbac_cookie_bearer_precedence_tls12_rejection_and_corrupted_key_fail_closed() {
    let (tmp, disp) = setup_dispatcher();
    let pki = generate_test_pki();

    // 1. Corrupted signing.key (including 32-char ASCII typo) causes Dispatcher::new to fail closed.
    let bad_dir = tmp.path().join("bad-key-data");
    std::fs::create_dir_all(&bad_dir).unwrap();
    std::fs::write(
        bad_dir.join("signing.key"),
        "0123456789abcdef0123456789abcdef\n",
    )
    .unwrap();
    let bad_engine = Arc::new(
        Engine::open(
            tmp.path().join("project"),
            tmp.path().join("person"),
            bad_dir.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let bad_disp = Dispatcher::new(bad_engine, bad_dir.join("daemon.sock"), "admin".into());
    assert!(
        bad_disp.is_err(),
        "Dispatcher::new must fail closed on malformed 32-char signing.key"
    );

    // 2. Central RBAC in `Dispatcher::handle_with_auth`: in-process Viewer cannot call `token.revoke`.
    let viewer_auth = AuthContext::remote_principal("viewer-inproc".into(), Role::Viewer, None);
    let inproc_denied = disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(9), "token.revoke", json!({ "id": "tok-1" })),
            Surface::Cli,
            &viewer_auth,
        )
        .await;
    assert_eq!(
        inproc_denied.error.as_ref().map(|e| e.code),
        Some(ErrorCode::Forbidden.json_rpc_code())
    );

    // 3. Over-HTTP project-scoped BridgeRelay RBAC + WS Worker/Deployer subscription isolation + Cookie/Bearer precedence.
    let srv = RemoteServer::bind(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        Arc::clone(&disp),
    )
    .await
    .unwrap();
    let addr = srv.local_addr();
    let endpoint = addr.to_string();

    let bridge_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "alpha-bridge".into(),
            role: Role::BridgeRelay,
            project: Some("alpha".into()),
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let bridge_cli =
        HttpClient::connect(&endpoint, &bridge_tok, "bridge", "0.1.0", Surface::Bridge)
            .await
            .unwrap();
    let cross_proj = bridge_cli
        .call_raw(
            "token.create",
            json!({
                "name": "beta-link",
                "role": "viewer",
                "project": "beta",
                "purpose": "gate_link"
            }),
        )
        .await
        .expect_err("project-scoped bridge_relay cannot mint gate_link for another project");
    assert_eq!(cross_proj.code, ErrorCode::Forbidden);

    let scoped_ok = bridge_cli
        .call_raw(
            "token.create",
            json!({
                "name": "alpha-link",
                "role": "viewer",
                "purpose": "gate_link"
            }),
        )
        .await
        .expect("project-scoped bridge_relay gate_link with omitted project pins its own project");
    assert_eq!(scoped_ok["meta"]["project"], json!("alpha"));

    // Project-scoped Admin MUST NOT escape `auth.project` via `token.create { purpose: "service" }`.
    let alpha_admin_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "alpha-admin".into(),
            role: Role::Admin,
            project: Some("alpha".into()),
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let alpha_admin_cli =
        HttpClient::connect(&endpoint, &alpha_admin_tok, "cli", "0.1.0", Surface::Cli)
            .await
            .unwrap();
    let admin_cross_proj = alpha_admin_cli
        .call_raw(
            "token.create",
            json!({
                "name": "escape-beta",
                "role": "admin",
                "project": "beta",
                "purpose": "service"
            }),
        )
        .await
        .expect_err("project-scoped admin cannot mint service token for another project");
    assert_eq!(admin_cross_proj.code, ErrorCode::Forbidden);

    let admin_pinned = alpha_admin_cli
        .call_raw(
            "token.create",
            json!({
                "name": "alpha-ci",
                "role": "viewer",
                "purpose": "service"
            }),
        )
        .await
        .expect("project-scoped admin minting service token without project pins its own project");
    assert_eq!(admin_pinned["meta"]["project"], json!("alpha"));

    // Worker and Deployer cannot subscribe to `"runs"` or `"run:<id>"` over `/ws`; Worker CAN subscribe to `"workers"`.
    let worker_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "worker-1".into(),
            role: Role::Worker,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let deployer_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "deployer-1".into(),
            role: Role::Deployer,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    for (tok, expect_workers_ok) in [(&worker_tok, true), (&deployer_tok, false)] {
        let mut req = format!("ws://{addr}/ws").into_client_request().unwrap();
        req.headers_mut()
            .insert("Authorization", format!("Bearer {tok}").parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        ws.send(WsMessage::Text(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "subscribe",
                "params": { "topic": "runs" }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        let reply: serde_json::Value =
            serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        assert_eq!(
            reply["error"]["code"],
            json!(ErrorCode::Forbidden.json_rpc_code()),
            "role must be forbidden from subscribing to `runs`: {reply}"
        );

        ws.send(WsMessage::Text(
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "subscribe",
                "params": { "topic": "workers" }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        let w_reply: serde_json::Value =
            serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        let _ = expect_workers_ok;
        assert_eq!(
            w_reply["error"]["code"],
            json!(ErrorCode::Invalid.json_rpc_code()),
            "removed phantom `workers` topic must return invalid/unknown_topic: {w_reply}"
        );
    }

    // Cookie + bogus Bearer on `/ws` with NO Origin MUST reject 401 (never bypass Origin via cookie fallback).
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let sid = disp
        .web_sessions()
        .create_session(AuthContext::local_admin("admin".into()), now_ms)
        .unwrap();
    let (st_smuggle, _, _) = raw_send(
        addr,
        &format!(
            "GET /ws HTTP/1.1\r\nHost: {addr}\r\nCookie: yunta_session={sid}\r\nAuthorization: Bearer bogus\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(
        st_smuggle, 401,
        "bogus Bearer with valid Cookie must fail 401 rather than falling back to cookie without Origin"
    );

    // Non-UTF-8 Origin header returns 400 Bad Request.
    let mut bad_utf8_stream = TcpStream::connect(addr).await.unwrap();
    let mut raw_req = format!("GET / HTTP/1.1\r\nHost: {addr}\r\nOrigin: ").into_bytes();
    raw_req.extend_from_slice(&[0xFF, 0xFE]);
    raw_req.extend_from_slice(b"\r\nConnection: close\r\n\r\n");
    bad_utf8_stream.write_all(&raw_req).await.unwrap();
    bad_utf8_stream.flush().await.unwrap();
    let mut rdr = BufReader::new(bad_utf8_stream);
    let mut st_line = String::new();
    rdr.read_line(&mut st_line).await.unwrap();
    assert!(
        st_line.contains("400"),
        "expected 400 for non-UTF-8 Origin header, got: {st_line}"
    );
    srv.stop().await;

    // 4. HttpClient strictly enforces TLS 1.3 minimum and rejects a TLS 1.2-only server.
    let certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(pki.server_cert_pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
    let key =
        rustls_pki_types::PrivateKeyDer::from_pem_slice(pki.server_key_pem.as_bytes()).unwrap();
    let tls12_cfg = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS12])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap(),
    );
    let tls12_acceptor = tokio_rustls::TlsAcceptor::from(tls12_cfg);
    let tls12_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tls12_addr = tls12_listener.local_addr().unwrap();
    let tls12_task = tokio::spawn(async move {
        if let Ok((stream, _)) = tls12_listener.accept().await {
            let _ = tls12_acceptor.accept(stream).await;
        }
    });
    let tls12_url = format!("https://127.0.0.1:{}", tls12_addr.port());
    let tls12_res = HttpClient::connect_with_ca_pem(
        &tls12_url,
        &worker_tok,
        pki.ca_pem.as_bytes(),
        "cli",
        "0.1.0",
        Surface::Cli,
    )
    .await;
    assert!(
        tls12_res.is_err(),
        "HttpClient must reject TLS 1.2-only servers (TLS 1.3 minimum enforced)"
    );
    tls12_task.abort();
}

#[tokio::test]
async fn gateway_sse_passthrough_normalizes_mixed_case_content_type_and_skips_gzip() {
    let (_tmp, disp) = setup_dispatcher();
    let release_chunk2 = Arc::new(Notify::new());
    let release_for_srv = Arc::clone(&release_chunk2);

    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    let upstream_task = tokio::spawn(async move {
        if let Ok((stream, _)) = upstream_listener.accept().await {
            let (r, mut w) = stream.into_split();
            let mut reader = BufReader::new(r);
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                return;
            }
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = line.trim().split_once(':') {
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0u8; content_len];
            if content_len > 0 && reader.read_exact(&mut body).await.is_err() {
                return;
            }
            // Deliberately emit mixed-case `Text/Event-Stream; charset=utf-8` so the gateway
            // must normalize the media type prefix before CompressionLayer evaluates predicates.
            let head = "HTTP/1.1 200 OK\r\nContent-Type: Text/Event-Stream; charset=utf-8\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            let _ = w.write_all(head.as_bytes()).await;
            let chunk1 = b"data: {\"type\":\"delta\",\"text\":\"mixed-case-first\"}\n\n";
            let _ = w
                .write_all(format!("{:x}\r\n", chunk1.len()).as_bytes())
                .await;
            let _ = w.write_all(chunk1).await;
            let _ = w.write_all(b"\r\n").await;
            let _ = w.flush().await;

            release_for_srv.notified().await;

            let chunk2 =
                b"data: {\"type\":\"message_delta\",\"usage\":{\"input_tokens\":14,\"output_tokens\":26}}\n\n";
            let _ = w
                .write_all(format!("{:x}\r\n", chunk2.len()).as_bytes())
                .await;
            let _ = w.write_all(chunk2).await;
            let _ = w.write_all(b"\r\n0\r\n\r\n").await;
            let _ = w.flush().await;
        }
    });

    disp.gateway()
        .configure(
            GatewayConfig {
                enabled: true,
                upstream_endpoint: upstream_addr.to_string(),
                upstream_path: "/messages".into(),
                provider_api_key: "sk-upstream-secret".into(),
                provider_header: "x-api-key".into(),
            },
            &yunta_sandbox::ca_bundle::CaBundle::default(),
        )
        .unwrap();

    let srv = RemoteServer::bind(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        Arc::clone(&disp),
    )
    .await
    .unwrap();
    let addr = srv.local_addr();

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let sse_run_gzip = seed_live_run(&disp, 20);
    let sse_jwt = GatewayState::issue_run_token(
        disp.policy().keypair(),
        &RunTokenClaims {
            run_id: sse_run_gzip.clone(),
            actor_id: "alice".into(),
            project: "default".into(),
            allowed_models: vec!["claude-sonnet-4-6".into()],
            max_tokens: Some(10_000),
            expires_at_ms: now_ms + 60_000,
            key_id: disp.policy().keypair().key_id().into(),
        },
    );

    let req_body = serde_json::to_string(&json!({
        "model": "claude-sonnet-4-6",
        "stream": true
    }))
    .unwrap();
    let raw_req = format!(
        "POST /gateway/messages HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {sse_jwt}\r\nAccept-Encoding: gzip\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{req_body}",
        req_body.len()
    );

    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(raw_req.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).await.unwrap();
    assert!(
        status_line.starts_with("HTTP/1.1 200"),
        "expected 200 OK for gateway SSE passthrough, got {status_line}"
    );
    let mut headers = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap() == 0 || line.trim().is_empty() {
            break;
        }
        headers.push_str(&line);
    }
    assert!(
        headers.lines().any(|line| {
            line.split_once(':').is_some_and(|(k, v)| {
                k.trim().eq_ignore_ascii_case("content-type")
                    && v.trim() == "text/event-stream; charset=utf-8"
            })
        }),
        "gateway must normalize SSE Content-Type prefix to lowercase text/event-stream, got:\n{headers}"
    );
    assert!(
        !headers.lines().any(|line| {
            line.split_once(':')
                .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case("content-encoding"))
        }),
        "SSE response must never be compressed with Content-Encoding even when Accept-Encoding: gzip is sent:\n{headers}"
    );

    // Chunk 1 must arrive unbuffered before upstream is unlocked to emit chunk 2.
    let mut first_buf = String::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !first_buf.contains("mixed-case-first") {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.unwrap();
            assert!(n > 0, "stream closed before chunk 1 arrived: {first_buf}");
            first_buf.push_str(&line);
        }
    })
    .await
    .expect("timed out waiting for unbuffered SSE chunk 1 under Accept-Encoding: gzip");

    release_chunk2.notify_one();
    let mut tail = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), reader.read_to_end(&mut tail))
        .await
        .expect("timed out waiting for SSE chunk 2")
        .unwrap();
    assert!(
        String::from_utf8_lossy(&tail).contains("message_delta"),
        "missing second SSE event: {}",
        String::from_utf8_lossy(&tail)
    );
    assert_eq!(disp.gateway().recorded_tokens(&sse_run_gzip), 40);

    srv.stop().await;
    upstream_task.abort();
}

#[tokio::test]
async fn wss_client_tls13_mtls_receives_unified_push_empty_decisions_and_initiatives() {
    use yunta_client::ws::WssClient;
    use yunta_domain::initiative::{InitiativeSpec, InitiativeStageSpec, InitiativeState};
    use yunta_protocol::views::{RunView, SubscriptionEvent};

    let (_tmp, disp) = setup_dispatcher();
    let pki = generate_test_pki();
    let srv = RemoteServer::bind_tls_pem(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        Arc::clone(&disp),
        pki.server_cert_pem.as_bytes(),
        pki.server_key_pem.as_bytes(),
        Some(pki.ca_pem.as_bytes()),
    )
    .await
    .expect("bind mTLS remote server");
    let addr = srv.local_addr();
    let endpoint = format!("https://127.0.0.1:{}", addr.port());

    let admin_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "wss-admin".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    // 1. Without mTLS client identity, WSS connect fails closed.
    let no_cert_err = WssClient::connect_with_tls_pem(
        &endpoint,
        &admin_tok,
        Some(pki.ca_pem.as_bytes()),
        None,
        "yunta-test",
        "0.1.0",
        Surface::Desktop,
    )
    .await;
    assert!(
        no_cert_err.is_err(),
        "mTLS WSS server must reject client without identity cert"
    );

    // 2. With valid CA + mTLS client identity PEM, WssClient connects and completes `initialize`.
    let wss = WssClient::connect_with_tls_pem(
        &endpoint,
        &admin_tok,
        Some(pki.ca_pem.as_bytes()),
        Some(pki.client_identity_pem.as_bytes()),
        "yunta-test",
        "0.1.0",
        Surface::Desktop,
    )
    .await
    .expect("connect WssClient over mTLS TLS 1.3");
    assert!(wss.is_connected());

    let mut rx = wss.subscribe_notifications();
    wss.subscribe("runs", None).await.unwrap();
    wss.subscribe("decisions", None).await.unwrap();
    wss.subscribe("initiatives", None).await.unwrap();

    // Save a simple gated workflow locally and start a run over WSS -> triggers RunChanged + non-empty DecisionsChanged.
    let wf_yaml = "version: 1\ndescription: wss push test\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  approve:\n    kind: gate\n    ask: always\n    options:\n      - id: ok\n        label: Approve\n";
    let save = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(1),
                "workflow.save",
                json!({
                    "name": "wss-push-wf",
                    "place": yunta_protocol::views::WorkflowPlace::Project,
                    "source": wf_yaml,
                    "expected": yunta_protocol::views::ExpectedRevision::Absent
                }),
            ),
            Surface::Cli,
        )
        .await;
    assert!(save.error.is_none());
    let started: RunView = wss
        .call("run.start", &json!({ "workflow": "wss-push-wf" }))
        .await
        .unwrap();
    let dec_id = started.decisions[0].id.clone();

    let mut saw_run_changed = false;
    let mut saw_nonempty_decisions = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(saw_run_changed && saw_nonempty_decisions) {
            let notif = rx.recv().await.unwrap();
            match SubscriptionEvent::from_notification(&notif) {
                Some(SubscriptionEvent::RunChanged { change, .. })
                    if change.run_id == started.id =>
                {
                    saw_run_changed = true;
                }
                Some(SubscriptionEvent::DecisionsChanged {
                    run_id, decisions, ..
                }) if run_id == started.id && !decisions.is_empty() => {
                    saw_nonempty_decisions = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("expected RunChanged and non-empty DecisionsChanged over WSS");

    // 2b. Adding a note on the open decision MUST broadcast `DecisionsChanged` with updated `note_count`.
    let _: serde_json::Value = wss
        .call(
            "decision.note",
            &json!({
                "run_id": started.id,
                "decision_id": dec_id,
                "part": yunta_domain::document::Part::Plan,
                "text": "check retry policy"
            }),
        )
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let notif = rx.recv().await.unwrap();
            if let Some(SubscriptionEvent::DecisionsChanged {
                run_id, decisions, ..
            }) = SubscriptionEvent::from_notification(&notif)
            {
                if run_id == started.id
                    && decisions
                        .iter()
                        .any(|d| d.id == dec_id && d.note_count >= 1)
                {
                    break;
                }
            }
        }
    })
    .await
    .expect("decision.note must broadcast DecisionsChanged with updated note_count");

    // 3. Resolve the final open decision -> MUST broadcast `DecisionsChanged` with empty `decisions`!
    let _: DecisionResolveResult = wss
        .call(
            "decision.resolve",
            &json!({
                "run_id": started.id,
                "decision_id": dec_id,
                "option": "ok"
            }),
        )
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let notif = rx.recv().await.unwrap();
            if let Some(SubscriptionEvent::DecisionsChanged {
                run_id, decisions, ..
            }) = SubscriptionEvent::from_notification(&notif)
            {
                if run_id == started.id && decisions.is_empty() {
                    break;
                }
            }
        }
    })
    .await
    .expect("final decision resolution must broadcast empty DecisionsChanged over WSS");

    // 4. Initiative state transitions MUST broadcast `InitiativesChanged` on `"initiatives"`.
    let spec = InitiativeSpec {
        id: "wss-init-1".to_string(),
        description: "WSS initiative push".to_string(),
        stages: vec![InitiativeStageSpec {
            id: "stage-a".to_string(),
            project_id: "default".to_string(),
            workflow: "wss-push-wf".to_string(),
            operation: None,
            after: Vec::new(),
            inputs: std::collections::BTreeMap::new(),
            wait_for: yunta_domain::initiative::StageWaitFor::PrOpened,
            on_upstream_no_changes: yunta_domain::initiative::UpstreamNoChangesPolicy::Skip,
        }],
    };
    let _: serde_json::Value = wss
        .call("initiative.define", &json!({ "spec": spec }))
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let notif = rx.recv().await.unwrap();
            if let Some(SubscriptionEvent::InitiativesChanged {
                topic,
                initiative_id,
                state,
            }) = SubscriptionEvent::from_notification(&notif)
            {
                if topic == "initiatives"
                    && initiative_id == "wss-init-1"
                    && state == InitiativeState::Defined
                {
                    break;
                }
            }
        }
    })
    .await
    .expect("initiative.define must broadcast InitiativesChanged over WSS");

    wss.close();
    assert!(wss.is_closed());
    srv.stop().await;
}

#[tokio::test]
async fn wss_client_zero_subscriber_gate_clear_drop_shutdown_and_reconnect_catchup() {
    use yunta_client::ws::WssClient;
    use yunta_domain::id::RunId;
    use yunta_protocol::views::{RunView, SubscriptionEvent};

    let (_tmp, disp) = setup_dispatcher();
    let pki = generate_test_pki();
    let srv = RemoteServer::bind_tls_pem(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        Arc::clone(&disp),
        pki.server_cert_pem.as_bytes(),
        pki.server_key_pem.as_bytes(),
        Some(pki.ca_pem.as_bytes()),
    )
    .await
    .unwrap();
    let addr = srv.local_addr();
    let endpoint = format!("https://127.0.0.1:{}", addr.port());

    let admin_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "wss-zero-sub".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let wf_yaml = r#"version: 1
description: Gate workflow for zero-subscriber clear and reconnect catch-up
defaults:
  on_failure: { "*": ask }
nodes:
  approve:
    kind: gate
    ask: always
    options:
      - { id: ok, label: Approve }
"#;
    let save = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(1),
                "workflow.save",
                json!({
                    "name": "zero-sub-wf",
                    "place": yunta_protocol::views::WorkflowPlace::Project,
                    "source": wf_yaml,
                    "expected": yunta_protocol::views::ExpectedRevision::Absent
                }),
            ),
            Surface::Cli,
        )
        .await;
    assert!(save.error.is_none());

    // 1. Start the run and open its gate while ZERO WSS clients are subscribed (`receiver_count() == 0`).
    let started_resp = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(2),
                "run.start",
                json!({ "workflow": "zero-sub-wf" }),
            ),
            Surface::Cli,
        )
        .await;
    assert!(started_resp.error.is_none());
    let started: RunView = serde_json::from_value(started_resp.result.unwrap()).unwrap();
    let dec_id = started
        .decisions
        .iter()
        .find(|d| d.open)
        .expect("gate decision opened with 0 subscribers")
        .id
        .clone();

    // 2. Connect a fresh WssClient AFTER the gate opened, subscribe, and resolve the final decision.
    let wss = WssClient::connect_with_tls_pem(
        &endpoint,
        &admin_tok,
        Some(pki.ca_pem.as_bytes()),
        Some(pki.client_identity_pem.as_bytes()),
        "wss-zero-sub-test",
        "0.1.0",
        Surface::Desktop,
    )
    .await
    .unwrap();
    let mut rx = wss.subscribe_notifications();
    wss.subscribe("decisions", None).await.unwrap();
    wss.subscribe(&format!("run:{}", started.id), None)
        .await
        .unwrap();

    let _: DecisionResolveResult = wss
        .call(
            "decision.resolve",
            &json!({
                "run_id": started.id,
                "decision_id": dec_id,
                "option": "ok"
            }),
        )
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let notif = rx.recv().await.unwrap();
            if let Some(SubscriptionEvent::DecisionsChanged {
                run_id, decisions, ..
            }) = SubscriptionEvent::from_notification(&notif)
            {
                if run_id == started.id && decisions.is_empty() {
                    break;
                }
            }
        }
    })
    .await
    .expect("resolving a gate opened with 0 subscribers must still emit empty DecisionsChanged");

    // 3. Dropping a WssClient WITHOUT calling `close()` must terminate its background task cleanly
    // (closing its notification broadcast channel instead of busy-looping).
    {
        let ephemeral = WssClient::connect_with_tls_pem(
            &endpoint,
            &admin_tok,
            Some(pki.ca_pem.as_bytes()),
            Some(pki.client_identity_pem.as_bytes()),
            "wss-drop-test",
            "0.1.0",
            Surface::Desktop,
        )
        .await
        .unwrap();
        let mut ephemeral_rx = ephemeral.subscribe_notifications();
        drop(ephemeral);
        let closed_ok = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match ephemeral_rx.recv().await {
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                }
            }
        })
        .await;
        assert!(
            closed_ok.is_ok(),
            "dropping WssClient without close() must shut down its background supervisor cleanly"
        );
    }

    // 4. Restart the remote TLS server on the SAME address while `wss` stays alive ->
    // `wss` must reconnect via `backon`, replay subscriptions, and catch up on a run created during downtime.
    let second_resp = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(3),
                "run.start",
                json!({ "workflow": "zero-sub-wf" }),
            ),
            Surface::Cli,
        )
        .await;
    assert!(second_resp.error.is_none());
    let second_run: RunView = serde_json::from_value(second_resp.result.unwrap()).unwrap();
    let second_topic = format!("run:{}", second_run.id);
    wss.subscribe(&second_topic, None).await.unwrap();
    let initial_rev = second_run.revision;

    // Drain any initial snapshot frame before forcing disconnect.
    let _ = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await;
    srv.stop().await;

    // Mutate `second_run` while the server listener is offline so `revision` advances past `initial_rev`.
    let second_dec = second_run
        .decisions
        .iter()
        .find(|d| d.open)
        .unwrap()
        .id
        .clone();
    let resolve_resp = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(4),
                "decision.resolve",
                json!({
                    "run_id": second_run.id,
                    "decision_id": second_dec,
                    "option": "ok"
                }),
            ),
            Surface::Cli,
        )
        .await;
    assert!(resolve_resp.error.is_none());

    // Re-bind the TLS server on the exact same `SocketAddr` over the same `Dispatcher`.
    let srv2 = RemoteServer::bind_tls_pem(
        addr,
        Arc::clone(&disp),
        pki.server_cert_pem.as_bytes(),
        pki.server_key_pem.as_bytes(),
        Some(pki.ca_pem.as_bytes()),
    )
    .await
    .unwrap();

    let caught_up_run: RunId = second_run.id.clone();
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            match rx.recv().await {
                Ok(notif) => {
                    if let Some(SubscriptionEvent::RunChanged { change, .. }) =
                        SubscriptionEvent::from_notification(&notif)
                    {
                        if change.run_id == caught_up_run && change.revision > initial_rev {
                            break;
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(e) => panic!("notification stream closed unexpectedly during reconnect: {e}"),
            }
        }
    })
    .await
    .expect(
        "WssClient must reconnect and catch up on missed RunChanged revision via since_revision",
    );

    wss.close();
    assert!(wss.is_closed());
    srv2.stop().await;
}

/// The TLS error `err` carries, looked up through its source chain, including the inner error of
/// an `io::Error`, whose `source` skips it.
fn rustls_error_in<'a>(err: &'a (dyn std::error::Error + 'static)) -> Option<&'a rustls::Error> {
    let mut current = Some(err);
    while let Some(e) = current {
        if let Some(tls) = e.downcast_ref::<rustls::Error>() {
            return Some(tls);
        }
        if let Some(inner) = e
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
        {
            if let Some(tls) = rustls_error_in(inner) {
                return Some(tls);
            }
        }
        current = e.source();
    }
    None
}

/// The daemon's HTTP client constructor and the client-side processes' constructor each trust a
/// server whose certificate chains to a private root exactly when that root is in their bundle,
/// and otherwise refuse it as signed by an unknown issuer.
#[tokio::test]
async fn daemon_and_client_http_clients_trust_exactly_the_roots_of_their_bundle() {
    let (_tmp, disp) = setup_dispatcher();
    let pki = generate_test_pki();
    let tls_srv = RemoteServer::bind_tls_pem(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        Arc::clone(&disp),
        pki.server_cert_pem.as_bytes(),
        pki.server_key_pem.as_bytes(),
        None,
    )
    .await
    .expect("bind TLS 1.3 server");
    let url = format!("https://127.0.0.1:{}/healthz", tls_srv.local_addr().port());

    let daemon_bundle =
        yunta_sandbox::ca_bundle::CaBundle::from_pem(pki.ca_pem.as_bytes()).unwrap();
    let client_bundle =
        yunta_client::http::ClientCaBundle::from_pem(pki.ca_pem.as_bytes()).unwrap();
    let constructors =
        [
            (
                "daemon",
                yunta_engine::trust::http_client_builder(&daemon_bundle).unwrap(),
                yunta_engine::trust::http_client_builder(
                    &yunta_sandbox::ca_bundle::CaBundle::default(),
                )
                .unwrap(),
            ),
            (
                "client-side",
                yunta_client::http::http_client_builder(&client_bundle).unwrap(),
                yunta_client::http::http_client_builder(
                    &yunta_client::http::ClientCaBundle::default(),
                )
                .unwrap(),
            ),
        ];
    for (who, with_root, without_root) in constructors {
        let resp = with_root
            .build()
            .unwrap()
            .get(&url)
            .send()
            .await
            .unwrap_or_else(|err| {
                panic!("the {who} client trusting the root must connect: {err:?}")
            });
        assert!(resp.status().is_success(), "{who}: {}", resp.status());

        let err = without_root
            .build()
            .unwrap()
            .get(&url)
            .send()
            .await
            .expect_err("a client without the root must refuse the server");
        assert!(
            matches!(
                rustls_error_in(&err),
                Some(rustls::Error::InvalidCertificate(
                    rustls::CertificateError::UnknownIssuer
                ))
            ),
            "the {who} client without the root must refuse an unknown issuer: {err:?}"
        );
    }
    tls_srv.stop().await;
}

/// A TLS endpoint that speaks just enough of the PostgreSQL wire protocol to tell a refused
/// certificate from an accepted one: it grants the TLS upgrade, finishes the handshake with the
/// server certificate of `pki`, and answers the startup message with a fatal error whose message
/// is `reached`.
async fn postgres_tls_endpoint(pki: &TestPki, reached: &'static str) -> SocketAddr {
    let certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(pki.server_cert_pem.as_bytes())
            .collect::<Result<_, _>>()
            .unwrap();
    let key =
        rustls_pki_types::PrivateKeyDer::from_pem_slice(pki.server_key_pem.as_bytes()).unwrap();
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                // The client asks for TLS with an eight-byte request; `S` grants it.
                let mut tls_request = [0u8; 8];
                if tcp.read_exact(&mut tls_request).await.is_err()
                    || tcp.write_all(b"S").await.is_err()
                {
                    return;
                }
                let Ok(mut stream) = acceptor.accept(tcp).await else {
                    return;
                };
                // The startup message: its length, itself included, then its body.
                let mut len = [0u8; 4];
                if stream.read_exact(&mut len).await.is_err() {
                    return;
                }
                let mut body = vec![0u8; (u32::from_be_bytes(len) as usize).saturating_sub(4)];
                if stream.read_exact(&mut body).await.is_err() {
                    return;
                }
                let mut fields = Vec::new();
                for (code, value) in [
                    (b'S', "FATAL"),
                    (b'V', "FATAL"),
                    (b'C', "28000"),
                    (b'M', reached),
                ] {
                    fields.push(code);
                    fields.extend_from_slice(value.as_bytes());
                    fields.push(0);
                }
                fields.push(0);
                let mut error_response = vec![b'E'];
                error_response.extend_from_slice(&(fields.len() as u32 + 4).to_be_bytes());
                error_response.extend_from_slice(&fields);
                // best-effort: the client may already have closed after reading the error.
                let _ = stream.write_all(&error_response).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    addr
}

/// The PostgreSQL control store trusts a server whose certificate chains to a private root
/// exactly when that root is among its extra roots: the roots the daemon hands it from
/// `network.ca_bundle`.
/// Reached by: `crates/store/src/postgres/mod.rs`, `crates/store/src/postgres/pubsub.rs`
#[tokio::test]
async fn the_postgres_store_trusts_exactly_the_roots_the_daemon_hands_it() {
    let pki = generate_test_pki();
    let addr = postgres_tls_endpoint(&pki, "the startup message arrived over TLS").await;
    let bundle = yunta_sandbox::ca_bundle::CaBundle::from_pem(pki.ca_pem.as_bytes()).unwrap();
    let connect = |extra_roots: Vec<Vec<u8>>| {
        yunta_store::postgres::PostgresStore::connect_async(yunta_store::postgres::PostgresConfig {
            dsn: format!(
                "postgres://yunta@127.0.0.1:{}/yunta?sslmode=require",
                addr.port()
            ),
            extra_roots,
            ..Default::default()
        })
    };

    let with_root = bundle
        .extra_roots()
        .iter()
        .map(|der| der.as_ref().to_vec())
        .collect();
    let Err(past_tls) = connect(with_root).await else {
        panic!("the endpoint refuses every login");
    };
    assert!(
        past_tls
            .to_string()
            .contains("the startup message arrived over TLS"),
        "a store that trusts the root must finish the handshake and reach the server: {past_tls}"
    );

    let Err(refused) = connect(Vec::new()).await else {
        panic!("the endpoint refuses every login");
    };
    assert!(
        refused.to_string().contains("UnknownIssuer"),
        "a store without the root must refuse the certificate as signed by an unknown issuer: {refused}"
    );
}

/// The daemon's bundle is the roots its trusted layers name, or the refusal that explains why
/// they give none. It never falls back to the system's roots alone while a layer that could add
/// a root does not parse or names a bundle that does not load.
/// Reached by: `crates/engine/src/trust.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn the_daemon_bundle_is_the_roots_of_its_layers_or_the_refusal_that_explains_their_absence() {
    let tmp = TempDir::new().unwrap();
    let data = tmp.path().join("data");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    let org_layer = data.join("org-config.yaml");
    let host_paths = yunta_testkit::host::host_paths(tmp.path().join("home"));
    let load =
        |remote| yunta_engine::trust::DaemonCaBundle::load(&host_paths, &data, None, &repo, remote);

    let no_bundle = load(false).await;
    assert!(!no_bundle.bundle().unwrap().has_extra_roots());
    assert_eq!(no_bundle.view(false), Default::default());

    let root = tmp.path().join("corp-root.pem");
    std::fs::write(&root, generate_test_pki().ca_pem).unwrap();
    std::fs::write(
        &org_layer,
        format!("version: 1\nnetwork:\n  ca_bundle: {root:?}\n"),
    )
    .unwrap();
    let with_root = load(false).await;
    assert_eq!(with_root.bundle().unwrap().extra_roots().len(), 1);
    // The test machine's system root holds no roots file: a launch's staged file holds the
    // bundle alone, and `daemon.status` says so.
    let trust = with_root.view(false);
    assert!(
        trust.missing.is_none() && trust.bundle_without_system_roots,
        "{trust:?}"
    );
    // A roots file under the machine's system root is the one staging reads: no note.
    let system_roots = host_paths.system_root.join("etc/ssl/cert.pem");
    std::fs::create_dir_all(system_roots.parent().unwrap()).unwrap();
    std::fs::write(&system_roots, generate_test_pki().ca_pem).unwrap();
    assert_eq!(load(false).await.view(false), Default::default());

    // A layer that does not parse may hold the bundle: the daemon trusts nothing in its place.
    std::fs::write(&org_layer, "version: 1\nnetwork: [\n").unwrap();
    let broken_layer = load(false).await.bundle().unwrap_err();
    assert_eq!(broken_layer.rule.as_deref(), Some("config_invalid"));
    assert!(
        broken_layer.fix.contains("org-config.yaml")
            && broken_layer.fix.contains("yunta daemon restart"),
        "{}",
        broken_layer.fix
    );
    // A daemon that serves remote callers tells them no path of its configuration, and keeps
    // the path for its own log.
    let served_remotely = load(true).await;
    let told = served_remotely.bundle().unwrap_err();
    assert_eq!(told.rule.as_deref(), Some("config_invalid"));
    assert!(!told.fix.contains("org-config.yaml"), "{}", told.fix);
    assert!(served_remotely
        .start_error()
        .is_some_and(|cause| cause.fix.contains("org-config.yaml")));
    // `daemon.status` names the cause, with the path for a local reader only.
    let missing = load(false).await.view(false).missing.unwrap();
    assert_eq!(missing.code, "config_invalid");
    assert!(missing.message.contains("org-config.yaml"), "{missing:?}");
    assert!(
        missing.fix.ends_with(", then run `yunta daemon restart`"),
        "{missing:?}"
    );
    let missing_remote = load(false).await.view(true).missing.unwrap();
    assert!(
        !missing_remote.message.contains("org-config.yaml"),
        "{missing_remote:?}"
    );
    assert!(
        !missing_remote.fix.contains("org-config.yaml"),
        "{missing_remote:?}"
    );

    let not_a_bundle = tmp.path().join("not-a-bundle.pem");
    std::fs::write(&not_a_bundle, "not a certificate\n").unwrap();
    std::fs::write(
        &org_layer,
        format!("version: 1\nnetwork:\n  ca_bundle: {not_a_bundle:?}\n"),
    )
    .unwrap();
    let bad_bundle = load(false).await.bundle().unwrap_err();
    assert_eq!(
        bad_bundle.rule.as_deref(),
        Some("network_ca_bundle_invalid")
    );
    assert_eq!(
        load(false)
            .await
            .view(false)
            .missing
            .map(|missing| missing.code),
        Some("network_ca_bundle_invalid".to_string())
    );
    assert!(
        bad_bundle.fix.contains("yunta daemon restart"),
        "{}",
        bad_bundle.fix
    );
}
