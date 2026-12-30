//! Local loopback web and remote HTTP/HTTPS + WebSocket server built on `axum`,
//! `axum-server`, `tower-http`, `cookie`, and `rustls` (TLS 1.3 + optional mTLS).
//!
//! Serves the embedded TypeScript/React web workspace (`/` and SPA routes,
//! static assets, `/ws`), JSON-RPC 2.0 (`/rpc`), health (`/healthz`),
//! JWKS (`/.well-known/jwks.json`), and the streaming model gateway
//! (`/gateway/messages`).

use std::future::Ready;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{
    ConnectInfo, DefaultBodyLimit, Path as AxumPath, Query, State, WebSocketUpgrade,
};
use axum::http::header::{
    AUTHORIZATION, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, CONTENT_TYPE, COOKIE,
    HOST, LOCATION, ORIGIN, SET_COOKIE,
};
use axum::http::{HeaderMap, HeaderValue, Method as HttpMethod, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use axum_extra::extract::CookieJar;
use axum_server::accept::Accept;
use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};
use axum_server::{Handle, Server};
use bytes::Bytes;
use cookie::{Cookie, SameSite};
use futures_util::StreamExt;
use ipnet::IpNet;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tower_http::compression::predicate::DefaultPredicate;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowOrigin, CorsLayer};
use yunta_domain::event::Surface;
use yunta_domain::id::{DecisionId, Digest};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcId, RpcResponse};
use yunta_store::traits::BlobStore;

use crate::auth::{sha256_hex, AuthContext, WEB_SESSION_COOKIE_NAME};
use crate::cluster_runtime::{
    verify_local_blob_signature, LocalBlobOp, LocalBlobQuery, MAX_LOCAL_BLOB_UPLOAD_BYTES,
};
use crate::dispatch::{ActiveClientGuard, Dispatcher};
use crate::gateway::MAX_GATEWAY_BUFFERED_BODY_BYTES;
use crate::maintenance::DaemonService;
use crate::oidc::{OidcDiscoveryView, OidcVerifier};
use crate::requests::carry_out;
use crate::web_assets::{
    build_web_csp_header, build_web_csp_meta, has_web_bundle, is_spa_route, load_index_html_from,
    load_static_asset_from, sanitize_next_path,
};
use crate::ws::MAX_WS_PAYLOAD_BYTES;

/// Maximum allowed HTTP request body size for RPC and gateway frames (4 MiB).
const MAX_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Maximum wait time in seconds to complete a TLS handshake on an accepted TCP socket.
const TLS_HANDSHAKE_TIMEOUT_SECS: u64 = 15;

/// Maximum wait time in seconds to read HTTP/1.1 request headers before closing an idle socket.
const HTTP_HEADER_READ_TIMEOUT_SECS: u64 = 15;

/// Graceful drain ceiling in seconds before forcing remaining HTTP connections closed on stop. It
/// counts from [`RemoteServer::stop`], which comes once the runs are let go, so a page that waits
/// for its run is answered first.
const GRACEFUL_SHUTDOWN_SECS: u64 = 2;

/// IPv4 loopback prefix length (`/8`) trusted by default for local reverse-proxy `X-Forwarded-Proto`.
const IPV4_LOOPBACK_PREFIX_LEN: u8 = 8;

/// IPv6 loopback prefix length (`/128`) trusted by default for local reverse-proxy `X-Forwarded-Proto`.
const IPV6_LOOPBACK_PREFIX_LEN: u8 = 128;

/// OpenMetrics 1.0 media type returned on `GET /metrics`.
const OPENMETRICS_CONTENT_TYPE: &str = "application/openmetrics-text; version=1.0.0; charset=utf-8";

/// Cookie name storing the one-time OIDC CSRF state nonce during browser login redirect.
const OIDC_STATE_COOKIE_NAME: &str = "yunta_oidc_state";

/// Lifetime in milliseconds of a pending interactive browser OIDC login state (5 minutes).
const OIDC_LOGIN_STATE_TTL_MS: i64 = 300_000;

/// Number of random bytes drawn for interactive OIDC login state nonces (192 bits).
const OIDC_STATE_ENTROPY_BYTES: usize = 24;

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
    service: Arc<DaemonService>,
    bound_addr: SocketAddr,
    mode: ServerMode,
    tls_enabled: bool,
    trusted_proxies: Arc<Vec<IpNet>>,
    web_dist_dir: Option<PathBuf>,
}

/// Parsed auth/redirect query parameters on browser SPA routes.
#[derive(Debug, Default)]
struct FallbackQuery {
    token: Option<String>,
    next: Option<String>,
}

/// Query parameters authorizing HMAC-signed local `/blobs/{digest}` transfers.
#[derive(Debug, Deserialize)]
struct BlobTransferQuery {
    op: String,
    exp: i64,
    max: u64,
    sig: String,
}

/// Accepted TCP stream holding the daemon's active client guard until the socket closes.
struct TrackedStream {
    inner: TcpStream,
    _guard: ActiveClientGuard,
}

impl AsyncRead for TrackedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for TrackedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// `axum-server` acceptor that disables Nagle buffering and tracks each active connection
/// against the dispatcher's client counter.
#[derive(Clone)]
struct TrackingAcceptor {
    service: Arc<DaemonService>,
}

impl<S> Accept<TcpStream, S> for TrackingAcceptor {
    type Stream = TrackedStream;
    type Service = S;
    type Future = Ready<io::Result<(Self::Stream, Self::Service)>>;

    fn accept(&self, stream: TcpStream, service: S) -> Self::Future {
        // best-effort: disable Nagle buffering to avoid Delayed-ACK stalls on keep-alive RPCs.
        let _ = stream.set_nodelay(true);
        let guard = self.service.track_client();
        std::future::ready(Ok((
            TrackedStream {
                inner: stream,
                _guard: guard,
            },
            service,
        )))
    }
}

/// Running TCP HTTP/HTTPS/WebSocket server handle for remote `--listen` or on-demand local web.
pub struct RemoteServer {
    addr: SocketAddr,
    tls_enabled: bool,
    service: Arc<DaemonService>,
    handle: Handle<SocketAddr>,
    shutdown_task: Option<tokio::task::JoinHandle<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl RemoteServer {
    /// Binds a remote plain-HTTP/WebSocket server on `bind_addr` (pass `127.0.0.1:0` for an ephemeral port).
    pub async fn bind(
        bind_addr: SocketAddr,
        dispatcher: Arc<Dispatcher>,
    ) -> Result<Self, std::io::Error> {
        Self::bind_internal(
            bind_addr,
            DaemonService::ready(dispatcher),
            ServerMode::Remote,
            None,
            None,
        )
        .await
    }

    /// Binds a remote plain-HTTP/WebSocket server serving static web assets from `web_dist_dir`.
    pub async fn bind_with_web_dist(
        bind_addr: SocketAddr,
        dispatcher: Arc<Dispatcher>,
        web_dist_dir: PathBuf,
    ) -> Result<Self, std::io::Error> {
        Self::bind_internal(
            bind_addr,
            DaemonService::ready(dispatcher),
            ServerMode::Remote,
            None,
            Some(web_dist_dir),
        )
        .await
    }

    /// Binds a remote TLS 1.3 HTTPS/WSS server on `bind_addr` using PEM files from `tls_config`.
    pub async fn bind_tls(
        bind_addr: SocketAddr,
        dispatcher: Arc<Dispatcher>,
        tls_config: TlsServerConfig,
    ) -> Result<Self, std::io::Error> {
        Self::bind_tls_service(bind_addr, DaemonService::ready(dispatcher), tls_config).await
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
        Self::bind_internal(
            bind_addr,
            DaemonService::ready(dispatcher),
            ServerMode::Remote,
            Some(rustls_cfg),
            None,
        )
        .await
    }

    /// Binds a remote plain-HTTP/WebSocket server around an outer [`DaemonService`].
    pub async fn bind_service(
        bind_addr: SocketAddr,
        service: Arc<DaemonService>,
    ) -> Result<Self, std::io::Error> {
        Self::bind_internal(bind_addr, service, ServerMode::Remote, None, None).await
    }

    /// Binds a remote TLS 1.3 HTTPS/WSS server around an outer [`DaemonService`].
    pub async fn bind_tls_service(
        bind_addr: SocketAddr,
        service: Arc<DaemonService>,
        tls_config: TlsServerConfig,
    ) -> Result<Self, std::io::Error> {
        let cert_pem = tokio::fs::read(&tls_config.cert_pem_path).await?;
        let key_pem = tokio::fs::read(&tls_config.key_pem_path).await?;
        let client_ca_pem = match tls_config.client_ca_pem_path {
            Some(ref path) => Some(tokio::fs::read(path).await?),
            None => None,
        };
        let rustls_cfg = build_rustls_server_config(&cert_pem, &key_pem, client_ca_pem.as_deref())?;
        Self::bind_internal(
            bind_addr,
            service,
            ServerMode::Remote,
            Some(rustls_cfg),
            None,
        )
        .await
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
        Self::bind_local_web_service(bind_addr, DaemonService::ready(dispatcher))
    }

    /// Binds an on-demand local loopback web server directly against an outer [`DaemonService`]
    /// so browser sessions and WebSockets survive `Maintenance -> Ready` seamlessly.
    pub fn bind_local_web_service(
        bind_addr: SocketAddr,
        service: Arc<DaemonService>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Self, std::io::Error>> + Send>>
    {
        Box::pin(Self::bind_internal(
            bind_addr,
            service,
            ServerMode::LocalWeb,
            None,
            None,
        ))
    }

    async fn bind_internal(
        bind_addr: SocketAddr,
        service: Arc<DaemonService>,
        mode: ServerMode,
        rustls_cfg: Option<Arc<rustls::ServerConfig>>,
        web_dist_dir: Option<PathBuf>,
    ) -> Result<Self, std::io::Error> {
        if mode == ServerMode::Remote {
            if let Some(dispatcher) = service.ready_dispatcher() {
                dispatcher.set_remote_mode(true);
            }
        }
        let listener = TcpListener::bind(bind_addr).await?;
        let addr = listener.local_addr()?;
        let tls_enabled = rustls_cfg.is_some();
        if mode == ServerMode::Remote {
            if let Some(dispatcher) = service.ready_dispatcher() {
                let scheme = if tls_enabled { "https" } else { "http" };
                let reachable_host = match addr.ip() {
                    std::net::IpAddr::V4(v4) if v4.is_unspecified() => {
                        if tls_enabled {
                            "localhost".to_string()
                        } else {
                            "127.0.0.1".to_string()
                        }
                    }
                    std::net::IpAddr::V6(v6) if v6.is_unspecified() => {
                        if tls_enabled {
                            "localhost".to_string()
                        } else {
                            "[::1]".to_string()
                        }
                    }
                    std::net::IpAddr::V4(v4) => {
                        if tls_enabled && v4.is_loopback() {
                            "localhost".to_string()
                        } else {
                            v4.to_string()
                        }
                    }
                    std::net::IpAddr::V6(v6) => {
                        if tls_enabled && v6.is_loopback() {
                            "localhost".to_string()
                        } else {
                            format!("[{v6}]")
                        }
                    }
                };
                let local_base = format!("{scheme}://{reachable_host}:{}", addr.port());
                if dispatcher.public_base_url().is_none() {
                    dispatcher.set_public_base_url(local_base.clone());
                }
                let gw_server_base = dispatcher.public_base_url().unwrap_or(local_base);
                dispatcher.attach_gateway_session_hook(gw_server_base);
            }
        }
        let trusted_proxies = Arc::new(trusted_proxies_from_env());
        let state = HttpAppState {
            service: Arc::clone(&service),
            bound_addr: addr,
            mode,
            tls_enabled,
            trusted_proxies,
            web_dist_dir,
        };
        let router = build_router(state);
        let handle = Handle::new();
        let tracking = TrackingAcceptor {
            service: Arc::clone(&service),
        };

        let shutdown_handle = handle.clone();
        let mut shutdown_rx = service.subscribe_shutdown();
        let shutdown_task = tokio::spawn(async move {
            if shutdown_rx.recv().await.is_ok() {
                shutdown_handle.graceful_shutdown(None);
            }
        });

        let serve_handle = handle.clone();
        let task = if let Some(tls_cfg) = rustls_cfg {
            let acceptor = RustlsAcceptor::new(RustlsConfig::from_config(tls_cfg))
                .handshake_timeout(Duration::from_secs(TLS_HANDSHAKE_TIMEOUT_SECS))
                .acceptor(tracking);
            let mut server = Server::from_listener(listener)
                .acceptor(acceptor)
                .handle(serve_handle);
            server
                .http_builder()
                .http1()
                .header_read_timeout(Duration::from_secs(HTTP_HEADER_READ_TIMEOUT_SECS));
            tokio::spawn(async move {
                if let Err(err) = server
                    .serve(router.into_make_service_with_connect_info::<SocketAddr>())
                    .await
                {
                    tracing::warn!(error = %err, "HTTPS server exited with error");
                }
            })
        } else {
            let mut server = Server::from_listener(listener)
                .acceptor(tracking)
                .handle(serve_handle);
            server
                .http_builder()
                .http1()
                .header_read_timeout(Duration::from_secs(HTTP_HEADER_READ_TIMEOUT_SECS));
            tokio::spawn(async move {
                if let Err(err) = server
                    .serve(router.into_make_service_with_connect_info::<SocketAddr>())
                    .await
                {
                    tracing::warn!(error = %err, "HTTP server exited with error");
                }
            })
        };

        Ok(Self {
            addr,
            tls_enabled,
            service,
            handle,
            shutdown_task: Some(shutdown_task),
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

    /// Returns the outer [`DaemonService`].
    #[must_use]
    pub fn service(&self) -> &Arc<DaemonService> {
        &self.service
    }

    /// Returns the active Ready [`Dispatcher`], or `None` while in Maintenance Mode.
    #[must_use]
    pub fn ready_dispatcher(&self) -> Option<Arc<Dispatcher>> {
        self.service.ready_dispatcher()
    }

    /// Stops the HTTP accept loop, gracefully drains active keep-alive connections,
    /// and flushes buffered audit entries to the control store.
    pub async fn stop(mut self) {
        self.handle.graceful_shutdown(None);
        if let Some(h) = self.shutdown_task.take() {
            h.abort();
        }
        if let Some(mut h) = self.task.take() {
            let drains = Duration::from_secs(GRACEFUL_SHUTDOWN_SECS);
            if tokio::time::timeout(drains, &mut h).await.is_err() {
                self.handle.shutdown();
                // best-effort: a server whose connections were cut ends at once.
                let _ = h.await;
            }
        }
        if let Some(disp) = self.service.ready_dispatcher() {
            disp.audit().flush_async().await;
        }
    }
}

impl Drop for RemoteServer {
    fn drop(&mut self) {
        self.handle.shutdown();
        if let Some(h) = self.shutdown_task.take() {
            h.abort();
        }
        if let Some(h) = self.task.take() {
            h.abort();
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
    let builder = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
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
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(root_store),
            Arc::clone(&provider),
        )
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
    // `DefaultPredicate` excludes `text/event-stream`, gRPC, images, and tiny payloads.
    let compression = CompressionLayer::new().compress_when(DefaultPredicate::new());
    let cors = CorsLayer::new()
        .allow_methods([HttpMethod::GET, HttpMethod::POST])
        .allow_origin(AllowOrigin::list(std::iter::empty::<HeaderValue>()));

    let blob_limit = usize::try_from(MAX_LOCAL_BLOB_UPLOAD_BYTES).unwrap_or(MAX_HTTP_BODY_BYTES);
    let blob_routes = Router::new()
        .route("/blobs/{digest}", get(handle_blob_get).put(handle_blob_put))
        .layer(DefaultBodyLimit::max(blob_limit));

    Router::new()
        .route("/ws", get(handle_ws))
        .route("/favicon.ico", get(handle_favicon))
        .route("/healthz", get(handle_healthz))
        .route("/metrics", get(handle_metrics))
        .route("/.well-known/jwks.json", get(handle_jwks))
        .route("/.well-known/yunta-oidc", get(handle_oidc_discovery))
        .route("/auth/login", get(handle_auth_login))
        .route("/auth/callback", get(handle_auth_callback))
        .route("/auth/logout", post(handle_auth_logout))
        .route("/gateway/messages", post(handle_gateway_messages))
        .route("/gateway/v1/messages", post(handle_gateway_messages))
        .route("/gateway/chat/completions", post(handle_gateway_messages))
        .route(
            "/gateway/v1/chat/completions",
            post(handle_gateway_messages),
        )
        .route("/gateway/responses", post(handle_gateway_messages))
        .route("/gateway/v1/responses", post(handle_gateway_messages))
        .route(
            "/internal/opened-places",
            get(handle_opened_places_get).post(handle_opened_places_post),
        )
        .route("/hooks/{*path}", post(handle_connector_delivery))
        .route("/connectors/callback", get(consent_callback))
        .route("/rpc", post(handle_rpc))
        .route("/assets/{*path}", get(handle_static_asset))
        .fallback(handle_fallback)
        .layer(DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES))
        .merge(blob_routes)
        .layer(compression)
        .layer(cors)
        .with_state(state)
}

async fn consent_callback(
    State(state): State<HttpAppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if has_invalid_host_or_origin(&headers)
        || (!effective_is_tls(&state, peer.ip(), &headers) && !peer.ip().is_loopback())
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let accepted = state.service.ready_dispatcher().is_some_and(|daemon| {
        daemon
            .connectors
            .consent_callback(uri.query().unwrap_or_default())
    });
    let (status, message) = if accepted {
        (
            StatusCode::OK,
            "Return to the Yunta tab to finish connecting your account. You can close this tab.",
        )
    } else {
        (
            StatusCode::BAD_REQUEST,
            "This request is no longer active. Return to Yunta and connect again.",
        )
    };
    (
        status,
        [
            ("cache-control", "no-store"),
            ("referrer-policy", "no-referrer"),
            (
                "content-security-policy",
                "default-src 'none'; frame-ancestors 'none'",
            ),
        ],
        message,
    )
        .into_response()
}

async fn handle_connector_delivery(
    State(state): State<HttpAppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StatusCode> {
    let protected = match state.mode {
        ServerMode::Remote => effective_is_tls(&state, peer.ip(), &headers),
        ServerMode::LocalWeb => {
            peer.ip().is_loopback() && forwarded_https(peer.ip(), &state.trusted_proxies, &headers)
        }
    };
    if !protected || has_invalid_host_or_origin(&headers) {
        return Err(StatusCode::NOT_FOUND);
    }
    let daemon = state
        .service
        .ready_dispatcher()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    daemon.connectors.deliver(uri.path(), headers, body).await
}

async fn handle_ws(
    State(state): State<HttpAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    jar: CookieJar,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    if has_invalid_host_or_origin(&headers) {
        return protocol_error_response(
            StatusCode::BAD_REQUEST,
            ProtocolError::invalid(
                "invalid_host_or_origin",
                "Request contains an invalid or duplicate Host or Origin header.",
            ),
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
        effective_is_tls(&state, peer_addr.ip(), &headers),
        host.as_deref(),
        origin,
        require_origin,
    ) {
        return protocol_error_response(
            StatusCode::FORBIDDEN,
            ProtocolError::new(
                ErrorCode::Forbidden,
                Some("origin_refused"),
                "Request Host or Origin is not permitted.",
            ),
        );
    }

    let now_ms = current_epoch_ms();
    let (mut auth, ws_guard) = match authenticate_ws(
        &state.service,
        bearer,
        &jar,
        now_ms,
        state.mode == ServerMode::Remote,
    )
    .await
    {
        Ok(pair) => pair,
        Err(err) => return protocol_error_response(StatusCode::UNAUTHORIZED, err),
    };
    if let Some(disp) = state.service.ready_dispatcher() {
        if let Some(resp) = check_http_rate_limit(&disp, &auth.actor_id, now_ms) {
            return resp;
        }
    }

    auth.transport = request_transport(&state, peer_addr.ip(), &headers);
    let ws_upgrade = match ws {
        Ok(u) => u,
        Err(rejection) => {
            tracing::warn!(error = %rejection, "WebSocket upgrade rejected");
            return protocol_error_response(
                rejection.status(),
                ProtocolError::invalid(
                    "invalid_ws_upgrade",
                    "WebSocket upgrade request is invalid.",
                )
                .with_fix("Connect using a valid WebSocket upgrade handshake."),
            );
        }
    };

    let service = Arc::clone(&state.service);
    ws_upgrade
        .max_message_size(MAX_WS_PAYLOAD_BYTES)
        .max_frame_size(MAX_WS_PAYLOAD_BYTES)
        .on_upgrade(move |socket| async move {
            crate::ws::serve_axum_ws(socket, service, auth, ws_guard).await;
        })
}

async fn handle_favicon(
    State(state): State<HttpAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, peer_addr.ip(), &headers, &uri, false) {
        return resp;
    }
    StatusCode::NO_CONTENT.into_response()
}

fn maintenance_service_unavailable_response(reason: Option<String>) -> Response {
    let err = ProtocolError::new(
        ErrorCode::Unavailable,
        Some("migration_required"),
        reason.unwrap_or_else(|| "pending storage migration required".to_string()),
    )
    .with_fix("Run `yunta migrate --apply` or apply it from the Migration view.");
    protocol_error_response(StatusCode::SERVICE_UNAVAILABLE, err)
}

async fn handle_healthz(
    State(state): State<HttpAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, peer_addr.ip(), &headers, &uri, false) {
        return resp;
    }
    if state.mode != ServerMode::Remote {
        return not_found_response();
    }
    let health = if let Some(disp) = state.service.ready_dispatcher() {
        json!({
            "ok": true,
            "mode": "ready",
            "version": env!("CARGO_PKG_VERSION"),
            "failed_webhooks": disp.outbox().total_failed_deliveries(),
            "cluster": disp.cluster_status(),
        })
    } else {
        json!({
            "ok": true,
            "mode": "maintenance",
            "version": env!("CARGO_PKG_VERSION"),
            "maintenance_reason": state.service.maintenance_reason(),
        })
    };
    json_vec_response(
        StatusCode::OK,
        serde_json::to_vec(&health).unwrap_or_default(),
    )
}

async fn handle_blob_put(
    State(state): State<HttpAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    AxumPath(digest_raw): AxumPath<String>,
    query: Result<Query<BlobTransferQuery>, axum::extract::rejection::QueryRejection>,
    body: Body,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, peer_addr.ip(), &headers, &uri, false) {
        return resp;
    }
    if state.mode != ServerMode::Remote {
        return not_found_response();
    }
    let Some(disp) = state.service.ready_dispatcher() else {
        return maintenance_service_unavailable_response(state.service.maintenance_reason());
    };
    let now_ms = current_epoch_ms();
    let rate_actor = format!("blob:{}", peer_addr.ip());
    if let Some(resp) = check_http_rate_limit(&disp, &rate_actor, now_ms) {
        return resp;
    }
    let Ok(digest) = Digest::parse(&digest_raw) else {
        return protocol_error_response(
            StatusCode::BAD_REQUEST,
            ProtocolError::invalid("invalid_blob_digest", "The blob digest is invalid."),
        );
    };
    let Ok(Query(q)) = query else {
        return protocol_error_response(
            StatusCode::FORBIDDEN,
            ProtocolError::new(
                ErrorCode::Forbidden,
                Some("missing_blob_signature"),
                "Signed blob transfer query parameters are missing.",
            ),
        );
    };
    // Verify HMAC signature strictly BEFORE reading a single byte of the request body.
    if let Err(err) = verify_local_blob_signature(
        disp.policy().keypair(),
        LocalBlobOp::Put,
        &digest,
        LocalBlobQuery {
            op: &q.op,
            exp_ms: q.exp,
            max_bytes: q.max,
            sig: &q.sig,
        },
        current_epoch_ms(),
    ) {
        return protocol_error_response(StatusCode::FORBIDDEN, err);
    }
    let effective_max = q.max.min(MAX_LOCAL_BLOB_UPLOAD_BYTES);
    if let Some(cl_val) = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        if cl_val > effective_max {
            return protocol_error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                ProtocolError::invalid(
                    "blob_too_large",
                    "The blob upload exceeds the signed size limit.",
                ),
            );
        }
    }
    let max_len = usize::try_from(effective_max).unwrap_or(usize::MAX);
    let mut buf = Vec::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk_res) = stream.next().await {
        let Ok(chunk) = chunk_res else {
            return protocol_error_response(
                StatusCode::BAD_REQUEST,
                ProtocolError::invalid(
                    "blob_stream_failed",
                    "Failed reading the blob upload stream.",
                ),
            );
        };
        let next_len = buf.len().saturating_add(chunk.len());
        if next_len > max_len {
            return protocol_error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                ProtocolError::invalid(
                    "blob_too_large",
                    "The blob upload exceeds the signed size limit.",
                ),
            );
        }
        buf.extend_from_slice(&chunk);
    }
    let actual = Digest::of_bytes(&buf);
    if actual != digest {
        return protocol_error_response(
            StatusCode::BAD_REQUEST,
            ProtocolError::invalid(
                "blob_digest_mismatch",
                "Uploaded blob bytes do not match the declared SHA-256 digest.",
            ),
        );
    }
    let blobs = Arc::clone(disp.engine().blobs());
    let put_res = tokio::task::spawn_blocking(move || blobs.put(&buf, effective_max)).await;
    match put_res {
        Ok(Ok(_)) => StatusCode::OK.into_response(),
        Ok(Err(err)) => {
            let proto = yunta_engine::engine::store_error_to_protocol(err);
            protocol_error_response(http_status_for_error_code(proto.code), proto)
        }
        Err(err) => {
            tracing::error!(error = %err, "blob upload task panicked or cancelled");
            protocol_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                ProtocolError::internal("Blob storage task failed."),
            )
        }
    }
}

async fn handle_blob_get(
    State(state): State<HttpAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    AxumPath(digest_raw): AxumPath<String>,
    query: Result<Query<BlobTransferQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, peer_addr.ip(), &headers, &uri, false) {
        return resp;
    }
    if state.mode != ServerMode::Remote {
        return not_found_response();
    }
    let Some(disp) = state.service.ready_dispatcher() else {
        return maintenance_service_unavailable_response(state.service.maintenance_reason());
    };
    let now_ms = current_epoch_ms();
    let rate_actor = format!("blob:{}", peer_addr.ip());
    if let Some(resp) = check_http_rate_limit(&disp, &rate_actor, now_ms) {
        return resp;
    }
    let Ok(digest) = Digest::parse(&digest_raw) else {
        return protocol_error_response(
            StatusCode::BAD_REQUEST,
            ProtocolError::invalid("invalid_blob_digest", "The blob digest is invalid."),
        );
    };
    let Ok(Query(q)) = query else {
        return protocol_error_response(
            StatusCode::FORBIDDEN,
            ProtocolError::new(
                ErrorCode::Forbidden,
                Some("missing_blob_signature"),
                "Signed blob transfer query parameters are missing.",
            ),
        );
    };
    if let Err(err) = verify_local_blob_signature(
        disp.policy().keypair(),
        LocalBlobOp::Get,
        &digest,
        LocalBlobQuery {
            op: &q.op,
            exp_ms: q.exp,
            max_bytes: q.max,
            sig: &q.sig,
        },
        current_epoch_ms(),
    ) {
        return protocol_error_response(StatusCode::FORBIDDEN, err);
    }
    let blobs = Arc::clone(disp.engine().blobs());
    let get_res = tokio::task::spawn_blocking(move || blobs.get(&digest)).await;
    match get_res {
        Ok(Ok(bytes)) => Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/octet-stream")
            .header(CACHE_CONTROL, "no-store")
            .body(Body::from(bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Ok(Err(yunta_store::traits::StoreError::ObjectNotFound { .. })) => protocol_error_response(
            StatusCode::NOT_FOUND,
            ProtocolError::not_found("blob", &digest_raw),
        ),
        Ok(Err(err)) => {
            let proto = yunta_engine::engine::store_error_to_protocol(err);
            protocol_error_response(http_status_for_error_code(proto.code), proto)
        }
        Err(err) => {
            tracing::error!(error = %err, "blob retrieval task panicked or cancelled");
            protocol_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                ProtocolError::internal("Blob retrieval task failed."),
            )
        }
    }
}

async fn handle_metrics(
    State(state): State<HttpAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, peer_addr.ip(), &headers, &uri, false) {
        return resp;
    }
    if state.mode != ServerMode::Remote {
        return not_found_response();
    }
    let Some(disp) = state.service.ready_dispatcher() else {
        return maintenance_service_unavailable_response(state.service.maintenance_reason());
    };
    let Some(raw_token) = extract_bearer(header_str(&headers, AUTHORIZATION)) else {
        return protocol_error_response(
            StatusCode::UNAUTHORIZED,
            ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("missing_token"),
                "Missing Authorization Bearer token for `/metrics`.",
            )
            .with_fix("Provide a valid `Authorization: Bearer <token>` header."),
        );
    };
    let now_ms = current_epoch_ms();
    let auth = match authenticate_remote_bearer(&state.service, raw_token, now_ms).await {
        Ok(auth) => auth,
        Err(err) => return protocol_error_response(StatusCode::UNAUTHORIZED, err),
    };
    if !auth
        .role
        .can_invoke(yunta_protocol::methods::Method::MetricsExport)
    {
        return protocol_error_response(
            StatusCode::FORBIDDEN,
            ProtocolError::new(
                ErrorCode::Forbidden,
                Some("forbidden"),
                "Caller role is not authorized to read `/metrics`.",
            ),
        );
    }
    if let Some(resp) = check_http_rate_limit(&disp, &auth.actor_id, now_ms) {
        return resp;
    }
    match disp.render_openmetrics_for_auth(&auth) {
        Ok(text) => Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, OPENMETRICS_CONTENT_TYPE)
            .body(Body::from(text))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Err(err) => {
            let err = disp.told_to(&auth, err);
            let status = match err.code {
                ErrorCode::NotFound => StatusCode::NOT_FOUND,
                _ => StatusCode::FORBIDDEN,
            };
            protocol_error_response(status, err)
        }
    }
}

async fn handle_jwks(
    State(state): State<HttpAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, peer_addr.ip(), &headers, &uri, false) {
        return resp;
    }
    if state.mode != ServerMode::Remote {
        return not_found_response();
    }
    let Some(disp) = state.service.ready_dispatcher() else {
        return maintenance_service_unavailable_response(state.service.maintenance_reason());
    };
    let jwks = crate::gateway::GatewayState::jwks_json(disp.policy().keypair());
    json_vec_response(
        StatusCode::OK,
        serde_json::to_vec(&jwks).unwrap_or_default(),
    )
}

async fn handle_oidc_discovery(
    State(state): State<HttpAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, peer_addr.ip(), &headers, &uri, false) {
        return resp;
    }
    if state.mode != ServerMode::Remote {
        return not_found_response();
    }
    let Some(disp) = state.service.ready_dispatcher() else {
        return maintenance_service_unavailable_response(state.service.maintenance_reason());
    };
    let view = disp
        .oidc_verifier()
        .map_or_else(OidcDiscoveryView::disabled, |v| v.config().discovery_view());
    json_vec_response(
        StatusCode::OK,
        serde_json::to_vec(&view).unwrap_or_default(),
    )
}

fn check_http_rate_limit(disp: &Dispatcher, actor_id: &str, now_ms: i64) -> Option<Response> {
    match disp.policy().check_rate_limit(actor_id, now_ms) {
        Ok(()) => None,
        Err(err) => Some(protocol_error_response(StatusCode::TOO_MANY_REQUESTS, err)),
    }
}

#[derive(Debug, Default, Deserialize)]
struct AuthLoginQuery {
    #[serde(default)]
    next: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AuthCallbackQuery {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

async fn handle_auth_login(
    State(state): State<HttpAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    query: Result<Query<AuthLoginQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, peer_addr.ip(), &headers, &uri, false) {
        return resp;
    }
    if state.mode != ServerMode::Remote {
        return not_found_response();
    }
    let Some(disp) = state.service.ready_dispatcher() else {
        return maintenance_service_unavailable_response(state.service.maintenance_reason());
    };
    let Some(verifier) = disp.oidc_verifier() else {
        return protocol_error_response(
            StatusCode::NOT_FOUND,
            ProtocolError::new(
                ErrorCode::NotFound,
                Some("oidc_not_configured"),
                "OIDC browser login is not configured on this server.",
            ),
        );
    };
    let now_ms = current_epoch_ms();
    let rate_actor = format!("auth:{}", peer_addr.ip());
    if let Some(resp) = check_http_rate_limit(&disp, &rate_actor, now_ms) {
        return resp;
    }
    let endpoints = match verifier.discover_browser_endpoints(now_ms).await {
        Ok(ep) => ep,
        Err(err) => return protocol_error_response(StatusCode::SERVICE_UNAVAILABLE, err),
    };
    let (code_verifier, code_challenge) = match OidcVerifier::generate_pkce_pair() {
        Ok(pair) => pair,
        Err(err) => return protocol_error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    };
    let mut state_rnd = [0u8; OIDC_STATE_ENTROPY_BYTES];
    if let Err(err) = getrandom::fill(&mut state_rnd) {
        tracing::error!(error = %err, "OS cryptographic randomness unavailable for OIDC login state");
        return protocol_error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            ProtocolError::new(
                ErrorCode::Internal,
                Some("entropy_unavailable"),
                "OS cryptographic randomness unavailable.",
            ),
        );
    }
    let login_state = const_hex::encode(state_rnd);
    let is_tls = effective_is_tls(&state, peer_addr.ip(), &headers);
    let redirect_uri = if let Some(base) = disp
        .public_base_url()
        .map(|u| u.trim().trim_end_matches('/').to_string())
        .filter(|u| !u.is_empty())
    {
        format!("{base}/auth/callback")
    } else {
        let scheme = if is_tls { "https" } else { "http" };
        let host =
            extract_request_host(&headers, &uri).unwrap_or_else(|| state.bound_addr.to_string());
        format!("{scheme}://{host}/auth/callback")
    };
    let next_path = query
        .ok()
        .and_then(|Query(q)| q.next)
        .map(|raw| sanitize_next_path(Some(&raw)))
        .unwrap_or_else(|| "/".to_string());
    let auth_url = match verifier.build_authorize_url(
        &endpoints.authorization_endpoint,
        &redirect_uri,
        &login_state,
        &code_challenge,
    ) {
        Ok(url) => url,
        Err(err) => return protocol_error_response(StatusCode::SERVICE_UNAVAILABLE, err),
    };
    let state_hash = sha256_hex(login_state.as_bytes());
    let pending_row = yunta_store::server_state::PersistedOidcPendingLogin {
        state_hash,
        code_verifier,
        redirect_uri,
        next_path,
        created_at_ms: now_ms,
        expires_at_ms: now_ms.saturating_add(OIDC_LOGIN_STATE_TTL_MS),
    };
    if let Err(err) = disp
        .engine()
        .store_arc()
        .insert_oidc_pending_login(&pending_row, now_ms)
    {
        tracing::warn!(error = %err, "failed persisting OIDC pending login state");
        return protocol_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("oidc_state_unavailable"),
                "Could not persist OIDC login state.",
            )
            .with_fix("Retry sign-in shortly."),
        );
    }
    let state_cookie = Cookie::build((OIDC_STATE_COOKIE_NAME, login_state))
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(is_tls)
        .path("/auth/callback")
        .build();
    let max_age_secs = OIDC_LOGIN_STATE_TTL_MS.div_euclid(1_000);
    Response::builder()
        .status(StatusCode::FOUND)
        .header(LOCATION, auth_url)
        .header(
            SET_COOKIE,
            format!("{state_cookie}; Max-Age={max_age_secs}"),
        )
        .header(CACHE_CONTROL, "no-store")
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn handle_auth_callback(
    State(state): State<HttpAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    jar: CookieJar,
    query: Result<Query<AuthCallbackQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, peer_addr.ip(), &headers, &uri, false) {
        return resp;
    }
    if state.mode != ServerMode::Remote {
        return not_found_response();
    }
    let Some(disp) = state.service.ready_dispatcher() else {
        return maintenance_service_unavailable_response(state.service.maintenance_reason());
    };
    let Some(verifier) = disp.oidc_verifier() else {
        return protocol_error_response(
            StatusCode::NOT_FOUND,
            ProtocolError::new(
                ErrorCode::NotFound,
                Some("oidc_not_configured"),
                "OIDC browser login is not configured on this server.",
            ),
        );
    };
    let now_ms = current_epoch_ms();
    let rate_actor = format!("auth:{}", peer_addr.ip());
    if let Some(resp) = check_http_rate_limit(&disp, &rate_actor, now_ms) {
        return resp;
    }
    let Ok(Query(q)) = query else {
        return with_no_store(protocol_error_response(
            StatusCode::BAD_REQUEST,
            ProtocolError::invalid(
                "oidc_callback_invalid",
                "The OIDC callback query is missing or invalid.",
            ),
        ));
    };
    if let Some(oidc_err) = q.error.filter(|s| !s.trim().is_empty()) {
        tracing::warn!(oidc_error = %oidc_err, "identity provider returned OIDC error");
        return with_no_store(protocol_error_response(
            StatusCode::UNAUTHORIZED,
            ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("oidc_provider_error"),
                "The identity provider rejected the sign-in request.",
            )
            .with_fix("Retry signing in or contact your identity provider administrator."),
        ));
    }
    let Some(code) = q.code.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return with_no_store(protocol_error_response(
            StatusCode::BAD_REQUEST,
            ProtocolError::invalid(
                "oidc_missing_code",
                "The OIDC authorization code is missing.",
            ),
        ));
    };
    let Some(raw_state) = q.state.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return with_no_store(protocol_error_response(
            StatusCode::BAD_REQUEST,
            ProtocolError::invalid("oidc_missing_state", "The OIDC login state is missing."),
        ));
    };
    let Some(cookie_state) = jar.get(OIDC_STATE_COOKIE_NAME).map(Cookie::value) else {
        return with_no_store(protocol_error_response(
            StatusCode::UNAUTHORIZED,
            ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("oidc_missing_cookie"),
                "The OIDC login state cookie is missing.",
            )
            .with_fix("Restart sign-in from `/auth/login`."),
        ));
    };
    let query_hash = sha256_hex(raw_state.as_bytes());
    let cookie_hash = sha256_hex(cookie_state.as_bytes());
    if query_hash != cookie_hash {
        return with_no_store(protocol_error_response(
            StatusCode::UNAUTHORIZED,
            ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("oidc_state_mismatch"),
                "The OIDC login state did not match.",
            )
            .with_fix("Restart sign-in from `/auth/login`."),
        ));
    }
    let pending = match disp
        .engine()
        .store_arc()
        .take_oidc_pending_login(&query_hash, now_ms)
    {
        Ok(Some(row)) => row,
        Ok(None) => {
            return with_no_store(protocol_error_response(
                StatusCode::UNAUTHORIZED,
                ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some("oidc_state_unknown"),
                    "The OIDC login state is unknown or has already been used.",
                )
                .with_fix("Restart sign-in from `/auth/login`."),
            ));
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed consuming OIDC pending login state");
            return with_no_store(protocol_error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("oidc_state_unavailable"),
                    "Could not verify OIDC login state.",
                )
                .with_fix("Retry sign-in shortly."),
            ));
        }
    };
    if now_ms >= pending.expires_at_ms
        || now_ms.saturating_sub(pending.created_at_ms) >= OIDC_LOGIN_STATE_TTL_MS
    {
        return with_no_store(protocol_error_response(
            StatusCode::UNAUTHORIZED,
            ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("oidc_state_expired"),
                "The OIDC login session expired.",
            )
            .with_fix("Restart sign-in from `/auth/login`."),
        ));
    }
    let auth = match verifier
        .exchange_authorization_code(code, &pending.redirect_uri, &pending.code_verifier, now_ms)
        .await
    {
        Ok(ctx) => ctx,
        Err(err) => return with_no_store(auth_callback_error_response(err)),
    };
    let sid = match state.service.web_sessions().create_session(auth, now_ms) {
        Ok(s) => s,
        Err(err) => {
            return with_no_store(protocol_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                err,
            ));
        }
    };
    let is_tls = effective_is_tls(&state, peer_addr.ip(), &headers);
    let session_cookie = Cookie::build((WEB_SESSION_COOKIE_NAME, sid))
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(is_tls)
        .path("/")
        .build();
    let clear_state_cookie = Cookie::build((OIDC_STATE_COOKIE_NAME, ""))
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(is_tls)
        .path("/auth/callback")
        .build();
    let next_loc = sanitize_next_path(Some(&pending.next_path));
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(LOCATION, next_loc)
        .header(SET_COOKIE, session_cookie.to_string())
        .header(SET_COOKIE, format!("{clear_state_cookie}; Max-Age=0"))
        .header(CACHE_CONTROL, "no-store")
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn handle_auth_logout(
    State(state): State<HttpAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    jar: CookieJar,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, peer_addr.ip(), &headers, &uri, true) {
        return resp;
    }
    if let Some(c) = jar.get(WEB_SESSION_COOKIE_NAME) {
        match state.service.web_sessions().revoke_session_id(c.value()) {
            Ok(Some(session_hash)) => {
                if let Some(disp) = state.service.ready_dispatcher() {
                    disp.notify_web_session_revoked(session_hash);
                }
            }
            Ok(None) => {}
            Err(err) => {
                return with_no_store(protocol_error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    err,
                ));
            }
        }
    }
    let is_tls = effective_is_tls(&state, peer_addr.ip(), &headers);
    let clear_same_site = if state.mode == ServerMode::Remote {
        SameSite::Lax
    } else {
        SameSite::Strict
    };
    let clear_cookie = Cookie::build((WEB_SESSION_COOKIE_NAME, ""))
        .http_only(true)
        .same_site(clear_same_site)
        .secure(is_tls)
        .path("/")
        .build();
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/json")
        .header(SET_COOKIE, format!("{clear_cookie}; Max-Age=0"))
        .header(CACHE_CONTROL, "no-store")
        .body(Body::from("{\"ok\":true}"))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn handle_gateway_messages(
    State(state): State<HttpAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, peer_addr.ip(), &headers, &uri, false) {
        return resp;
    }
    if state.mode != ServerMode::Remote {
        return not_found_response();
    }
    let Some(disp) = state.service.ready_dispatcher() else {
        return maintenance_service_unavailable_response(state.service.maintenance_reason());
    };
    let run_token = extract_bearer(header_str(&headers, AUTHORIZATION)).or_else(|| {
        headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    });
    let Some(run_token) = run_token else {
        return protocol_error_response(
            StatusCode::UNAUTHORIZED,
            ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("missing_gateway_token"),
                "Missing gateway run token.",
            ),
        );
    };
    let now_ms = current_epoch_ms();
    let mut claims = match crate::gateway::GatewayState::verify_run_token(
        run_token,
        &disp.policy().keypair().public_key_bytes(),
        now_ms,
    ) {
        Ok(claims) => claims,
        Err(err) => {
            let status = match err.code {
                ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
                ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::UNAUTHORIZED,
            };
            return protocol_error_response(status, err);
        }
    };
    let unavailable = || {
        protocol_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("gateway_budget_store_unavailable"),
                "Cannot verify the current gateway token budget.",
            ),
        )
    };
    let Ok(usage) = disp.engine().live_gateway_usage(&claims.run_id) else {
        return unavailable();
    };
    let Some(live) = usage else {
        let err = ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("gateway_run_not_live"),
            format!(
                "gateway run token for `{}` is no longer active because the run is stopped, finished, closed, or missing",
                claims.run_id
            ),
        );
        return protocol_error_response(StatusCode::UNAUTHORIZED, err);
    };
    let gateway_rate_actor = if claims.actor_id.trim().is_empty() {
        claims.run_id.as_str()
    } else {
        claims.actor_id.as_str()
    };
    if let Some(resp) = check_http_rate_limit(&disp, gateway_rate_actor, now_ms) {
        return resp;
    }
    if disp
        .gateway()
        .reconcile_run_usage(&claims.run_id, live.used)
        .is_err()
    {
        return unavailable();
    }
    // A grant counts for the turn under way too, whose token was signed before it.
    let signed = claims.max_tokens;
    claims.max_tokens = signed.map(|cap| live.limit.map_or(cap, |limit| limit.max(cap)));
    match disp
        .gateway()
        .forward_request_stream_for_claims(&claims, &body, &headers)
        .await
    {
        Ok(upstream) => {
            let status = upstream.status;
            let content_type = upstream.content_type.clone();
            if upstream.is_sse {
                let normalized_sse_ct = normalize_sse_content_type(&content_type);
                let stream = upstream.into_usage_tracking_stream();
                Response::builder()
                    .status(status)
                    .header(CONTENT_TYPE, normalized_sse_ct)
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
                        let status = if err.code == ErrorCode::Internal {
                            StatusCode::INTERNAL_SERVER_ERROR
                        } else {
                            StatusCode::BAD_GATEWAY
                        };
                        protocol_error_response(status, err)
                    }
                }
            }
        }
        Err(err) => gateway_error_response(err),
    }
}

async fn handle_rpc(
    State(state): State<HttpAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    jar: CookieJar,
    body: Bytes,
) -> Response {
    if has_invalid_host_or_origin(&headers) {
        return protocol_error_response(
            StatusCode::BAD_REQUEST,
            ProtocolError::invalid(
                "invalid_host_or_origin",
                "Request contains an invalid or duplicate Host or Origin header.",
            ),
        );
    }
    let bearer = extract_bearer(header_str(&headers, AUTHORIZATION));
    let has_cookie_header = headers.contains_key(COOKIE);
    let using_cookie =
        state.mode == ServerMode::LocalWeb || (bearer.is_none() && has_cookie_header);
    let require_origin = state.mode == ServerMode::LocalWeb || using_cookie;
    let host = extract_request_host(&headers, &uri);
    let origin = header_str(&headers, ORIGIN);

    if !validate_host_and_origin(
        state.mode,
        state.bound_addr,
        effective_is_tls(&state, peer_addr.ip(), &headers),
        host.as_deref(),
        origin,
        require_origin,
    ) {
        return protocol_error_response(
            StatusCode::FORBIDDEN,
            ProtocolError::new(
                ErrorCode::Forbidden,
                Some("origin_refused"),
                "Request Host or Origin is not permitted.",
            ),
        );
    }

    let now_ms = current_epoch_ms();
    let (mut auth, surface) = if using_cookie {
        let sid = jar
            .get(WEB_SESSION_COOKIE_NAME)
            .map(Cookie::value)
            .unwrap_or_default();
        match state
            .service
            .web_sessions()
            .authenticate_session_id_for_listener(sid, now_ms, state.mode == ServerMode::Remote)
        {
            Ok((hash, mut ctx)) => {
                ctx.web_session = Some(hash);
                (ctx, Surface::Web)
            }
            Err(err) => return rpc_pre_dispatch_auth_error_response(err),
        }
    } else {
        let surface = parse_surface(header_str(&headers, "x-yunta-surface"));
        let Some(raw_token) = bearer else {
            let err_resp = RpcResponse::err(
                RpcId::Null,
                ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some("missing_token"),
                    "Authorization Bearer token is missing.",
                )
                .with_fix("Provide `Authorization: Bearer <token>`."),
            );
            return json_vec_response(
                StatusCode::UNAUTHORIZED,
                serde_json::to_vec(&err_resp).unwrap_or_default(),
            );
        };
        match authenticate_remote_bearer(&state.service, raw_token, now_ms).await {
            Ok(ctx) => (ctx, surface),
            Err(err) => return rpc_pre_dispatch_auth_error_response(err),
        }
    };

    auth.transport = request_transport(&state, peer_addr.ip(), &headers);
    let resp = match parse_frame(&body) {
        Ok(RpcFrame::Request(req)) => {
            // In a task of its own: the server drops what runs here when the caller hangs up, and
            // what the daemon was doing for it would end halfway.
            let service = Arc::clone(&state.service);
            carry_out(state.service.requests(), req, |req| async move {
                service.handle_with_auth(req, surface, &auth).await
            })
            .await
        }
        Ok(_) => RpcResponse::err(
            RpcId::Null,
            ProtocolError::invalid("expected_request", "POST /rpc expects a JSON-RPC request"),
        ),
        Err(err) => RpcResponse::err(RpcId::Null, err),
    };
    json_vec_response(
        StatusCode::OK,
        serde_json::to_vec(&resp).unwrap_or_default(),
    )
}

async fn handle_static_asset(
    State(state): State<HttpAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    jar: CookieJar,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, peer_addr.ip(), &headers, &uri, false) {
        return resp;
    }
    let now_ms = current_epoch_ms();
    if state.mode == ServerMode::LocalWeb {
        let authed = jar.get(WEB_SESSION_COOKIE_NAME).is_some_and(|c| {
            state
                .service
                .web_sessions()
                .authenticate_session_id_for_listener(c.value(), now_ms, false)
                .is_ok()
        });
        if !authed {
            return protocol_error_response(
                StatusCode::UNAUTHORIZED,
                ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some("session_expired"),
                    "Your local web session has expired.",
                )
                .with_fix("Run `yunta open` to start a new local web session."),
            );
        }
    }
    if let Some(asset) = load_static_asset_from(state.web_dist_dir.as_deref(), uri.path()) {
        let cache_control = if asset.immutable {
            if matches!(state.mode, ServerMode::LocalWeb) {
                "private, max-age=31536000, immutable"
            } else {
                "public, max-age=31536000, immutable"
            }
        } else {
            "no-cache"
        };
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, asset.content_type)
            .header(CACHE_CONTROL, cache_control)
            .body(Body::from(asset.bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    } else {
        protocol_error_response(
            StatusCode::NOT_FOUND,
            ProtocolError::new(
                ErrorCode::NotFound,
                Some("asset_not_found"),
                "The requested web asset was not found.",
            )
            .with_fix("Reload the page or verify that the web UI bundle is installed."),
        )
    }
}

async fn handle_fallback(
    State(state): State<HttpAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    method: HttpMethod,
    uri: Uri,
    headers: HeaderMap,
    jar: CookieJar,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, peer_addr.ip(), &headers, &uri, false) {
        return resp;
    }
    let clean_path = uri.path();
    if method != HttpMethod::GET || !is_spa_route(clean_path) {
        return not_found_response();
    }

    let q = match parse_fallback_query(uri.query()) {
        Ok(parsed) => parsed,
        Err(()) => {
            return protocol_error_response(
                StatusCode::BAD_REQUEST,
                ProtocolError::invalid(
                    "invalid_auth_query",
                    "Duplicate authentication query parameters are not allowed.",
                ),
            );
        }
    };
    let now_ms = current_epoch_ms();
    let host = extract_request_host(&headers, &uri);
    let is_tls = effective_is_tls(&state, peer_addr.ip(), &headers);

    if let Some(tok) = q.token {
        let auth_res = match state.mode {
            ServerMode::LocalWeb => state.service.authenticate_web_login(&tok, now_ms, true),
            ServerMode::Remote => state.service.authenticate_gate_link(&tok, now_ms),
        };
        let auth = match auth_res {
            Ok(a) => a,
            Err(err) => {
                let status = match err.code {
                    ErrorCode::Forbidden => StatusCode::FORBIDDEN,
                    ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
                    ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
                    _ => StatusCode::UNAUTHORIZED,
                };
                return protocol_error_response(status, err);
            }
        };
        let fallback_next = build_fallback_next_path(clean_path, uri.query());
        let decoded_next = q.next.or(fallback_next);
        let next_loc = sanitize_next_path(decoded_next.as_deref());
        if let Some(disp) = state.service.ready_dispatcher() {
            if let Some((dec_id, place)) = parse_decision_place_visit(clean_path, uri.query())
                .or_else(|| parse_decision_place_visit_from_href(&next_loc))
            {
                disp.record_decision_visit(&auth, &dec_id, &place);
            }
        }
        let sid = match state.service.web_sessions().create_session(auth, now_ms) {
            Ok(s) => s,
            Err(err) => {
                return protocol_error_response(StatusCode::INTERNAL_SERVER_ERROR, err);
            }
        };
        let session_same_site = if state.mode == ServerMode::Remote {
            SameSite::Lax
        } else {
            SameSite::Strict
        };
        let session_cookie = Cookie::build((WEB_SESSION_COOKIE_NAME, sid))
            .http_only(true)
            .same_site(session_same_site)
            .secure(is_tls)
            .path("/")
            .build();
        return Response::builder()
            .status(StatusCode::SEE_OTHER)
            .header(LOCATION, next_loc)
            .header(SET_COOKIE, session_cookie.to_string())
            .header(CACHE_CONTROL, "no-store")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    let cookie_auth = jar.get(WEB_SESSION_COOKIE_NAME).and_then(|c| {
        state
            .service
            .web_sessions()
            .authenticate_session_id_for_listener(
                c.value(),
                now_ms,
                state.mode == ServerMode::Remote,
            )
            .ok()
            .map(|(_, ctx)| ctx)
    });
    if state.mode == ServerMode::LocalWeb && cookie_auth.is_none() {
        let expired_html = "<!doctype html>\n<html lang=\"en\">\n<head><meta charset=\"utf-8\"><title>Yunta</title></head>\n<body><main><h1>Web session expired</h1><p>Run <code>yunta open</code> to start a new local web session.</p></main></body>\n</html>\n";
        let header_csp = build_web_csp_header(host.as_deref(), is_tls);
        return html_csp_response(
            StatusCode::UNAUTHORIZED,
            &header_csp,
            expired_html.as_bytes(),
        );
    }
    let bearer_header = extract_bearer(header_str(&headers, AUTHORIZATION));
    if state.mode == ServerMode::Remote && cookie_auth.is_none() && bearer_header.is_none() {
        if let Some(disp) = state.service.ready_dispatcher() {
            if disp
                .oidc_verifier()
                .is_some_and(|v| v.config().client_id.is_some())
            {
                let requested = match uri.query().filter(|q| !q.is_empty()) {
                    Some(q) => format!("{clean_path}?{q}"),
                    None => clean_path.to_string(),
                };
                let safe_next = sanitize_next_path(Some(&requested));
                let encoded_next: String =
                    url::form_urlencoded::byte_serialize(safe_next.as_bytes()).collect();
                return Response::builder()
                    .status(StatusCode::FOUND)
                    .header(LOCATION, format!("/auth/login?next={encoded_next}"))
                    .header(CACHE_CONTROL, "no-store")
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
        }
    }
    if let Some(disp) = state.service.ready_dispatcher() {
        if let Some((dec_id, place)) = parse_decision_place_visit(clean_path, uri.query()) {
            if let Some(ctx) = cookie_auth {
                disp.record_decision_visit(&ctx, &dec_id, &place);
            } else if let Some(raw_token) = bearer_header {
                if let Ok(ctx) = authenticate_remote_bearer(&state.service, raw_token, now_ms).await
                {
                    disp.record_decision_visit(&ctx, &dec_id, &place);
                }
            }
        }
    }

    if !has_web_bundle(state.web_dist_dir.as_deref()) && accept_prefers_json(&headers) {
        return protocol_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("web_bundle_unavailable"),
                "The web UI bundle is unavailable on this daemon.",
            )
            .with_fix(
                "Use the CLI (`yunta`) or TUI (`yunta tui`), or install a build that includes the web UI bundle.",
            ),
        );
    }

    let meta_csp = build_web_csp_meta(host.as_deref(), is_tls);
    let header_csp = build_web_csp_header(host.as_deref(), is_tls);
    let html = load_index_html_from(state.web_dist_dir.as_deref(), &meta_csp);
    html_csp_response(StatusCode::OK, &header_csp, &html)
}

fn parse_fallback_query(raw_query: Option<&str>) -> Result<FallbackQuery, ()> {
    let mut out = FallbackQuery::default();
    let Some(query) = raw_query.filter(|q| !q.is_empty()) else {
        return Ok(out);
    };
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        match k.as_ref() {
            "t" | "token" => {
                if out.token.is_some() {
                    return Err(());
                }
                out.token = Some(v.into_owned());
            }
            "next" => {
                if out.next.is_some() {
                    return Err(());
                }
                out.next = Some(v.into_owned());
            }
            _ => {}
        }
    }
    Ok(out)
}

fn build_fallback_next_path(clean_path: &str, raw_query: Option<&str>) -> Option<String> {
    if clean_path == "/" || clean_path == "/index.html" {
        return None;
    }
    let Some(query) = raw_query.filter(|q| !q.is_empty()) else {
        return Some(clean_path.to_string());
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|seg| !seg.is_empty())
        .filter(|seg| {
            let decoded_key = url::form_urlencoded::parse(seg.as_bytes())
                .next()
                .map(|(k, _)| k.into_owned());
            !matches!(decoded_key.as_deref(), Some("t" | "token" | "next"))
        })
        .collect();
    if kept.is_empty() {
        Some(clean_path.to_string())
    } else {
        Some(format!("{clean_path}?{}", kept.join("&")))
    }
}

#[derive(Debug, Deserialize)]
struct OpenedPlacesQuery {
    decision_id: String,
}

#[derive(Debug, Deserialize)]
struct OpenedPlacesPostBody {
    decision_id: String,
    place: String,
}

async fn authenticate_opened_places_actor(
    state: &HttpAppState,
    headers: &HeaderMap,
    jar: &CookieJar,
) -> Result<AuthContext, Response> {
    let now_ms = current_epoch_ms();
    if state.mode == ServerMode::Remote {
        if let Some(raw_token) = extract_bearer(header_str(headers, AUTHORIZATION)) {
            return authenticate_remote_bearer(&state.service, raw_token, now_ms)
                .await
                .map_err(|err| {
                    let status = match err.code {
                        ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
                        ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
                        _ => StatusCode::UNAUTHORIZED,
                    };
                    protocol_error_response(status, err)
                });
        }
    }
    if let Some(c) = jar.get(WEB_SESSION_COOKIE_NAME) {
        if let Ok((_, ctx)) = state
            .service
            .web_sessions()
            .authenticate_session_id_for_listener(
                c.value(),
                now_ms,
                state.mode == ServerMode::Remote,
            )
        {
            return Ok(ctx);
        }
    }
    Err(protocol_error_response(
        StatusCode::UNAUTHORIZED,
        ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("unauthenticated"),
            "Authentication is required.",
        ),
    ))
}

fn with_no_store(mut resp: Response) -> Response {
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn handle_opened_places_get(
    State(state): State<HttpAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    jar: CookieJar,
    query: Result<Query<OpenedPlacesQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    with_no_store(handle_opened_places_get_inner(state, peer_addr, uri, headers, jar, query).await)
}

async fn handle_opened_places_get_inner(
    state: HttpAppState,
    peer_addr: SocketAddr,
    uri: Uri,
    headers: HeaderMap,
    jar: CookieJar,
    query: Result<Query<OpenedPlacesQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    if let Some(resp) = check_common_host_origin(&state, peer_addr.ip(), &headers, &uri, false) {
        return resp;
    }
    let auth = match authenticate_opened_places_actor(&state, &headers, &jar).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let Ok(Query(q)) = query else {
        return protocol_error_response(
            StatusCode::BAD_REQUEST,
            ProtocolError::invalid(
                "invalid_params",
                "Missing or invalid opened-places query parameters.",
            ),
        );
    };
    let Ok(dec_id) = DecisionId::parse(q.decision_id.trim()) else {
        return protocol_error_response(
            StatusCode::BAD_REQUEST,
            ProtocolError::invalid(
                "invalid_decision_id",
                "The `decision_id` parameter is invalid.",
            ),
        );
    };
    let Some(disp) = state.service.ready_dispatcher() else {
        return maintenance_service_unavailable_response(state.service.maintenance_reason());
    };
    if let Some(resp) = check_http_rate_limit(&disp, &auth.actor_id, current_epoch_ms()) {
        return resp;
    }
    if let Err(err) = disp.check_decision_project_scope(&auth, &dec_id) {
        return protocol_error_response(StatusCode::FORBIDDEN, disp.told_to(&auth, err));
    }
    let reader = disp.canonical_actor_key(&auth);
    let places = match disp.opened_places_for_actor(&reader, &dec_id, None) {
        Ok(places) => places,
        Err(err) => {
            let err = disp.told_to(&auth, err);
            return protocol_error_response(
                if err.code == ErrorCode::NotFound {
                    StatusCode::NOT_FOUND
                } else {
                    http_status_for_error_code(err.code)
                },
                err,
            );
        }
    };
    let payload = serde_json::to_vec(&json!({
        "decision_id": dec_id.as_str(),
        "places": places,
    }))
    .unwrap_or_default();
    json_vec_response(StatusCode::OK, payload)
}

async fn handle_opened_places_post(
    State(state): State<HttpAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    jar: CookieJar,
    body: Bytes,
) -> Response {
    with_no_store(handle_opened_places_post_inner(state, peer_addr, uri, headers, jar, body).await)
}

async fn handle_opened_places_post_inner(
    state: HttpAppState,
    peer_addr: SocketAddr,
    uri: Uri,
    headers: HeaderMap,
    jar: CookieJar,
    body: Bytes,
) -> Response {
    let using_cookie = extract_bearer(header_str(&headers, AUTHORIZATION)).is_none()
        && jar.get(WEB_SESSION_COOKIE_NAME).is_some();
    let require_origin = state.mode == ServerMode::LocalWeb || using_cookie;
    if let Some(resp) =
        check_common_host_origin(&state, peer_addr.ip(), &headers, &uri, require_origin)
    {
        return resp;
    }
    let auth = match authenticate_opened_places_actor(&state, &headers, &jar).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let Ok(req) = serde_json::from_slice::<OpenedPlacesPostBody>(&body) else {
        return protocol_error_response(
            StatusCode::BAD_REQUEST,
            ProtocolError::invalid(
                "invalid_params",
                "The opened-places request payload is invalid.",
            ),
        );
    };
    let Ok(dec_id) = DecisionId::parse(req.decision_id.trim()) else {
        return protocol_error_response(
            StatusCode::BAD_REQUEST,
            ProtocolError::invalid("invalid_decision_id", "The `decision_id` field is invalid."),
        );
    };
    let Some(disp) = state.service.ready_dispatcher() else {
        return maintenance_service_unavailable_response(state.service.maintenance_reason());
    };
    if let Some(resp) = check_http_rate_limit(&disp, &auth.actor_id, current_epoch_ms()) {
        return resp;
    }
    if let Err(err) = disp.check_decision_project_scope(&auth, &dec_id) {
        return protocol_error_response(StatusCode::FORBIDDEN, disp.told_to(&auth, err));
    }
    let place = req.place.trim();
    if place.is_empty() {
        return protocol_error_response(
            StatusCode::BAD_REQUEST,
            ProtocolError::invalid("empty_place", "The `place` field cannot be empty."),
        );
    }
    let reader = disp.canonical_actor_key(&auth);
    let places = match disp.opened_places_for_actor(&reader, &dec_id, Some(place)) {
        Ok(places) => places,
        Err(err) => {
            let err = disp.told_to(&auth, err);
            return protocol_error_response(
                if err.code == ErrorCode::NotFound {
                    StatusCode::NOT_FOUND
                } else {
                    http_status_for_error_code(err.code)
                },
                err,
            );
        }
    };
    let payload = serde_json::to_vec(&json!({
        "ok": true,
        "decision_id": dec_id.as_str(),
        "places": places,
    }))
    .unwrap_or_default();
    json_vec_response(StatusCode::OK, payload)
}

fn parse_decision_place_visit(
    clean_path: &str,
    raw_query: Option<&str>,
) -> Option<(DecisionId, String)> {
    let segs: Vec<&str> = clean_path.split('/').filter(|s| !s.is_empty()).collect();
    let dec_str = match segs.as_slice() {
        ["runs", _, "decisions", dec] => *dec,
        ["decisions", dec] => *dec,
        _ => return None,
    };
    let dec_id = DecisionId::parse(dec_str).ok()?;
    let mut place: Option<String> = None;
    if let Some(q) = raw_query.filter(|s| !s.is_empty()) {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            if k == "place" {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    place = Some(trimmed.to_string());
                }
            }
        }
    }
    Some((dec_id, place.unwrap_or_else(|| "overview".to_string())))
}

fn parse_decision_place_visit_from_href(href: &str) -> Option<(DecisionId, String)> {
    let (path, query) = match href.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (href, None),
    };
    parse_decision_place_visit(path, query)
}

fn check_common_host_origin(
    state: &HttpAppState,
    peer_ip: IpAddr,
    headers: &HeaderMap,
    uri: &Uri,
    require_origin: bool,
) -> Option<Response> {
    if has_invalid_host_or_origin(headers) {
        return Some(protocol_error_response(
            StatusCode::BAD_REQUEST,
            ProtocolError::invalid(
                "invalid_host_or_origin",
                "Request contains an invalid or duplicate Host or Origin header.",
            ),
        ));
    }
    let host = extract_request_host(headers, uri);
    let origin = header_str(headers, ORIGIN);
    if !validate_host_and_origin(
        state.mode,
        state.bound_addr,
        effective_is_tls(state, peer_ip, headers),
        host.as_deref(),
        origin,
        require_origin,
    ) {
        return Some(protocol_error_response(
            StatusCode::FORBIDDEN,
            ProtocolError::new(
                ErrorCode::Forbidden,
                Some("origin_refused"),
                "Request Host or Origin is not permitted.",
            ),
        ));
    }
    None
}

fn request_transport(
    state: &HttpAppState,
    peer_ip: IpAddr,
    headers: &HeaderMap,
) -> crate::auth::Transport {
    if state.mode == ServerMode::LocalWeb || effective_is_tls(state, peer_ip, headers) {
        crate::auth::Transport::Protected
    } else {
        crate::auth::Transport::Network
    }
}

fn effective_is_tls(state: &HttpAppState, peer_ip: IpAddr, headers: &HeaderMap) -> bool {
    effective_is_tls_for_peer(
        state.mode,
        state.tls_enabled,
        peer_ip,
        &state.trusted_proxies,
        headers,
    )
}

fn effective_is_tls_for_peer(
    mode: ServerMode,
    tls_enabled: bool,
    peer_ip: IpAddr,
    trusted_proxies: &[IpNet],
    headers: &HeaderMap,
) -> bool {
    if mode == ServerMode::LocalWeb {
        return false;
    }
    if tls_enabled {
        return true;
    }
    forwarded_https(peer_ip, trusted_proxies, headers)
}

fn forwarded_https(peer_ip: IpAddr, trusted_proxies: &[IpNet], headers: &HeaderMap) -> bool {
    is_trusted_proxy(peer_ip, trusted_proxies)
        && headers.get_all("x-forwarded-proto").iter().count() == 1
        && header_str(headers, "x-forwarded-proto")
            .is_some_and(|p| p.trim().eq_ignore_ascii_case("https"))
}

fn default_trusted_proxies() -> Vec<IpNet> {
    let mut nets = Vec::new();
    if let Ok(v4) = ipnet::Ipv4Net::new(Ipv4Addr::new(127, 0, 0, 0), IPV4_LOOPBACK_PREFIX_LEN) {
        nets.push(IpNet::V4(v4));
    }
    if let Ok(v6) = ipnet::Ipv6Net::new(Ipv6Addr::LOCALHOST, IPV6_LOOPBACK_PREFIX_LEN) {
        nets.push(IpNet::V6(v6));
    }
    nets
}

fn parse_trusted_proxies(raw: Option<&str>) -> Vec<IpNet> {
    let Some(spec) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return default_trusted_proxies();
    };
    if spec.eq_ignore_ascii_case("none") {
        return Vec::new();
    }
    let mut nets = Vec::new();
    for entry in spec.split(',') {
        let token = entry.trim();
        if token.is_empty() {
            continue;
        }
        if let Ok(net) = IpNet::from_str(token) {
            nets.push(net);
        } else if let Ok(ip) = IpAddr::from_str(token) {
            nets.push(IpNet::from(ip.to_canonical()));
        } else {
            tracing::warn!(
                entry = token,
                "ignoring invalid YUNTA_TRUSTED_PROXIES entry"
            );
        }
    }
    nets
}

fn trusted_proxies_from_env() -> Vec<IpNet> {
    let raw = std::env::var("YUNTA_TRUSTED_PROXIES").ok();
    parse_trusted_proxies(raw.as_deref())
}

fn is_trusted_proxy(peer_ip: IpAddr, trusted_proxies: &[IpNet]) -> bool {
    let canonical = peer_ip.to_canonical();
    trusted_proxies.iter().any(|net| net.contains(&canonical))
}

async fn authenticate_remote_bearer(
    service: &Arc<DaemonService>,
    raw_token: &str,
    now_ms: i64,
) -> Result<AuthContext, ProtocolError> {
    let Some(disp) = service.ready_dispatcher() else {
        return Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("migration_required"),
            service
                .maintenance_reason()
                .unwrap_or_else(|| "pending storage migration required".to_string()),
        ));
    };
    if !raw_token.starts_with("ytk_") && OidcVerifier::looks_like_jwt(raw_token) {
        if let Some(oidc) = disp.oidc_verifier() {
            return oidc.verify_bearer(raw_token, now_ms).await;
        }
    }
    disp.tokens().authenticate(raw_token, now_ms)
}

async fn authenticate_ws(
    service: &Arc<DaemonService>,
    bearer: Option<&str>,
    jar: &CookieJar,
    now_ms: i64,
    remote_listener: bool,
) -> Result<(AuthContext, Option<crate::auth::WebSocketSessionGuard>), ProtocolError> {
    if let Some(raw_token) = bearer {
        let auth = authenticate_remote_bearer(service, raw_token, now_ms).await?;
        return Ok((auth, None));
    }
    if let Some(cookie) = jar.get(WEB_SESSION_COOKIE_NAME) {
        let (sess_hash, mut auth) = service
            .web_sessions()
            .authenticate_session_id_for_listener(cookie.value(), now_ms, remote_listener)?;
        let Some(guard) = service.web_sessions().track_ws(sess_hash) else {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("session_expired"),
                "web session expired, revoked, or capacity exceeded; sign in again",
            ));
        };
        if !matches!(
            service
                .web_sessions()
                .validate_and_touch_hash(guard.session_hash(), now_ms),
            Ok(true)
        ) {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("session_expired"),
                "web session expired or revoked; sign in again",
            ));
        }
        auth.web_session = Some(guard.session_hash().to_owned());
        return Ok((auth, Some(guard)));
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
                origin_matches_host(o.trim(), h.trim(), tls_enabled)
            }
            None => !require_origin,
        }
    }
}

fn json_vec_response(status: StatusCode, body: Vec<u8>) -> Response {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn http_status_for_error_code(code: ErrorCode) -> StatusCode {
    match code {
        ErrorCode::Invalid | ErrorCode::Incompatible => StatusCode::BAD_REQUEST,
        ErrorCode::NotFound => StatusCode::NOT_FOUND,
        ErrorCode::Conflict => StatusCode::CONFLICT,
        ErrorCode::Refused | ErrorCode::Forbidden => StatusCode::FORBIDDEN,
        ErrorCode::Unauthenticated => StatusCode::UNAUTHORIZED,
        ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn protocol_error_response(status: StatusCode, error: ProtocolError) -> Response {
    let scrubbed = crate::maintenance::scrub_unexpected_internal(error);
    let payload = serde_json::to_vec(&scrubbed).unwrap_or_default();
    json_vec_response(status, payload)
}

fn auth_callback_error_response(error: ProtocolError) -> Response {
    let status = match error.code {
        ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::UNAUTHORIZED,
    };
    protocol_error_response(status, error)
}

fn gateway_error_response(error: ProtocolError) -> Response {
    let status = match error.code {
        ErrorCode::Invalid => StatusCode::BAD_REQUEST,
        ErrorCode::Unauthenticated => StatusCode::UNAUTHORIZED,
        ErrorCode::Forbidden | ErrorCode::Refused => StatusCode::FORBIDDEN,
        ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::BAD_GATEWAY,
    };
    protocol_error_response(status, error)
}

fn rpc_pre_dispatch_auth_error_response(error: ProtocolError) -> Response {
    let scrubbed = crate::maintenance::scrub_unexpected_internal(error);
    let status = match scrubbed.code {
        ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::UNAUTHORIZED,
    };
    let err_resp = RpcResponse::err(RpcId::Null, scrubbed);
    json_vec_response(status, serde_json::to_vec(&err_resp).unwrap_or_default())
}

fn accept_prefers_json(headers: &HeaderMap) -> bool {
    let Some(accept) = header_str(headers, axum::http::header::ACCEPT) else {
        return false;
    };
    let lower = accept.to_ascii_lowercase();
    lower.contains("application/json") && !lower.contains("text/html")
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
    protocol_error_response(
        StatusCode::NOT_FOUND,
        ProtocolError::new(
            ErrorCode::NotFound,
            Some("not_found"),
            "The requested endpoint or resource was not found.",
        ),
    )
}

fn origin_matches_host(origin: &str, host: &str, tls_enabled: bool) -> bool {
    let Ok(parsed_origin) = url::Url::parse(origin) else {
        return false;
    };
    let scheme_ok = if tls_enabled {
        parsed_origin.scheme() == "https"
    } else {
        matches!(parsed_origin.scheme(), "https" | "http")
    };
    if !scheme_ok
        || !parsed_origin.username().is_empty()
        || parsed_origin.password().is_some()
        || parsed_origin.path() != "/"
        || parsed_origin.query().is_some()
        || parsed_origin.fragment().is_some()
        || !origin.eq_ignore_ascii_case(&parsed_origin.origin().ascii_serialization())
    {
        return false;
    }
    if host.contains('/') || host.contains('\\') {
        return false;
    }
    let Ok(parsed_host) = url::Url::parse(&format!("{}://{host}", parsed_origin.scheme())) else {
        return false;
    };
    parsed_host.username().is_empty()
        && parsed_host.password().is_none()
        && parsed_host.path() == "/"
        && parsed_host.query().is_none()
        && parsed_host.fragment().is_none()
        && parsed_origin.origin() == parsed_host.origin()
}

fn normalize_sse_content_type(raw: &str) -> String {
    match raw.split_once(';') {
        Some((_, params)) => format!("text/event-stream;{params}"),
        None => "text/event-stream".to_string(),
    }
}

fn current_epoch_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn trusted_proxy_gates_x_forwarded_proto_by_peer_cidr() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        let defaults = default_trusted_proxies();

        // Loopback IPv4, IPv6, and IPv4-mapped IPv6 are trusted by default.
        assert!(effective_is_tls_for_peer(
            ServerMode::Remote,
            false,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &defaults,
            &headers
        ));
        assert!(effective_is_tls_for_peer(
            ServerMode::Remote,
            false,
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            &defaults,
            &headers
        ));
        assert!(effective_is_tls_for_peer(
            ServerMode::Remote,
            false,
            IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped()),
            &defaults,
            &headers
        ));

        let mut ambiguous = headers.clone();
        ambiguous.append("x-forwarded-proto", HeaderValue::from_static("http"));
        assert!(!forwarded_https(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &defaults,
            &ambiguous,
        ));

        // Untrusted internet peer MUST NOT spoof X-Forwarded-Proto.
        assert!(!effective_is_tls_for_peer(
            ServerMode::Remote,
            false,
            IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)),
            &defaults,
            &headers
        ));

        // Explicit CIDR list honors listed proxy ranges and rejects others.
        let custom = parse_trusted_proxies(Some("10.0.0.0/8, 198.51.100.7"));
        assert!(effective_is_tls_for_peer(
            ServerMode::Remote,
            false,
            IpAddr::V4(Ipv4Addr::new(10, 4, 5, 6)),
            &custom,
            &headers
        ));
        assert!(effective_is_tls_for_peer(
            ServerMode::Remote,
            false,
            IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7)),
            &custom,
            &headers
        ));
        assert!(!effective_is_tls_for_peer(
            ServerMode::Remote,
            false,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &custom,
            &headers
        ));

        // Explicit `none` disables proxy trust completely.
        let none = parse_trusted_proxies(Some("none"));
        assert!(!effective_is_tls_for_peer(
            ServerMode::Remote,
            false,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &none,
            &headers
        ));
    }

    #[test]
    fn origin_matches_host_handles_slashes_default_ports_and_ipv6() {
        assert!(origin_matches_host(
            "https://example.com",
            "example.com",
            true
        ));
        assert!(origin_matches_host(
            "https://example.com",
            "example.com:443",
            true
        ));
        assert!(!origin_matches_host(
            "http://example.com",
            "example.com:80",
            true
        ));
        assert!(origin_matches_host(
            "http://[::1]:8080",
            "[::1]:8080",
            false
        ));
        assert!(origin_matches_host(
            "https://[::1]:8443",
            "[::1]:8443",
            true
        ));
        assert!(!origin_matches_host(
            "https://example.com",
            "example.com/evil",
            true
        ));
        assert!(!origin_matches_host(
            "https://example.com",
            r"example.com\evil",
            true
        ));
        assert!(!origin_matches_host(
            "https://example.com/path",
            "example.com",
            true
        ));
        assert!(!origin_matches_host(
            "https://user@example.com",
            "example.com",
            true
        ));
    }

    #[tokio::test]
    async fn internal_errors_on_auth_callback_gateway_and_rpc_pre_dispatch_scrub_with_fault_id() {
        let raw_internal = || {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("lock"),
                "secret internal mutex poisoned at /var/lib/yunta/secret",
            )
        };

        let cb_resp = auth_callback_error_response(raw_internal());
        assert_eq!(cb_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let cb_bytes = axum::body::to_bytes(cb_resp.into_body(), 16 * 1024)
            .await
            .unwrap();
        let cb_err: ProtocolError = serde_json::from_slice(&cb_bytes).unwrap();
        assert_eq!(cb_err.problem, "An internal daemon error occurred.");
        assert!(cb_err
            .fault_id
            .as_deref()
            .is_some_and(|id| id.starts_with("flt_")));

        let gw_resp = gateway_error_response(raw_internal());
        assert_eq!(gw_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let gw_bytes = axum::body::to_bytes(gw_resp.into_body(), 16 * 1024)
            .await
            .unwrap();
        let gw_err: ProtocolError = serde_json::from_slice(&gw_bytes).unwrap();
        assert_eq!(gw_err.problem, "An internal daemon error occurred.");
        assert!(gw_err
            .fault_id
            .as_deref()
            .is_some_and(|id| id.starts_with("flt_")));

        let rpc_resp = rpc_pre_dispatch_auth_error_response(raw_internal());
        assert_eq!(rpc_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let rpc_bytes = axum::body::to_bytes(rpc_resp.into_body(), 16 * 1024)
            .await
            .unwrap();
        let rpc_err: RpcResponse = serde_json::from_slice(&rpc_bytes).unwrap();
        let err_obj = rpc_err.error.expect("expected RPC error");
        assert_eq!(err_obj.message, "An internal daemon error occurred.");
        assert!(err_obj
            .data
            .fault_id
            .as_deref()
            .is_some_and(|id| id.starts_with("flt_")));

        let unavail_rpc = rpc_pre_dispatch_auth_error_response(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("migration_required"),
            "pending storage migration required",
        ));
        assert_eq!(unavail_rpc.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
