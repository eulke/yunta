//! Loopback web listener security, WebSocket live subscription, on-demand
//! lifecycle, and cross-project workflow save contract tests.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use yunta_domain::event::Surface;
use yunta_domain::id::Timestamp;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{Role, TokenCreateParams, TokenPurpose};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
}

fn setup_git_project(dir: &std::path::Path) {
    std::fs::create_dir_all(dir.join(".yunta")).unwrap();
    std::fs::write(dir.join("README.md"), "web\n").unwrap();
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

#[tokio::test]
async fn loopback_web_enforces_host_origin_csp_cookie_and_single_use_tokens() {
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
    let srv =
        RemoteServer::bind_local_web("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
            .await
            .unwrap();
    let addr = srv.local_addr();

    // 1. Foreign Host header must be refused with 403 Forbidden.
    let (st_host, _, _) = send_req(
        addr,
        "GET / HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(st_host, 403);

    // 2. Foreign Origin header must be refused with 403 Forbidden.
    let (st_origin, _, _) = send_req(
        addr,
        &format!(
            "GET / HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(st_origin, 403);

    // 3. Single-use `web` token redirects 303 with HttpOnly SameSite=Strict cookie; second use fails 401.
    let web_tok = disp
        .tokens()
        .create_with_locality(
            &TokenCreateParams {
                name: "open-once".into(),
                role: Role::Admin,
                project: None,
                purpose: TokenPurpose::Web,
                expires_at_ms: None,
            },
            true,
        )
        .unwrap()
        .token;
    let first_req = format!(
        "GET /?t={web_tok}&next=/work HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    );
    let (st1, headers1, _) = send_req(addr, &first_req).await;
    assert_eq!(st1, 303, "first single-use web token must redirect 303");
    assert!(
        headers1.to_ascii_lowercase().contains("location: /work"),
        "expected safe next redirect, got:\n{headers1}"
    );
    assert!(
        headers1.contains("HttpOnly; SameSite=Strict; Path=/"),
        "expected HttpOnly SameSite=Strict cookie, got:\n{headers1}"
    );
    let cookie_pair = extract_set_cookie(&headers1).expect("Set-Cookie header present");

    let (st2, _, _) = send_req(addr, &first_req).await;
    assert_eq!(st2, 401, "second single-use web token redemption must fail");

    // 4. Valid loopback Host + session cookie returns 200 OK with strict CSP naming exact ws://{addr}.
    let (st_ok, headers_ok, _) = send_req(
        addr,
        &format!(
            "GET / HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie_pair}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(st_ok, 200);
    let csp_lower = headers_ok.to_ascii_lowercase();
    assert!(
        csp_lower.contains("content-security-policy: default-src 'none'"),
        "expected strict CSP header, got:\n{headers_ok}"
    );
    assert!(
        csp_lower.contains(&format!("connect-src 'self' ws://{addr}")),
        "expected explicit ws:// connect-src in CSP, got:\n{headers_ok}"
    );

    // 5. Cookie-authenticated POST /rpc requires exact matching Origin (blocks CSRF).
    let rpc_body = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "daemon.status",
        "params": {}
    }))
    .unwrap();
    let rpc_no_origin = format!(
        "POST /rpc HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie_pair}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{rpc_body}",
        rpc_body.len()
    );
    let (st_csrf, _, _) = send_req(addr, &rpc_no_origin).await;
    assert_eq!(
        st_csrf, 403,
        "cookie POST /rpc without Origin must be refused"
    );

    let rpc_with_origin = format!(
        "POST /rpc HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nCookie: {cookie_pair}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{rpc_body}",
        rpc_body.len()
    );
    let (st_rpc, _, body_rpc) = send_req(addr, &rpc_with_origin).await;
    assert_eq!(
        st_rpc, 200,
        "cookie POST /rpc with matching Origin must succeed"
    );
    let rpc_json: serde_json::Value = serde_json::from_slice(&body_rpc).unwrap();
    assert!(
        rpc_json.get("result").is_some(),
        "expected RPC result: {rpc_json}"
    );

    // 6. Real RFC 6455 WebSocket upgrade + initialize + subscribe + live push on /ws.
    let ws_key = "dGhlIHNhbXBsZSBub25jZQ==";
    // Foreign Origin on /ws must be refused 403.
    let (st_ws_bad, _, _) = send_req(
        addr,
        &format!(
            "GET /ws HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://evil.example\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\nCookie: {cookie_pair}\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(st_ws_bad, 403);

    // Valid cookie + matching Origin upgrades to 101 Switching Protocols.
    let mut ws = TcpStream::connect(addr).await.unwrap();
    let upgrade_req = format!(
        "GET /ws HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\nCookie: {cookie_pair}\r\n\r\n"
    );
    ws.write_all(upgrade_req.as_bytes()).await.unwrap();
    ws.flush().await.unwrap();

    let mut ws_reader = BufReader::new(ws);
    let mut status_line = String::new();
    ws_reader.read_line(&mut status_line).await.unwrap();
    assert!(
        status_line.starts_with("HTTP/1.1 101"),
        "expected 101 Switching Protocols, got {status_line}"
    );
    let mut ws_headers = String::new();
    loop {
        let mut line = String::new();
        ws_reader.read_line(&mut line).await.unwrap();
        if line.trim().is_empty() {
            break;
        }
        ws_headers.push_str(&line);
    }
    let expected_accept = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";
    assert!(
        ws_headers.lines().any(|line| {
            line.split_once(':').is_some_and(|(k, v)| {
                k.trim().eq_ignore_ascii_case("sec-websocket-accept") && v.trim() == expected_accept
            })
        }),
        "expected RFC 6455 Sec-WebSocket-Accept {expected_accept}, got:\n{ws_headers}"
    );

    // Send masked JSON-RPC `initialize` frame over WebSocket.
    let init_frame = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "initialize",
        "params": {
            "protocol_version": yunta_protocol::methods::PROTOCOL_VERSION,
            "client_name": "yunta-web",
            "client_version": "0.1.0",
            "surface": "web"
        }
    }))
    .unwrap();
    write_masked_ws_text(ws_reader.get_mut(), &init_frame).await;
    let init_resp_raw = read_server_ws_text(&mut ws_reader).await;
    let init_resp: serde_json::Value = serde_json::from_slice(&init_resp_raw).unwrap();
    let caps = init_resp["result"]["capabilities"].as_array().unwrap();
    assert!(
        caps.iter().any(|c| c.as_str() == Some("web")),
        "expected `web` capability in initialize response: {init_resp}"
    );

    // Subscribe to `runs` and verify a newly published run arrives live over WebSocket.
    let sub_frame = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "subscribe",
        "params": { "topic": "runs" }
    }))
    .unwrap();
    write_masked_ws_text(ws_reader.get_mut(), &sub_frame).await;
    let sub_resp_raw = read_server_ws_text(&mut ws_reader).await;
    let sub_resp: serde_json::Value = serde_json::from_slice(&sub_resp_raw).unwrap();
    assert_eq!(sub_resp["result"]["topic"], "runs");

    // Save a minimal workflow and start a run via dispatcher; WS must receive live push.
    let wf_yaml = "version: 1\ndescription: ws smoke\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  step1:\n    kind: gate\n    options:\n      - id: ok\n        label: ok\n";
    let save_resp = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(12),
                "workflow.save",
                json!({
                    "name": "ws-smoke",
                    "place": yunta_protocol::views::WorkflowPlace::Project,
                    "source": wf_yaml,
                    "expected": yunta_protocol::views::ExpectedRevision::Absent
                }),
            ),
            Surface::Cli,
        )
        .await;
    assert!(save_resp.error.is_none(), "save failed: {save_resp:?}");

    let start_resp = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(13),
                "run.start",
                json!({ "workflow": "ws-smoke" }),
            ),
            Surface::Cli,
        )
        .await;
    assert!(
        start_resp.error.is_none(),
        "run.start failed: {start_resp:?}"
    );

    let pushed_raw =
        tokio::time::timeout(Duration::from_secs(3), read_server_ws_text(&mut ws_reader))
            .await
            .expect("timed out waiting for live WS push");
    let pushed: serde_json::Value = serde_json::from_slice(&pushed_raw).unwrap();
    assert_eq!(pushed["method"], "subscription.event");
    assert!(
        pushed["params"]["topic"]
            .as_str()
            .unwrap_or("")
            .starts_with("run:"),
        "expected run change notification over WS, got: {pushed}"
    );

    drop(ws_reader);
    srv.stop().await;
}

#[tokio::test]
async fn on_demand_local_web_starts_on_token_create_and_closes_when_idle() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let other_project = tmp.path().join("other-project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    setup_git_project(&project);
    setup_git_project(&other_project);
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
    let disp =
        Arc::new(Dispatcher::new(engine, data.join("daemon.sock"), "local-person".into()).unwrap());
    disp.attach_self(&disp);
    // Keep idle expiry short so the reaper closes the loopback listener quickly in tests.
    disp.web_sessions().set_idle_timeout_ms(80);

    // 0. Before `yunta open` (`token.create { purpose: "web" }`), NO loopback web listener exists.
    assert!(disp.local_web_addr().is_none());

    // Remote callers MUST NOT be able to mint a local `web` token.
    let remote_auth = AuthContext::remote_principal("remote-admin".into(), Role::Admin, None);
    let denied = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "token.create",
                json!({ "name": "nope", "role": "admin", "purpose": "web" }),
            ),
            Surface::Cli,
            &remote_auth,
        )
        .await;
    assert!(denied.error.is_some(), "remote web token must be denied");
    assert!(disp.local_web_addr().is_none());

    // Local `token.create { purpose: "web" }` starts the loopback listener and returns `web_url`.
    let created_resp = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(2),
                "token.create",
                json!({ "name": "web-open", "role": "admin", "purpose": "web" }),
            ),
            Surface::Cli,
        )
        .await;
    assert!(
        created_resp.error.is_none(),
        "local token.create failed: {created_resp:?}"
    );
    let web_url = created_resp.result.unwrap()["web_url"]
        .as_str()
        .expect("local web_url must be populated")
        .to_string();
    let web_addr = disp.local_web_addr().expect("loopback web listener bound");
    assert!(web_url.starts_with(&format!("http://{web_addr}/?t=")));

    // Unauthenticated GET /today on LocalWeb must return 401 instructing `yunta open`.
    let (st_unauth, _, body_unauth) = send_req(
        web_addr,
        &format!("GET /today HTTP/1.1\r\nHost: {web_addr}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(st_unauth, 401);
    assert!(
        String::from_utf8_lossy(&body_unauth).contains("yunta open"),
        "expected expired-session prompt"
    );

    // Wrong port in Host must be refused 403.
    let wrong_port = web_addr.port().wrapping_add(1).max(1);
    let (st_wrong_port, _, _) = send_req(
        web_addr,
        &format!(
            "GET /today HTTP/1.1\r\nHost: 127.0.0.1:{wrong_port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(st_wrong_port, 403);

    // Redeem the single-use URL with `&next=/runs/run_demo`.
    let path_and_query = web_url.strip_prefix(&format!("http://{web_addr}")).unwrap();
    let (st_redeem, hdr_redeem, _) = send_req(
        web_addr,
        &format!(
            "GET {path_and_query}&next=/runs/run_demo HTTP/1.1\r\nHost: {web_addr}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(st_redeem, 303);
    assert!(
        hdr_redeem
            .to_ascii_lowercase()
            .contains("location: /runs/run_demo"),
        "expected safe next redirect, got:\n{hdr_redeem}"
    );
    let cookie = extract_set_cookie(&hdr_redeem).expect("session cookie set");

    // Authenticated GET /runs/run_demo succeeds with 200 OK and strict CSP.
    let (st_page, hdr_page, _) = send_req(
        web_addr,
        &format!(
            "GET /runs/run_demo HTTP/1.1\r\nHost: {web_addr}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(st_page, 200);
    assert!(
        hdr_page
            .to_ascii_lowercase()
            .contains(&format!("connect-src 'self' ws://{web_addr}")),
        "missing exact ws:// CSP on LocalWeb:\n{hdr_page}"
    );

    // Register another project and verify `workflow.save` + `workflow.get` with `other_project`.
    let add_proj = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(3),
                "project.add",
                json!({ "name": "beta", "path": other_project.display().to_string() }),
            ),
            Surface::Web,
        )
        .await;
    assert!(add_proj.error.is_none());
    let save_other = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(4),
                "workflow.save",
                json!({
                    "name": "cross",
                    "place": yunta_protocol::views::WorkflowPlace::OtherProject { project: "beta".into() },
                    "source": "version: 1\ndescription: cross\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  a:\n    kind: gate\n    options:\n      - id: go\n        label: go\n",
                    "expected": yunta_protocol::views::ExpectedRevision::Absent
                }),
            ),
            Surface::Web,
        )
        .await;
    assert!(
        save_other.error.is_none(),
        "other_project save failed: {save_other:?}"
    );
    assert!(other_project.join(".yunta/workflows/cross.yaml").is_file());

    // Wait reactively for the idle reaper to close the loopback listener after the 80ms session timeout.
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        loop {
            tick.tick().await;
            if disp.local_web_addr().is_none() {
                break;
            }
        }
    })
    .await;
    assert!(
        closed.is_ok(),
        "expected loopback web listener to auto-close after session idle timeout"
    );
    assert!(
        TcpStream::connect(web_addr).await.is_err(),
        "loopback port must refuse connections after idle close"
    );
}

#[tokio::test]
async fn local_web_enforces_purpose_separation_csrf_headers_ws_masking_and_remote_other_project_scope(
) {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let other_project = tmp.path().join("other-project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    setup_git_project(&project);
    setup_git_project(&other_project);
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
    let disp =
        Arc::new(Dispatcher::new(engine, data.join("daemon.sock"), "local-person".into()).unwrap());
    disp.attach_self(&disp);

    // 1. `token.create { purpose: "web" }` rejects expires_at_ms beyond the 60s lifetime cap.
    let far_future = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        + 3_600_000;
    let ttl_err = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(1),
                "token.create",
                json!({
                    "name": "too-long",
                    "role": "admin",
                    "purpose": "web",
                    "expires_at_ms": far_future
                }),
            ),
            Surface::Cli,
        )
        .await;
    assert_eq!(
        ttl_err.error.as_ref().map(|e| e.code),
        Some(yunta_protocol::error::ErrorCode::Invalid.json_rpc_code()),
        "web token TTL beyond 60s must be rejected: {ttl_err:?}"
    );

    // 2. Mint a real local `web` token AND a `service` token.
    let web_resp = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(2),
                "token.create",
                json!({ "name": "web-open", "role": "admin", "purpose": "web" }),
            ),
            Surface::Cli,
        )
        .await;
    let web_tok = web_resp.result.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let web_addr = disp.local_web_addr().expect("local web bound");

    let svc_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "svc-api".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    // 3. `service` token MUST NOT be redeemable at `GET /?t=`.
    let (st_svc_web, _, _) = send_req(
        web_addr,
        &format!("GET /?t={svc_tok} HTTP/1.1\r\nHost: {web_addr}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(st_svc_web, 401, "service token must not mint web cookie");

    // 4. `web` token MUST NOT work as `Authorization: Bearer` on `POST /rpc`.
    let rpc_body = r#"{"jsonrpc":"2.0","id":1,"method":"daemon.status","params":{}}"#;
    let (st_web_bearer, _, _) = send_req(
        web_addr,
        &format!(
            "POST /rpc HTTP/1.1\r\nHost: {web_addr}\r\nOrigin: http://{web_addr}\r\nAuthorization: Bearer {web_tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{rpc_body}",
            rpc_body.len()
        ),
    )
    .await;
    assert_eq!(st_web_bearer, 401, "web token must not work as Bearer");

    // 5. Duplicate Host header returns 400; bad Host on unknown 404 route returns 403.
    let (st_dup_host, _, _) = send_req(
        web_addr,
        &format!(
            "GET /today HTTP/1.1\r\nHost: {web_addr}\r\nHost: evil.example\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(st_dup_host, 400);
    let (st_404_bad_host, _, _) = send_req(
        web_addr,
        "GET /no-such-asset.xyz HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(st_404_bad_host, 403);

    // 6. Redeeming `GET /work?t=<tok>` without `&next=` preserves `/work`!
    let (st_redeem, hdr_redeem, _) = send_req(
        web_addr,
        &format!("GET /work?t={web_tok} HTTP/1.1\r\nHost: {web_addr}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(st_redeem, 303);
    assert!(
        hdr_redeem.to_ascii_lowercase().contains("location: /work"),
        "expected /work redirect, got:\n{hdr_redeem}"
    );
    let cookie = extract_set_cookie(&hdr_redeem).expect("session cookie set");

    // 7. Cookie CSRF on LocalWeb `POST /rpc`: cross-origin or missing Origin -> 403; same-origin -> 200.
    let (st_csrf_evil, _, _) = send_req(
        web_addr,
        &format!(
            "POST /rpc HTTP/1.1\r\nHost: {web_addr}\r\nOrigin: https://evil.example\r\nCookie: {cookie}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{rpc_body}",
            rpc_body.len()
        ),
    )
    .await;
    assert_eq!(st_csrf_evil, 403);
    let (st_csrf_missing, _, _) = send_req(
        web_addr,
        &format!(
            "POST /rpc HTTP/1.1\r\nHost: {web_addr}\r\nCookie: {cookie}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{rpc_body}",
            rpc_body.len()
        ),
    )
    .await;
    assert_eq!(st_csrf_missing, 403);
    let (st_rpc_ok, _, body_rpc_ok) = send_req(
        web_addr,
        &format!(
            "POST /rpc HTTP/1.1\r\nHost: {web_addr}\r\nOrigin: http://{web_addr}\r\nCookie: {cookie}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{rpc_body}",
            rpc_body.len()
        ),
    )
    .await;
    assert_eq!(st_rpc_ok, 200);
    assert!(String::from_utf8_lossy(&body_rpc_ok).contains("\"result\""));

    // 8. Live `/ws` on LocalWeb: valid masked RPC succeeds, then unmasked client frame is closed (0x88).
    let mut ws_stream = TcpStream::connect(web_addr).await.unwrap();
    let ws_req = format!(
        "GET /ws HTTP/1.1\r\nHost: {web_addr}\r\nOrigin: http://{web_addr}\r\nCookie: {cookie}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    ws_stream.write_all(ws_req.as_bytes()).await.unwrap();
    ws_stream.flush().await.unwrap();
    let mut ws_reader = BufReader::new(ws_stream);
    let mut upgrade_hdr = String::new();
    loop {
        let mut line = String::new();
        ws_reader.read_line(&mut line).await.unwrap();
        upgrade_hdr.push_str(&line);
        if line == "\r\n" {
            break;
        }
    }
    assert!(upgrade_hdr.starts_with("HTTP/1.1 101"));
    write_masked_ws_text(
        ws_reader.get_mut(),
        br#"{"jsonrpc":"2.0","id":10,"method":"subscribe","params":{"topic":"runs"}}"#,
    )
    .await;
    let sub_resp_raw = read_server_ws_text(&mut ws_reader).await;
    let sub_resp: serde_json::Value = serde_json::from_slice(&sub_resp_raw).unwrap();
    assert_eq!(sub_resp["result"]["topic"], "runs");

    // Send an UNMASKED client text frame (RFC 6455 protocol violation) -> server must send Close (opcode 0x8).
    let unmasked = [0x81u8, 0x02, b'h', b'i'];
    ws_reader.get_mut().write_all(&unmasked).await.unwrap();
    ws_reader.get_mut().flush().await.unwrap();
    let mut close_head = [0u8; 2];
    tokio::time::timeout(
        Duration::from_secs(2),
        ws_reader.read_exact(&mut close_head),
    )
    .await
    .expect("expected Close frame after unmasked client frame")
    .expect("read Close header");
    assert_eq!(
        close_head[0] & 0x0F,
        0x08,
        "expected WS Close opcode (0x08), got {:#x}",
        close_head[0]
    );
    drop(ws_reader);

    // 9. Remote `workflow.save` for `OtherProject` enforces auth.project scope before existence checks.
    let wf_yaml = "version: 1\ndescription: scoped\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  a:\n    kind: gate\n    options:\n      - id: ok\n        label: ok\n";
    let unscoped_remote_admin =
        AuthContext::remote_principal("remote-root-admin".into(), Role::Admin, None);
    let missing_proj = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(20),
                "workflow.save",
                json!({
                    "name": "scoped-wf",
                    "place": yunta_protocol::views::WorkflowPlace::OtherProject { project: "nonexistent".into() },
                    "source": wf_yaml,
                    "expected": yunta_protocol::views::ExpectedRevision::Absent
                }),
            ),
            Surface::Web,
            &unscoped_remote_admin,
        )
        .await;
    assert_eq!(
        missing_proj.error.as_ref().map(|e| e.code),
        Some(yunta_protocol::error::ErrorCode::NotFound.json_rpc_code())
    );
    let remote_admin =
        AuthContext::remote_principal("remote-admin".into(), Role::Admin, Some("alpha".into()));
    let scoped_missing_proj = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(20),
                "workflow.save",
                json!({
                    "name": "scoped-wf",
                    "place": yunta_protocol::views::WorkflowPlace::OtherProject { project: "nonexistent".into() },
                    "source": wf_yaml,
                    "expected": yunta_protocol::views::ExpectedRevision::Absent
                }),
            ),
            Surface::Web,
            &remote_admin,
        )
        .await;
    assert_eq!(
        scoped_missing_proj.error.as_ref().map(|e| e.code),
        Some(yunta_protocol::error::ErrorCode::Forbidden.json_rpc_code())
    );

    let add_proj = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(21),
                "project.add",
                json!({ "name": "beta", "path": other_project.display().to_string() }),
            ),
            Surface::Cli,
        )
        .await;
    assert!(add_proj.error.is_none());

    let wrong_scope = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(22),
                "workflow.save",
                json!({
                    "name": "scoped-wf",
                    "place": yunta_protocol::views::WorkflowPlace::OtherProject { project: "beta".into() },
                    "source": wf_yaml,
                    "expected": yunta_protocol::views::ExpectedRevision::Absent
                }),
            ),
            Surface::Web,
            &remote_admin,
        )
        .await;
    assert_eq!(
        wrong_scope.error.as_ref().map(|e| e.code),
        Some(yunta_protocol::error::ErrorCode::Forbidden.json_rpc_code()),
        "remote actor scoped to `alpha` must be refused on `beta`: {wrong_scope:?}"
    );

    // 10. Remote `workflow.get` enforces `auth.project` scope on `OtherProject` and refuses `Person` layer.
    let save_beta_local = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(23),
                "workflow.save",
                json!({
                    "name": "beta-secret",
                    "place": yunta_protocol::views::WorkflowPlace::OtherProject { project: "beta".into() },
                    "source": wf_yaml,
                    "expected": yunta_protocol::views::ExpectedRevision::Absent
                }),
            ),
            Surface::Cli,
        )
        .await;
    assert!(save_beta_local.error.is_none());

    let save_person_local = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(24),
                "workflow.save",
                json!({
                    "name": "host-personal",
                    "place": yunta_protocol::views::WorkflowPlace::Person,
                    "source": wf_yaml,
                    "expected": yunta_protocol::views::ExpectedRevision::Absent
                }),
            ),
            Surface::Cli,
        )
        .await;
    assert!(save_person_local.error.is_none());

    let remote_get_other = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(25),
                "workflow.get",
                json!({
                    "name": "beta-secret",
                    "place": yunta_protocol::views::WorkflowPlace::OtherProject { project: "beta".into() }
                }),
            ),
            Surface::Web,
            &remote_admin,
        )
        .await;
    assert_eq!(
        remote_get_other.error.as_ref().map(|e| e.code),
        Some(yunta_protocol::error::ErrorCode::Forbidden.json_rpc_code()),
        "remote actor scoped to `alpha` must not read `beta` workflows: {remote_get_other:?}"
    );

    let remote_get_person_explicit = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(26),
                "workflow.get",
                json!({
                    "name": "host-personal",
                    "place": yunta_protocol::views::WorkflowPlace::Person
                }),
            ),
            Surface::Web,
            &remote_admin,
        )
        .await;
    assert_eq!(
        remote_get_person_explicit.error.as_ref().map(|e| e.code),
        Some(yunta_protocol::error::ErrorCode::Refused.json_rpc_code()),
        "remote workflow.get on Person place must be refused: {remote_get_person_explicit:?}"
    );

    let remote_get_person_implicit = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(27),
                "workflow.get",
                json!({
                    "name": "host-personal",
                    "place": null
                }),
            ),
            Surface::Web,
            &remote_admin,
        )
        .await;
    assert_eq!(
        remote_get_person_implicit.error.as_ref().map(|e| e.code),
        Some(yunta_protocol::error::ErrorCode::NotFound.json_rpc_code()),
        "remote workflow.get with place=null must never expose server host personal layer: {remote_get_person_implicit:?}"
    );
}

fn extract_set_cookie(headers: &str) -> Option<String> {
    for line in headers.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("set-cookie") {
                return v.trim().split(';').next().map(|s| s.trim().to_string());
            }
        }
    }
    None
}

async fn write_masked_ws_text(stream: &mut TcpStream, payload: &[u8]) {
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x81); // FIN | Text
    if payload.len() < 126 {
        frame.push(0x80 | (payload.len() as u8));
    } else {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (idx, b) in payload.iter().enumerate() {
        frame.push(b ^ mask[idx % 4]);
    }
    stream.write_all(&frame).await.unwrap();
    stream.flush().await.unwrap();
}

async fn read_server_ws_text(reader: &mut BufReader<TcpStream>) -> Vec<u8> {
    let mut head = [0u8; 2];
    reader.read_exact(&mut head).await.unwrap();
    assert_eq!(head[0] & 0x0F, 0x01, "expected text frame");
    assert_eq!(head[1] & 0x80, 0, "server frames must be unmasked");
    let len_code = head[1] & 0x7F;
    let len = match len_code {
        0..=125 => usize::from(len_code),
        126 => {
            let mut ext = [0u8; 2];
            reader.read_exact(&mut ext).await.unwrap();
            usize::from(u16::from_be_bytes(ext))
        }
        127 => {
            let mut ext = [0u8; 8];
            reader.read_exact(&mut ext).await.unwrap();
            usize::try_from(u64::from_be_bytes(ext)).unwrap()
        }
        _ => unreachable!(),
    };
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await.unwrap();
    payload
}

async fn send_req(addr: SocketAddr, raw: &str) -> (u16, String, Vec<u8>) {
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
async fn websocket_connection_tracks_single_active_client_and_releases_on_close() {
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
    let srv = RemoteServer::bind(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        Arc::clone(&disp),
    )
    .await
    .unwrap();
    let addr = srv.local_addr();

    let service_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "ws-count".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    assert_eq!(
        disp.active_clients(),
        0,
        "fresh server must start with zero active clients"
    );

    let mut ws = TcpStream::connect(addr).await.unwrap();
    let upgrade_req = format!(
        "GET /ws HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {service_tok}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    ws.write_all(upgrade_req.as_bytes()).await.unwrap();
    ws.flush().await.unwrap();

    let mut ws_reader = BufReader::new(ws);
    let mut status_line = String::new();
    ws_reader.read_line(&mut status_line).await.unwrap();
    assert!(
        status_line.starts_with("HTTP/1.1 101"),
        "expected 101 Switching Protocols, got {status_line}"
    );
    loop {
        let mut line = String::new();
        ws_reader.read_line(&mut line).await.unwrap();
        if line.trim().is_empty() {
            break;
        }
    }

    // Complete a JSON-RPC roundtrip so the upgraded WebSocket handler task is actively running.
    let init_frame = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocol_version": yunta_protocol::methods::PROTOCOL_VERSION,
            "client_name": "yunta-web",
            "client_version": "0.1.0",
            "surface": "web"
        }
    }))
    .unwrap();
    write_masked_ws_text(ws_reader.get_mut(), &init_frame).await;
    let init_resp = read_server_ws_text(&mut ws_reader).await;
    assert!(
        String::from_utf8_lossy(&init_resp).contains("\"capabilities\""),
        "expected initialize response over WS"
    );

    assert_eq!(
        disp.active_clients(),
        1,
        "one open WebSocket connection must count as exactly 1 active client (never double-counted)"
    );

    drop(ws_reader);

    let released = tokio::time::timeout(Duration::from_secs(3), async {
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        loop {
            tick.tick().await;
            if disp.active_clients() == 0 {
                break;
            }
        }
    })
    .await;
    assert!(
        released.is_ok(),
        "active_clients must drop back to 0 after WebSocket disconnect (still {})",
        disp.active_clients()
    );

    srv.stop().await;
}

#[tokio::test]
async fn gate_link_preserves_decision_path_and_query_params_with_split_csp() {
    use yunta_client::http::HttpClient;
    use yunta_domain::id::{DecisionId, RunId};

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
    let srv = RemoteServer::bind(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        Arc::clone(&disp),
    )
    .await
    .expect("bind remote");
    let addr = srv.local_addr();
    let public_url = format!("http://{addr}");

    let admin_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "bridge-admin".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let client = HttpClient::connect(&public_url, &admin_tok, "test", "0.1.0", Surface::Bridge)
        .await
        .unwrap();
    let run_id = RunId::example();
    let dec_id = DecisionId::example();
    let created: yunta_protocol::methods::TokenCreatedView = client
        .call(
            "token.create",
            &TokenCreateParams {
                name: format!("gate-{dec_id}"),
                role: Role::Viewer,
                project: None,
                purpose: TokenPurpose::GateLink,
                expires_at_ms: None,
            },
        )
        .await
        .expect("a token for one decision");
    let expected_path = format!("/runs/{run_id}/decisions/{dec_id}");

    // Duplicate/smuggled `%74=leak` alongside `?t=` must fail closed with 400 without consuming the token.
    let path_and_query = format!("{expected_path}?t={}", created.token);
    let dup_req = format!("{path_and_query}&place=task:auth&lines=12-24&%74=leak");
    let (dup_status, _, _) = send_req(
        addr,
        &format!("GET {dup_req} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(
        dup_status, 400,
        "duplicate auth query parameter must fail closed with 400"
    );

    // Clean deep-link with safe query params (`place` & `lines`) redeems once and preserves them verbatim.
    let deep_req = format!("{path_and_query}&place=task:auth&lines=12-24");
    let (status, headers, _) = send_req(
        addr,
        &format!("GET {deep_req} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(status, 303, "expected 303 See Other, headers:\n{headers}");
    let location = headers
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim().eq_ignore_ascii_case("location").then(|| v.trim())
        })
        .expect("Location header present");
    assert_eq!(
        location,
        format!("{expected_path}?place=task:auth&lines=12-24"),
        "GateLink 303 redirect must strip t/token/next while preserving place & lines"
    );
    let cookie = extract_set_cookie(&headers).expect("session cookie minted");

    // Authenticated GET on the deep decision URL returns 200 OK with split CSP3 header vs <meta> and no-store.
    let (html_status, html_headers, html_body) = send_req(
        addr,
        &format!(
            "GET {location} HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(html_status, 200);
    let hdr_lower = html_headers.to_ascii_lowercase();
    assert!(
        hdr_lower.contains("cache-control: no-store"),
        "index.html must carry Cache-Control: no-store:\n{html_headers}"
    );
    assert!(
        hdr_lower.contains("frame-ancestors 'none'"),
        "HTTP CSP header must enforce frame-ancestors 'none':\n{html_headers}"
    );
    let html_text = String::from_utf8_lossy(&html_body);
    assert!(
        !html_text.contains("frame-ancestors"),
        "<meta> CSP must omit frame-ancestors because browsers restrict it to HTTP headers:\n{html_text}"
    );

    srv.stop().await;
}

#[tokio::test]
async fn vite_assets_route_serves_immutable_files_and_blocks_traversal() {
    let dir = TempDir::new().unwrap();
    let dist_dir = dir.path().join("vite-dist");
    std::fs::create_dir_all(dist_dir.join("assets")).unwrap();
    std::fs::write(
        dist_dir.join("index.html"),
        "<!doctype html><html><head><meta http-equiv=\"Content-Security-Policy\" content=\"placeholder\"></head><body><script type=\"module\" src=\"/assets/index-abc123.js\"></script></body></html>",
    )
    .unwrap();
    std::fs::write(
        dist_dir.join("assets/index-abc123.js"),
        "export const yunta = 1;\n",
    )
    .unwrap();
    std::fs::write(
        dist_dir.join("assets/index-abc123.css"),
        "body { margin: 0; }\n",
    )
    .unwrap();
    std::fs::write(dist_dir.join("assets/.env"), "SECRET=nope\n").unwrap();

    let project = dir.path().join("project");
    let person = dir.path().join("person");
    let data = dir.path().join("data");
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
            yunta_testkit::host::host_paths(dir.path().join("home")),
        )
        .unwrap(),
    );
    let disp = Arc::new(Dispatcher::new(engine, data.join("daemon.sock"), "admin".into()).unwrap());
    let srv = RemoteServer::bind_with_web_dist(
        "127.0.0.1:0".parse().unwrap(),
        Arc::clone(&disp),
        dist_dir,
    )
    .await
    .unwrap();
    let addr = srv.local_addr();
    let tok_resp = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(1),
                "token.create",
                json!({
                    "name": "vite-asset-test",
                    "role": "admin",
                    "purpose": "gate_link"
                }),
            ),
            Surface::Cli,
        )
        .await;
    assert!(
        tok_resp.error.is_none(),
        "token.create: {:?}",
        tok_resp.error
    );
    let tok_res = tok_resp.result.unwrap();
    assert!(
        tok_res.get("web_bundle_available").is_none(),
        "gate_link token.create must omit web_bundle_available: {tok_res}"
    );
    let web_tok = tok_res
        .get("token")
        .and_then(|v| v.as_str())
        .unwrap()
        .to_string();

    // Local `purpose == web` token.create reports `web_bundle_available == Some(has_web_bundle(None))`.
    let local_web_resp = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(201),
                "token.create",
                json!({
                    "name": "local-web-check",
                    "role": "admin",
                    "purpose": "web",
                }),
            ),
            Surface::Cli,
        )
        .await;
    assert!(local_web_resp.error.is_none());
    assert_eq!(
        local_web_resp
            .result
            .unwrap()
            .get("web_bundle_available")
            .and_then(|v| v.as_bool()),
        Some(yunta_server::web_assets::has_web_bundle(None)),
        "local web token.create must report web_bundle_available matching has_web_bundle(None)"
    );

    // Service and GateLink tokens MUST omit `web_bundle_available` on the wire.
    for (name, purpose) in [("svc-check", "service"), ("gate-check", "gate_link")] {
        let other_resp = disp
            .handle(
                RpcRequest::new(
                    RpcId::Number(202),
                    "token.create",
                    json!({
                        "name": name,
                        "role": "admin",
                        "purpose": purpose,
                    }),
                ),
                Surface::Cli,
            )
            .await;
        assert!(other_resp.error.is_none());
        let obj = other_resp.result.unwrap();
        assert!(
            obj.get("web_bundle_available").is_none(),
            "{purpose} token.create must omit web_bundle_available: {obj}"
        );
    }

    // Remote Service token.create MUST also omit `web_bundle_available`.
    let remote_auth = AuthContext::remote_principal("remote-admin".into(), Role::Admin, None);
    let remote_svc = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(203),
                "token.create",
                json!({
                    "name": "remote-svc",
                    "role": "admin",
                    "purpose": "service",
                }),
            ),
            Surface::Cli,
            &remote_auth,
        )
        .await;
    assert!(remote_svc.error.is_none());
    assert!(remote_svc
        .result
        .unwrap()
        .get("web_bundle_available")
        .is_none());

    let (redeem_status, redeem_hdrs, _) = send_req(
        addr,
        &format!("GET /today?t={web_tok} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(redeem_status, 303);
    let cookie = extract_set_cookie(&redeem_hdrs).expect("session cookie");

    // Vite index.html served with no-store, rewritten <meta> CSP (no frame-ancestors), and script tag.
    let (idx_status, idx_hdrs, idx_body) = send_req(
        addr,
        &format!(
            "GET /today HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(idx_status, 200);
    assert!(idx_hdrs
        .to_ascii_lowercase()
        .contains("cache-control: no-store"));
    let idx_text = String::from_utf8_lossy(&idx_body);
    assert!(idx_text.contains("/assets/index-abc123.js"));
    assert!(idx_text.contains("'wasm-unsafe-eval'"));
    assert!(!idx_text.contains("frame-ancestors"));

    // Content-hashed JS and CSS assets under /assets/* return 200 with immutable caching and UTF-8 MIME types.
    let (js_status, js_hdrs, js_body) = send_req(
        addr,
        &format!("GET /assets/index-abc123.js HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(js_status, 200);
    let js_lower = js_hdrs.to_ascii_lowercase();
    assert!(js_lower.contains("cache-control: public, max-age=31536000, immutable"));
    assert!(js_lower.contains("content-type: application/javascript; charset=utf-8"));
    assert_eq!(
        String::from_utf8_lossy(&js_body),
        "export const yunta = 1;\n"
    );

    let (css_status, css_hdrs, css_body) = send_req(
        addr,
        &format!("GET /assets/index-abc123.css HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(css_status, 200);
    let css_lower = css_hdrs.to_ascii_lowercase();
    assert!(css_lower.contains("cache-control: public, max-age=31536000, immutable"));
    assert!(css_lower.contains("content-type: text/css; charset=utf-8"));
    assert_eq!(String::from_utf8_lossy(&css_body), "body { margin: 0; }\n");

    // Hidden dotfile and `..` traversal under /assets/* must fail closed with 404.
    let (dot_status, _, _) = send_req(
        addr,
        &format!("GET /assets/.env HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(dot_status, 404);

    let trav_status = send_req(
        addr,
        &format!("GET /assets/../index.html HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"),
    )
    .await
    .0;
    assert_eq!(trav_status, 404);

    // Exact `/workspace` SPA route supports direct navigation, query params, and session-link
    // redemption while keeping `/workspace/<unknown>` and unrelated paths 404.
    let ws_tok_resp = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(204),
                "token.create",
                json!({
                    "name": "workspace-deep-link",
                    "role": "admin",
                    "purpose": "gate_link"
                }),
            ),
            Surface::Cli,
        )
        .await;
    assert!(ws_tok_resp.error.is_none());
    let ws_tok = ws_tok_resp
        .result
        .unwrap()
        .get("token")
        .and_then(|v| v.as_str())
        .unwrap()
        .to_string();

    let (ws_redeem_status, ws_redeem_hdrs, _) = send_req(
        addr,
        &format!(
            "GET /workspace?t={ws_tok}&tab=members HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(ws_redeem_status, 303);
    let ws_location = ws_redeem_hdrs
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim().eq_ignore_ascii_case("location").then(|| v.trim())
        })
        .expect("Location header present");
    assert_eq!(ws_location, "/workspace?tab=members");
    let ws_cookie = extract_set_cookie(&ws_redeem_hdrs).expect("session cookie");

    for path in ["/workspace", "/workspace?tab=members"] {
        let (st, hdrs, body) = send_req(
            addr,
            &format!(
                "GET {path} HTTP/1.1\r\nHost: {addr}\r\nCookie: {ws_cookie}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(st, 200, "expected 200 for {path}");
        assert!(
            hdrs.to_ascii_lowercase()
                .contains("cache-control: no-store"),
            "expected no-store on {path}, got:\n{hdrs}"
        );
        assert!(String::from_utf8_lossy(&body).contains("/assets/index-abc123.js"));
    }

    for missing in ["/workspace/unknown", "/not-a-route"] {
        let (st, _, _) = send_req(
            addr,
            &format!(
                "GET {missing} HTTP/1.1\r\nHost: {addr}\r\nCookie: {ws_cookie}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(st, 404, "expected 404 for {missing}");
    }

    srv.stop().await;
}

#[tokio::test]
async fn opened_places_cookie_sync_sets_no_store_and_enforces_origin_csrf() {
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
    let srv =
        RemoteServer::bind_local_web("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
            .await
            .unwrap();
    let addr = srv.local_addr();

    // Create a gated run with an open decision.
    let wf_yaml = "version: 1\ndescription: opened places contract\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  review:\n    kind: gate\n    options:\n      - id: approve\n        label: Approve\n";
    let save_resp = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(1),
                "workflow.save",
                json!({
                    "name": "opened-places-wf",
                    "place": yunta_protocol::views::WorkflowPlace::Project,
                    "source": wf_yaml,
                    "expected": yunta_protocol::views::ExpectedRevision::Absent
                }),
            ),
            Surface::Cli,
        )
        .await;
    assert!(save_resp.error.is_none(), "save failed: {save_resp:?}");
    let start_resp = disp
        .handle(
            RpcRequest::new(
                RpcId::Number(2),
                "run.start",
                json!({ "workflow": "opened-places-wf" }),
            ),
            Surface::Cli,
        )
        .await;
    assert!(start_resp.error.is_none(), "start failed: {start_resp:?}");
    let run_val = start_resp.result.unwrap();
    let dec_id = run_val["decisions"][0]["id"].as_str().unwrap().to_string();

    // Redeem a local web token to obtain a session cookie.
    let web_tok = disp
        .tokens()
        .create_with_locality(
            &TokenCreateParams {
                name: "web-places".into(),
                role: Role::Admin,
                project: None,
                purpose: TokenPurpose::Web,
                expires_at_ms: None,
            },
            true,
        )
        .unwrap()
        .token;
    let (redeem_st, redeem_hdrs, _) = send_req(
        addr,
        &format!("GET /?t={web_tok} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(redeem_st, 303);
    let cookie = extract_set_cookie(&redeem_hdrs).expect("session cookie");

    // Foreign Host on GET omitting `decision_id` must still fail with 403 (Host/Origin checked
    // before query decoding) AND carry Cache-Control: no-store.
    let (host_st, host_hdrs, _) = send_req(
        addr,
        "GET /internal/opened-places HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(host_st, 403);
    assert!(
        host_hdrs
            .to_ascii_lowercase()
            .contains("cache-control: no-store"),
        "403 Host GET /internal/opened-places must emit Cache-Control: no-store, got:\n{host_hdrs}"
    );

    // Unauthenticated GET omitting `decision_id` must still fail with 401 (auth checked before
    // query decoding) AND carry Cache-Control: no-store.
    let (unauth_st, unauth_hdrs, _) = send_req(
        addr,
        &format!(
            "GET /internal/opened-places HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(unauth_st, 401);
    assert!(
        unauth_hdrs
            .to_ascii_lowercase()
            .contains("cache-control: no-store"),
        "401 GET /internal/opened-places must emit Cache-Control: no-store, got:\n{unauth_hdrs}"
    );

    // Authenticated GET omitting `decision_id` must return 400 JSON with Cache-Control: no-store.
    let (bad_q_st, bad_q_hdrs, _) = send_req(
        addr,
        &format!(
            "GET /internal/opened-places HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(bad_q_st, 400);
    assert!(
        bad_q_hdrs
            .to_ascii_lowercase()
            .contains("cache-control: no-store"),
        "400 GET /internal/opened-places must emit Cache-Control: no-store, got:\n{bad_q_hdrs}"
    );

    // Cookie POST without Origin is refused 403 (CSRF protection) with Cache-Control: no-store.
    let post_body = serde_json::to_string(&json!({
        "decision_id": dec_id,
        "place": "overview",
    }))
    .unwrap();
    let (csrf_st, csrf_hdrs, _) = send_req(
        addr,
        &format!(
            "POST /internal/opened-places HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{post_body}",
            post_body.len()
        ),
    )
    .await;
    assert_eq!(csrf_st, 403);
    assert!(
        csrf_hdrs
            .to_ascii_lowercase()
            .contains("cache-control: no-store"),
        "403 POST /internal/opened-places must emit Cache-Control: no-store, got:\n{csrf_hdrs}"
    );

    // Cookie POST with matching same-origin Origin records place and sets Cache-Control: no-store.
    let (post_st, post_hdrs, post_resp_body) = send_req(
        addr,
        &format!(
            "POST /internal/opened-places HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nCookie: {cookie}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{post_body}",
            post_body.len()
        ),
    )
    .await;
    assert_eq!(post_st, 200);
    assert!(
        post_hdrs
            .to_ascii_lowercase()
            .contains("cache-control: no-store"),
        "POST /internal/opened-places must emit Cache-Control: no-store, got:\n{post_hdrs}"
    );
    let post_json: serde_json::Value = serde_json::from_slice(&post_resp_body).unwrap();
    assert_eq!(post_json["places"], json!(["overview"]));

    // Cookie GET returns the recorded places and Cache-Control: no-store.
    let (get_st, get_hdrs, get_body) = send_req(
        addr,
        &format!(
            "GET /internal/opened-places?decision_id={dec_id} HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(get_st, 200);
    assert!(
        get_hdrs
            .to_ascii_lowercase()
            .contains("cache-control: no-store"),
        "GET /internal/opened-places must emit Cache-Control: no-store, got:\n{get_hdrs}"
    );
    let get_json: serde_json::Value = serde_json::from_slice(&get_body).unwrap();
    assert_eq!(get_json["decision_id"], dec_id);
    assert_eq!(get_json["places"], json!(["overview"]));

    srv.stop().await;
}

#[tokio::test]
async fn http_missing_bundle_and_rest_errors_use_clean_html_and_protocol_error_envelopes() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    setup_git_project(&project);
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let empty_dist = tmp.path().join("empty-web-dist");
    std::fs::create_dir_all(&empty_dist).unwrap();

    let engine = Engine::open(
        project,
        person,
        data,
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    let disp = Arc::new(
        Dispatcher::new(Arc::new(engine), tmp.path().join("d.sock"), "ana".into()).unwrap(),
    );
    let srv = RemoteServer::bind_with_web_dist(
        "127.0.0.1:0".parse().unwrap(),
        Arc::clone(&disp),
        empty_dist.clone(),
    )
    .await
    .unwrap();
    let addr = srv.local_addr();

    if !yunta_server::web_assets::has_web_bundle(Some(&empty_dist)) {
        // Browser document navigation with missing bundle renders clean CSP HTML without `cargo xtask web`.
        let (html_st, html_hdrs, html_body) = send_req(
            addr,
            &format!(
                "GET / HTTP/1.1\r\nHost: {addr}\r\nAccept: text/html\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(html_st, 200);
        assert!(html_hdrs
            .to_ascii_lowercase()
            .contains("content-type: text/html"));
        let html_str = String::from_utf8_lossy(&html_body);
        assert!(html_str.contains("Web UI unavailable"));
        assert!(!html_str.contains("cargo xtask web"));

        // JSON Accept on missing bundle returns ProtocolError JSON.
        let (json_st, _, json_body) = send_req(
            addr,
            &format!(
                "GET / HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(json_st, 503);
        let bundle_err: yunta_protocol::error::ProtocolError =
            serde_json::from_slice(&json_body).unwrap();
        assert_eq!(bundle_err.rule.as_deref(), Some("web_bundle_unavailable"));
    }

    // Missing /assets/* returns ProtocolError JSON (`asset_not_found`) without `cargo xtask web`.
    let (asset_st, _, asset_body) = send_req(
        addr,
        &format!(
            "GET /assets/missing-123.js HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(asset_st, 404);
    let asset_err: yunta_protocol::error::ProtocolError =
        serde_json::from_slice(&asset_body).unwrap();
    assert_eq!(asset_err.code, yunta_protocol::error::ErrorCode::NotFound);
    assert_eq!(asset_err.rule.as_deref(), Some("asset_not_found"));
    assert!(!asset_err.problem.contains("cargo xtask web"));

    // REST 404 and /internal/opened-places 401 return unified ProtocolError JSON.
    let (nf_st, _, nf_body) = send_req(
        addr,
        &format!("GET /no-such-route HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(nf_st, 404);
    let nf_err: yunta_protocol::error::ProtocolError = serde_json::from_slice(&nf_body).unwrap();
    assert_eq!(nf_err.code, yunta_protocol::error::ErrorCode::NotFound);
    assert_eq!(nf_err.rule.as_deref(), Some("not_found"));

    let (unauth_st, _, unauth_body) = send_req(
        addr,
        &format!(
            "GET /internal/opened-places HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(unauth_st, 401);
    let unauth_err: yunta_protocol::error::ProtocolError =
        serde_json::from_slice(&unauth_body).unwrap();
    assert_eq!(
        unauth_err.code,
        yunta_protocol::error::ErrorCode::Unauthenticated
    );
    assert_eq!(unauth_err.rule.as_deref(), Some("unauthenticated"));

    srv.stop().await;
}
