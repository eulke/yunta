//! Remote HTTP/1.1 JSON-RPC 2.0 server serving `/rpc`, `/healthz`, and `/metrics`
//! with bearer token authentication and role-based access control.

use std::net::SocketAddr;
use std::sync::Arc;

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use yunta_domain::event::Surface;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::Method;
use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcId, RpcResponse};

use crate::dispatch::Dispatcher;

/// Maximum allowed HTTP request body size for remote RPC frames (4 MiB).
const MAX_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Running remote TCP/HTTP JSON-RPC server handle.
pub struct RemoteServer {
    addr: SocketAddr,
    dispatcher: Arc<Dispatcher>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl RemoteServer {
    /// Binds a remote HTTP JSON-RPC server on `bind_addr` (pass `127.0.0.1:0` for ephemeral port).
    pub async fn bind(
        bind_addr: SocketAddr,
        dispatcher: Arc<Dispatcher>,
    ) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind(bind_addr).await?;
        let addr = listener.local_addr()?;
        let disp = Arc::clone(&dispatcher);
        let mut shutdown_rx = disp.subscribe_shutdown();

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.recv() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break; };
                        let d = Arc::clone(&disp);
                        tokio::spawn(async move {
                            handle_http_connection(stream, d).await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            addr,
            dispatcher,
            task: Some(task),
        })
    }

    /// Returns the bound listening address.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Returns the underlying dispatcher.
    #[must_use]
    pub fn dispatcher(&self) -> &Arc<Dispatcher> {
        &self.dispatcher
    }

    /// Stops the remote HTTP accept loop cleanly.
    pub async fn stop(mut self) {
        if let Some(h) = self.task.take() {
            h.abort();
        }
    }
}

impl Drop for RemoteServer {
    fn drop(&mut self) {
        if let Some(h) = self.task.take() {
            h.abort();
        }
    }
}

async fn handle_http_connection(stream: tokio::net::TcpStream, disp: Arc<Dispatcher>) {
    let _client_guard = disp.track_client();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let http_method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");

    let mut content_length: usize = 0;
    let mut auth_header: Option<String> = None;
    let mut surface_header: Option<String> = None;
    let mut host_header: Option<String> = None;
    let mut origin_header: Option<String> = None;

    loop {
        let mut header_line = String::new();
        if reader.read_line(&mut header_line).await.unwrap_or(0) == 0 {
            return;
        }
        let trimmed = header_line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            match key.as_str() {
                "content-length" => content_length = val.parse().unwrap_or(0),
                "authorization" => auth_header = Some(val),
                "x-yunta-surface" => surface_header = Some(val),
                "host" => host_header = Some(val),
                "origin" => origin_header = Some(val),
                _ => {}
            }
        }
    }

    if content_length > MAX_HTTP_BODY_BYTES {
        // best-effort: inform client that request payload exceeds limit.
        let _ = write_http_response(
            &mut write_half,
            "413 Payload Too Large",
            "application/json",
            b"{\"error\":\"body too large\"}",
        )
        .await;
        return;
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).await.is_err() {
        return;
    }

    let (clean_path, query) = path.split_once('?').unwrap_or((path, ""));

    match (http_method, clean_path) {
        ("GET", "/") | ("GET", "/index.html") => {
            if !is_loopback_host_and_origin(host_header.as_deref(), origin_header.as_deref()) {
                // best-effort: refuse foreign Host or Origin on loopback web UI.
                let _ = write_http_response(
                    &mut write_half,
                    "403 Forbidden",
                    "application/json",
                    b"{\"error\":\"foreign host or origin refused\"}",
                )
                .await;
                return;
            }
            if let Some(tok) = query_param(query, "token") {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
                    .unwrap_or(0);
                if let Err(err) = disp.tokens().authenticate(tok, now_ms) {
                    let payload = serde_json::to_vec(&err).unwrap_or_default();
                    // best-effort: reject spent/invalid single-use web token.
                    let _ = write_http_response(
                        &mut write_half,
                        "401 Unauthorized",
                        "application/json",
                        &payload,
                    )
                    .await;
                    return;
                }
            }
            let html = "<!doctype html>\n<html lang=\"en\">\n<head><meta charset=\"utf-8\"><title>Yunta</title></head>\n<body><div id=\"surco-root\">Yunta web workspace ready. Run <code>cargo xtask web</code> to build the WebAssembly bundle.</div></body>\n</html>\n";
            // best-effort: serve web entry page with strict CSP.
            let _ = write_web_html_response(&mut write_half, "200 OK", html.as_bytes()).await;
        }
        ("GET", "/healthz") => {
            let health = json!({
                "ok": true,
                "version": env!("CARGO_PKG_VERSION"),
                "failed_webhooks": disp.outbox().total_failed_deliveries(),
            });
            let payload = serde_json::to_vec(&health).unwrap_or_default();
            // best-effort: write health response before closing socket.
            let _ =
                write_http_response(&mut write_half, "200 OK", "application/json", &payload).await;
        }
        ("GET", "/metrics") => {
            if disp
                .policy()
                .active_policy()
                .is_some_and(|p| !p.metrics_allowed)
            {
                // best-effort: notify caller that metrics are disabled by org policy.
                let _ = write_http_response(
                    &mut write_half,
                    "403 Forbidden",
                    "application/json",
                    b"{\"error\":\"metrics disabled by organization policy\"}",
                )
                .await;
                return;
            }
            let text = disp.render_openmetrics();
            // best-effort: write OpenMetrics payload before closing socket.
            let _ = write_http_response(
                &mut write_half,
                "200 OK",
                "text/plain; version=0.0.4",
                text.as_bytes(),
            )
            .await;
        }
        ("GET", "/.well-known/jwks.json") => {
            let jwks = crate::gateway::GatewayState::jwks_json(disp.policy().keypair());
            let payload = serde_json::to_vec(&jwks).unwrap_or_default();
            // best-effort: write JWKS document before closing socket.
            let _ =
                write_http_response(&mut write_half, "200 OK", "application/json", &payload).await;
        }
        ("POST", "/gateway/messages") => {
            let bearer = auth_header.as_deref().and_then(|h| {
                h.strip_prefix("Bearer ")
                    .or_else(|| h.strip_prefix("bearer "))
            });
            let Some(run_token) = bearer else {
                // best-effort: return 401 when gateway run token is absent.
                let _ = write_http_response(
                    &mut write_half,
                    "401 Unauthorized",
                    "application/json",
                    b"{\"error\":\"missing gateway run token\"}",
                )
                .await;
                return;
            };
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
                .unwrap_or(0);
            match disp
                .gateway()
                .forward_request(disp.policy().keypair(), run_token, &body, now_ms)
                .await
            {
                Ok((code, upstream_body)) => {
                    let status = if code == 200 {
                        "200 OK".to_string()
                    } else {
                        format!("{code} Upstream")
                    };
                    // best-effort: relay upstream gateway response body to session.
                    let _ = write_http_response(
                        &mut write_half,
                        &status,
                        "application/json",
                        &upstream_body,
                    )
                    .await;
                }
                Err(err) => {
                    let status = match err.code {
                        ErrorCode::Unauthenticated => "401 Unauthorized",
                        ErrorCode::Forbidden | ErrorCode::Refused => "403 Forbidden",
                        _ => "502 Bad Gateway",
                    };
                    let payload = serde_json::to_vec(&err).unwrap_or_default();
                    // best-effort: write structured gateway rejection before closing.
                    let _ =
                        write_http_response(&mut write_half, status, "application/json", &payload)
                            .await;
                }
            }
        }
        ("POST", "/rpc") => {
            if !is_loopback_host_and_origin(host_header.as_deref(), origin_header.as_deref()) {
                // best-effort: refuse cross-origin browser requests to /rpc.
                let _ = write_http_response(
                    &mut write_half,
                    "403 Forbidden",
                    "application/json",
                    b"{\"error\":\"foreign host or origin refused\"}",
                )
                .await;
                return;
            }
            let surface = match surface_header.as_deref() {
                Some("mcp") => Surface::Mcp,
                Some("tui") => Surface::Tui,
                Some("web") => Surface::Web,
                Some("desktop") => Surface::Desktop,
                Some("bridge") => Surface::Bridge,
                _ => Surface::Cli,
            };
            let bearer = auth_header.as_deref().and_then(|h| {
                h.strip_prefix("Bearer ")
                    .or_else(|| h.strip_prefix("bearer "))
            });
            let Some(raw_token) = bearer else {
                let err_resp = RpcResponse::err(
                    RpcId::Number(0),
                    ProtocolError::new(
                        ErrorCode::Unauthenticated,
                        Some("missing_token"),
                        "provide `Authorization: Bearer <token>`",
                    ),
                );
                let payload = serde_json::to_vec(&err_resp).unwrap_or_default();
                // best-effort: write 401 response before closing.
                let _ = write_http_response(
                    &mut write_half,
                    "401 Unauthorized",
                    "application/json",
                    &payload,
                )
                .await;
                return;
            };

            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
                .unwrap_or(0);
            let auth = match disp.tokens().authenticate(raw_token, now_ms) {
                Ok(ctx) => ctx,
                Err(err) => {
                    let err_resp = RpcResponse::err(RpcId::Number(0), err);
                    let payload = serde_json::to_vec(&err_resp).unwrap_or_default();
                    // best-effort: write 401 error response before closing.
                    let _ = write_http_response(
                        &mut write_half,
                        "401 Unauthorized",
                        "application/json",
                        &payload,
                    )
                    .await;
                    return;
                }
            };

            let resp = match parse_frame(&body) {
                Ok(RpcFrame::Request(req)) => {
                    if let Some(m) = Method::parse(&req.method) {
                        if let Err(err) = auth.authorize(m) {
                            disp.audit().record(
                                now_ms,
                                &auth.actor_id,
                                auth.role,
                                surface,
                                &req.method,
                                false,
                                Some(err.code),
                                err.rule.clone(),
                            );
                            RpcResponse::err(req.id, err)
                        } else {
                            disp.handle_with_auth(req, surface, &auth).await
                        }
                    } else {
                        disp.handle_with_auth(req, surface, &auth).await
                    }
                }
                Ok(_) => RpcResponse::err(
                    RpcId::Number(0),
                    ProtocolError::invalid(
                        "expected_request",
                        "POST /rpc expects a JSON-RPC request",
                    ),
                ),
                Err(err) => RpcResponse::err(RpcId::Number(0), err),
            };
            let payload = serde_json::to_vec(&resp).unwrap_or_default();
            // best-effort: write RPC response before closing connection.
            let _ =
                write_http_response(&mut write_half, "200 OK", "application/json", &payload).await;
        }
        _ => {
            // best-effort: write 404 for unknown HTTP path.
            let _ = write_http_response(
                &mut write_half,
                "404 Not Found",
                "application/json",
                b"{\"error\":\"not found\"}",
            )
            .await;
        }
    }
}

async fn write_web_html_response(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    status: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Security-Policy: default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; connect-src 'self'\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    writer.write_all(head.as_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await
}

fn is_loopback_host_and_origin(host: Option<&str>, origin: Option<&str>) -> bool {
    if let Some(h) = host {
        let lower = h.trim().to_ascii_lowercase();
        let allowed = lower == "127.0.0.1"
            || lower.starts_with("127.0.0.1:")
            || lower == "localhost"
            || lower.starts_with("localhost:")
            || lower == "[::1]"
            || lower.starts_with("[::1]:");
        if !allowed {
            return false;
        }
    }
    if let Some(o) = origin {
        let lower = o.trim().to_ascii_lowercase();
        let allowed = lower.starts_with("http://127.0.0.1")
            || lower.starts_with("http://localhost")
            || lower.starts_with("https://127.0.0.1")
            || lower.starts_with("https://localhost");
        if !allowed {
            return false;
        }
    }
    true
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(v);
            }
        }
    }
    None
}

async fn write_http_response(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    writer.write_all(head.as_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await
}
