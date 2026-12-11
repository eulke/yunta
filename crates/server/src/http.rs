//! Local loopback web and remote HTTP/1.1 + WebSocket server serving the Surco
//! WebAssembly workspace (`/` and SPA routes, static assets, `/ws`), JSON-RPC 2.0
//! (`/rpc`), health (`/healthz`), OpenMetrics (`/metrics`), JWKS, and the optional
//! model gateway (`/gateway/messages`).

use std::net::SocketAddr;
use std::sync::Arc;

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use yunta_domain::event::Surface;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::Method;
use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcId, RpcResponse};

use crate::auth::{AuthContext, WEB_SESSION_COOKIE_NAME};
use crate::dispatch::Dispatcher;
use crate::web_assets::{
    build_web_csp, is_spa_route, load_index_html, load_static_asset, sanitize_next_path,
};

/// Maximum allowed HTTP request body size for RPC and gateway frames (4 MiB).
const MAX_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Listener mode distinguishing the on-demand loopback web host from a remote `--listen` server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerMode {
    Remote,
    LocalWeb,
}

/// Running TCP HTTP/WebSocket server handle for either remote `--listen` or on-demand local web.
pub struct RemoteServer {
    addr: SocketAddr,
    dispatcher: Arc<Dispatcher>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl RemoteServer {
    /// Binds a remote HTTP/WebSocket server on `bind_addr` (pass `127.0.0.1:0` for an ephemeral port).
    pub async fn bind(
        bind_addr: SocketAddr,
        dispatcher: Arc<Dispatcher>,
    ) -> Result<Self, std::io::Error> {
        Self::bind_with_mode(bind_addr, dispatcher, ServerMode::Remote).await
    }

    /// Binds an on-demand local loopback web server strictly enforcing exact-port loopback
    /// `Host`/`Origin` headers and `HttpOnly; SameSite=Strict` session cookies.
    ///
    /// Boxed to break the recursive `Future` cycle between HTTP RPC handling and
    /// on-demand loopback listener creation during `token.create`.
    pub fn bind_local_web(
        bind_addr: SocketAddr,
        dispatcher: Arc<Dispatcher>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Self, std::io::Error>> + Send>>
    {
        Box::pin(Self::bind_with_mode(
            bind_addr,
            dispatcher,
            ServerMode::LocalWeb,
        ))
    }

    async fn bind_with_mode(
        bind_addr: SocketAddr,
        dispatcher: Arc<Dispatcher>,
        mode: ServerMode,
    ) -> Result<Self, std::io::Error> {
        dispatcher.attach_self(&dispatcher);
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
                            handle_http_connection(stream, d, addr, mode).await;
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

    /// Stops the HTTP accept loop cleanly.
    pub async fn stop(mut self) {
        if let Some(h) = self.task.take() {
            h.abort();
            // best-effort: wait for accept loop task cancellation.
            let _ = h.await;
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

#[derive(Default)]
struct HttpHeaders {
    content_length: usize,
    auth: Option<String>,
    cookie: Option<String>,
    surface: Option<String>,
    host: Option<String>,
    origin: Option<String>,
    forwarded_proto: Option<String>,
    upgrade: Option<String>,
    connection: Option<String>,
    ws_key: Option<String>,
    ws_version: Option<String>,
    duplicate_host_or_origin: bool,
}

#[allow(clippy::too_many_lines)]
async fn handle_http_connection(
    stream: tokio::net::TcpStream,
    disp: Arc<Dispatcher>,
    bound_addr: SocketAddr,
    mode: ServerMode,
) {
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

    let mut headers = HttpHeaders::default();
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
                "content-length" => headers.content_length = val.parse().unwrap_or(0),
                "authorization" => headers.auth = Some(val),
                "cookie" => match headers.cookie.as_mut() {
                    Some(existing) => {
                        existing.push_str("; ");
                        existing.push_str(&val);
                    }
                    None => headers.cookie = Some(val),
                },
                "x-yunta-surface" => headers.surface = Some(val),
                "x-forwarded-proto" => headers.forwarded_proto = Some(val),
                "host" => {
                    if headers.host.is_some() {
                        headers.duplicate_host_or_origin = true;
                    } else {
                        headers.host = Some(val);
                    }
                }
                "origin" => {
                    if headers.origin.is_some() {
                        headers.duplicate_host_or_origin = true;
                    } else {
                        headers.origin = Some(val);
                    }
                }
                "upgrade" => headers.upgrade = Some(val),
                "connection" => headers.connection = Some(val),
                "sec-websocket-key" => headers.ws_key = Some(val),
                "sec-websocket-version" => headers.ws_version = Some(val),
                _ => {}
            }
        }
    }

    if headers.duplicate_host_or_origin {
        // best-effort: reject ambiguous duplicate Host or Origin headers.
        let _ = write_http_response(
            &mut write_half,
            "400 Bad Request",
            "application/json",
            b"{\"error\":\"duplicate host or origin header\"}",
        )
        .await;
        return;
    }

    if mode == ServerMode::LocalWeb
        && !validate_host_and_origin(
            mode,
            bound_addr,
            headers.host.as_deref(),
            headers.origin.as_deref(),
            false,
        )
    {
        // best-effort: every request on the local loopback web listener must carry valid Host/Origin.
        let _ = write_http_response(
            &mut write_half,
            "403 Forbidden",
            "application/json",
            b"{\"error\":\"foreign host or origin refused\"}",
        )
        .await;
        return;
    }

    if headers.content_length > MAX_HTTP_BODY_BYTES {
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

    let mut body = vec![0u8; headers.content_length];
    if headers.content_length > 0 && reader.read_exact(&mut body).await.is_err() {
        return;
    }

    let (clean_path, query) = path.split_once('?').unwrap_or((path, ""));
    let now_ms = current_epoch_ms();
    let is_tls = mode == ServerMode::Remote
        && headers
            .forwarded_proto
            .as_deref()
            .is_some_and(|p| p.trim().eq_ignore_ascii_case("https"));

    match (http_method, clean_path) {
        ("GET", "/ws") => {
            if !validate_host_and_origin(
                mode,
                bound_addr,
                headers.host.as_deref(),
                headers.origin.as_deref(),
                true,
            ) {
                // best-effort: refuse cross-origin WebSocket upgrades.
                let _ = write_http_response(
                    &mut write_half,
                    "403 Forbidden",
                    "application/json",
                    b"{\"error\":\"foreign host or origin refused\"}",
                )
                .await;
                return;
            }
            let is_ws_upgrade = headers
                .upgrade
                .as_deref()
                .is_some_and(|u| u.eq_ignore_ascii_case("websocket"))
                && headers
                    .connection
                    .as_deref()
                    .is_some_and(|c| c.to_ascii_lowercase().contains("upgrade"))
                && headers.ws_version.as_deref() == Some("13");
            let Some(ws_key) = headers.ws_key.as_deref().filter(|k| !k.trim().is_empty()) else {
                // best-effort: reject non-WebSocket request to /ws.
                let _ = write_http_response(
                    &mut write_half,
                    "400 Bad Request",
                    "application/json",
                    b"{\"error\":\"missing Sec-WebSocket-Key\"}",
                )
                .await;
                return;
            };
            if !is_ws_upgrade {
                // best-effort: reject invalid WebSocket upgrade headers.
                let _ = write_http_response(
                    &mut write_half,
                    "426 Upgrade Required",
                    "application/json",
                    b"{\"error\":\"expected WebSocket upgrade\"}",
                )
                .await;
                return;
            }

            let auth_res = authenticate_ws(&disp, mode, &headers, now_ms);
            let (auth, ws_guard) = match auth_res {
                Ok(pair) => pair,
                Err(err) => {
                    let payload = serde_json::to_vec(&err).unwrap_or_default();
                    // best-effort: reject unauthenticated WebSocket upgrade.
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

            crate::ws::serve_ws_session(reader, write_half, ws_key, disp, auth, ws_guard).await;
        }
        ("GET", "/favicon.ico") => {
            if !validate_host_and_origin(
                mode,
                bound_addr,
                headers.host.as_deref(),
                headers.origin.as_deref(),
                false,
            ) {
                // best-effort: refuse foreign Host/Origin on favicon.
                let _ = write_http_response(
                    &mut write_half,
                    "403 Forbidden",
                    "application/json",
                    b"{\"error\":\"foreign host or origin refused\"}",
                )
                .await;
                return;
            }
            // best-effort: silence browser favicon 404 probes.
            let _ = write_empty_response(&mut write_half, "204 No Content").await;
        }
        ("GET", p) if is_spa_route(p) => {
            if !validate_host_and_origin(
                mode,
                bound_addr,
                headers.host.as_deref(),
                headers.origin.as_deref(),
                false,
            ) {
                // best-effort: refuse foreign Host or Origin on web UI.
                let _ = write_http_response(
                    &mut write_half,
                    "403 Forbidden",
                    "application/json",
                    b"{\"error\":\"foreign host or origin refused\"}",
                )
                .await;
                return;
            }
            let raw_tok = query_param(query, "t").or_else(|| query_param(query, "token"));
            if let Some(tok) = raw_tok {
                let auth = match disp.tokens().authenticate_web_login(
                    tok,
                    now_ms,
                    mode == ServerMode::LocalWeb,
                ) {
                    Ok(a) => a,
                    Err(err) => {
                        let status = if err.code == ErrorCode::Forbidden {
                            "403 Forbidden"
                        } else {
                            "401 Unauthorized"
                        };
                        let payload = serde_json::to_vec(&err).unwrap_or_default();
                        // best-effort: reject spent/invalid/non-web login token.
                        let _ = write_http_response(
                            &mut write_half,
                            status,
                            "application/json",
                            &payload,
                        )
                        .await;
                        return;
                    }
                };
                let sid = match disp.web_sessions().create_session(auth, now_ms) {
                    Ok(s) => s,
                    Err(err) => {
                        let payload = serde_json::to_vec(&err).unwrap_or_default();
                        // best-effort: report session creation error.
                        let _ = write_http_response(
                            &mut write_half,
                            "500 Internal Server Error",
                            "application/json",
                            &payload,
                        )
                        .await;
                        return;
                    }
                };
                let fallback_next = (clean_path != "/" && clean_path != "/index.html")
                    .then(|| clean_path.to_string());
                let decoded_next = query_param(query, "next")
                    .map(percent_decode)
                    .or(fallback_next);
                let next_loc = sanitize_next_path(decoded_next.as_deref());
                // best-effort: issue HttpOnly SameSite=Strict cookie and strip token from URL.
                let _ = write_session_redirect(&mut write_half, &sid, &next_loc, is_tls).await;
                return;
            }

            if mode == ServerMode::LocalWeb {
                let authed = headers.cookie.as_deref().is_some_and(|c| {
                    disp.web_sessions()
                        .authenticate_cookie_header(c, now_ms)
                        .is_ok()
                });
                if !authed {
                    let expired_html = "<!doctype html>\n<html lang=\"en\">\n<head><meta charset=\"utf-8\"><title>Yunta</title></head>\n<body><main><h1>Web session expired</h1><p>Run <code>yunta open</code> to start a new local web session.</p></main></body>\n</html>\n";
                    let csp = build_web_csp(headers.host.as_deref(), is_tls);
                    // best-effort: tell returning tab to run `yunta open` again.
                    let _ = write_web_html_response(
                        &mut write_half,
                        "401 Unauthorized",
                        &csp,
                        expired_html.as_bytes(),
                    )
                    .await;
                    return;
                }
            }

            let csp = build_web_csp(headers.host.as_deref(), is_tls);
            let html = load_index_html(&csp);
            // best-effort: serve web entry page with strict CSP.
            let _ = write_web_html_response(&mut write_half, "200 OK", &csp, &html).await;
        }
        ("GET", "/boot.js" | "/surco.css" | "/pkg/yunta_web.js" | "/pkg/yunta_web_bg.wasm") => {
            if !validate_host_and_origin(
                mode,
                bound_addr,
                headers.host.as_deref(),
                headers.origin.as_deref(),
                false,
            ) {
                // best-effort: refuse foreign Host or Origin on static assets.
                let _ = write_http_response(
                    &mut write_half,
                    "403 Forbidden",
                    "application/json",
                    b"{\"error\":\"foreign host or origin refused\"}",
                )
                .await;
                return;
            }
            if mode == ServerMode::LocalWeb {
                let authed = headers.cookie.as_deref().is_some_and(|c| {
                    disp.web_sessions()
                        .authenticate_cookie_header(c, now_ms)
                        .is_ok()
                });
                if !authed {
                    // best-effort: require valid session cookie for local static assets.
                    let _ = write_http_response(
                        &mut write_half,
                        "401 Unauthorized",
                        "application/json",
                        b"{\"error\":\"web session expired; run yunta open\"}",
                    )
                    .await;
                    return;
                }
            }
            if let Some(asset) = load_static_asset(clean_path) {
                // best-effort: serve embedded or on-disk web asset.
                let _ = write_http_response(
                    &mut write_half,
                    "200 OK",
                    asset.content_type,
                    &asset.bytes,
                )
                .await;
            } else {
                // best-effort: report missing web bundle asset.
                let _ = write_http_response(
                    &mut write_half,
                    "404 Not Found",
                    "application/json",
                    b"{\"error\":\"web bundle asset not built; run cargo xtask web\"}",
                )
                .await;
            }
        }
        ("GET", "/healthz") if mode == ServerMode::Remote => {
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
        ("GET", "/metrics") if mode == ServerMode::Remote => {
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
        ("GET", "/.well-known/jwks.json") if mode == ServerMode::Remote => {
            let jwks = crate::gateway::GatewayState::jwks_json(disp.policy().keypair());
            let payload = serde_json::to_vec(&jwks).unwrap_or_default();
            // best-effort: write JWKS document before closing socket.
            let _ =
                write_http_response(&mut write_half, "200 OK", "application/json", &payload).await;
        }
        ("POST", "/gateway/messages") if mode == ServerMode::Remote => {
            let bearer = extract_bearer(headers.auth.as_deref());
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
            let bearer = extract_bearer(headers.auth.as_deref());
            let using_cookie =
                mode == ServerMode::LocalWeb || (bearer.is_none() && headers.cookie.is_some());
            let require_origin = mode == ServerMode::LocalWeb || using_cookie;
            if !validate_host_and_origin(
                mode,
                bound_addr,
                headers.host.as_deref(),
                headers.origin.as_deref(),
                require_origin,
            ) {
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

            let (auth, surface) = if using_cookie {
                let cookie_hdr = headers.cookie.as_deref().unwrap_or("");
                match disp
                    .web_sessions()
                    .authenticate_cookie_header(cookie_hdr, now_ms)
                {
                    Ok((_, ctx)) => (ctx, Surface::Web),
                    Err(err) => {
                        let err_resp = RpcResponse::err(RpcId::Number(0), err);
                        let payload = serde_json::to_vec(&err_resp).unwrap_or_default();
                        // best-effort: write 401 session error before closing.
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
            } else {
                let surface = parse_surface(headers.surface.as_deref());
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
                match disp.tokens().authenticate(raw_token, now_ms) {
                    Ok(ctx) => (ctx, surface),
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

fn authenticate_ws(
    disp: &Arc<Dispatcher>,
    mode: ServerMode,
    headers: &HttpHeaders,
    now_ms: i64,
) -> Result<(AuthContext, Option<crate::auth::WebSocketSessionGuard>), ProtocolError> {
    if let Some(cookie_hdr) = headers.cookie.as_deref() {
        if let Ok((sess_hash, auth)) = disp
            .web_sessions()
            .authenticate_cookie_header(cookie_hdr, now_ms)
        {
            let guard = disp.web_sessions().track_ws(sess_hash);
            return Ok((auth, guard));
        }
    }
    if mode == ServerMode::Remote {
        if let Some(bearer) = extract_bearer(headers.auth.as_deref()) {
            let auth = disp.tokens().authenticate(bearer, now_ms)?;
            return Ok((auth, None));
        }
    }
    Err(ProtocolError::new(
        ErrorCode::Unauthenticated,
        Some("missing_web_session"),
        "web session missing or expired; run `yunta open` to authenticate",
    ))
}

fn extract_bearer(auth_header: Option<&str>) -> Option<&str> {
    auth_header.and_then(|h| {
        h.strip_prefix("Bearer ")
            .or_else(|| h.strip_prefix("bearer "))
    })
}

fn parse_surface(surface_header: Option<&str>) -> Surface {
    match surface_header {
        Some("mcp") => Surface::Mcp,
        Some("tui") => Surface::Tui,
        Some("web") => Surface::Web,
        Some("desktop") => Surface::Desktop,
        Some("bridge") => Surface::Bridge,
        _ => Surface::Cli,
    }
}

fn validate_host_and_origin(
    mode: ServerMode,
    bound_addr: SocketAddr,
    host: Option<&str>,
    origin: Option<&str>,
    require_origin: bool,
) -> bool {
    let port = bound_addr.port();
    if mode == ServerMode::LocalWeb {
        let Some(h) = host else {
            return false;
        };
        let lower_host = h.trim().to_ascii_lowercase();
        let expected_ip = format!("127.0.0.1:{port}");
        let expected_localhost = format!("localhost:{port}");
        if lower_host != expected_ip && lower_host != expected_localhost {
            return false;
        }
        match origin {
            Some(o) => {
                let lower_origin = o.trim().to_ascii_lowercase();
                lower_origin == format!("http://{expected_ip}")
                    || lower_origin == format!("http://{expected_localhost}")
            }
            None => !require_origin,
        }
    } else if bound_addr.ip().is_loopback() {
        let Some(h) = host else {
            return false;
        };
        let lower = h.trim().to_ascii_lowercase();
        let expected_ip = format!("127.0.0.1:{port}");
        let expected_localhost = format!("localhost:{port}");
        let expected_v6 = format!("[::1]:{port}");
        if lower != expected_ip && lower != expected_localhost && lower != expected_v6 {
            return false;
        }
        match origin {
            Some(o) => {
                let lower_o = o.trim().to_ascii_lowercase();
                lower_o == format!("http://{expected_ip}")
                    || lower_o == format!("http://{expected_localhost}")
                    || lower_o == format!("https://{expected_ip}")
                    || lower_o == format!("https://{expected_localhost}")
            }
            None => !require_origin,
        }
    } else {
        match origin {
            Some(o) => {
                let Some(h) = host else {
                    return false;
                };
                let stripped = o
                    .trim()
                    .strip_prefix("https://")
                    .or_else(|| o.trim().strip_prefix("http://"))
                    .unwrap_or("");
                stripped.eq_ignore_ascii_case(h.trim())
            }
            None => !require_origin,
        }
    }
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

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes.get(i) == Some(&b'%') {
            if let (Some(&hi), Some(&lo)) = (bytes.get(i + 1), bytes.get(i + 2)) {
                if let (Some(h), Some(l)) = (hex_nibble(hi), hex_nibble(lo)) {
                    out.push((h << 4) | l);
                    i += 3;
                    continue;
                }
            }
        }
        if let Some(&b) = bytes.get(i) {
            out.push(b);
        }
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| raw.to_string())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn current_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0)
}

async fn write_session_redirect(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    session_id: &str,
    location: &str,
    secure: bool,
) -> std::io::Result<()> {
    let secure_attr = if secure { "; Secure" } else { "" };
    let head = format!(
        "HTTP/1.1 303 See Other\r\nLocation: {location}\r\nSet-Cookie: {WEB_SESSION_COOKIE_NAME}={session_id}; HttpOnly; SameSite=Strict{secure_attr}; Path=/\r\nCache-Control: no-store\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    writer.write_all(head.as_bytes()).await?;
    writer.flush().await
}

async fn write_empty_response(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    status: &str,
) -> std::io::Result<()> {
    let head = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    writer.write_all(head.as_bytes()).await?;
    writer.flush().await
}

async fn write_web_html_response(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    status: &str,
    csp: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Security-Policy: {csp}\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    writer.write_all(head.as_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await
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
