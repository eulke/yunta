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
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use base64::Engine;
use bytes::Bytes;
use http::header::{self, HeaderName};
use http::{Method, Request, Response, StatusCode, Uri};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use ipnet::{Ipv4Net, Ipv6Net};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use url::Url;

use crate::confinement::{ProxyEndpoint, SandboxError};

/// Maximum HTTP proxy request header buffer size accepted before rejecting (16 KiB).
pub const MAX_HEADER_BYTES: usize = 16 * 1024;

/// Maximum seconds allowed for a client to transmit request headers (mitigates Slowloris stalls).
const PROXY_HEADER_READ_TIMEOUT_SECS: u64 = 15;

/// Default port for plain HTTP proxy forwarding when omitted from a URL.
const DEFAULT_HTTP_PORT: u16 = 80;

/// Default port for HTTPS `CONNECT` tunneling permitted for public hosts.
const DEFAULT_HTTPS_PORT: u16 = 443;

/// Complete IANA / RFC 6890 non-global IPv4 CIDR ranges blocked unless `private: true`.
static FORBIDDEN_V4_NETS: LazyLock<Vec<Ipv4Net>> = LazyLock::new(|| {
    [
        // RFC 1122 "this network"
        "0.0.0.0/8",
        // RFC 1918 private
        "10.0.0.0/8",
        // RFC 6598 CGNAT / shared address space
        "100.64.0.0/10",
        // RFC 1122 loopback
        "127.0.0.0/8",
        // RFC 3927 link-local & cloud IMDS
        "169.254.0.0/16",
        // RFC 1918 private
        "172.16.0.0/12",
        // RFC 6890 IETF protocol assignments
        "192.0.0.0/24",
        // RFC 5737 TEST-NET-1
        "192.0.2.0/24",
        // RFC 7526 retired 6to4 relay anycast
        "192.88.99.0/24",
        // RFC 1918 private
        "192.168.0.0/16",
        // RFC 2544 benchmarking
        "198.18.0.0/15",
        // RFC 5737 TEST-NET-2
        "198.51.100.0/24",
        // RFC 5737 TEST-NET-3
        "203.0.113.0/24",
        // RFC 5771 multicast
        "224.0.0.0/4",
        // RFC 1112 reserved & limited broadcast 255.255.255.255/32
        "240.0.0.0/4",
    ]
    .iter()
    .filter_map(|cidr| cidr.parse().ok())
    .collect()
});

/// Complete IANA / RFC 6890 non-global IPv6 CIDR ranges blocked unless `private: true`.
static FORBIDDEN_V6_NETS: LazyLock<Vec<Ipv6Net>> = LazyLock::new(|| {
    [
        // RFC 4291 unspecified
        "::/128",
        // RFC 4291 loopback
        "::1/128",
        // RFC 4291 retired IPv4-compatible addresses
        "::/96",
        // RFC 4291 IPv4-mapped (also unwrapped to IPv4 check)
        "::ffff:0:0/96",
        // RFC 6890 IPv4-translated non-global prefix
        "::ffff:0:0:0/96",
        // RFC 6052 IPv4-IPv6 NAT64 well-known prefix
        "64:ff9b::/96",
        // RFC 8215 IPv4-IPv6 local-use NAT64
        "64:ff9b:1::/48",
        // RFC 6666 discard-only
        "100::/64",
        // RFC 3849 documentation
        "2001:db8::/32",
        // RFC 2928 IETF protocol assignments (incl. Teredo)
        "2001::/23",
        // RFC 3056 6to4 (can embed private IPv4)
        "2002::/16",
        // RFC 4193 Unique Local Addresses (ULA)
        "fc00::/7",
        // RFC 4291 link-local unicast
        "fe80::/10",
        // RFC 3879 retired site-local
        "fec0::/10",
        // RFC 4291 multicast
        "ff00::/8",
    ]
    .iter()
    .filter_map(|cidr| cidr.parse().ok())
    .collect()
});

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
#[derive(Debug, Clone, Default)]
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
    /// Optional local test override mapping `host -> SocketAddr` so unit tests need zero external DNS.
    pub host_overrides: BTreeMap<String, SocketAddr>,
}

/// Recorded byte counters per contacted host returned when the session closes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyStats {
    pub bytes_by_host: BTreeMap<String, u64>,
    pub denied_requests: u64,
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
/// multicast CIDR range (`ipnet`).
pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_v4(v4),
        IpAddr::V6(v6) => is_forbidden_v6(v6),
    }
}

fn is_forbidden_v4(ip: Ipv4Addr) -> bool {
    FORBIDDEN_V4_NETS.iter().any(|net| net.contains(&ip))
}

fn is_forbidden_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_forbidden_v4(v4);
    }
    FORBIDDEN_V6_NETS.iter().any(|net| net.contains(&ip))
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
                                let cfg_c = Arc::clone(&cfg);
                                let stats_c = Arc::clone(&stats_bg);
                                let conn_rx = rx.clone();
                                tokio::spawn(async move {
                                    serve_proxy_connection(stream, cfg_c, stats_c, conn_rx).await;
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
                                let cfg_c = Arc::clone(&cfg);
                                let stats_c = Arc::clone(&stats_bg);
                                let conn_rx = rx.clone();
                                tokio::spawn(async move {
                                    serve_proxy_connection(stream, cfg_c, stats_c, conn_rx).await;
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
    mut shutdown_rx: watch::Receiver<bool>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    if *shutdown_rx.borrow() {
        return;
    }
    let io = TokioIo::new(stream);
    let req_shutdown_rx = shutdown_rx.clone();
    let service = service_fn(move |req: Request<Incoming>| {
        let cfg_c = Arc::clone(&cfg);
        let stats_c = Arc::clone(&stats);
        let rx_c = req_shutdown_rx.clone();
        async move { Ok::<_, Infallible>(handle_proxy_request(req, cfg_c, stats_c, rx_c).await) }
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
        record_denied(&stats);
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
            record_denied(&stats);
            return text_response(StatusCode::BAD_REQUEST, msg);
        }
    };

    let normalized_host = target.host.trim_end_matches('.').to_string();
    let is_denied = cfg.denied_hosts.iter().any(|d| {
        d.trim_end_matches('.')
            .eq_ignore_ascii_case(&normalized_host)
    });
    if is_denied {
        record_denied(&stats);
        return text_response(
            StatusCode::FORBIDDEN,
            "host denied by organization policy\n",
        );
    }

    let is_allowed = cfg.allowed_hosts.iter().any(|a| {
        a.trim_end_matches('.')
            .eq_ignore_ascii_case(&normalized_host)
    });
    if !cfg.allow_open_public && !is_allowed {
        record_denied(&stats);
        return text_response(StatusCode::FORBIDDEN, "host not in session allowlist\n");
    }

    let allow_private = cfg.private_hosts.iter().any(|p| {
        p.trim_end_matches('.')
            .eq_ignore_ascii_case(&normalized_host)
    });
    if !validate_port_policy(is_connect, target.port, allow_private) {
        record_denied(&stats);
        return text_response(
            StatusCode::FORBIDDEN,
            "port not permitted by proxy policy\n",
        );
    }

    let target_addr = match resolve_target(&target.host, target.port, allow_private, &cfg).await {
        Ok(addr) => addr,
        Err((status, body)) => {
            record_denied(&stats);
            return text_response(status, body);
        }
    };

    let Ok(mut upstream) = TcpStream::connect(target_addr).await else {
        return text_response(StatusCode::BAD_GATEWAY, "upstream connect failed\n");
    };

    if is_connect {
        let stats_tunnel = Arc::clone(&stats);
        let host_tunnel = normalized_host;
        tokio::spawn(async move {
            let upgraded = tokio::select! {
                res = hyper::upgrade::on(req) => match res {
                    Ok(u) => u,
                    Err(_) => return,
                },
                _ = wait_for_shutdown(&mut shutdown_rx) => return,
            };
            let mut client_io = TokioIo::new(upgraded);
            tokio::select! {
                res = tokio::io::copy_bidirectional(&mut client_io, &mut upstream) => {
                    if let Ok((tx_bytes, rx_bytes)) = res {
                        record_bytes(
                            &stats_tunnel,
                            &host_tunnel,
                            tx_bytes.saturating_add(rx_bytes),
                        );
                    }
                }
                _ = wait_for_shutdown(&mut shutdown_rx) => {}
            }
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

async fn forward_plain_http(
    req: Request<Incoming>,
    upstream: TcpStream,
    host: &str,
    port: u16,
    origin_uri: Option<Uri>,
    stats: Arc<Mutex<ProxyStats>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Response<ProxyBody> {
    let io = TokioIo::new(upstream);
    let Ok((mut sender, conn)) = hyper::client::conn::http1::Builder::new()
        .preserve_header_case(true)
        .title_case_headers(true)
        .handshake(io)
        .await
    else {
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
        res = sender.send_request(out_req) => match res {
            Ok(resp) => resp,
            Err(_) => return text_response(StatusCode::BAD_GATEWAY, "upstream request failed\n"),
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

async fn resolve_target(
    host: &str,
    port: u16,
    allow_private: bool,
    cfg: &ProxyConfig,
) -> Result<SocketAddr, (StatusCode, &'static str)> {
    if let Some(&override_addr) = cfg.host_overrides.get(host) {
        if !allow_private && is_forbidden_ip(override_addr.ip()) {
            return Err((StatusCode::FORBIDDEN, "private IP destination blocked\n"));
        }
        return Ok(override_addr);
    }
    let addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| (StatusCode::BAD_GATEWAY, "DNS lookup failed\n"))?;
    let mut chosen = None;
    for addr in addrs {
        if !allow_private && is_forbidden_ip(addr.ip()) {
            return Err((StatusCode::FORBIDDEN, "private IP destination blocked\n"));
        }
        if chosen.is_none() {
            chosen = Some(addr);
        }
    }
    chosen.ok_or((StatusCode::BAD_GATEWAY, "no DNS addresses\n"))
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

fn record_bytes(stats: &Arc<Mutex<ProxyStats>>, host: &str, bytes: u64) {
    if bytes == 0 {
        return;
    }
    if let Ok(mut guard) = stats.lock() {
        let entry = guard.bytes_by_host.entry(host.to_string()).or_insert(0);
        *entry = entry.saturating_add(bytes);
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
    fn proxy_auth_verifies_basic_and_bearer_tokens_in_constant_time() {
        let basic = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("yunta:secret-tok")
        );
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
            host_overrides,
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
            host_overrides,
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
}
