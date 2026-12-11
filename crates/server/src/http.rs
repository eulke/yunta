//! Local loopback web and remote HTTP/HTTPS + WebSocket server built on `axum`,
//! `hyper-util`, and `tokio-rustls` (TLS 1.3 + optional mTLS).
//!
//! Serves the Surco WebAssembly workspace (`/` and SPA routes, static assets,
//! `/ws`), JSON-RPC 2.0 (`/rpc`), health (`/healthz`), OpenMetrics (`/metrics`),
//! JWKS (`/.well-known/jwks.json`), and the streaming model gateway
//! (`/gateway/messages`).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{DefaultBodyLimit, State, WebSocketUpgrade};
use axum::http::header::{
    AUTHORIZATION, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, COOKIE, HOST, LOCATION,
    ORIGIN, SET_COOKIE,
};
use axum::http::{HeaderMap, HeaderValue, Method as HttpMethod, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use bytes::Bytes;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder as AutoConnBuilder;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::json;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use yunta_domain::event::Surface;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcId, RpcResponse};

use crate::auth::{AuthContext, WEB_SESSION_COOKIE_NAME};
use crate::dispatch::Dispatcher;
use crate::gateway::MAX_GATEWAY_BUFFERED_BODY_BYTES;
use crate::oidc::{OidcDiscoveryView, OidcVerifier};
use crate::web_assets::{
    build_web_csp, is_spa_route, load_index_html, load_static_asset, sanitize_next_path,
};
use crate::ws::MAX_WS_PAYLOAD_BYTES;

/// Maximum allowed HTTP request body size for RPC and gateway frames (4 MiB).
const MAX_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Maximum wait time in seconds to complete a TLS handshake on an accepted TCP socket.
const TLS_HANDSHAKE_TIMEOUT_SECS: u64 = 15;

/// Maximum wait time in seconds to read HTTP/1.1 request headers before closing an idle socket.
const HTTP_HEADER_READ_TIMEOUT_SECS: u64 = 15;

/// PEM certificate and private key paths configuring TLS 1.3 (and optional mTLS) for remote servers.
#[derive(Debug, Clone)]
pub struct TlsServerConfig {
    pub cert_pem_path: PathBuf,
    pub key_pem_path: PathBuf,
    /// Optional client CA PEM bundle enabling mutual TLS (mTLS) client certificate verification.
    pub client_ca_pem_path: Option<PathBuf>,
}

/// Listener mode distinguishing the on-demand loopback web host from a remote `--listen` server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerMode {
    Remote,
    LocalWeb,
}

#[derive(Clone)]
struct HttpAppState {
    disp: Arc<Dispatcher>,
    bound_addr: SocketAddr,
    mode: ServerMode,
    tls_enabled: bool,
}

/// Running TCP HTTP/HTTPS/WebSocket server handle for remote `--listen` or on-demand local web.
pub struct RemoteServer {
    addr: SocketAddr,
    tls_enabled: bool,
    dispatcher: Arc<Dispatcher>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl RemoteServer {
    /// Binds a remote plain-HTTP/WebSocket server on `bind_addr` (pass `127.0.0.1:0` for an ephemeral port).
    pub async fn bind(
        bind_addr: SocketAddr,
        dispatcher: Arc<Dispatcher>,
    ) -> Result<Self, std::io::Error> {
        Self::bind_internal(bind_addr, dispatcher, ServerMode::Remote, None).await
    }

    /// Binds a remote TLS 1.3 HTTPS/WSS server on `bind_addr` using PEM files from `tls_config`.
    pub async fn bind_tls(
        bind_addr: SocketAddr,
        dispatcher: Arc<Dispatcher>,
        tls_config: TlsServerConfig,
    ) -> Result<Self, std::io::Error> {
        let cert_pem = tokio::fs::read(&tls_config.cert_pem_path).await?;
        let key_pem = tokio::fs::read(&tls_config.key_pem_path).await?;
        let client_ca_pem = match tls_config.client_ca_pem_path {
            Some(ref path) => Some(tokio::fs::read(path).await?),
            None => None,
        };
        Self::bind_tls_pem(
            bind_addr,
            dispatcher,
            &cert_pem,
            &key_pem,
            client_ca_pem.as_deref(),
        )
        .await
    }

    /// Binds a remote TLS 1.3 HTTPS/WSS server on `bind_addr` using in-memory PEM buffers.
    pub async fn bind_tls_pem(
        bind_addr: SocketAddr,
        dispatcher: Arc<Dispatcher>,
        cert_pem: &[u8],
        key_pem: &[u8],
        client_ca_pem: Option<&[u8]>,
    ) -> Result<Self, std::io::Error> {
        let rustls_cfg = build_rustls_server_config(cert_pem, key_pem, client_ca_pem)?;
        let acceptor = TlsAcceptor::from(rustls_cfg);
        Self::bind_internal(bind_addr, dispatcher, ServerMode::Remote, Some(acceptor)).await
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
        Box::pin(Self::bind_internal(
            bind_addr,
            dispatcher,
            ServerMode::LocalWeb,
            None,
        ))
    }

    async fn bind_internal(
        bind_addr: SocketAddr,
        dispatcher: Arc<Dispatcher>,
        mode: ServerMode,
        tls_acceptor: Option<TlsAcceptor>,
    ) -> Result<Self, std::io::Error> {
        dispatcher.attach_self(&dispatcher);
        if mode == ServerMode::Remote {
            dispatcher.set_remote_mode(true);
        }
        let listener = TcpListener::bind(bind_addr).await?;
        let addr = listener.local_addr()?;
        let tls_enabled = tls_acceptor.is_some();
        let state = HttpAppState {
            disp: Arc::clone(&dispatcher),
            bound_addr: addr,
            mode,
            tls_enabled,
        };
        let router = build_router(state);
        let disp = Arc::clone(&dispatcher);
        let mut shutdown_rx = disp.subscribe_shutdown();

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.recv() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break; };
                        // best-effort: disable Nagle buffering to avoid Delayed-ACK stalls on keep-alive RPCs.
                        let _ = stream.set_nodelay(true);
                        let r = router.clone();
                        let d = Arc::clone(&disp);
                        let acceptor = tls_acceptor.clone();
                        tokio::spawn(async move {
                            let _client_guard = d.track_client();
                            if let Some(tls) = acceptor {
                                let handshake = tokio::time::timeout(
                                    Duration::from_secs(TLS_HANDSHAKE_TIMEOUT_SECS),
                                    tls.accept(stream),
                                )
                                .await;
                                let Ok(Ok(tls_stream)) = handshake else {
                                    return;
                                };
                                serve_io(tls_stream, r, d).await;
                            } else {
                                serve_io(stream, r, d).await;
                            }
                        });
                    }
                }
            }
        });

        Ok(Self {
            addr,
            tls_enabled,
            dispatcher,
            task: Some(task),
        })
    }

    /// Returns the bound listening address.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Returns `true` when this server terminates TLS 1.3 directly.
    #[must_use]
    pub const fn is_tls(&self) -> bool {
        self.tls_enabled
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

async fn serve_io<IO>(io: IO, router: Router, disp: Arc<Dispatcher>)
where
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let mut builder = AutoConnBuilder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(HTTP_HEADER_READ_TIMEOUT_SECS));
    builder.http2().timer(TokioTimer::new());

    let svc = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
        let mut r = router.clone();
        async move {
            use tower::Service as _;
            r.call(req).await
        }
    });

    let conn = builder.serve_connection_with_upgrades(TokioIo::new(io), svc);
    tokio::pin!(conn);
    let mut shutdown_rx = disp.subscribe_shutdown();

    tokio::select! {
        // best-effort: close cleanly when the connection finishes or peer resets.
        _ = conn.as_mut() => {}
        _ = shutdown_rx.recv() => {
            conn.as_mut().graceful_shutdown();
            // best-effort: allow in-flight response frames to flush briefly.
            let _ = tokio::time::timeout(Duration::from_secs(2), conn).await;
        }
    }
}

fn build_rustls_server_config(
    cert_pem: &[u8],
    key_pem: &[u8],
    client_ca_pem: Option<&[u8]>,
) -> std::io::Result<Arc<rustls::ServerConfig>> {
    // best-effort: install aws-lc-rs as the default rustls crypto provider once per process.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid TLS certificate PEM: {e}"),
            )
        })?;
    if certs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "TLS certificate PEM contains no certificates",
        ));
    }

    let key = PrivateKeyDer::from_pem_slice(key_pem).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid TLS private key PEM: {e}"),
        )
    })?;

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("cannot configure TLS 1.3: {e}"),
            )
        })?;

    let mut cfg = if let Some(ca_bytes) = client_ca_pem {
        let mut root_store = rustls::RootCertStore::empty();
        let ca_certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(ca_bytes)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("invalid client CA PEM: {e}"),
                )
            })?;
        for cert in ca_certs {
            root_store.add(cert).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("cannot load client CA certificate: {e}"),
                )
            })?;
        }
        let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(root_store))
            .build()
            .map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("cannot build mTLS client verifier: {e}"),
                )
            })?;
        builder
            .with_client_cert_verifier(verifier)
            .with_single_cert(certs, key)
    } else {
        builder.with_no_client_auth().with_single_cert(certs, key)
    }
    .map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("TLS certificate and key mismatch: {e}"),
        )
    })?;

    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

fn build_router(state: HttpAppState) -> Router {
    Router::new()
        .route("/ws", get(handle_ws))
        .route("/favicon.ico", get(handle_favicon))
        .route("/healthz", get(handle_healthz))
        .route("/metrics", get(handle_metrics))
        .route("/.well-known/jwks.json", get(handle_jwks))
        .route("/.well-known/yunta-oidc", get(handle_oidc_discovery))
        .route("/gateway/messages", post(handle_gateway_messages))
        .route("/rpc", post(handle_rpc))
        .route("/boot.js", get(handle_static_asset))
        .route("/surco.css", get(handle_static_asset))
        .route("/pkg/yunta_web.js", get(handle_static_asset))
        .route("/pkg/yunta_web_bg.wasm", get(handle_static_asset))
        .fallback(handle_fallback)
        .layer(DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES))
        .with_state(state)
}

async fn handle_ws(
    State(state): State<HttpAppState>,
    uri: Uri,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    if has_invalid_host_or_origin(&headers) {
        return json_bytes_response(
            StatusCode::BAD_REQUEST,
            b"{\"error\":\"invalid or duplicate host or origin header\"}",
        );
    }
    let host = extract_request_host(&headers, &uri);
    let origin = header_str(&headers, ORIGIN);
    let bearer = (state.mode == ServerMode::Remote)
        .then(|| extract_bearer(header_str(&headers, AUTHORIZATION)))
        .flatten();
    let require_origin = bearer.is_none();

    if !validate_host_and_origin(
        state.mode,
        state.bound_addr,
        effective_is_tls(&state, &headers),
        host.as_deref(),
        origin,
        require_origin,
    ) {
        return json_bytes_response(
            StatusCode::FORBIDDEN,
            b"{\"error\":\"foreign host or origin refused\"}",
        );
    }

    let now_ms = current_epoch_ms();
    let (auth, ws_guard) = match authenticate_ws(&state.disp, bearer, &headers, now_ms).await {
        Ok(pair) => pair,
        Err(err) => {
            let payload = serde_json::to_vec(&err).unwrap_or_default();
            return json_vec_response(StatusCode::UNAUTHORIZED, payload);
        }
    };

    let ws_upgrade = match ws {
        Ok(u) => u,
        Err(rejection) => return rejection.into_response(),
    };

    let disp = Arc::clone(&state.disp);
    ws_upgrade
        .max_message_size(MAX_WS_PAYLOAD_BYTES)
        .max_frame_size(MAX_WS_PAYLOAD_BYTES)
        .on_upgrade(move |socket| async move {
            crate::ws::serve_axum_ws(socket, disp, auth, ws_guard).await;
        })
}

async fn handle_favicon(
    State(state): State<HttpAppState>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, &headers, &uri, false) {
        return resp;
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn handle_healthz(
    State(state): State<HttpAppState>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, &headers, &uri, false) {
        return resp;
    }
    if state.mode != ServerMode::Remote {
        return not_found_response();
    }
    let health = json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "failed_webhooks": state.disp.outbox().total_failed_deliveries(),
    });
    json_vec_response(
        StatusCode::OK,
        serde_json::to_vec(&health).unwrap_or_default(),
    )
}

async fn handle_metrics(
    State(state): State<HttpAppState>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, &headers, &uri, false) {
        return resp;
    }
    if state.mode != ServerMode::Remote {
        return not_found_response();
    }
    if state
        .disp
        .policy()
        .active_policy()
        .is_some_and(|p| !p.metrics_allowed)
    {
        return json_bytes_response(
            StatusCode::FORBIDDEN,
            b"{\"error\":\"metrics disabled by organization policy\"}",
        );
    }
    let text = state.disp.render_openmetrics();
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/plain; version=0.0.4")
        .body(Body::from(text))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn handle_jwks(State(state): State<HttpAppState>, uri: Uri, headers: HeaderMap) -> Response {
    if let Some(resp) = check_common_host_origin(&state, &headers, &uri, false) {
        return resp;
    }
    if state.mode != ServerMode::Remote {
        return not_found_response();
    }
    let jwks = crate::gateway::GatewayState::jwks_json(state.disp.policy().keypair());
    json_vec_response(
        StatusCode::OK,
        serde_json::to_vec(&jwks).unwrap_or_default(),
    )
}

async fn handle_oidc_discovery(
    State(state): State<HttpAppState>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, &headers, &uri, false) {
        return resp;
    }
    if state.mode != ServerMode::Remote {
        return not_found_response();
    }
    let view = state
        .disp
        .oidc_verifier()
        .map_or_else(OidcDiscoveryView::disabled, |v| v.config().discovery_view());
    json_vec_response(
        StatusCode::OK,
        serde_json::to_vec(&view).unwrap_or_default(),
    )
}

async fn handle_gateway_messages(
    State(state): State<HttpAppState>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, &headers, &uri, false) {
        return resp;
    }
    if state.mode != ServerMode::Remote {
        return not_found_response();
    }
    let Some(run_token) = extract_bearer(header_str(&headers, AUTHORIZATION)) else {
        return json_bytes_response(
            StatusCode::UNAUTHORIZED,
            b"{\"error\":\"missing gateway run token\"}",
        );
    };
    let now_ms = current_epoch_ms();
    match state
        .disp
        .gateway()
        .forward_request_stream(
            state.disp.policy().keypair(),
            run_token,
            &body,
            &headers,
            now_ms,
        )
        .await
    {
        Ok(upstream) => {
            let status = upstream.status;
            let content_type = upstream.content_type.clone();
            if upstream.is_sse {
                let stream = upstream.into_usage_tracking_stream();
                Response::builder()
                    .status(status)
                    .header(CONTENT_TYPE, content_type)
                    .header(CACHE_CONTROL, "no-cache")
                    .header("x-accel-buffering", "no")
                    .body(Body::from_stream(stream))
                    .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
            } else {
                match upstream
                    .collect_bytes_bounded(MAX_GATEWAY_BUFFERED_BODY_BYTES)
                    .await
                {
                    Ok(bytes) => Response::builder()
                        .status(status)
                        .header(CONTENT_TYPE, content_type)
                        .body(Body::from(bytes))
                        .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response()),
                    Err(err) => {
                        let payload = serde_json::to_vec(&err).unwrap_or_default();
                        json_vec_response(StatusCode::BAD_GATEWAY, payload)
                    }
                }
            }
        }
        Err(err) => {
            let status = match err.code {
                ErrorCode::Invalid => StatusCode::BAD_REQUEST,
                ErrorCode::Unauthenticated => StatusCode::UNAUTHORIZED,
                ErrorCode::Forbidden | ErrorCode::Refused => StatusCode::FORBIDDEN,
                _ => StatusCode::BAD_GATEWAY,
            };
            let payload = serde_json::to_vec(&err).unwrap_or_default();
            json_vec_response(status, payload)
        }
    }
}

async fn handle_rpc(
    State(state): State<HttpAppState>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if has_invalid_host_or_origin(&headers) {
        return json_bytes_response(
            StatusCode::BAD_REQUEST,
            b"{\"error\":\"invalid or duplicate host or origin header\"}",
        );
    }
    let bearer = extract_bearer(header_str(&headers, AUTHORIZATION));
    let cookie_hdr = collect_cookie_header(&headers);
    let using_cookie =
        state.mode == ServerMode::LocalWeb || (bearer.is_none() && cookie_hdr.is_some());
    let require_origin = state.mode == ServerMode::LocalWeb || using_cookie;
    let host = extract_request_host(&headers, &uri);
    let origin = header_str(&headers, ORIGIN);

    if !validate_host_and_origin(
        state.mode,
        state.bound_addr,
        effective_is_tls(&state, &headers),
        host.as_deref(),
        origin,
        require_origin,
    ) {
        return json_bytes_response(
            StatusCode::FORBIDDEN,
            b"{\"error\":\"foreign host or origin refused\"}",
        );
    }

    let now_ms = current_epoch_ms();
    let (auth, surface) = if using_cookie {
        let cookie_str = cookie_hdr.as_deref().unwrap_or("");
        match state
            .disp
            .web_sessions()
            .authenticate_cookie_header(cookie_str, now_ms)
        {
            Ok((_, ctx)) => (ctx, Surface::Web),
            Err(err) => {
                let err_resp = RpcResponse::err(RpcId::Number(0), err);
                return json_vec_response(
                    StatusCode::UNAUTHORIZED,
                    serde_json::to_vec(&err_resp).unwrap_or_default(),
                );
            }
        }
    } else {
        let surface = parse_surface(header_str(&headers, "x-yunta-surface"));
        let Some(raw_token) = bearer else {
            let err_resp = RpcResponse::err(
                RpcId::Number(0),
                ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some("missing_token"),
                    "provide `Authorization: Bearer <token>`",
                ),
            );
            return json_vec_response(
                StatusCode::UNAUTHORIZED,
                serde_json::to_vec(&err_resp).unwrap_or_default(),
            );
        };
        match authenticate_remote_bearer(&state.disp, raw_token, now_ms).await {
            Ok(ctx) => (ctx, surface),
            Err(err) => {
                let err_resp = RpcResponse::err(RpcId::Number(0), err);
                return json_vec_response(
                    StatusCode::UNAUTHORIZED,
                    serde_json::to_vec(&err_resp).unwrap_or_default(),
                );
            }
        }
    };

    let resp = match parse_frame(&body) {
        Ok(RpcFrame::Request(req)) => state.disp.handle_with_auth(req, surface, &auth).await,
        Ok(_) => RpcResponse::err(
            RpcId::Number(0),
            ProtocolError::invalid("expected_request", "POST /rpc expects a JSON-RPC request"),
        ),
        Err(err) => RpcResponse::err(RpcId::Number(0), err),
    };
    json_vec_response(
        StatusCode::OK,
        serde_json::to_vec(&resp).unwrap_or_default(),
    )
}

async fn handle_static_asset(
    State(state): State<HttpAppState>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, &headers, &uri, false) {
        return resp;
    }
    let now_ms = current_epoch_ms();
    if state.mode == ServerMode::LocalWeb {
        let authed = collect_cookie_header(&headers).is_some_and(|c| {
            state
                .disp
                .web_sessions()
                .authenticate_cookie_header(&c, now_ms)
                .is_ok()
        });
        if !authed {
            return json_bytes_response(
                StatusCode::UNAUTHORIZED,
                b"{\"error\":\"web session expired; run yunta open\"}",
            );
        }
    }
    if let Some(asset) = load_static_asset(uri.path()) {
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, asset.content_type)
            .body(Body::from(asset.bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    } else {
        json_bytes_response(
            StatusCode::NOT_FOUND,
            b"{\"error\":\"web bundle asset not built; run cargo xtask web\"}",
        )
    }
}

async fn handle_fallback(
    State(state): State<HttpAppState>,
    method: HttpMethod,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, &headers, &uri, false) {
        return resp;
    }
    let clean_path = uri.path();
    if method != HttpMethod::GET || !is_spa_route(clean_path) {
        return not_found_response();
    }

    let query = uri.query().unwrap_or("");
    let now_ms = current_epoch_ms();
    let host = extract_request_host(&headers, &uri);
    let is_tls = effective_is_tls(&state, &headers);

    let raw_tok = query_param(query, "t").or_else(|| query_param(query, "token"));
    if let Some(tok) = raw_tok {
        let auth = match state.disp.tokens().authenticate_web_login(
            tok,
            now_ms,
            state.mode == ServerMode::LocalWeb,
        ) {
            Ok(a) => a,
            Err(err) => {
                let status = if err.code == ErrorCode::Forbidden {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::UNAUTHORIZED
                };
                let payload = serde_json::to_vec(&err).unwrap_or_default();
                return json_vec_response(status, payload);
            }
        };
        let sid = match state.disp.web_sessions().create_session(auth, now_ms) {
            Ok(s) => s,
            Err(err) => {
                let payload = serde_json::to_vec(&err).unwrap_or_default();
                return json_vec_response(StatusCode::INTERNAL_SERVER_ERROR, payload);
            }
        };
        let fallback_next =
            (clean_path != "/" && clean_path != "/index.html").then(|| clean_path.to_string());
        let decoded_next = query_param(query, "next")
            .map(percent_decode)
            .or(fallback_next);
        let next_loc = sanitize_next_path(decoded_next.as_deref());
        let secure_attr = if is_tls { "; Secure" } else { "" };
        let cookie_val = format!(
            "{WEB_SESSION_COOKIE_NAME}={sid}; HttpOnly; SameSite=Strict{secure_attr}; Path=/"
        );
        return Response::builder()
            .status(StatusCode::SEE_OTHER)
            .header(LOCATION, next_loc)
            .header(SET_COOKIE, cookie_val)
            .header(CACHE_CONTROL, "no-store")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    if state.mode == ServerMode::LocalWeb {
        let authed = collect_cookie_header(&headers).is_some_and(|c| {
            state
                .disp
                .web_sessions()
                .authenticate_cookie_header(&c, now_ms)
                .is_ok()
        });
        if !authed {
            let expired_html = "<!doctype html>\n<html lang=\"en\">\n<head><meta charset=\"utf-8\"><title>Yunta</title></head>\n<body><main><h1>Web session expired</h1><p>Run <code>yunta open</code> to start a new local web session.</p></main></body>\n</html>\n";
            let csp = build_web_csp(host.as_deref(), is_tls);
            return html_csp_response(StatusCode::UNAUTHORIZED, &csp, expired_html.as_bytes());
        }
    }

    let csp = build_web_csp(host.as_deref(), is_tls);
    let html = load_index_html(&csp);
    html_csp_response(StatusCode::OK, &csp, &html)
}

fn check_common_host_origin(
    state: &HttpAppState,
    headers: &HeaderMap,
    uri: &Uri,
    require_origin: bool,
) -> Option<Response> {
    if has_invalid_host_or_origin(headers) {
        return Some(json_bytes_response(
            StatusCode::BAD_REQUEST,
            b"{\"error\":\"invalid or duplicate host or origin header\"}",
        ));
    }
    let host = extract_request_host(headers, uri);
    let origin = header_str(headers, ORIGIN);
    if !validate_host_and_origin(
        state.mode,
        state.bound_addr,
        effective_is_tls(state, headers),
        host.as_deref(),
        origin,
        require_origin,
    ) {
        return Some(json_bytes_response(
            StatusCode::FORBIDDEN,
            b"{\"error\":\"foreign host or origin refused\"}",
        ));
    }
    None
}

fn effective_is_tls(state: &HttpAppState, headers: &HeaderMap) -> bool {
    if state.mode == ServerMode::LocalWeb {
        return false;
    }
    state.tls_enabled
        || header_str(headers, "x-forwarded-proto")
            .is_some_and(|p| p.trim().eq_ignore_ascii_case("https"))
}

async fn authenticate_remote_bearer(
    disp: &Arc<Dispatcher>,
    raw_token: &str,
    now_ms: i64,
) -> Result<AuthContext, ProtocolError> {
    if !raw_token.starts_with("ytk_") && OidcVerifier::looks_like_jwt(raw_token) {
        if let Some(oidc) = disp.oidc_verifier() {
            return oidc.verify_bearer(raw_token, now_ms).await;
        }
    }
    disp.tokens().authenticate(raw_token, now_ms)
}

async fn authenticate_ws(
    disp: &Arc<Dispatcher>,
    bearer: Option<&str>,
    headers: &HeaderMap,
    now_ms: i64,
) -> Result<(AuthContext, Option<crate::auth::WebSocketSessionGuard>), ProtocolError> {
    if let Some(raw_token) = bearer {
        let auth = authenticate_remote_bearer(disp, raw_token, now_ms).await?;
        return Ok((auth, None));
    }
    if let Some(cookie_hdr) = collect_cookie_header(headers) {
        let (sess_hash, auth) = disp
            .web_sessions()
            .authenticate_cookie_header(&cookie_hdr, now_ms)?;
        let guard = disp.web_sessions().track_ws(sess_hash);
        return Ok((auth, guard));
    }
    Err(ProtocolError::new(
        ErrorCode::Unauthenticated,
        Some("missing_web_session"),
        "web session missing or expired; run `yunta open` to authenticate",
    ))
}

fn has_invalid_host_or_origin(headers: &HeaderMap) -> bool {
    let host_vals: Vec<_> = headers.get_all(HOST).iter().collect();
    if host_vals.len() > 1 || host_vals.iter().any(|v| v.to_str().is_err()) {
        return true;
    }
    let origin_vals: Vec<_> = headers.get_all(ORIGIN).iter().collect();
    origin_vals.len() > 1 || origin_vals.iter().any(|v| v.to_str().is_err())
}

fn extract_request_host(headers: &HeaderMap, uri: &Uri) -> Option<String> {
    if let Some(h) = header_str(headers, HOST) {
        let trimmed = h.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    uri.authority().map(|a| a.as_str().to_string())
}

fn collect_cookie_header(headers: &HeaderMap) -> Option<String> {
    let mut joined = String::new();
    for val in headers.get_all(COOKIE) {
        if let Ok(s) = val.to_str() {
            if !joined.is_empty() {
                joined.push_str("; ");
            }
            joined.push_str(s);
        }
    }
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
}

fn header_str<K: axum::http::header::AsHeaderName>(headers: &HeaderMap, key: K) -> Option<&str> {
    headers.get(key).and_then(|v| v.to_str().ok())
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
    tls_enabled: bool,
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
    } else {
        // Remote mode allows any valid Host (including reverse-proxy domains even when
        // listening on a loopback address) and strictly validates Origin against Host
        // whenever Origin is present or browser-cookie CSRF protection requires it.
        match origin {
            Some(o) => {
                let Some(h) = host else {
                    return false;
                };
                let trimmed_origin = o.trim();
                let stripped = if tls_enabled {
                    trimmed_origin.strip_prefix("https://").unwrap_or("")
                } else {
                    trimmed_origin
                        .strip_prefix("https://")
                        .or_else(|| trimmed_origin.strip_prefix("http://"))
                        .unwrap_or("")
                };
                !stripped.is_empty() && stripped.eq_ignore_ascii_case(h.trim())
            }
            None => !require_origin,
        }
    }
}

fn json_bytes_response(status: StatusCode, body: &'static [u8]) -> Response {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn json_vec_response(status: StatusCode, body: Vec<u8>) -> Response {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn html_csp_response(status: StatusCode, csp: &str, body: &[u8]) -> Response {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/html; charset=utf-8")
        .header(CONTENT_SECURITY_POLICY, csp)
        .header(CACHE_CONTROL, "no-store")
        .body(Body::from(body.to_vec()))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn not_found_response() -> Response {
    json_bytes_response(StatusCode::NOT_FOUND, b"{\"error\":\"not found\"}")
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
