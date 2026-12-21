//! Per-session authenticated egress proxy (`CONNECT` + plain HTTP) built on
//! `hyper`, `hyper-util`, `http`, `url`, `subtle`, and `ipnet`.
//!
//! Runs inside the daemon outside the OS sandbox. Every HTTP request —
//! including every subsequent request on a persistent HTTP/1.1 keep-alive
//! connection — must present the session's `Proxy-Authorization` token
//! (verified in constant time) and target an allowlisted host whose resolved
//! IP addresses are globally routable (unless explicitly marked `private: true`).
//! Closes immediately when the session ends.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use base64::Engine;
use bytes::Bytes;
use http::header::{self, HeaderName};
use http::{Method, Request, Response, StatusCode, Uri};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use url::Url;
use yunta_domain::network_address::{
    is_any_loopback_ip, is_canonical_loopback_host, is_non_global_ip,
    is_unconditionally_forbidden_ip,
};

use crate::confinement::{ProxyEndpoint, SandboxError};

/// Maximum HTTP proxy request header buffer size accepted before rejecting (16 KiB).
pub const MAX_HEADER_BYTES: usize = 16 * 1024;

/// Maximum seconds allowed for a client to transmit request headers (mitigates Slowloris stalls).
const PROXY_HEADER_READ_TIMEOUT_SECS: u64 = 15;

/// 128 concurrent proxy connections/tunnels bound daemon file-descriptor usage per session.
pub const MAX_CONCURRENT_PROXY_CONNECTIONS: usize = 128;

/// 15 s upstream connect timeout prevents unreachable or blackholed upstreams from pinning tasks.
const DEFAULT_UPSTREAM_CONNECT_TIMEOUT_SECS: u64 = 15;

/// 600 s (10 min) tunnel idle timeout reaps stalled CONNECT tunnels without severing long-running LLM streams.
const DEFAULT_TUNNEL_IDLE_TIMEOUT_SECS: u64 = 600;

/// 16 KiB tunnel copy buffer balances throughput and per-connection memory footprint.
const TUNNEL_COPY_BUF_BYTES: usize = 16 * 1024;

/// 256 distinct host buckets prevent unbounded `bytes_by_host` growth under `network: open`.
pub const MAX_TRACKED_PROXY_HOSTS: usize = 256;

/// Overflow bucket aggregating transferred bytes once `MAX_TRACKED_PROXY_HOSTS` is reached.
pub const PROXY_OVERFLOW_HOST_BUCKET: &str = "_other";

/// Default port for plain HTTP proxy forwarding when omitted from a URL.
const DEFAULT_HTTP_PORT: u16 = 80;

/// Default port for HTTPS `CONNECT` tunneling permitted for public hosts.
const DEFAULT_HTTPS_PORT: u16 = 443;

/// Hop-by-hop headers stripped before forwarding plain HTTP proxy requests upstream.
const HOP_BY_HOP_HEADERS: &[&str] = &[
    "proxy-authorization",
    "proxy-connection",
    "keep-alive",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

type ProxyBody = http_body_util::combinators::BoxBody<Bytes, hyper::Error>;

/// Configuration for one per-session [`EgressProxy`].
#[derive(Clone, Default)]
pub struct ProxyConfig {
    pub token: String,
    pub allowed_hosts: BTreeSet<String>,
    /// Hostnames unconditionally denied by organization policy even under `network: open`.
    pub denied_hosts: BTreeSet<String>,
    /// When `true` (`network: open`), permits any public host on standard ports `80`/`443`
    /// while still denying private, loopback, and link-local destinations.
    pub allow_open_public: bool,
    /// Hosts explicitly marked `private: true` allowed to resolve to loopback/RFC1918 addresses
    /// and non-standard ports (for local gateways or tests).
    pub private_hosts: BTreeSet<String>,
    /// Exact `(host, port)` private endpoints (such as an active model gateway listener) permitted
    /// without opening other ports on the same host.
    pub private_endpoints: BTreeSet<(String, u16)>,
    /// Exact `(host, port)` external non-loopback private gateway endpoints that must never
    /// resolve to any loopback address (mitigating DNS rebinding onto host loopback services
    /// without breaking local built-in gateway or test `private_hosts`).
    pub external_non_loopback_private_endpoints: BTreeSet<(String, u16)>,
    /// Exact `(host, port)` public gateway endpoints permitted on non-standard ports (`1..=65535`)
    /// while keeping `allow_private = false` (RFC1918, loopback, link-local, and metadata stay denied).
    pub allowed_public_endpoints: BTreeSet<(String, u16)>,
    /// Host loopback ports unconditionally refused by the proxy (such as the daemon listener
    /// and other runs' Compose forwarders) even when targeting a private endpoint.
    pub denied_loopback_ports: BTreeSet<u16>,
    /// Optional local test override mapping `host -> SocketAddr` so unit tests need zero external DNS.
    pub host_overrides: BTreeMap<String, SocketAddr>,
    /// Optional multi-address test override mapping `host -> Vec<SocketAddr>` (exercises IPv6->IPv4 fallback).
    pub host_override_addrs: BTreeMap<String, Vec<SocketAddr>>,
    /// Optional corporate upstream HTTP proxy (`http://[user:pass@]host[:port]`) to chain all
    /// permitted outbound HTTP and CONNECT traffic through after host/port policy checks pass.
    pub upstream_proxy: Option<String>,
    /// Optional override for concurrent connection/tunnel cap (defaults to [`MAX_CONCURRENT_PROXY_CONNECTIONS`]).
    pub max_concurrent_connections: Option<usize>,
    /// Optional override for upstream connect timeout (defaults to 15 seconds).
    pub connect_timeout: Option<Duration>,
    /// Optional override for tunnel/request idle timeout (defaults to 600 seconds).
    pub idle_timeout: Option<Duration>,
}

impl ProxyConfig {
    fn max_connections(&self) -> usize {
        self.max_concurrent_connections
            .unwrap_or(MAX_CONCURRENT_PROXY_CONNECTIONS)
            .max(1)
    }

    fn effective_connect_timeout(&self) -> Duration {
        self.connect_timeout
            .unwrap_or_else(|| Duration::from_secs(DEFAULT_UPSTREAM_CONNECT_TIMEOUT_SECS))
    }

    fn effective_idle_timeout(&self) -> Duration {
        self.idle_timeout
            .unwrap_or_else(|| Duration::from_secs(DEFAULT_TUNNEL_IDLE_TIMEOUT_SECS))
    }
}

/// Maximum unique proxy denial/failure tuples retained per session for diagnostics.
pub const MAX_RECORDED_PROXY_DENIALS: usize = 16;

/// Specific policy or transport reason a session proxy request was denied or failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProxyDenialReason {
    HostNotAllowed,
    PolicyDeniedHost,
    PrivateOrLoopbackForbidden,
    NonStandardPortForbidden,
    DeniedLoopbackPort,
    UpstreamProxyError,
    UpstreamConnectFailed,
    DnsResolutionFailed,
    MalformedTarget,
    AuthRequired,
    ConcurrencyLimit,
}

/// One deduplicated target `(host, port, reason)` recorded by [`EgressProxy`] for failure
/// attribution without exposing URL paths, query strings, headers, or credentials.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ProxyDenial {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub reason: ProxyDenialReason,
}

/// Recorded byte counters per contacted host, denied request count, and bounded denial targets
/// returned when the session closes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyStats {
    pub bytes_by_host: BTreeMap<String, u64>,
    pub denied_requests: u64,
    pub denied_targets: Vec<ProxyDenial>,
}

/// Generate a URL-safe password independent of public run and process identifiers.
pub fn random_proxy_token() -> Result<String, String> {
    // 128 bits of randomness per proxy, including concurrent commands in one run.
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|err| format!("cannot generate proxy password: {err}"))?;
    // The Linux helper takes the token as an argument, so it cannot start with a hyphen.
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    Ok(format!("px-{encoded}"))
}

/// HTTP clients encode the session proxy URL credentials in Basic headers.
/// Treat this value as a secret anywhere a client can print request headers.
pub fn basic_proxy_credential(token: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(format!("yunta:{token}"))
}

/// Validates a `Proxy-Authorization` header against the expected session `token`
/// using constant-time byte comparison (`subtle::ConstantTimeEq`).
pub fn check_proxy_auth(header: Option<&str>, expected_token: &str) -> bool {
    if expected_token.is_empty() {
        return false;
    }
    let Some(raw) = header else {
        return false;
    };
    let expected = expected_token.as_bytes();
    let Some((scheme, rest)) = raw.trim().split_once(' ') else {
        return false;
    };
    let cred = rest.trim();
    if scheme.eq_ignore_ascii_case("bearer") {
        return constant_time_eq_bytes(cred.as_bytes(), expected);
    }
    if scheme.eq_ignore_ascii_case("basic") {
        if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(cred) {
            if let Ok(creds) = String::from_utf8(decoded) {
                if let Some((_user, pass)) = creds.split_once(':') {
                    return constant_time_eq_bytes(pass.as_bytes(), expected);
                }
            }
        }
    }
    false
}

fn constant_time_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// Returns `true` if `ip` lies in any non-global, private, loopback, link-local,
/// CGNAT, NAT64, IPv4-mapped, ULA, benchmarking, documentation, unspecified, or
/// multicast CIDR range (delegates to [`yunta_domain::network_address::is_non_global_ip`]).
pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    is_unconditionally_forbidden_ip(ip) || is_non_global_ip(ip)
}

fn normalize_host_for_match(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('.');
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    unbracketed.trim_end_matches('.').to_ascii_lowercase()
}

fn is_ip_denied_by_hosts(ip: IpAddr, denied_hosts: &BTreeSet<String>) -> bool {
    if denied_hosts.is_empty() {
        return false;
    }
    let ip_str = ip.to_string();
    if denied_hosts
        .iter()
        .any(|d| yunta_domain::policy::host_matches_deny_pattern(&ip_str, d))
    {
        return true;
    }
    if let IpAddr::V6(v6) = ip {
        if let Some(v4) = v6.to_ipv4_mapped() {
            let v4_str = v4.to_string();
            if denied_hosts
                .iter()
                .any(|d| yunta_domain::policy::host_matches_deny_pattern(&v4_str, d))
            {
                return true;
            }
        }
    }
    false
}

/// Validates that `port` conforms to the egress proxy port policy:
/// public hosts permit only `CONNECT` on port 443 and plain HTTP on port 80;
/// explicitly marked `private` hosts may use non-standard ports.
pub fn validate_port_policy(is_connect: bool, port: u16, allow_private: bool) -> bool {
    if allow_private {
        return true;
    }
    if is_connect {
        port == DEFAULT_HTTPS_PORT
    } else {
        port == DEFAULT_HTTP_PORT
    }
}

/// Running per-session egress proxy handle. Shut down on [`EgressProxy::close`] or drop.
pub struct EgressProxy {
    endpoint: ProxyEndpoint,
    stats: Arc<Mutex<ProxyStats>>,
    shutdown: watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

impl EgressProxy {
    /// Binds a loopback TCP egress proxy on `127.0.0.1:0` (used on macOS).
    pub async fn bind_tcp(config: ProxyConfig) -> Result<Self, SandboxError> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| SandboxError::Proxy(format!("cannot bind loopback proxy: {e}")))?;
        let port = listener
            .local_addr()
            .map_err(|e| SandboxError::Proxy(format!("cannot read proxy addr: {e}")))?
            .port();
        let endpoint = ProxyEndpoint::LoopbackTcp {
            port,
            token: config.token.clone(),
        };
        let stats = Arc::new(Mutex::new(ProxyStats::default()));
        let conn_limit = Arc::new(Semaphore::new(config.max_connections()));
        let cfg = Arc::new(config);
        let (tx, mut rx) = watch::channel(false);
        let stats_bg = Arc::clone(&stats);

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = wait_for_shutdown(&mut rx) => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _)) => {
                                let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() else {
                                    record_denied_with_reason(
                                        &stats_bg,
                                        None,
                                        None,
                                        ProxyDenialReason::ConcurrencyLimit,
                                        &rx,
                                    );
                                    drop(stream);
                                    continue;
                                };
                                let cfg_c = Arc::clone(&cfg);
                                let stats_c = Arc::clone(&stats_bg);
                                let conn_limit_c = Arc::clone(&conn_limit);
                                let conn_rx = rx.clone();
                                tokio::spawn(async move {
                                    serve_proxy_connection(
                                        stream,
                                        cfg_c,
                                        stats_c,
                                        conn_limit_c,
                                        permit,
                                        conn_rx,
                                    )
                                    .await;
                                });
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;
                // Tear down TCP_LISTEN in the kernel immediately so concurrent
                // forked children between fork() and execve() cannot keep the
                // closed proxy socket accepting connections.
                // best-effort: listener may already be shut down by the OS.
                let _ = nix::sys::socket::shutdown(
                    listener.as_raw_fd(),
                    nix::sys::socket::Shutdown::Both,
                );
            }
            drop(listener);
        });

        Ok(Self {
            endpoint,
            stats,
            shutdown: tx,
            task: Some(task),
        })
    }

    /// Binds a Unix domain socket egress proxy (used on Linux inside `--unshare-net`).
    #[cfg(unix)]
    pub async fn bind_unix(socket_path: &Path, config: ProxyConfig) -> Result<Self, SandboxError> {
        if let Some(parent) = socket_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        if tokio::fs::try_exists(socket_path).await.unwrap_or(false) {
            tokio::fs::remove_file(socket_path).await?;
        }
        let listener = tokio::net::UnixListener::bind(socket_path)
            .map_err(|e| SandboxError::Proxy(format!("cannot bind unix proxy: {e}")))?;
        let endpoint = ProxyEndpoint::UnixSocket {
            socket_path: socket_path.to_path_buf(),
            token: config.token.clone(),
        };
        let stats = Arc::new(Mutex::new(ProxyStats::default()));
        let conn_limit = Arc::new(Semaphore::new(config.max_connections()));
        let cfg = Arc::new(config);
        let (tx, mut rx) = watch::channel(false);
        let stats_bg = Arc::clone(&stats);

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = wait_for_shutdown(&mut rx) => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _)) => {
                                let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() else {
                                    record_denied_with_reason(
                                        &stats_bg,
                                        None,
                                        None,
                                        ProxyDenialReason::ConcurrencyLimit,
                                        &rx,
                                    );
                                    drop(stream);
                                    continue;
                                };
                                let cfg_c = Arc::clone(&cfg);
                                let stats_c = Arc::clone(&stats_bg);
                                let conn_limit_c = Arc::clone(&conn_limit);
                                let conn_rx = rx.clone();
                                tokio::spawn(async move {
                                    serve_proxy_connection(
                                        stream,
                                        cfg_c,
                                        stats_c,
                                        conn_limit_c,
                                        permit,
                                        conn_rx,
                                    )
                                    .await;
                                });
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;
                // Tear down listen socket in the kernel immediately so forked
                // children cannot keep accepting on a closed proxy socket.
                // best-effort: listener may already be shut down by the OS.
                let _ = nix::sys::socket::shutdown(
                    listener.as_raw_fd(),
                    nix::sys::socket::Shutdown::Both,
                );
            }
            drop(listener);
        });

        Ok(Self {
            endpoint,
            stats,
            shutdown: tx,
            task: Some(task),
        })
    }

    /// Returns the endpoint descriptor passed into [`crate::confinement::Confinement`].
    pub fn endpoint(&self) -> &ProxyEndpoint {
        &self.endpoint
    }

    /// Proxy URLs and Bearer headers expose the password directly. Basic
    /// authentication encodes the URL username and password together.
    pub fn redaction_values(&self) -> [String; 2] {
        let (ProxyEndpoint::LoopbackTcp { token, .. } | ProxyEndpoint::UnixSocket { token, .. }) =
            &self.endpoint;
        [token.clone(), basic_proxy_credential(token)]
    }

    /// Returns a snapshot of current per-host byte counts and denied request totals.
    pub fn stats(&self) -> ProxyStats {
        self.stats.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// Shuts down the proxy listener, terminates all active keep-alive connections and
    /// `CONNECT` tunnels immediately, and returns final [`ProxyStats`].
    pub async fn close(mut self) -> ProxyStats {
        // best-effort: notify listener and all active connections/tunnels to close.
        let _ = self.shutdown.send(true);
        if let Some(handle) = self.task.take() {
            // best-effort: wait for listener loop exit.
            let _ = handle.await;
        }
        tokio::task::yield_now().await;
        if let ProxyEndpoint::UnixSocket { socket_path, .. } = &self.endpoint {
            // best-effort: remove Unix socket file on shutdown.
            let _ = tokio::fs::remove_file(socket_path).await;
        }
        self.stats()
    }
}

impl Drop for EgressProxy {
    fn drop(&mut self) {
        // best-effort: notify listener and all active connections/tunnels on drop.
        let _ = self.shutdown.send(true);
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
        if let ProxyEndpoint::UnixSocket { socket_path, .. } = &self.endpoint {
            // best-effort: clean up socket file on drop.
            let _ = std::fs::remove_file(socket_path);
        }
    }
}

async fn serve_proxy_connection<S>(
    stream: S,
    cfg: Arc<ProxyConfig>,
    stats: Arc<Mutex<ProxyStats>>,
    conn_limit: Arc<Semaphore>,
    permit: OwnedSemaphorePermit,
    mut shutdown_rx: watch::Receiver<bool>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    if *shutdown_rx.borrow() {
        return;
    }
    let io = TokioIo::new(stream);
    let req_shutdown_rx = shutdown_rx.clone();
    let conn_permit = Arc::new(Mutex::new(Some(permit)));
    let service = service_fn(move |req: Request<Incoming>| {
        let cfg_c = Arc::clone(&cfg);
        let stats_c = Arc::clone(&stats);
        let limit_c = Arc::clone(&conn_limit);
        let permit_c = Arc::clone(&conn_permit);
        let rx_c = req_shutdown_rx.clone();
        async move {
            Ok::<_, Infallible>(
                handle_proxy_request(req, cfg_c, stats_c, limit_c, permit_c, rx_c).await,
            )
        }
    });
    let conn = hyper::server::conn::http1::Builder::new()
        .preserve_header_case(true)
        .title_case_headers(true)
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(PROXY_HEADER_READ_TIMEOUT_SECS))
        .max_buf_size(MAX_HEADER_BYTES)
        .serve_connection(io, service)
        .with_upgrades();
    tokio::pin!(conn);
    tokio::select! {
        // best-effort: client disconnect or header timeout closes connection cleanly.
        _ = conn.as_mut() => {}
        _ = wait_for_shutdown(&mut shutdown_rx) => {}
    }
}

async fn handle_proxy_request(
    req: Request<Incoming>,
    cfg: Arc<ProxyConfig>,
    stats: Arc<Mutex<ProxyStats>>,
    conn_limit: Arc<Semaphore>,
    conn_permit: Arc<Mutex<Option<OwnedSemaphorePermit>>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Response<ProxyBody> {
    if *shutdown_rx.borrow() {
        record_denied(&stats);
        return text_response(
            StatusCode::PROXY_AUTHENTICATION_REQUIRED,
            "session proxy closed\n",
        );
    }
    let proxy_auth = req
        .headers()
        .get(header::PROXY_AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if !check_proxy_auth(proxy_auth, &cfg.token) {
        record_denied_with_reason(
            &stats,
            None,
            None,
            ProxyDenialReason::AuthRequired,
            &shutdown_rx,
        );
        return Response::builder()
            .status(StatusCode::PROXY_AUTHENTICATION_REQUIRED)
            .header(header::PROXY_AUTHENTICATE, "Basic realm=\"yunta\"")
            .body(empty_body())
            .unwrap_or_else(|_| text_response(StatusCode::PROXY_AUTHENTICATION_REQUIRED, ""));
    }

    let is_connect = req.method() == Method::CONNECT;
    let target = match extract_proxy_target(&req, is_connect) {
        Ok(t) => t,
        Err(msg) => {
            record_denied_with_reason(
                &stats,
                None,
                None,
                ProxyDenialReason::MalformedTarget,
                &shutdown_rx,
            );
            return text_response(StatusCode::BAD_REQUEST, msg);
        }
    };

    let normalized_host = normalize_host_for_match(&target.host);
    let is_denied = cfg
        .denied_hosts
        .iter()
        .any(|d| yunta_domain::policy::host_matches_deny_pattern(&normalized_host, d));
    if is_denied {
        record_denied_with_reason(
            &stats,
            Some(&normalized_host),
            Some(target.port),
            ProxyDenialReason::PolicyDeniedHost,
            &shutdown_rx,
        );
        return text_response(
            StatusCode::FORBIDDEN,
            "host denied by organization policy\n",
        );
    }

    let is_private_endpoint = cfg
        .private_endpoints
        .iter()
        .chain(cfg.external_non_loopback_private_endpoints.iter())
        .any(|(h, p)| *p == target.port && normalize_host_for_match(h) == normalized_host);
    let is_allowed_public_endpoint = cfg
        .allowed_public_endpoints
        .iter()
        .any(|(h, p)| *p == target.port && normalize_host_for_match(h) == normalized_host);
    let is_allowed = is_private_endpoint
        || is_allowed_public_endpoint
        || cfg
            .allowed_hosts
            .iter()
            .any(|a| normalize_host_for_match(a) == normalized_host);
    if !cfg.allow_open_public && !is_allowed {
        record_denied_with_reason(
            &stats,
            Some(&normalized_host),
            Some(target.port),
            ProxyDenialReason::HostNotAllowed,
            &shutdown_rx,
        );
        return text_response(StatusCode::FORBIDDEN, "host not in session allowlist\n");
    }

    let is_private_host = cfg
        .private_hosts
        .iter()
        .any(|p| normalize_host_for_match(p) == normalized_host);
    let allow_private = is_private_endpoint || is_private_host;
    if !validate_port_policy(
        is_connect,
        target.port,
        allow_private || is_allowed_public_endpoint,
    ) {
        record_denied_with_reason(
            &stats,
            Some(&normalized_host),
            Some(target.port),
            ProxyDenialReason::NonStandardPortForbidden,
            &shutdown_rx,
        );
        return text_response(
            StatusCode::FORBIDDEN,
            "port not permitted by proxy policy\n",
        );
    }

    // Pinned local/private destinations (such as the daemon's loopback model gateway) MUST
    // connect directly instead of chaining through an external corporate `upstream_proxy`,
    // which would both fail to reach host loopback and leak `Authorization` run tokens.
    if !allow_private {
        if let Some(ref upstream_raw) = cfg.upstream_proxy {
            if let Err((status, body, reason)) =
                validate_upstream_target_ssrf(&normalized_host, target.port, &cfg.denied_hosts)
                    .await
            {
                record_denied_with_reason(
                    &stats,
                    Some(&normalized_host),
                    Some(target.port),
                    reason,
                    &shutdown_rx,
                );
                return text_response(status, body);
            }
            return forward_via_upstream_proxy(
                req,
                upstream_raw,
                is_connect,
                &normalized_host,
                target.port,
                target.origin_uri,
                Arc::clone(&cfg),
                stats,
                conn_limit,
                conn_permit,
                shutdown_rx,
            )
            .await;
        }
    }

    let target_addrs = match resolve_targets(
        &normalized_host,
        target.port,
        allow_private,
        is_private_endpoint,
        is_private_host,
        &cfg,
    )
    .await
    {
        Ok(addrs) => addrs,
        Err((status, body, reason)) => {
            record_denied_with_reason(
                &stats,
                Some(&normalized_host),
                Some(target.port),
                reason,
                &shutdown_rx,
            );
            return text_response(status, body);
        }
    };

    let connect_timeout = cfg.effective_connect_timeout();
    let idle_timeout = cfg.effective_idle_timeout();
    let Ok(upstream) = connect_first_reachable(&target_addrs, connect_timeout).await else {
        record_proxy_failure(
            &stats,
            Some(&normalized_host),
            Some(target.port),
            ProxyDenialReason::UpstreamConnectFailed,
            &shutdown_rx,
        );
        return text_response(StatusCode::BAD_GATEWAY, "upstream connect failed\n");
    };

    if is_connect {
        let taken_permit = conn_permit.lock().ok().and_then(|mut g| g.take());
        let tunnel_permit = match taken_permit {
            Some(p) => p,
            None => match conn_limit.try_acquire_owned() {
                Ok(p) => p,
                Err(_) => {
                    record_denied_with_reason(
                        &stats,
                        Some(&normalized_host),
                        Some(target.port),
                        ProxyDenialReason::ConcurrencyLimit,
                        &shutdown_rx,
                    );
                    return text_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "proxy connection limit reached\n",
                    );
                }
            },
        };
        let stats_tunnel = Arc::clone(&stats);
        let host_tunnel = normalized_host;
        tokio::spawn(async move {
            let _permit = tunnel_permit;
            let upgraded = tokio::select! {
                res = hyper::upgrade::on(req) => match res {
                    Ok(u) => u,
                    Err(_) => return,
                },
                _ = wait_for_shutdown(&mut shutdown_rx) => return,
            };
            let client_io = TokioIo::new(upgraded);
            copy_bidirectional_counted(
                client_io,
                upstream,
                stats_tunnel,
                host_tunnel,
                idle_timeout,
                shutdown_rx,
            )
            .await;
        });
        return Response::builder()
            .status(StatusCode::OK)
            .body(empty_body())
            .unwrap_or_else(|_| text_response(StatusCode::OK, ""));
    }

    forward_plain_http(
        req,
        upstream,
        &normalized_host,
        target.port,
        target.origin_uri,
        connect_timeout,
        idle_timeout,
        stats,
        shutdown_rx,
    )
    .await
}

struct ProxyTarget {
    host: String,
    port: u16,
    origin_uri: Option<Uri>,
}

fn extract_proxy_target(
    req: &Request<Incoming>,
    is_connect: bool,
) -> Result<ProxyTarget, &'static str> {
    if is_connect {
        if req.uri().scheme().is_some() || req.uri().path_and_query().is_some() {
            return Err("CONNECT requires authority-form host:port target\n");
        }
        let auth = req
            .uri()
            .authority()
            .ok_or("CONNECT requires authority-form host:port target\n")?;
        if auth.as_str().contains('@') {
            return Err("credentials forbidden in CONNECT authority\n");
        }
        let port = auth
            .port_u16()
            .ok_or("CONNECT authority must specify explicit port\n")?;
        let host = auth
            .host()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        if host.is_empty() {
            return Err("empty CONNECT host\n");
        }
        return Ok(ProxyTarget {
            host,
            port,
            origin_uri: None,
        });
    }

    let raw_uri = req.uri().to_string();
    let parsed =
        Url::parse(&raw_uri).map_err(|_| "plain HTTP proxy requires absolute http:// URL\n")?;
    if parsed.scheme() != "http" {
        return Err("only http:// scheme is supported for plain proxy forwarding\n");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("credentials forbidden in proxy request URL\n");
    }
    let raw_host = parsed
        .host_str()
        .ok_or("missing host in proxy request URL\n")?;
    let host = raw_host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if host.is_empty() {
        return Err("empty host in proxy request URL\n");
    }
    let port = parsed.port().unwrap_or(DEFAULT_HTTP_PORT);
    let mut origin = parsed.path().to_string();
    if origin.is_empty() {
        origin.push('/');
    }
    if let Some(q) = parsed.query() {
        origin.push('?');
        origin.push_str(q);
    }
    let origin_uri = origin
        .parse::<Uri>()
        .map_err(|_| "invalid origin-form request URI\n")?;
    Ok(ProxyTarget {
        host,
        port,
        origin_uri: Some(origin_uri),
    })
}

#[allow(clippy::too_many_arguments)]
async fn forward_plain_http(
    req: Request<Incoming>,
    upstream: TcpStream,
    host: &str,
    port: u16,
    origin_uri: Option<Uri>,
    connect_timeout: Duration,
    idle_timeout: Duration,
    stats: Arc<Mutex<ProxyStats>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Response<ProxyBody> {
    let io = TokioIo::new(upstream);
    let Ok(Ok((mut sender, conn))) = tokio::time::timeout(
        connect_timeout,
        hyper::client::conn::http1::Builder::new()
            .preserve_header_case(true)
            .title_case_headers(true)
            .handshake(io),
    )
    .await
    else {
        record_proxy_failure(
            &stats,
            Some(host),
            Some(port),
            ProxyDenialReason::UpstreamConnectFailed,
            &shutdown_rx,
        );
        return text_response(StatusCode::BAD_GATEWAY, "upstream handshake failed\n");
    };
    let mut conn_shutdown = shutdown_rx.clone();
    tokio::spawn(async move {
        tokio::select! {
            // best-effort: drive upstream HTTP/1.1 connection until completion.
            _ = conn => {}
            _ = wait_for_shutdown(&mut conn_shutdown) => {}
        }
    });

    let (mut parts, body) = req.into_parts();
    if let Some(uri) = origin_uri {
        parts.uri = uri;
    }
    strip_hop_by_hop_headers(&mut parts.headers);
    // Overwrite `Host` with the validated authority from the request target to prevent
    // virtual-host smuggling (`GET http://allowed.example/` + `Host: internal.example`).
    let host_authority = if host.contains(':') {
        if port == DEFAULT_HTTP_PORT {
            format!("[{host}]")
        } else {
            format!("[{host}]:{port}")
        }
    } else if port == DEFAULT_HTTP_PORT {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };
    let Ok(host_header) = http::HeaderValue::from_str(&host_authority) else {
        return text_response(StatusCode::BAD_REQUEST, "invalid target host header\n");
    };
    parts.headers.insert(header::HOST, host_header);

    let counted_req_body = CountingBody::new(body, Arc::clone(&stats), host.to_string());
    let out_req = Request::from_parts(parts, counted_req_body);

    let upstream_resp = tokio::select! {
        res = tokio::time::timeout(idle_timeout, sender.send_request(out_req)) => match res {
            Ok(Ok(resp)) => resp,
            _ => {
                record_proxy_failure(
                    &stats,
                    Some(host),
                    Some(port),
                    ProxyDenialReason::UpstreamConnectFailed,
                    &shutdown_rx,
                );
                return text_response(StatusCode::BAD_GATEWAY, "upstream request failed\n");
            }
        },
        _ = wait_for_shutdown(&mut shutdown_rx) => {
            return text_response(StatusCode::BAD_GATEWAY, "session proxy closed\n");
        }
    };
    let (mut resp_parts, resp_body) = upstream_resp.into_parts();
    strip_hop_by_hop_headers(&mut resp_parts.headers);
    let counted_resp_body = CountingBody::new(resp_body, stats, host.to_string()).boxed();
    Response::from_parts(resp_parts, counted_resp_body)
}

/// Enforces private-IP and cloud-metadata SSRF protection before forwarding a non-private
/// target through an `upstream_proxy`. Rejects canonical and non-canonical WHATWG IP literals
/// (decimal, hex, octal, shorthand IPv4, IPv6), case-insensitive `localhost`/`.local`/metadata
/// hostnames, and any host that locally resolves to a non-global IP address.
///
/// Note: in split-horizon corporate networks where local DNS cannot resolve external hostnames
/// that the upstream corporate proxy resolves on the session's behalf, a local DNS lookup failure
/// does not block domain names (IP literals and reserved local/metadata names remain denied
/// unconditionally); operators running an `upstream_proxy` must enforce their own corporate egress
/// DNS/SSRF policy against DNS rebinding.
async fn validate_upstream_target_ssrf(
    normalized_host: &str,
    port: u16,
    denied_hosts: &BTreeSet<String>,
) -> Result<(), (StatusCode, &'static str, ProxyDenialReason)> {
    let stripped = normalized_host
        .trim_start_matches('[')
        .trim_end_matches(']');
    if let Ok(ip) = stripped.parse::<IpAddr>() {
        if is_forbidden_ip(ip) {
            return Err((
                StatusCode::FORBIDDEN,
                "private or metadata IP destination forbidden\n",
                ProxyDenialReason::PrivateOrLoopbackForbidden,
            ));
        }
        if is_ip_denied_by_hosts(ip, denied_hosts) {
            return Err((
                StatusCode::FORBIDDEN,
                "host denied by organization policy\n",
                ProxyDenialReason::PolicyDeniedHost,
            ));
        }
        return Ok(());
    }
    // Parse with WHATWG `url::Host` to normalize non-canonical IPv4/IPv6 literals
    // (for example `2852039166`, `0xa9fea9fe`, `127.1`, `0177.0.0.1`) and IDNA domain names
    // that raw `CONNECT` authorities pass without URL normalization; fail closed on invalid hosts.
    let domain = match url::Host::parse(normalized_host) {
        Ok(url::Host::Ipv4(v4)) => {
            let ip = IpAddr::V4(v4);
            if is_forbidden_ip(ip) {
                return Err((
                    StatusCode::FORBIDDEN,
                    "private or metadata IP destination forbidden\n",
                    ProxyDenialReason::PrivateOrLoopbackForbidden,
                ));
            }
            if is_ip_denied_by_hosts(ip, denied_hosts) {
                return Err((
                    StatusCode::FORBIDDEN,
                    "host denied by organization policy\n",
                    ProxyDenialReason::PolicyDeniedHost,
                ));
            }
            return Ok(());
        }
        Ok(url::Host::Ipv6(v6)) => {
            let ip = IpAddr::V6(v6);
            if is_forbidden_ip(ip) {
                return Err((
                    StatusCode::FORBIDDEN,
                    "private or metadata IP destination forbidden\n",
                    ProxyDenialReason::PrivateOrLoopbackForbidden,
                ));
            }
            if is_ip_denied_by_hosts(ip, denied_hosts) {
                return Err((
                    StatusCode::FORBIDDEN,
                    "host denied by organization policy\n",
                    ProxyDenialReason::PolicyDeniedHost,
                ));
            }
            return Ok(());
        }
        Ok(url::Host::Domain(domain)) => domain,
        Err(_) => {
            return Err((
                StatusCode::FORBIDDEN,
                "invalid target host destination forbidden\n",
                ProxyDenialReason::MalformedTarget,
            ));
        }
    };
    let lower = domain.trim_end_matches('.').to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower == "metadata.google.internal"
        || lower.ends_with(".metadata.google.internal")
        || lower == "metadata.goog"
        || lower.ends_with(".metadata.goog")
    {
        return Err((
            StatusCode::FORBIDDEN,
            "private or metadata hostname destination forbidden\n",
            ProxyDenialReason::PrivateOrLoopbackForbidden,
        ));
    }
    if let Ok(addrs) = tokio::net::lookup_host((lower.as_str(), port)).await {
        for addr in addrs {
            if is_forbidden_ip(addr.ip()) {
                return Err((
                    StatusCode::FORBIDDEN,
                    "resolved private or metadata IP destination forbidden\n",
                    ProxyDenialReason::PrivateOrLoopbackForbidden,
                ));
            }
            if is_ip_denied_by_hosts(addr.ip(), denied_hosts) {
                return Err((
                    StatusCode::FORBIDDEN,
                    "resolved IP denied by organization policy\n",
                    ProxyDenialReason::PolicyDeniedHost,
                ));
            }
        }
    }
    Ok(())
}

/// Maximum response header bytes read from an upstream HTTP proxy `CONNECT` handshake (`16 KiB`).
const MAX_UPSTREAM_CONNECT_HDR_BYTES: usize = 16 * 1024;

/// The organization's upstream HTTP proxy, parsed from `network.upstream_proxy`: where Yunta's
/// traffic to a public host leaves the machine, and the credential it presents there.
/// Not the session's egress proxy, which chains to this one.
#[derive(Clone, PartialEq, Eq)]
pub struct UpstreamProxy {
    host: String,
    port: u16,
    /// The `Proxy-Authorization` value built from the URL's user and password.
    authorization: Option<String>,
}

impl std::fmt::Debug for UpstreamProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamProxy")
            .field("host", &self.host)
            .field("port", &self.port)
            .field(
                "authorization",
                &self.authorization.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Why the upstream proxy opened no tunnel to a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamFailure {
    /// `network.upstream_proxy` is not a URL.
    InvalidUrl,
    /// The URL's scheme is not `http`.
    NotHttp,
    /// The URL names no host.
    MissingHost,
    /// The proxy's host did not resolve.
    Dns,
    /// No address of the proxy accepted a connection.
    Connect,
    /// The `CONNECT` request could not be written.
    Write,
    /// The proxy did not answer the `CONNECT` request in time.
    TimedOut,
    /// The proxy closed the connection before answering.
    Closed,
    /// The proxy's answer exceeded `MAX_UPSTREAM_CONNECT_HDR_BYTES`.
    HeaderTooLarge,
    /// The proxy asked for a credential it was not given or refused the one it was.
    AuthenticationRequired,
    /// The proxy answered the `CONNECT` request with a status other than success.
    Refused,
}

impl UpstreamFailure {
    /// The denial the session's proxy records: a fault of the upstream proxy's configuration or
    /// credential, or a host it could not reach.
    fn denial_reason(self) -> ProxyDenialReason {
        match self {
            Self::TimedOut | Self::Closed | Self::Refused => {
                ProxyDenialReason::UpstreamConnectFailed
            }
            Self::InvalidUrl
            | Self::NotHttp
            | Self::MissingHost
            | Self::Dns
            | Self::Connect
            | Self::Write
            | Self::HeaderTooLarge
            | Self::AuthenticationRequired => ProxyDenialReason::UpstreamProxyError,
        }
    }

    /// The body of the `502` the session's proxy answers the CLI with, which is also what the
    /// probe shows of a tunnel the upstream proxy did not open.
    pub const fn response_body(self) -> &'static str {
        match self {
            Self::InvalidUrl => "invalid upstream_proxy URL\n",
            Self::NotHttp => "upstream_proxy must use http:// scheme\n",
            Self::MissingHost => "upstream_proxy missing host\n",
            Self::Dns => "upstream proxy DNS failed\n",
            Self::Connect => "upstream proxy connect failed\n",
            Self::Write => "upstream CONNECT write failed\n",
            Self::TimedOut => "upstream CONNECT response timed out\n",
            Self::Closed => "upstream CONNECT closed before response\n",
            Self::HeaderTooLarge => "upstream CONNECT response header too large\n",
            Self::AuthenticationRequired | Self::Refused => "upstream CONNECT rejected\n",
        }
    }
}

impl UpstreamProxy {
    /// The upstream proxy `raw` names: an `http://` URL with a host, and an optional user and
    /// password sent as `Basic` proxy authorization.
    pub fn parse(raw: &str) -> Result<Self, UpstreamFailure> {
        let parsed = Url::parse(raw.trim()).map_err(|_| UpstreamFailure::InvalidUrl)?;
        if parsed.scheme() != "http" {
            return Err(UpstreamFailure::NotHttp);
        }
        let host = parsed.host_str().ok_or(UpstreamFailure::MissingHost)?;
        let authorization =
            (!parsed.username().is_empty() || parsed.password().is_some()).then(|| {
                let creds = format!("{}:{}", parsed.username(), parsed.password().unwrap_or(""));
                format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(creds)
                )
            });
        Ok(Self {
            host: host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_string(),
            port: parsed.port_or_known_default().unwrap_or(DEFAULT_HTTP_PORT),
            authorization,
        })
    }

    /// A connection to the proxy itself, through the first of its addresses that accepts one
    /// within `timeout`.
    async fn connect(&self, timeout: Duration) -> Result<TcpStream, UpstreamFailure> {
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((self.host.as_str(), self.port))
            .await
            .map_err(|_| UpstreamFailure::Dns)?
            .collect();
        connect_first_reachable(&addrs, timeout)
            .await
            .map_err(|_| UpstreamFailure::Connect)
    }

    /// A tunnel through the proxy to `host:port`: the proxy accepted a `CONNECT` and every byte
    /// written after it reaches the host. Each step waits at most `timeout`.
    pub async fn tunnel(
        &self,
        host: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<TcpStream, UpstreamFailure> {
        let mut upstream = self.connect(timeout).await?;
        let authority = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        let mut connect_req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
        if let Some(auth) = &self.authorization {
            connect_req.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
        }
        connect_req.push_str("\r\n");
        if tokio::time::timeout(timeout, upstream.write_all(connect_req.as_bytes()))
            .await
            .map_or(true, |r| r.is_err())
        {
            return Err(UpstreamFailure::Write);
        }
        let mut hdr_buf = Vec::new();
        let mut byte = [0u8; 1];
        let hdr_deadline = Instant::now() + timeout;
        loop {
            let remaining = hdr_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(UpstreamFailure::TimedOut);
            }
            match tokio::time::timeout(remaining, upstream.read(&mut byte)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return Err(UpstreamFailure::Closed),
                Ok(Ok(_)) => {
                    hdr_buf.push(byte[0]);
                    if hdr_buf.ends_with(b"\r\n\r\n") {
                        break;
                    }
                    if hdr_buf.len() >= MAX_UPSTREAM_CONNECT_HDR_BYTES {
                        return Err(UpstreamFailure::HeaderTooLarge);
                    }
                }
            }
        }
        let first_line = String::from_utf8_lossy(&hdr_buf)
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        match first_line.split_whitespace().nth(1).unwrap_or("") {
            status if status.starts_with('2') => Ok(upstream),
            "407" => Err(UpstreamFailure::AuthenticationRequired),
            _ => Err(UpstreamFailure::Refused),
        }
    }
}

/// Records `failure` against `target_host:target_port` and answers the CLI with a `502`.
fn upstream_failure_response(
    stats: &Arc<Mutex<ProxyStats>>,
    target_host: &str,
    target_port: u16,
    failure: UpstreamFailure,
    shutdown_rx: &watch::Receiver<bool>,
) -> Response<ProxyBody> {
    record_proxy_failure(
        stats,
        Some(target_host),
        Some(target_port),
        failure.denial_reason(),
        shutdown_rx,
    );
    text_response(StatusCode::BAD_GATEWAY, failure.response_body())
}

#[allow(clippy::too_many_arguments)]
async fn forward_via_upstream_proxy(
    req: Request<Incoming>,
    upstream_raw: &str,
    is_connect: bool,
    target_host: &str,
    target_port: u16,
    origin_uri: Option<Uri>,
    cfg: Arc<ProxyConfig>,
    stats: Arc<Mutex<ProxyStats>>,
    conn_limit: Arc<Semaphore>,
    conn_permit: Arc<Mutex<Option<OwnedSemaphorePermit>>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Response<ProxyBody> {
    let connect_timeout = cfg.effective_connect_timeout();
    let idle_timeout = cfg.effective_idle_timeout();

    let upstream_proxy = match UpstreamProxy::parse(upstream_raw) {
        Ok(proxy) => proxy,
        Err(failure) => {
            return upstream_failure_response(
                &stats,
                target_host,
                target_port,
                failure,
                &shutdown_rx,
            )
        }
    };

    if is_connect {
        let upstream = match upstream_proxy
            .tunnel(target_host, target_port, connect_timeout)
            .await
        {
            Ok(upstream) => upstream,
            Err(failure) => {
                return upstream_failure_response(
                    &stats,
                    target_host,
                    target_port,
                    failure,
                    &shutdown_rx,
                )
            }
        };

        let taken_permit = conn_permit.lock().ok().and_then(|mut g| g.take());
        let tunnel_permit = match taken_permit {
            Some(p) => p,
            None => match conn_limit.try_acquire_owned() {
                Ok(p) => p,
                Err(_) => {
                    record_denied_with_reason(
                        &stats,
                        Some(target_host),
                        Some(target_port),
                        ProxyDenialReason::ConcurrencyLimit,
                        &shutdown_rx,
                    );
                    return text_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "proxy connection limit reached\n",
                    );
                }
            },
        };
        let stats_tunnel = Arc::clone(&stats);
        let host_tunnel = target_host.to_string();
        tokio::spawn(async move {
            let _permit = tunnel_permit;
            let upgraded = tokio::select! {
                res = hyper::upgrade::on(req) => match res {
                    Ok(u) => u,
                    Err(_) => return,
                },
                _ = wait_for_shutdown(&mut shutdown_rx) => return,
            };
            let client_io = TokioIo::new(upgraded);
            copy_bidirectional_counted(
                client_io,
                upstream,
                stats_tunnel,
                host_tunnel,
                idle_timeout,
                shutdown_rx,
            )
            .await;
        });
        return Response::builder()
            .status(StatusCode::OK)
            .body(empty_body())
            .unwrap_or_else(|_| text_response(StatusCode::OK, ""));
    }

    // Plain HTTP request chained through upstream HTTP proxy using absolute-form URI.
    let upstream = match upstream_proxy.connect(connect_timeout).await {
        Ok(upstream) => upstream,
        Err(failure) => {
            return upstream_failure_response(
                &stats,
                target_host,
                target_port,
                failure,
                &shutdown_rx,
            )
        }
    };
    let io = TokioIo::new(upstream);
    let Ok(Ok((mut sender, conn))) = tokio::time::timeout(
        connect_timeout,
        hyper::client::conn::http1::Builder::new()
            .preserve_header_case(true)
            .title_case_headers(true)
            .handshake(io),
    )
    .await
    else {
        record_proxy_failure(
            &stats,
            Some(target_host),
            Some(target_port),
            ProxyDenialReason::UpstreamProxyError,
            &shutdown_rx,
        );
        return text_response(StatusCode::BAD_GATEWAY, "upstream proxy handshake failed\n");
    };
    let mut conn_shutdown = shutdown_rx.clone();
    tokio::spawn(async move {
        tokio::select! {
            // best-effort: drive chained upstream HTTP/1.1 connection until completion.
            _ = conn => {}
            _ = wait_for_shutdown(&mut conn_shutdown) => {}
        }
    });

    let (mut parts, body) = req.into_parts();
    let path_and_query = origin_uri
        .as_ref()
        .and_then(|u| u.path_and_query())
        .map_or("/", |pq| pq.as_str());
    let host_authority = if target_host.contains(':') {
        if target_port == DEFAULT_HTTP_PORT {
            format!("[{target_host}]")
        } else {
            format!("[{target_host}]:{target_port}")
        }
    } else if target_port == DEFAULT_HTTP_PORT {
        target_host.to_string()
    } else {
        format!("{target_host}:{target_port}")
    };
    let abs_uri = format!("http://{host_authority}{path_and_query}");
    let Ok(parsed_uri) = abs_uri.parse::<Uri>() else {
        return text_response(StatusCode::BAD_REQUEST, "invalid chained request URI\n");
    };
    parts.uri = parsed_uri;
    strip_hop_by_hop_headers(&mut parts.headers);
    if let Ok(host_hdr) = http::HeaderValue::from_str(&host_authority) {
        parts.headers.insert(header::HOST, host_hdr);
    }
    if let Some(auth) = &upstream_proxy.authorization {
        if let Ok(auth_hdr) = http::HeaderValue::from_str(auth) {
            parts.headers.insert(header::PROXY_AUTHORIZATION, auth_hdr);
        }
    }

    let counted_req_body = CountingBody::new(body, Arc::clone(&stats), target_host.to_string());
    let out_req = Request::from_parts(parts, counted_req_body);
    let upstream_resp = tokio::select! {
        res = tokio::time::timeout(idle_timeout, sender.send_request(out_req)) => match res {
            Ok(Ok(resp)) => resp,
            _ => {
                record_proxy_failure(
                    &stats,
                    Some(target_host),
                    Some(target_port),
                    ProxyDenialReason::UpstreamConnectFailed,
                    &shutdown_rx,
                );
                return text_response(StatusCode::BAD_GATEWAY, "upstream proxy request failed\n");
            }
        },
        _ = wait_for_shutdown(&mut shutdown_rx) => {
            return text_response(StatusCode::BAD_GATEWAY, "session proxy closed\n");
        }
    };
    if upstream_resp.status() == StatusCode::PROXY_AUTHENTICATION_REQUIRED {
        record_proxy_failure(
            &stats,
            Some(target_host),
            Some(target_port),
            ProxyDenialReason::UpstreamProxyError,
            &shutdown_rx,
        );
    }
    let (mut resp_parts, resp_body) = upstream_resp.into_parts();
    strip_hop_by_hop_headers(&mut resp_parts.headers);
    let counted_resp_body = CountingBody::new(resp_body, stats, target_host.to_string()).boxed();
    Response::from_parts(resp_parts, counted_resp_body)
}

fn strip_hop_by_hop_headers(headers: &mut http::HeaderMap) {
    let connection_tokens: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .filter_map(|tok| HeaderName::from_bytes(tok.trim().as_bytes()).ok())
        .filter(|name| *name != header::HOST && *name != header::CONTENT_LENGTH)
        .collect();
    for name in connection_tokens {
        headers.remove(name);
    }
    headers.remove(header::CONNECTION);
    for name in HOP_BY_HOP_HEADERS {
        headers.remove(*name);
    }
}

/// Streaming `hyper::body::Body` wrapper counting transferred bytes per contacted host
/// without buffering entire payloads in memory.
struct CountingBody<B> {
    inner: B,
    stats: Arc<Mutex<ProxyStats>>,
    host: String,
}

impl<B> CountingBody<B> {
    fn new(inner: B, stats: Arc<Mutex<ProxyStats>>, host: String) -> Self {
        Self { inner, stats, host }
    }
}

impl<B> Body for CountingBody<B>
where
    B: Body<Data = Bytes, Error = hyper::Error> + Unpin,
{
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let poll = Pin::new(&mut self.inner).poll_frame(cx);
        if let Poll::Ready(Some(Ok(ref frame))) = poll {
            if let Some(data) = frame.data_ref() {
                if let Ok(len) = u64::try_from(data.len()) {
                    record_bytes(&self.stats, &self.host, len);
                }
            }
        }
        poll
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

/// Copies bytes bidirectionally between a `CONNECT` client and upstream socket, recording
/// transferred bytes atomically per chunk (so shutdown or drop never loses accounting) and
/// closing cleanly if both directions stay silent beyond `idle_timeout`.
async fn copy_bidirectional_counted<A, B>(
    client: A,
    upstream: B,
    stats: Arc<Mutex<ProxyStats>>,
    host: String,
    idle_timeout: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (mut c_read, mut c_write) = tokio::io::split(client);
    let (mut u_read, mut u_write) = tokio::io::split(upstream);
    let started = Instant::now();
    let last_activity_ms = Arc::new(AtomicU64::new(0));
    let touch = |tracker: &AtomicU64| {
        let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        tracker.store(elapsed, Ordering::Relaxed);
    };

    let stats_c2u = Arc::clone(&stats);
    let host_c2u = host.clone();
    let act_c2u = Arc::clone(&last_activity_ms);
    let c2u = async move {
        let mut buf = vec![0u8; TUNNEL_COPY_BUF_BYTES];
        loop {
            match c_read.read(&mut buf).await {
                Ok(0) => {
                    // best-effort: propagate client half-close to upstream.
                    let _ = u_write.shutdown().await;
                    break;
                }
                Ok(n) => {
                    let Some(slice) = buf.get(..n) else {
                        break;
                    };
                    if u_write.write_all(slice).await.is_err() {
                        break;
                    }
                    touch(&act_c2u);
                    if let Ok(len) = u64::try_from(n) {
                        record_bytes(&stats_c2u, &host_c2u, len);
                    }
                }
                Err(_) => break,
            }
        }
    };

    let stats_u2c = Arc::clone(&stats);
    let host_u2c = host;
    let act_u2c = Arc::clone(&last_activity_ms);
    let u2c = async move {
        let mut buf = vec![0u8; TUNNEL_COPY_BUF_BYTES];
        loop {
            match u_read.read(&mut buf).await {
                Ok(0) => {
                    // best-effort: propagate upstream half-close to client.
                    let _ = c_write.shutdown().await;
                    break;
                }
                Ok(n) => {
                    let Some(slice) = buf.get(..n) else {
                        break;
                    };
                    if c_write.write_all(slice).await.is_err() {
                        break;
                    }
                    touch(&act_u2c);
                    if let Ok(len) = u64::try_from(n) {
                        record_bytes(&stats_u2c, &host_u2c, len);
                    }
                }
                Err(_) => break,
            }
        }
    };

    let idle_ms = u64::try_from(idle_timeout.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    let act_idle = Arc::clone(&last_activity_ms);
    let idle_watch = async move {
        loop {
            let now_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let last_ms = act_idle.load(Ordering::Relaxed);
            let silent_ms = now_ms.saturating_sub(last_ms);
            if silent_ms >= idle_ms {
                break;
            }
            let wait_ms = idle_ms.saturating_sub(silent_ms).max(1);
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        }
    };

    tokio::select! {
        _ = async { tokio::join!(c2u, u2c) } => {}
        _ = idle_watch => {}
        _ = wait_for_shutdown(&mut shutdown_rx) => {}
    }
}

fn validate_resolved_addr(
    normalized_host: &str,
    port: u16,
    addr: SocketAddr,
    allow_private: bool,
    is_private_endpoint: bool,
    is_private_host: bool,
    cfg: &ProxyConfig,
) -> Result<(), (StatusCode, &'static str, ProxyDenialReason)> {
    let ip = addr.ip();
    if is_unconditionally_forbidden_ip(ip) {
        return Err((
            StatusCode::FORBIDDEN,
            "metadata or unspecified IP destination blocked\n",
            ProxyDenialReason::PrivateOrLoopbackForbidden,
        ));
    }
    if !allow_private && is_forbidden_ip(ip) {
        return Err((
            StatusCode::FORBIDDEN,
            "private IP destination blocked\n",
            ProxyDenialReason::PrivateOrLoopbackForbidden,
        ));
    }
    let is_loopback = is_any_loopback_ip(ip);
    if is_loopback
        && (cfg.denied_loopback_ports.contains(&port)
            || cfg.denied_loopback_ports.contains(&addr.port()))
    {
        return Err((
            StatusCode::FORBIDDEN,
            "loopback port denied by confinement policy\n",
            ProxyDenialReason::DeniedLoopbackPort,
        ));
    }
    let is_external_non_loopback_private = cfg
        .external_non_loopback_private_endpoints
        .iter()
        .any(|(h, p)| *p == port && normalize_host_for_match(h) == normalized_host);
    if is_external_non_loopback_private && is_loopback {
        return Err((
            StatusCode::FORBIDDEN,
            "external private gateway cannot resolve to loopback\n",
            ProxyDenialReason::PrivateOrLoopbackForbidden,
        ));
    }
    if is_private_endpoint
        && !is_private_host
        && is_canonical_loopback_host(normalized_host)
        && !is_loopback
    {
        return Err((
            StatusCode::FORBIDDEN,
            "loopback gateway host must resolve to loopback\n",
            ProxyDenialReason::PrivateOrLoopbackForbidden,
        ));
    }
    if is_ip_denied_by_hosts(ip, &cfg.denied_hosts) {
        return Err((
            StatusCode::FORBIDDEN,
            "resolved IP denied by organization policy\n",
            ProxyDenialReason::PolicyDeniedHost,
        ));
    }
    Ok(())
}

async fn resolve_targets(
    normalized_host: &str,
    port: u16,
    allow_private: bool,
    is_private_endpoint: bool,
    is_private_host: bool,
    cfg: &ProxyConfig,
) -> Result<Vec<SocketAddr>, (StatusCode, &'static str, ProxyDenialReason)> {
    if let Some(override_addrs) = cfg.host_override_addrs.get(normalized_host) {
        if override_addrs.is_empty() {
            return Err((
                StatusCode::BAD_GATEWAY,
                "no DNS addresses\n",
                ProxyDenialReason::DnsResolutionFailed,
            ));
        }
        for &addr in override_addrs {
            validate_resolved_addr(
                normalized_host,
                port,
                addr,
                allow_private,
                is_private_endpoint,
                is_private_host,
                cfg,
            )?;
        }
        return Ok(override_addrs.clone());
    }
    if let Some(&override_addr) = cfg.host_overrides.get(normalized_host) {
        validate_resolved_addr(
            normalized_host,
            port,
            override_addr,
            allow_private,
            is_private_endpoint,
            is_private_host,
            cfg,
        )?;
        return Ok(vec![override_addr]);
    }
    let addrs = tokio::net::lookup_host((normalized_host, port))
        .await
        .map_err(|_| {
            (
                StatusCode::BAD_GATEWAY,
                "DNS lookup failed\n",
                ProxyDenialReason::DnsResolutionFailed,
            )
        })?;
    let mut validated = Vec::new();
    for addr in addrs {
        validate_resolved_addr(
            normalized_host,
            port,
            addr,
            allow_private,
            is_private_endpoint,
            is_private_host,
            cfg,
        )?;
        if !validated.contains(&addr) {
            validated.push(addr);
        }
    }
    if validated.is_empty() {
        return Err((
            StatusCode::BAD_GATEWAY,
            "no DNS addresses\n",
            ProxyDenialReason::DnsResolutionFailed,
        ));
    }
    Ok(validated)
}

/// Attempts each resolved address in order (enabling IPv6 -> IPv4 fallback when an earlier
/// address family is unreachable) within the overall `connect_timeout` budget.
pub(crate) async fn connect_first_reachable(
    addrs: &[SocketAddr],
    connect_timeout: Duration,
) -> Result<TcpStream, std::io::Error> {
    if addrs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "no target addresses",
        ));
    }
    let overall_deadline = Instant::now() + connect_timeout;
    let mut last_err =
        std::io::Error::new(std::io::ErrorKind::TimedOut, "upstream connect timed out");
    let count = u32::try_from(addrs.len()).unwrap_or(1).max(1);
    for (idx, addr) in addrs.iter().enumerate() {
        let remaining = overall_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        // Leave headroom for fallback addresses if multiple candidates exist.
        let attempts_left = count.saturating_sub(u32::try_from(idx).unwrap_or(0)).max(1);
        let per_attempt = remaining
            .checked_div(attempts_left)
            .unwrap_or(remaining)
            .max(Duration::from_millis(50))
            .min(remaining);
        match tokio::time::timeout(per_attempt, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(err)) => last_err = err,
            Err(_) => {
                last_err =
                    std::io::Error::new(std::io::ErrorKind::TimedOut, "upstream connect timed out");
            }
        }
    }
    Err(last_err)
}

fn empty_body() -> ProxyBody {
    Full::new(Bytes::new())
        .map_err(|never| match never {})
        .boxed()
}

fn text_response(status: StatusCode, body: &'static str) -> Response<ProxyBody> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(
            Full::new(Bytes::from_static(body.as_bytes()))
                .map_err(|never| match never {})
                .boxed(),
        )
        .unwrap_or_else(|_| Response::new(empty_body()))
}

fn record_denied(stats: &Arc<Mutex<ProxyStats>>) {
    if let Ok(mut g) = stats.lock() {
        g.denied_requests = g.denied_requests.saturating_add(1);
    }
}

fn push_denied_target_locked(
    g: &mut ProxyStats,
    host: Option<&str>,
    port: Option<u16>,
    reason: ProxyDenialReason,
) {
    let entry = ProxyDenial {
        host: host.map(str::to_string),
        port,
        reason,
    };
    if g.denied_targets.contains(&entry) {
        return;
    }
    if g.denied_targets.len() >= MAX_RECORDED_PROXY_DENIALS {
        g.denied_targets.remove(0);
    }
    g.denied_targets.push(entry);
}

fn record_denied_with_reason(
    stats: &Arc<Mutex<ProxyStats>>,
    host: Option<&str>,
    port: Option<u16>,
    reason: ProxyDenialReason,
    shutdown_rx: &watch::Receiver<bool>,
) {
    let shutting_down = *shutdown_rx.borrow();
    if let Ok(mut g) = stats.lock() {
        g.denied_requests = g.denied_requests.saturating_add(1);
        if !shutting_down {
            push_denied_target_locked(&mut g, host, port, reason);
        }
    }
}

fn record_proxy_failure(
    stats: &Arc<Mutex<ProxyStats>>,
    host: Option<&str>,
    port: Option<u16>,
    reason: ProxyDenialReason,
    shutdown_rx: &watch::Receiver<bool>,
) {
    if *shutdown_rx.borrow() {
        return;
    }
    if let Ok(mut g) = stats.lock() {
        push_denied_target_locked(&mut g, host, port, reason);
    }
}

fn record_bytes(stats: &Arc<Mutex<ProxyStats>>, host: &str, bytes: u64) {
    if bytes == 0 {
        return;
    }
    if let Ok(mut guard) = stats.lock() {
        if let Some(entry) = guard.bytes_by_host.get_mut(host) {
            *entry = entry.saturating_add(bytes);
        } else if guard.bytes_by_host.len() < MAX_TRACKED_PROXY_HOSTS {
            guard.bytes_by_host.insert(host.to_string(), bytes);
        } else {
            let overflow = guard
                .bytes_by_host
                .entry(PROXY_OVERFLOW_HOST_BUCKET.to_string())
                .or_insert(0);
            *overflow = overflow.saturating_add(bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn private_and_non_global_ipv4_and_ipv6_ranges_are_blocked() {
        for forbidden in [
            "0.0.0.1",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.168.1.1",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:169.254.169.254",
            "::ffff:127.0.0.1",
            "64:ff9b::169.254.169.254",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
        ] {
            let ip: IpAddr = forbidden.parse().unwrap();
            assert!(is_forbidden_ip(ip), "expected {forbidden} to be blocked");
        }
        for public in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "2606:4700:4700::1111",
        ] {
            let ip: IpAddr = public.parse().unwrap();
            assert!(!is_forbidden_ip(ip), "expected {public} to be allowed");
        }
    }

    #[test]
    fn proxy_passwords_are_independent_and_url_safe() {
        let token = random_proxy_token().unwrap();
        assert_ne!(token, random_proxy_token().unwrap());
        assert_eq!(
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(token.strip_prefix("px-").unwrap())
                .unwrap()
                .len(),
            16
        );
    }

    #[test]
    fn proxy_auth_verifies_basic_and_bearer_tokens_in_constant_time() {
        let basic = format!("Basic {}", basic_proxy_credential("secret-tok"));
        assert!(check_proxy_auth(Some(&basic), "secret-tok"));
        assert!(check_proxy_auth(Some("Bearer secret-tok"), "secret-tok"));
        assert!(!check_proxy_auth(Some(&basic), "wrong-tok"));
        assert!(!check_proxy_auth(Some("Bearer wrong"), "secret-tok"));
        assert!(!check_proxy_auth(Some("Bearer "), ""));
        assert!(!check_proxy_auth(None, "secret-tok"));
    }

    #[tokio::test]
    async fn plain_http_keep_alive_reauthenticates_and_enforces_host_policy_every_request() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = upstream.accept().await {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
            }
        });

        let mut allowed_hosts = BTreeSet::new();
        allowed_hosts.insert("allowed.example".to_string());
        let mut private_hosts = BTreeSet::new();
        private_hosts.insert("allowed.example".to_string());
        let mut host_overrides = BTreeMap::new();
        host_overrides.insert("allowed.example".to_string(), up_addr);
        host_overrides.insert("evil.example".to_string(), up_addr);

        let proxy = EgressProxy::bind_tcp(ProxyConfig {
            token: "tok-ka".to_string(),
            allowed_hosts,
            denied_hosts: BTreeSet::new(),
            allow_open_public: false,
            private_hosts,
            private_endpoints: BTreeSet::new(),
            host_overrides,
            upstream_proxy: None,
            ..ProxyConfig::default()
        })
        .await
        .unwrap();
        let ProxyEndpoint::LoopbackTcp { port, .. } = proxy.endpoint() else {
            panic!("expected loopback tcp");
        };
        let auth = base64::engine::general_purpose::STANDARD.encode("yunta:tok-ka");

        let mut conn = TcpStream::connect(("127.0.0.1", *port)).await.unwrap();
        // Request 1: valid auth & allowed host on a persistent keep-alive connection -> 200 OK.
        let req1 = format!(
            "GET http://allowed.example/first HTTP/1.1\r\nHost: allowed.example\r\nProxy-Authorization: Basic {auth}\r\n\r\n"
        );
        conn.write_all(req1.as_bytes()).await.unwrap();
        let mut buf = [0u8; 512];
        let n1 = conn.read(&mut buf).await.unwrap();
        let resp1 = std::str::from_utf8(&buf[..n1]).unwrap();
        assert!(resp1.starts_with("HTTP/1.1 200"), "req1 failed: {resp1}");

        // Request 2 on the SAME keep-alive socket WITHOUT Proxy-Authorization -> MUST be 407!
        let req2 = "GET http://allowed.example/second HTTP/1.1\r\nHost: allowed.example\r\n\r\n";
        conn.write_all(req2.as_bytes()).await.unwrap();
        let n2 = conn.read(&mut buf).await.unwrap();
        let resp2 = std::str::from_utf8(&buf[..n2]).unwrap();
        assert!(
            resp2.starts_with("HTTP/1.1 407"),
            "keep-alive unauthenticated request must be 407, got: {resp2}"
        );

        // Request 3 on the SAME keep-alive socket WITH valid auth to an unlisted host -> MUST be 403!
        let req3 = format!(
            "GET http://evil.example/steal HTTP/1.1\r\nHost: evil.example\r\nProxy-Authorization: Basic {auth}\r\nConnection: close\r\n\r\n"
        );
        conn.write_all(req3.as_bytes()).await.unwrap();
        let n3 = conn.read(&mut buf).await.unwrap();
        let resp3 = std::str::from_utf8(&buf[..n3]).unwrap();
        assert!(
            resp3.starts_with("HTTP/1.1 403"),
            "keep-alive disallowed host must be 403, got: {resp3}"
        );

        let stats = proxy.close().await;
        assert_eq!(stats.denied_requests, 2);
        assert!(
            stats
                .bytes_by_host
                .get("allowed.example")
                .copied()
                .unwrap_or(0)
                >= 2
        );
    }

    #[tokio::test]
    async fn plain_http_rewrites_smuggled_host_header_and_close_cuts_keep_alive_and_connect() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = upstream.local_addr().unwrap();
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel::<String>();
        let (tunnel_ready_tx, tunnel_ready_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            // 1. Plain HTTP connection: record the exact request headers received upstream.
            if let Ok((mut s, _)) = upstream.accept().await {
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let _ = seen_tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
            }
            // 2. CONNECT tunnel upstream: echo bytes until proxy closes the tunnel.
            if let Ok((mut s, _)) = upstream.accept().await {
                let _ = tunnel_ready_tx.send(());
                let mut buf = [0u8; 64];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if s.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        });

        let mut allowed_hosts = BTreeSet::new();
        allowed_hosts.insert("allowed.example".to_string());
        let mut private_hosts = BTreeSet::new();
        private_hosts.insert("allowed.example".to_string());
        let mut host_overrides = BTreeMap::new();
        host_overrides.insert("allowed.example".to_string(), up_addr);

        let proxy = EgressProxy::bind_tcp(ProxyConfig {
            token: "tok-sec".to_string(),
            allowed_hosts,
            denied_hosts: BTreeSet::new(),
            allow_open_public: false,
            private_hosts,
            private_endpoints: BTreeSet::new(),
            host_overrides,
            upstream_proxy: None,
            ..ProxyConfig::default()
        })
        .await
        .unwrap();
        let ProxyEndpoint::LoopbackTcp { port, .. } = proxy.endpoint() else {
            panic!("expected loopback tcp");
        };
        let auth = base64::engine::general_purpose::STANDARD.encode("yunta:tok-sec");

        // 1. Plain HTTP request with smuggled `Host: evil-internal.example` and `Connection: host`.
        let mut ka_conn = TcpStream::connect(("127.0.0.1", *port)).await.unwrap();
        let smuggled = format!(
            "GET http://allowed.example/path HTTP/1.1\r\nHost: evil-internal.example\r\nConnection: host\r\nProxy-Authorization: BASIC {auth}\r\n\r\n"
        );
        ka_conn.write_all(smuggled.as_bytes()).await.unwrap();
        let mut buf = [0u8; 512];
        let n = ka_conn.read(&mut buf).await.unwrap();
        assert!(std::str::from_utf8(&buf[..n])
            .unwrap()
            .starts_with("HTTP/1.1 200"));
        let upstream_req = seen_rx.await.unwrap();
        let lower_req = upstream_req.to_ascii_lowercase();
        assert!(
            lower_req.contains("host: allowed.example\r\n"),
            "upstream must receive canonical validated Host header, got: {upstream_req}"
        );
        assert!(
            !lower_req.contains("evil-internal.example"),
            "smuggled Host must never reach upstream: {upstream_req}"
        );
        assert!(
            !lower_req.contains("proxy-authorization"),
            "Proxy-Authorization must be stripped before upstream: {upstream_req}"
        );

        // 2. Open CONNECT tunnel on explicit port 80 for a `private: true` host.
        let mut tun_conn = TcpStream::connect(("127.0.0.1", *port)).await.unwrap();
        let connect_req = "CONNECT allowed.example:80 HTTP/1.1\r\nHost: allowed.example:80\r\nProxy-Authorization: Bearer tok-sec\r\n\r\n";
        tun_conn.write_all(connect_req.as_bytes()).await.unwrap();
        let tn = tun_conn.read(&mut buf).await.unwrap();
        let tun_resp = std::str::from_utf8(&buf[..tn]).unwrap();
        assert!(
            tun_resp.starts_with("HTTP/1.1 200"),
            "CONNECT private-host:80 must succeed, got: {tun_resp}"
        );
        tunnel_ready_rx.await.unwrap();
        tun_conn.write_all(b"ping").await.unwrap();
        let mut echo = [0u8; 4];
        tun_conn.read_exact(&mut echo).await.unwrap();
        assert_eq!(&echo, b"ping");

        // 3. Closing the proxy MUST immediately terminate BOTH the idle keep-alive socket and
        // the live CONNECT tunnel so no survivor process can keep using the revoked token.
        let _ = proxy.close().await;

        let post_close_ka = tokio::time::timeout(Duration::from_secs(2), async {
            let req = "GET http://allowed.example/after-close HTTP/1.1\r\nHost: allowed.example\r\nProxy-Authorization: Bearer tok-sec\r\n\r\n";
            if ka_conn.write_all(req.as_bytes()).await.is_err() {
                return 0usize;
            }
            ka_conn.read(&mut buf).await.unwrap_or(0)
        })
        .await
        .expect("keep-alive connection must close immediately on proxy.close()");
        assert_eq!(
            post_close_ka, 0,
            "closed proxy must not serve further requests on an existing keep-alive socket"
        );

        let post_close_tun = tokio::time::timeout(Duration::from_secs(2), tun_conn.read(&mut buf))
            .await
            .expect("CONNECT tunnel must terminate immediately on proxy.close()");
        assert!(
            matches!(post_close_tun, Ok(0) | Err(_)),
            "closed proxy must close existing CONNECT tunnel, got: {post_close_tun:?}"
        );
    }

    #[tokio::test]
    async fn upstream_proxy_chains_plain_http_and_connect_while_enforcing_denied_hosts() {
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_listener.local_addr().unwrap();
        let (http_seen_tx, http_seen_rx) = tokio::sync::oneshot::channel::<String>();
        let (connect_seen_tx, connect_seen_rx) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            // 1. Plain HTTP forwarded to upstream proxy with absolute-form URI + upstream auth.
            if let Ok((mut s, _)) = up_listener.accept().await {
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let _ = http_seen_tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\nchained")
                    .await;
            }
            // 2. CONNECT forwarded to upstream proxy, then echoes bytes through tunnel.
            if let Ok((mut s, _)) = up_listener.accept().await {
                let mut buf = [0u8; 1024];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let _ = connect_seen_tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
                let _ = s
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await;
                let mut echo = [0u8; 4];
                if s.read_exact(&mut echo).await.is_ok() {
                    let _ = s.write_all(&echo).await;
                }
            }
        });

        let mut allowed_hosts = BTreeSet::new();
        allowed_hosts.insert("api.allowed.example".to_string());
        let mut denied_hosts = BTreeSet::new();
        denied_hosts.insert("blocked.example".to_string());

        let proxy = EgressProxy::bind_tcp(ProxyConfig {
            token: "sess-tok".to_string(),
            allowed_hosts,
            denied_hosts,
            allow_open_public: false,
            private_hosts: BTreeSet::new(),
            private_endpoints: BTreeSet::new(),
            host_overrides: BTreeMap::new(),
            upstream_proxy: Some(format!("http://corp:pass@{up_addr}")),
            ..ProxyConfig::default()
        })
        .await
        .unwrap();
        let ProxyEndpoint::LoopbackTcp { port, .. } = proxy.endpoint() else {
            panic!("expected loopback tcp");
        };

        // Denied host MUST still fail 403 locally before contacting upstream_proxy.
        let mut c0 = TcpStream::connect(("127.0.0.1", *port)).await.unwrap();
        c0.write_all(b"GET http://blocked.example/ HTTP/1.1\r\nHost: blocked.example\r\nProxy-Authorization: Bearer sess-tok\r\nConnection: close\r\n\r\n").await.unwrap();
        let mut buf = [0u8; 512];
        let n0 = c0.read(&mut buf).await.unwrap();
        assert!(std::str::from_utf8(&buf[..n0])
            .unwrap()
            .starts_with("HTTP/1.1 403"));

        // Plain HTTP chains through upstream_proxy with corporate Basic auth.
        let mut c1 = TcpStream::connect(("127.0.0.1", *port)).await.unwrap();
        c1.write_all(b"GET http://api.allowed.example/api HTTP/1.1\r\nHost: api.allowed.example\r\nProxy-Authorization: Bearer sess-tok\r\nConnection: close\r\n\r\n").await.unwrap();
        let n1 = c1.read(&mut buf).await.unwrap();
        assert!(std::str::from_utf8(&buf[..n1]).unwrap().contains("chained"));
        let seen_http = http_seen_rx.await.unwrap();
        assert!(seen_http.starts_with("GET http://api.allowed.example/api HTTP/1.1"));
        let expected_corp_auth = base64::engine::general_purpose::STANDARD.encode("corp:pass");
        assert!(seen_http.contains(&format!("Basic {expected_corp_auth}")));

        // CONNECT chains through upstream_proxy and relays tunnel traffic.
        let mut c2 = TcpStream::connect(("127.0.0.1", *port)).await.unwrap();
        c2.write_all(b"CONNECT api.allowed.example:443 HTTP/1.1\r\nHost: api.allowed.example:443\r\nProxy-Authorization: Bearer sess-tok\r\n\r\n").await.unwrap();
        let n2 = c2.read(&mut buf).await.unwrap();
        assert!(std::str::from_utf8(&buf[..n2])
            .unwrap()
            .starts_with("HTTP/1.1 200"));
        let seen_connect = connect_seen_rx.await.unwrap();
        assert!(seen_connect.starts_with("CONNECT api.allowed.example:443 HTTP/1.1"));
        assert!(seen_connect.contains(&format!("Basic {expected_corp_auth}")));
        c2.write_all(b"pong").await.unwrap();
        let mut reply = [0u8; 4];
        c2.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"pong");

        let _ = proxy.close().await;
    }

    #[tokio::test]
    async fn private_endpoint_pins_exact_port_and_upstream_proxy_enforces_ssrf_guard() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Start a fake local gateway listener on port A and a second local service on port B.
        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_port = gw_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = gw_listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            }
        });
        let secret_svc = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let secret_port = secret_svc.local_addr().unwrap().port();

        let mut private_endpoints = BTreeSet::new();
        private_endpoints.insert(("127.0.0.1".to_string(), gw_port));
        let proxy = EgressProxy::bind_tcp(ProxyConfig {
            token: "tok-pin".to_string(),
            allow_open_public: true,
            private_endpoints,
            upstream_proxy: None,
            ..ProxyConfig::default()
        })
        .await
        .unwrap();
        let ProxyEndpoint::LoopbackTcp { port, .. } = proxy.endpoint() else {
            panic!("expected loopback tcp");
        };

        // 1. Exact pinned gateway port on 127.0.0.1 succeeds.
        let mut c_ok = TcpStream::connect(("127.0.0.1", *port)).await.unwrap();
        c_ok.write_all(
            format!(
                "GET http://127.0.0.1:{gw_port}/gateway/v1/messages HTTP/1.1\r\nHost: 127.0.0.1:{gw_port}\r\nProxy-Authorization: Bearer tok-pin\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut buf = [0u8; 512];
        let n_ok = c_ok.read(&mut buf).await.unwrap();
        assert!(
            std::str::from_utf8(&buf[..n_ok])
                .unwrap()
                .starts_with("HTTP/1.1 200"),
            "pinned gateway port must be allowed"
        );

        // 2. Unpinned port on the same 127.0.0.1 host MUST be refused 403!
        let mut c_other = TcpStream::connect(("127.0.0.1", *port)).await.unwrap();
        c_other
            .write_all(
                format!(
                    "CONNECT 127.0.0.1:{secret_port} HTTP/1.1\r\nHost: 127.0.0.1:{secret_port}\r\nProxy-Authorization: Bearer tok-pin\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let n_other = c_other.read(&mut buf).await.unwrap();
        assert!(
            std::str::from_utf8(&buf[..n_other])
                .unwrap()
                .starts_with("HTTP/1.1 403"),
            "other loopback port must be forbidden: {}",
            String::from_utf8_lossy(&buf[..n_other])
        );
        let _ = proxy.close().await;
        drop(secret_svc);

        // 3. Even with `upstream_proxy` + `allow_open_public`, IMDS, loopback, RFC1918, localhost,
        //    and non-canonical IPv4 `CONNECT` literals MUST be refused 403 locally before
        //    contacting the upstream proxy, while a pinned local gateway in `private_endpoints`
        //    MUST bypass `upstream_proxy` and connect directly (never leaking run tokens upstream).
        let direct_gw = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_gw_addr = direct_gw.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = direct_gw.accept().await {
                let mut req = [0u8; 256];
                let _ = s.read(&mut req).await;
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\ndirect-gw")
                    .await;
            }
        });
        let trap_upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trap_upstream_addr = trap_upstream.local_addr().unwrap();
        let trap_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let trap_hits_srv = Arc::clone(&trap_hits);
        tokio::spawn(async move {
            while let Ok((_s, _)) = trap_upstream.accept().await {
                trap_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let mut up_private_ep = BTreeSet::new();
        up_private_ep.insert(("127.0.0.1".to_string(), direct_gw_addr.port()));
        let up_proxy = EgressProxy::bind_tcp(ProxyConfig {
            token: "tok-up".to_string(),
            allow_open_public: true,
            private_endpoints: up_private_ep,
            upstream_proxy: Some(format!("http://{trap_upstream_addr}")),
            ..ProxyConfig::default()
        })
        .await
        .unwrap();
        let ProxyEndpoint::LoopbackTcp { port: up_p, .. } = up_proxy.endpoint() else {
            panic!("expected loopback tcp");
        };
        // Pinned local gateway bypasses `upstream_proxy` and hits `direct_gw` directly.
        let mut c_direct = TcpStream::connect(("127.0.0.1", *up_p)).await.unwrap();
        c_direct
            .write_all(
                format!(
                    "GET http://127.0.0.1:{}/gateway/v1/messages HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nProxy-Authorization: Bearer tok-up\r\nAuthorization: Bearer run-jwt\r\nConnection: close\r\n\r\n",
                    direct_gw_addr.port(),
                    direct_gw_addr.port(),
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let n_direct = c_direct.read(&mut buf).await.unwrap();
        let direct_resp = String::from_utf8_lossy(&buf[..n_direct]);
        assert!(
            direct_resp.starts_with("HTTP/1.1 200") && direct_resp.contains("direct-gw"),
            "pinned private_endpoint must bypass upstream_proxy and connect directly: {direct_resp}"
        );
        assert_eq!(
            trap_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "upstream_proxy must NEVER receive local pinned gateway traffic"
        );

        for target in [
            "http://169.254.169.254/latest/meta-data/",
            "http://127.0.0.1/",
            "http://10.0.0.1/",
            "http://localhost/",
            "http://METADATA.GOOGLE.INTERNAL/",
        ] {
            let mut c = TcpStream::connect(("127.0.0.1", *up_p)).await.unwrap();
            c.write_all(
                format!(
                    "GET {target} HTTP/1.1\r\nHost: target\r\nProxy-Authorization: Bearer tok-up\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            let n = c.read(&mut buf).await.unwrap();
            assert!(
                std::str::from_utf8(&buf[..n])
                    .unwrap()
                    .starts_with("HTTP/1.1 403"),
                "upstream_proxy target `{target}` must fail closed 403, got: {}",
                String::from_utf8_lossy(&buf[..n])
            );
        }
        // Non-canonical IPv4 `CONNECT` literals MUST also fail closed 403.
        for connect_auth in [
            "2852039166:443",
            "0xa9fea9fe:443",
            "127.1:443",
            "0177.0.0.1:443",
            "METADATA.GOOGLE.INTERNAL:443",
        ] {
            let mut c = TcpStream::connect(("127.0.0.1", *up_p)).await.unwrap();
            c.write_all(
                format!(
                    "CONNECT {connect_auth} HTTP/1.1\r\nHost: {connect_auth}\r\nProxy-Authorization: Bearer tok-up\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            let n = c.read(&mut buf).await.unwrap();
            assert!(
                std::str::from_utf8(&buf[..n])
                    .unwrap()
                    .starts_with("HTTP/1.1 403"),
                "upstream_proxy CONNECT `{connect_auth}` must fail closed 403, got: {}",
                String::from_utf8_lossy(&buf[..n])
            );
        }
        assert_eq!(
            trap_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "forbidden SSRF targets must never reach upstream_proxy"
        );
        let _ = up_proxy.close().await;
    }

    #[tokio::test]
    async fn proxy_enforces_concurrency_cap_multi_addr_fallback_idle_timeout_open_connect_accounting_and_host_bound(
    ) {
        // 1. Bounded `bytes_by_host` cardinality aggregates overflow into `_other`.
        let stats = Arc::new(Mutex::new(ProxyStats::default()));
        for idx in 0..(MAX_TRACKED_PROXY_HOSTS + 10) {
            record_bytes(&stats, &format!("host-{idx}.example"), 5);
        }
        let snap = stats.lock().unwrap().clone();
        assert_eq!(
            snap.bytes_by_host.len(),
            MAX_TRACKED_PROXY_HOSTS + 1,
            "bytes_by_host cardinality must stay bounded"
        );
        assert_eq!(
            snap.bytes_by_host.get(PROXY_OVERFLOW_HOST_BUCKET),
            Some(&50)
        );

        // 2. Multi-address fallback (unreachable first addr -> live second addr) + incremental
        //    CONNECT byte accounting preserved even when `EgressProxy::close()` interrupts an
        //    open tunnel + concurrency cap enforcement.
        let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo_listener.local_addr().unwrap();
        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);

        let echo_task = tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut s, _)) = echo_listener.accept().await {
                    let mut buf = [0u8; 64];
                    if let Ok(n) = s.read(&mut buf).await {
                        let _ = s.write_all(&buf[..n]).await;
                    }
                    // Keep socket open until peer closes to test open-tunnel close accounting.
                    let _ = s.read(&mut buf).await;
                }
            }
        });

        let mut cfg = ProxyConfig {
            token: "tok-cap".to_string(),
            allowed_hosts: BTreeSet::from(["fallback.internal".to_string()]),
            private_hosts: BTreeSet::from(["fallback.internal".to_string()]),
            // Cap = 1 proves CONNECT transfers its single accepted permit rather than double-acquiring.
            max_concurrent_connections: Some(1),
            connect_timeout: Some(Duration::from_secs(3)),
            idle_timeout: Some(Duration::from_millis(300)),
            ..ProxyConfig::default()
        };
        cfg.host_override_addrs
            .insert("fallback.internal".to_string(), vec![dead_addr, echo_addr]);

        let proxy = EgressProxy::bind_tcp(cfg).await.unwrap();
        let ProxyEndpoint::LoopbackTcp { port, .. } = proxy.endpoint() else {
            panic!("expected loopback TCP endpoint");
        };
        let proxy_port = *port;

        // Open a CONNECT tunnel (falls back from `dead_addr` to `echo_addr`, holding the sole permit).
        let mut c1 = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
        c1.write_all(
            b"CONNECT fallback.internal:443 HTTP/1.1\r\nHost: fallback.internal:443\r\nProxy-Authorization: Bearer tok-cap\r\n\r\n",
        )
        .await
        .unwrap();
        let mut resp = [0u8; 256];
        let n = c1.read(&mut resp).await.unwrap();
        assert!(
            std::str::from_utf8(&resp[..n])
                .unwrap()
                .starts_with("HTTP/1.1 200"),
            "fallback CONNECT must succeed with max_concurrent_connections=1: {}",
            String::from_utf8_lossy(&resp[..n])
        );
        c1.write_all(b"hello-tunnel-bytes").await.unwrap();
        let mut echoed = [0u8; 18];
        c1.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"hello-tunnel-bytes");

        // While c1 holds the sole permit, a concurrent second connection c2 MUST be rejected
        // immediately by the semaphore and increment `denied_requests`.
        let mut c2 = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
        let _ = c2
            .write_all(
                b"GET http://fallback.internal/ HTTP/1.1\r\nHost: fallback.internal\r\nProxy-Authorization: Bearer tok-cap\r\n\r\n",
            )
            .await;
        let mut c2_buf = [0u8; 64];
        let c2_read = tokio::time::timeout(Duration::from_secs(2), c2.read(&mut c2_buf))
            .await
            .expect("rejected c2 must close immediately");
        assert!(
            matches!(c2_read, Ok(0) | Err(_)),
            "concurrent connection exceeding cap must be refused without response: {c2_read:?}"
        );
        assert!(
            proxy.stats().denied_requests >= 1,
            "concurrency-cap rejection must increment denied_requests"
        );

        // While c1 is still open and idle, verify idle timeout closes the tunnel cleanly AND
        // releases the permit so c3 can connect afterwards.
        let mut eof_buf = [0u8; 8];
        let eof_n = tokio::time::timeout(Duration::from_secs(3), c1.read(&mut eof_buf))
            .await
            .expect("idle timeout must close stalled CONNECT tunnel")
            .unwrap();
        assert_eq!(eof_n, 0, "expected EOF after tunnel idle timeout");
        drop(c1);

        let mut c3 = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
        c3.write_all(
            b"CONNECT fallback.internal:443 HTTP/1.1\r\nHost: fallback.internal:443\r\nProxy-Authorization: Bearer tok-cap\r\n\r\n",
        )
        .await
        .unwrap();
        let n3 = c3.read(&mut resp).await.unwrap();
        assert!(
            std::str::from_utf8(&resp[..n3])
                .unwrap()
                .starts_with("HTTP/1.1 200"),
            "connection after permit release must succeed: {}",
            String::from_utf8_lossy(&resp[..n3])
        );
        drop(c3);

        let final_stats = proxy.close().await;
        let recorded = final_stats
            .bytes_by_host
            .get("fallback.internal")
            .copied()
            .unwrap_or(0);
        assert!(
            recorded >= 36,
            "CONNECT tunnel must account tx+rx bytes atomically before teardown (got {recorded})"
        );
        let _ = echo_task.await;
    }

    #[tokio::test]
    async fn gateway_proxy_hardening_enforces_public_ports_dns_rebinding_loopback_and_denied_ips() {
        let mut cfg = ProxyConfig {
            token: "tok-gw".to_string(),
            allowed_public_endpoints: BTreeSet::from([("gw.example.com".to_string(), 8443)]),
            private_endpoints: BTreeSet::from([
                ("corp.internal".to_string(), 8443),
                ("localhost".to_string(), 18787),
                ("debian-builtin.local".to_string(), 9443),
            ]),
            external_non_loopback_private_endpoints: BTreeSet::from([(
                "corp.internal".to_string(),
                8443,
            )]),
            denied_loopback_ports: BTreeSet::from([19000]),
            denied_hosts: BTreeSet::from(["10.0.0.5".to_string()]),
            ..ProxyConfig::default()
        };

        // 1. Public custom-port endpoint allows port 8443 on global IP, denies RFC1918.
        assert!(validate_resolved_addr(
            "gw.example.com",
            8443,
            "93.184.216.34:8443".parse().unwrap(),
            false,
            false,
            false,
            &cfg
        )
        .is_ok());
        assert!(validate_resolved_addr(
            "gw.example.com",
            8443,
            "10.0.0.9:8443".parse().unwrap(),
            false,
            false,
            false,
            &cfg
        )
        .is_err());

        // 2. Cloud metadata & unspecified IPs stay blocked even when `allow_private == true`.
        for bad in [
            "169.254.169.254:80",
            "100.100.100.200:80",
            "0.0.0.0:80",
            "[fd00:ec2::254]:80",
            "[::ffff:169.254.169.254]:80",
        ] {
            assert!(
                validate_resolved_addr(
                    "corp.internal",
                    8443,
                    bad.parse().unwrap(),
                    true,
                    true,
                    false,
                    &cfg,
                )
                .is_err(),
                "`{bad}` must remain unconditionally blocked"
            );
        }

        // 3. External non-loopback private gateway cannot DNS-rebind to host loopback,
        //    while built-in non-external private endpoints on Debian `127.0.1.1` stay allowed.
        assert!(validate_resolved_addr(
            "corp.internal",
            8443,
            "127.0.0.1:8443".parse().unwrap(),
            true,
            true,
            false,
            &cfg,
        )
        .is_err());
        assert!(validate_resolved_addr(
            "debian-builtin.local",
            9443,
            "127.0.1.1:9443".parse().unwrap(),
            true,
            true,
            false,
            &cfg,
        )
        .is_ok());

        // 4. Denied loopback ports are rejected even on private loopback endpoints.
        assert!(validate_resolved_addr(
            "localhost",
            19000,
            "127.0.0.1:19000".parse().unwrap(),
            true,
            true,
            false,
            &cfg,
        )
        .is_err());

        // 5. `/etc/hosts` hijack of `localhost` to a non-loopback IP is rejected.
        assert!(validate_resolved_addr(
            "localhost",
            18787,
            "10.0.0.9:18787".parse().unwrap(),
            true,
            true,
            false,
            &cfg,
        )
        .is_err());

        // 6. Resolved IPv4-mapped IPv6 address matches IPv4 `denied_hosts` entry.
        assert!(validate_resolved_addr(
            "corp.internal",
            8443,
            "[::ffff:10.0.0.5]:8443".parse().unwrap(),
            true,
            true,
            false,
            &cfg,
        )
        .is_err());
        assert!(validate_resolved_addr(
            "corp.internal",
            8443,
            "10.0.0.6:8443".parse().unwrap(),
            true,
            true,
            false,
            &cfg,
        )
        .is_ok());

        // 7. `validate_upstream_target_ssrf` also enforces `denied_hosts` on IP literals.
        cfg.denied_hosts.insert("93.184.216.34".to_string());
        assert!(
            validate_upstream_target_ssrf("93.184.216.34", 443, &cfg.denied_hosts)
                .await
                .is_err()
        );
        assert!(
            validate_upstream_target_ssrf("[::ffff:93.184.216.34]", 443, &cfg.denied_hosts)
                .await
                .is_err()
        );
        // 8. Metadata subdomains are rejected symmetrically with exact metadata hosts.
        assert!(validate_upstream_target_ssrf(
            "sub.metadata.google.internal",
            80,
            &cfg.denied_hosts
        )
        .await
        .is_err());
        assert!(
            validate_upstream_target_ssrf("sub.metadata.goog", 80, &cfg.denied_hosts)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn proxy_records_deduped_bounded_denied_targets_without_inflating_denied_requests_on_connect_fail(
    ) {
        let token = "px-record-denials".to_string();
        let auth = basic_proxy_credential(&token);

        // Bind and drop a listener to guarantee a closed loopback port for `UpstreamConnectFailed`.
        let closed_addr = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap()
        };
        let mut cfg = ProxyConfig {
            token: token.clone(),
            allowed_hosts: BTreeSet::from(["down.example".into(), "ok.example".into()]),
            denied_hosts: BTreeSet::from(["blocked.corp".into()]),
            private_hosts: BTreeSet::from(["down.example".into()]),
            host_overrides: BTreeMap::from([("down.example".into(), closed_addr)]),
            connect_timeout: Some(Duration::from_millis(500)),
            ..ProxyConfig::default()
        };
        cfg.host_override_addrs
            .insert("nodns.example".into(), Vec::new());
        cfg.allowed_hosts.insert("nodns.example".into());

        let proxy = EgressProxy::bind_tcp(cfg).await.unwrap();
        let ProxyEndpoint::LoopbackTcp { port, .. } = proxy.endpoint() else {
            panic!("expected loopback tcp");
        };

        let send = |raw: String| async move {
            let mut s = TcpStream::connect(("127.0.0.1", *port)).await.unwrap();
            s.write_all(raw.as_bytes()).await.unwrap();
            let mut buf = vec![0u8; 1024];
            let n = s.read(&mut buf).await.unwrap();
            String::from_utf8_lossy(&buf[..n]).to_string()
        };

        // 1. Auth required
        assert!(send(
            "GET http://ok.example/ HTTP/1.1\r\nHost: ok.example\r\nConnection: close\r\n\r\n"
                .into()
        )
        .await
        .starts_with("HTTP/1.1 407"));
        // 2. Host not allowed (twice -> deduplicated in `denied_targets`, counted twice in `denied_requests`)
        for _ in 0..2 {
            assert!(send(format!(
                "CONNECT unlisted.example:443 HTTP/1.1\r\nHost: unlisted.example:443\r\nProxy-Authorization: Basic {auth}\r\nConnection: close\r\n\r\n"
            ))
            .await
            .starts_with("HTTP/1.1 403"));
        }
        // 3. Policy denied host
        assert!(send(format!(
            "CONNECT blocked.corp:443 HTTP/1.1\r\nHost: blocked.corp:443\r\nProxy-Authorization: Basic {auth}\r\nConnection: close\r\n\r\n"
        ))
        .await
        .starts_with("HTTP/1.1 403"));
        // 4. Non-standard port forbidden
        assert!(send(format!(
            "CONNECT ok.example:8443 HTTP/1.1\r\nHost: ok.example:8443\r\nProxy-Authorization: Basic {auth}\r\nConnection: close\r\n\r\n"
        ))
        .await
        .starts_with("HTTP/1.1 403"));
        // 5. DNS resolution failed
        assert!(send(format!(
            "CONNECT nodns.example:443 HTTP/1.1\r\nHost: nodns.example:443\r\nProxy-Authorization: Basic {auth}\r\nConnection: close\r\n\r\n"
        ))
        .await
        .starts_with("HTTP/1.1 502"));
        // 6. Upstream connect failed -> recorded in `denied_targets` WITHOUT inflating `denied_requests`!
        assert!(send(format!(
            "CONNECT down.example:443 HTTP/1.1\r\nHost: down.example:443\r\nProxy-Authorization: Basic {auth}\r\nConnection: close\r\n\r\n"
        ))
        .await
        .starts_with("HTTP/1.1 502"));

        let stats = proxy.close().await;
        assert_eq!(
            stats.denied_requests, 6,
            "UpstreamConnectFailed must not inflate denied_requests: {stats:?}"
        );
        assert!(stats.denied_targets.contains(&ProxyDenial {
            host: None,
            port: None,
            reason: ProxyDenialReason::AuthRequired,
        }));
        assert_eq!(
            stats
                .denied_targets
                .iter()
                .filter(|d| d.host.as_deref() == Some("unlisted.example"))
                .count(),
            1,
            "duplicate denials must be deduplicated"
        );
        assert!(stats.denied_targets.contains(&ProxyDenial {
            host: Some("blocked.corp".into()),
            port: Some(443),
            reason: ProxyDenialReason::PolicyDeniedHost,
        }));
        assert!(stats.denied_targets.contains(&ProxyDenial {
            host: Some("ok.example".into()),
            port: Some(8443),
            reason: ProxyDenialReason::NonStandardPortForbidden,
        }));
        assert!(stats.denied_targets.contains(&ProxyDenial {
            host: Some("nodns.example".into()),
            port: Some(443),
            reason: ProxyDenialReason::DnsResolutionFailed,
        }));
        assert!(stats.denied_targets.contains(&ProxyDenial {
            host: Some("down.example".into()),
            port: Some(443),
            reason: ProxyDenialReason::UpstreamConnectFailed,
        }));

        // Cap check at MAX_RECORDED_PROXY_DENIALS with ring eviction keeping most recent entries.
        let mut cap_stats = ProxyStats::default();
        for i in 0..(MAX_RECORDED_PROXY_DENIALS + 5) {
            push_denied_target_locked(
                &mut cap_stats,
                Some(&format!("h{i}.example")),
                Some(443),
                ProxyDenialReason::HostNotAllowed,
            );
        }
        assert_eq!(cap_stats.denied_targets.len(), MAX_RECORDED_PROXY_DENIALS);
        assert!(
            cap_stats.denied_targets.iter().any(|d| d.host.as_deref()
                == Some(&format!("h{}.example", MAX_RECORDED_PROXY_DENIALS + 4))),
            "ring buffer must retain the most recent denial after eviction"
        );
    }

    #[tokio::test]
    async fn upstream_proxy_connect_403_is_host_scoped_while_407_is_global_upstream_proxy_error() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        // Mock corporate upstream proxy replying 403 for `blocked-third-party.example` and 407 for
        // `need-auth.example` (both CONNECT and plain HTTP).
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = upstream.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp = if req.contains("blocked-third-party.example") {
                    "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"corp\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = ProxyConfig {
            token: "tok-up".to_string(),
            allowed_hosts: BTreeSet::from([
                "blocked-third-party.example".to_string(),
                "need-auth.example".to_string(),
            ]),
            upstream_proxy: Some(format!("http://{upstream_addr}")),
            ..ProxyConfig::default()
        };
        let proxy = EgressProxy::bind_tcp(cfg).await.unwrap();
        let ProxyEndpoint::LoopbackTcp { port, .. } = proxy.endpoint() else {
            panic!("expected loopback TCP endpoint");
        };
        let proxy_port = *port;

        let send = |raw: String| async move {
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", proxy_port))
                .await
                .unwrap();
            s.write_all(raw.as_bytes()).await.unwrap();
            let mut buf = vec![0u8; 1024];
            let n = s.read(&mut buf).await.unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        };

        // 1. CONNECT 403 from upstream proxy -> host-scoped UpstreamConnectFailed (NOT global UpstreamProxyError).
        let r1 = send(
            "CONNECT blocked-third-party.example:443 HTTP/1.1\r\nHost: blocked-third-party.example:443\r\nProxy-Authorization: Bearer tok-up\r\nConnection: close\r\n\r\n"
                .to_string(),
        )
        .await;
        assert!(r1.starts_with("HTTP/1.1 502"), "got: {r1}");

        // 2. CONNECT 407 from upstream proxy -> global UpstreamProxyError.
        let r2 = send(
            "CONNECT need-auth.example:443 HTTP/1.1\r\nHost: need-auth.example:443\r\nProxy-Authorization: Bearer tok-up\r\nConnection: close\r\n\r\n"
                .to_string(),
        )
        .await;
        assert!(r2.starts_with("HTTP/1.1 502"), "got: {r2}");

        // 3. Plain-HTTP 407 from upstream proxy -> global UpstreamProxyError.
        let r3 = send(
            "GET http://need-auth.example/health HTTP/1.1\r\nHost: need-auth.example\r\nProxy-Authorization: Bearer tok-up\r\nConnection: close\r\n\r\n"
                .to_string(),
        )
        .await;
        assert!(r3.starts_with("HTTP/1.1 407"), "got: {r3}");

        let stats = proxy.close().await;
        let _ = server.await;
        assert!(
            stats.denied_targets.contains(&ProxyDenial {
                host: Some("blocked-third-party.example".into()),
                port: Some(443),
                reason: ProxyDenialReason::UpstreamConnectFailed,
            }),
            "upstream 403 on CONNECT must record host-scoped UpstreamConnectFailed: {stats:?}"
        );
        assert!(
            !stats
                .denied_targets
                .iter()
                .any(|d| d.host.as_deref() == Some("blocked-third-party.example")
                    && d.reason == ProxyDenialReason::UpstreamProxyError),
            "upstream 403 must NOT record global UpstreamProxyError: {stats:?}"
        );
        assert!(
            stats.denied_targets.contains(&ProxyDenial {
                host: Some("need-auth.example".into()),
                port: Some(443),
                reason: ProxyDenialReason::UpstreamProxyError,
            }),
            "upstream 407 on CONNECT must record UpstreamProxyError: {stats:?}"
        );
        assert!(
            stats.denied_targets.contains(&ProxyDenial {
                host: Some("need-auth.example".into()),
                port: Some(80),
                reason: ProxyDenialReason::UpstreamProxyError,
            }),
            "upstream 407 on plain HTTP must record UpstreamProxyError: {stats:?}"
        );
    }
}
