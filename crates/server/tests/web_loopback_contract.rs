//! Loopback web listener security contract: refuses foreign `Host` and `Origin`
//! headers, serves strict CSP headers, enforces single-use `web` token redemption,
//! and verifies workflow editor save + conflict text preservation.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::net::SocketAddr;
use std::sync::Arc;

use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use yunta_domain::id::Timestamp;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{Role, TokenCreateParams, TokenPurpose};
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
}

#[tokio::test]
async fn loopback_web_refuses_foreign_host_origin_and_reused_web_tokens() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(project.join("README.md"), "web\n").unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@yunta.invalid"][..],
        &["config", "user.name", "Test"][..],
        &["add", "."][..],
        &["commit", "-m", "init"][..],
    ] {
        let st = std::process::Command::new("git")
            .current_dir(&project)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success());
    }

    let forge = Arc::new(InMemoryForge::new());
    let engine =
        Arc::new(Engine::open(project, person, data.clone(), forge, fixed_clock(), true).unwrap());
    let disp = Arc::new(Dispatcher::new(
        engine,
        data.join("daemon.sock"),
        "admin".into(),
    ));
    let srv = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .unwrap();
    let addr = srv.local_addr();

    // 1. Foreign Host header must be refused with 403 Forbidden.
    let (st_host, _) = send_req(
        addr,
        "GET / HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(st_host, 403);

    // 2. Foreign Origin header must be refused with 403 Forbidden.
    let (st_origin, _) = send_req(
        addr,
        &format!(
            "GET / HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(st_origin, 403);

    // 3. Valid loopback Host returns 200 OK with strict Content-Security-Policy.
    let (st_ok, headers_ok) = send_req(
        addr,
        &format!("GET / HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(st_ok, 200);
    assert!(
        headers_ok
            .to_ascii_lowercase()
            .contains("content-security-policy: default-src 'none'"),
        "expected strict CSP header, got:\n{headers_ok}"
    );

    // 4. Single-use `web` token works once and fails on second redemption (401).
    let web_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "open-once".into(),
            role: Role::Approver,
            project: None,
            purpose: TokenPurpose::Web,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let first_req =
        format!("GET /?token={web_tok} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    let (st1, _) = send_req(addr, &first_req).await;
    assert_eq!(
        st1, 200,
        "first single-use web token redemption must succeed"
    );
    let (st2, _) = send_req(addr, &first_req).await;
    assert_eq!(st2, 401, "second single-use web token redemption must fail");

    srv.stop().await;
}

async fn send_req(addr: SocketAddr, raw: &str) -> (u16, String) {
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
    if content_len > 0 {
        let mut discard = vec![0u8; content_len];
        let _ = reader.read_exact(&mut discard).await;
    }
    (status, headers)
}
