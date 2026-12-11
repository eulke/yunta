//! Per-session authenticated egress proxy (`CONNECT` + plain HTTP).
//!
//! Runs inside the daemon outside the OS sandbox. Every request must present
//! the session's `Proxy-Authorization` token and target an allowlisted host
//! whose resolved IP addresses are public (unless the host is explicitly marked
//! `private: true`). Closes immediately when the session ends.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, Mutex};

use base64::Engine;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::confinement::{ProxyEndpoint, SandboxError};

/// Maximum HTTP proxy request header size accepted before rejecting (16 KiB).
pub const MAX_HEADER_BYTES: usize = 16 * 1024;

/// Default port for plain HTTP proxy forwarding when omitted from a URL.
const DEFAULT_HTTP_PORT: u16 = 80;

/// Default port for HTTPS `CONNECT` tunneling permitted for public hosts.
const DEFAULT_HTTPS_PORT: u16 = 443;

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

/// Parsed proxy request header produced by [`parse_proxy_request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedProxyRequest {
    pub is_connect: bool,
    pub host: String,
    pub port: u16,
    pub proxy_auth: Option<String>,
    pub head_end: usize,
    pub request_line_rewrite: Option<String>,
}

/// Parses an HTTP `CONNECT` or plain HTTP proxy request from `buf`.
/// Returns `Ok(None)` if headers are incomplete, or `Err(status_line)` if malformed.
pub fn parse_proxy_request(buf: &[u8]) -> Result<Option<ParsedProxyRequest>, &'static str> {
    if buf.len() > MAX_HEADER_BYTES {
        return Err("HTTP/1.1 431 Request Header Fields Too Large\r\n\r\n");
    }
    let Some(header_end) = find_header_end(buf) else {
        return Ok(None);
    };
    let head_bytes = buf.get(..header_end).unwrap_or(&[]);
    let Ok(head) = std::str::from_utf8(head_bytes) else {
        return Err("HTTP/1.1 400 Bad Request\r\n\r\n");
    };
    let mut lines = head.split("\r\n");
    let Some(req_line) = lines.next() else {
        return Err("HTTP/1.1 400 Bad Request\r\n\r\n");
    };
    let mut parts = req_line.split_whitespace();
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err("HTTP/1.1 400 Bad Request\r\n\r\n");
    };
    if !version.starts_with("HTTP/1.") {
        return Err("HTTP/1.1 505 HTTP Version Not Supported\r\n\r\n");
    }

    let mut proxy_auth = None;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("proxy-authorization") {
                proxy_auth = Some(val.trim().to_string());
            }
        }
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        let Some((host, port)) = parse_host_port(target) else {
            return Err("HTTP/1.1 400 Bad Request\r\n\r\n");
        };
        return Ok(Some(ParsedProxyRequest {
            is_connect: true,
            host: host.to_ascii_lowercase(),
            port,
            proxy_auth,
            head_end: header_end + 4,
            request_line_rewrite: None,
        }));
    }

    // Plain HTTP absolute-URI request (`GET http://host[:port]/path HTTP/1.1`).
    let Some(rest) = target.strip_prefix("http://") else {
        return Err("HTTP/1.1 400 Bad Request\r\n\r\n");
    };
    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, format!("/{p}")),
        None => (rest, "/".to_string()),
    };
    let (host, port) = if authority.contains(':') {
        let Some((h, p)) = parse_host_port(authority) else {
            return Err("HTTP/1.1 400 Bad Request\r\n\r\n");
        };
        (h, p)
    } else {
        if authority.is_empty() {
            return Err("HTTP/1.1 400 Bad Request\r\n\r\n");
        }
        (authority.to_string(), DEFAULT_HTTP_PORT)
    };
    Ok(Some(ParsedProxyRequest {
        is_connect: false,
        host: host.to_ascii_lowercase(),
        port,
        proxy_auth,
        head_end: header_end + 4,
        request_line_rewrite: Some(format!("{method} {path} {version}")),
    }))
}

/// Validates a `Proxy-Authorization` header against the expected session `token`.
pub fn check_proxy_auth(header: Option<&str>, expected_token: &str) -> bool {
    let Some(raw) = header else {
        return false;
    };
    if let Some(bearer) = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))
    {
        return bearer.trim() == expected_token;
    }
    if let Some(b64) = raw
        .strip_prefix("Basic ")
        .or_else(|| raw.strip_prefix("basic "))
    {
        if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
            if let Ok(creds) = String::from_utf8(decoded) {
                if let Some((_user, pass)) = creds.split_once(':') {
                    return pass == expected_token;
                }
            }
        }
    }
    false
}

/// Returns `true` if `ip` is loopback, RFC1918 private, link-local, ULA, unspecified, or multicast.
pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_v4(v4),
        IpAddr::V6(v6) => is_forbidden_v6(v6),
    }
}

fn is_forbidden_v4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_documentation()
        || is_cgnat
}

fn is_forbidden_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_forbidden_v4(v4);
    }
    let seg0 = ip.segments()[0];
    let is_ula = (seg0 & 0xfe00) == 0xfc00;
    let is_link_local = (seg0 & 0xffc0) == 0xfe80;
    ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || is_ula || is_link_local
}

/// Running per-session egress proxy handle. Shut down on [`EgressProxy::close`] or drop.
pub struct EgressProxy {
    endpoint: ProxyEndpoint,
    stats: Arc<Mutex<ProxyStats>>,
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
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
        let (tx, mut rx) = oneshot::channel();
        let stats_bg = Arc::clone(&stats);

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _)) => {
                                let cfg_c = Arc::clone(&cfg);
                                let stats_c = Arc::clone(&stats_bg);
                                tokio::spawn(async move {
                                    handle_connection(stream, cfg_c, stats_c).await;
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
            shutdown: Some(tx),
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
        let (tx, mut rx) = oneshot::channel();
        let stats_bg = Arc::clone(&stats);

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _)) => {
                                let cfg_c = Arc::clone(&cfg);
                                let stats_c = Arc::clone(&stats_bg);
                                tokio::spawn(async move {
                                    handle_connection(stream, cfg_c, stats_c).await;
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
            shutdown: Some(tx),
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

    /// Shuts down the proxy listener and returns final [`ProxyStats`].
    pub async fn close(mut self) -> ProxyStats {
        if let Some(tx) = self.shutdown.take() {
            // best-effort: listener may already have stopped.
            let _ = tx.send(());
        }
        if let Some(handle) = self.task.take() {
            // best-effort: wait for listener loop exit.
            let _ = handle.await;
        }
        if let ProxyEndpoint::UnixSocket { socket_path, .. } = &self.endpoint {
            // best-effort: remove Unix socket file on shutdown.
            let _ = tokio::fs::remove_file(socket_path).await;
        }
        self.stats()
    }
}

impl Drop for EgressProxy {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            // best-effort: notify listener task on drop.
            let _ = tx.send(());
        }
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
        if let ProxyEndpoint::UnixSocket { socket_path, .. } = &self.endpoint {
            // best-effort: clean up socket file on drop.
            let _ = std::fs::remove_file(socket_path);
        }
    }
}

async fn handle_connection<S>(mut client: S, cfg: Arc<ProxyConfig>, stats: Arc<Mutex<ProxyStats>>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    let parsed = loop {
        match parse_proxy_request(&buf) {
            Ok(Some(req)) => break req,
            Ok(None) => {
                let Ok(n) = client.read(&mut chunk).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                if let Some(slice) = chunk.get(..n) {
                    buf.extend_from_slice(slice);
                }
            }
            Err(resp) => {
                // best-effort: write HTTP error response before closing.
                let _ = client.write_all(resp.as_bytes()).await;
                return;
            }
        }
    };

    if !check_proxy_auth(parsed.proxy_auth.as_deref(), &cfg.token) {
        record_denied(&stats);
        // best-effort: write 407 auth failure before closing.
        let _ = client
            .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"yunta\"\r\n\r\n")
            .await;
        return;
    }

    let normalized_host = parsed.host.trim_end_matches('.');
    let is_denied = cfg.denied_hosts.iter().any(|d| {
        d.trim_end_matches('.')
            .eq_ignore_ascii_case(normalized_host)
    });
    if is_denied {
        record_denied(&stats);
        // best-effort: write 403 policy host denial before closing.
        let _ = client
            .write_all(b"HTTP/1.1 403 Forbidden\r\n\r\nhost denied by organization policy\n")
            .await;
        return;
    }

    let is_allowed = cfg.allowed_hosts.iter().any(|a| {
        a.trim_end_matches('.')
            .eq_ignore_ascii_case(normalized_host)
    });
    if !cfg.allow_open_public && !is_allowed {
        record_denied(&stats);
        // best-effort: write 403 allowlist denial before closing.
        let _ = client
            .write_all(b"HTTP/1.1 403 Forbidden\r\n\r\nhost not in session allowlist\n")
            .await;
        return;
    }

    let allow_private = cfg.private_hosts.iter().any(|p| {
        p.trim_end_matches('.')
            .eq_ignore_ascii_case(normalized_host)
    });
    if !validate_port_policy(parsed.is_connect, parsed.port, allow_private) {
        record_denied(&stats);
        // best-effort: write 403 port denial before closing.
        let _ = client
            .write_all(b"HTTP/1.1 403 Forbidden\r\n\r\nport not permitted by proxy policy\n")
            .await;
        return;
    }
    let target_addr = match resolve_target(&parsed.host, parsed.port, allow_private, &cfg).await {
        Ok(addr) => addr,
        Err(resp) => {
            record_denied(&stats);
            // best-effort: write error status before closing.
            let _ = client.write_all(resp.as_bytes()).await;
            return;
        }
    };

    let Ok(mut upstream) = TcpStream::connect(target_addr).await else {
        // best-effort: write 502 upstream connect error before closing.
        let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
        return;
    };

    if parsed.is_connect {
        if client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .is_err()
        {
            return;
        }
        if let Some(trailing) = buf.get(parsed.head_end..) {
            if !trailing.is_empty() && upstream.write_all(trailing).await.is_err() {
                return;
            }
        }
    } else if let Some(rewritten_line) = &parsed.request_line_rewrite {
        let head_str = std::str::from_utf8(buf.get(..parsed.head_end).unwrap_or(&[])).unwrap_or("");
        let mut rebuilt = format!("{rewritten_line}\r\n");
        for line in head_str.split("\r\n").skip(1) {
            if line.is_empty() {
                continue;
            }
            if line
                .split_once(':')
                .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case("proxy-authorization"))
            {
                continue;
            }
            rebuilt.push_str(line);
            rebuilt.push_str("\r\n");
        }
        rebuilt.push_str("\r\n");
        if upstream.write_all(rebuilt.as_bytes()).await.is_err() {
            return;
        }
        if let Some(trailing) = buf.get(parsed.head_end..) {
            if !trailing.is_empty() && upstream.write_all(trailing).await.is_err() {
                return;
            }
        }
    }

    if let Ok((tx_bytes, rx_bytes)) =
        tokio::io::copy_bidirectional(&mut client, &mut upstream).await
    {
        if let Ok(mut guard) = stats.lock() {
            let entry = guard.bytes_by_host.entry(parsed.host).or_insert(0);
            *entry = entry.saturating_add(tx_bytes).saturating_add(rx_bytes);
        }
    }
}

async fn resolve_target(
    host: &str,
    port: u16,
    allow_private: bool,
    cfg: &ProxyConfig,
) -> Result<SocketAddr, &'static str> {
    if let Some(&override_addr) = cfg.host_overrides.get(host) {
        if !allow_private && is_forbidden_ip(override_addr.ip()) {
            return Err("HTTP/1.1 403 Forbidden\r\n\r\nprivate IP destination blocked\n");
        }
        return Ok(override_addr);
    }
    let addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| "HTTP/1.1 502 Bad Gateway\r\n\r\nDNS lookup failed\n")?;
    let mut chosen = None;
    for addr in addrs {
        if !allow_private && is_forbidden_ip(addr.ip()) {
            return Err("HTTP/1.1 403 Forbidden\r\n\r\nprivate IP destination blocked\n");
        }
        if chosen.is_none() {
            chosen = Some(addr);
        }
    }
    chosen.ok_or("HTTP/1.1 502 Bad Gateway\r\n\r\nno DNS addresses\n")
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

fn record_denied(stats: &Arc<Mutex<ProxyStats>>) {
    if let Ok(mut g) = stats.lock() {
        g.denied_requests = g.denied_requests.saturating_add(1);
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_host_port(authority: &str) -> Option<(String, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (ip, after) = rest.split_once("]:")?;
        let port = after.parse::<u16>().ok()?;
        return Some((ip.to_string(), port));
    }
    let (host, port_s) = authority.rsplit_once(':')?;
    if host.is_empty() {
        return None;
    }
    let port = port_s.parse::<u16>().ok()?;
    Some((host.to_string(), port))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn private_and_loopback_ips_are_blocked() {
        assert!(is_forbidden_ip("127.0.0.1".parse().unwrap()));
        assert!(is_forbidden_ip("10.0.0.1".parse().unwrap()));
        assert!(is_forbidden_ip("169.254.169.254".parse().unwrap()));
        assert!(is_forbidden_ip("::1".parse().unwrap()));
        assert!(is_forbidden_ip("fe80::1".parse().unwrap()));
        assert!(!is_forbidden_ip("1.1.1.1".parse().unwrap()));
        assert!(!is_forbidden_ip("8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn parses_connect_and_plain_http_with_auth() {
        let auth = base64::engine::general_purpose::STANDARD.encode("yunta:secret-tok");
        let req = format!(
            "CONNECT api.anthropic.com:443 HTTP/1.1\r\nHost: api.anthropic.com:443\r\nProxy-Authorization: Basic {auth}\r\n\r\n"
        );
        let parsed = parse_proxy_request(req.as_bytes()).unwrap().unwrap();
        assert!(parsed.is_connect);
        assert_eq!(parsed.host, "api.anthropic.com");
        assert_eq!(parsed.port, 443);
        assert!(check_proxy_auth(parsed.proxy_auth.as_deref(), "secret-tok"));
        assert!(!check_proxy_auth(parsed.proxy_auth.as_deref(), "wrong"));
    }

    proptest! {
        #[test]
        fn proxy_request_parser_never_panics_on_arbitrary_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
            let _ = parse_proxy_request(&bytes);
        }
    }
}
