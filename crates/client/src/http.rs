//! Cross-platform HTTP/HTTPS JSON-RPC 2.0 transport with TLS 1.3 (`rustls`),
//! connection pooling, and bearer authentication for [`crate::core::ClientCore`].
//!
//! Works identically on macOS, Linux, and Windows over TCP/TLS without platform-specific
//! socket dependencies.
//!
//! It also owns the trust store of every client-side process (CLI and SDK calls to a server,
//! bridges, the worker, `yunta login`): [`ClientCaBundle`] reads the roots [`CA_CERT_ENV`] names
//! and [`http_client_builder`] starts every HTTP client those processes build, so each trusts the
//! system's roots plus that one file. The websocket client takes the same roots.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use rustls_pki_types::pem::PemObject;
use rustls_pki_types::CertificateDer;
use serde::{de::DeserializeOwned, Serialize};
use yunta_protocol::error::{rule, ErrorCode, ProtocolError};
use yunta_protocol::methods::{Capability, InitializeResult, Role, PROTOCOL_VERSION};
use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcId, RpcRequest};
use yunta_protocol::views::RunViewSurface;

use crate::core::ClientCore;

/// TCP/TLS connect timeout in seconds for remote server HTTP clients.
const DEFAULT_HTTP_CONNECT_TIMEOUT_SECS: u64 = 10;

/// Per-request timeout in seconds for remote JSON-RPC HTTP calls.
const DEFAULT_HTTP_REQUEST_TIMEOUT_SECS: u64 = 60;

/// First request ID assigned after `initialize` (which uses ID `1`).
const FIRST_POST_INIT_RPC_ID: i64 = 2;

/// Maximum characters kept when summarizing a short plain-text HTTP error body.
const MAX_HTTP_PLAIN_TEXT_BODY_CHARS: usize = 160;

/// The environment variable naming the PEM file of extra roots every client-side process trusts.
pub const CA_CERT_ENV: &str = "YUNTA_CA_CERT";

/// The roots a client-side process trusts: the system's plus the PEM file [`CA_CERT_ENV`] names.
/// Not `yunta_sandbox::ca_bundle::CaBundle`: that one is the daemon's, read from
/// `network.ca_bundle`, while a client-side process may run where no host config exists.
#[derive(Debug, Clone, Default)]
pub struct ClientCaBundle {
    extra_roots: Vec<CertificateDer<'static>>,
}

impl ClientCaBundle {
    /// Reads the roots [`CA_CERT_ENV`] names; only the system's when it is unset or blank.
    pub async fn from_env() -> Result<Self, ProtocolError> {
        match load_env_pem(CA_CERT_ENV).await? {
            Some(pem) => Self::from_pem(&pem),
            None => Ok(Self::default()),
        }
    }

    /// Parses a PEM bundle of root certificates, refusing one with no certificate or with a
    /// certificate a TLS client cannot trust as a root.
    pub fn from_pem(pem: &[u8]) -> Result<Self, ProtocolError> {
        let mut store = rustls::RootCertStore::empty();
        let mut extra_roots = Vec::new();
        for cert in CertificateDer::pem_slice_iter(pem) {
            let der = cert.map_err(|_| {
                ProtocolError::invalid(
                    "invalid_ca_cert",
                    "Root CA PEM bundle contains malformed certificate data.",
                )
                .with_fix("Verify the CA file contains valid PEM-encoded X.509 certificates.")
            })?;
            store.add(der.clone()).map_err(|_| {
                ProtocolError::invalid(
                    "invalid_ca_cert",
                    "Root CA PEM bundle contains a certificate that cannot be trusted as a root.",
                )
                .with_fix("Provide a valid root CA certificate in PEM format.")
            })?;
            extra_roots.push(der);
        }
        if extra_roots.is_empty() {
            return Err(ProtocolError::invalid(
                "invalid_ca_cert",
                "Root CA PEM bundle contains no certificates.",
            )
            .with_fix("Provide a PEM file with at least one root CA certificate."));
        }
        Ok(Self { extra_roots })
    }

    /// The roots trusted on top of the system's, in file order.
    #[must_use]
    pub fn extra_roots(&self) -> &[CertificateDer<'static>] {
        &self.extra_roots
    }
}

/// Starts an HTTP client of a client-side process: it trusts the system's roots plus `ca_bundle`.
/// Not `yunta_engine::trust::http_client_builder`: that one starts the daemon's clients.
/// Fails when the client library refuses one of the bundle's roots, so no client trusts fewer
/// roots than the bundle names.
pub fn http_client_builder(ca_bundle: &ClientCaBundle) -> reqwest::Result<reqwest::ClientBuilder> {
    let roots = ca_bundle
        .extra_roots
        .iter()
        .map(|der| reqwest::Certificate::from_der(der))
        .collect::<reqwest::Result<Vec<_>>>()?;
    Ok(reqwest::Client::builder().tls_certs_merge(roots))
}

/// Cross-platform HTTP/HTTPS JSON-RPC 2.0 client talking to a remote Yunta server.
pub struct HttpClient {
    next_id: AtomicI64,
    base_url: String,
    bearer_token: String,
    surface_header: &'static str,
    server_info: InitializeResult,
    http: reqwest::Client,
}

impl HttpClient {
    /// Connects to `endpoint` (`https://host:port`, `http://host:port`, or bare `host:port`),
    /// authenticates with `bearer_token`, and completes the `initialize` handshake.
    ///
    /// Preserves `https://` strictly without ever downgrading to cleartext. Trusts the roots of
    /// [`ClientCaBundle::from_env`] for enterprise or self-signed deployments.
    pub async fn connect(
        endpoint: &str,
        bearer_token: &str,
        client_name: &str,
        client_version: &str,
        surface: RunViewSurface,
    ) -> Result<Self, ProtocolError> {
        let ca_bundle = ClientCaBundle::from_env().await?;
        let client_identity_pem = load_env_pem("YUNTA_CLIENT_IDENTITY_PEM").await?;
        Self::connect_with_trust(
            endpoint,
            bearer_token,
            &ca_bundle,
            client_identity_pem.as_deref(),
            client_name,
            client_version,
            surface,
        )
        .await
    }

    /// Connects to an HTTPS `endpoint` trusting an additional PEM root certificate `ca_pem`.
    pub async fn connect_with_ca_pem(
        endpoint: &str,
        bearer_token: &str,
        ca_pem: &[u8],
        client_name: &str,
        client_version: &str,
        surface: RunViewSurface,
    ) -> Result<Self, ProtocolError> {
        Self::connect_with_tls_pem(
            endpoint,
            bearer_token,
            Some(ca_pem),
            None,
            client_name,
            client_version,
            surface,
        )
        .await
    }

    /// Connects to `endpoint` with optional custom root CA PEM and optional mTLS client identity PEM.
    pub async fn connect_with_tls_pem(
        endpoint: &str,
        bearer_token: &str,
        ca_pem: Option<&[u8]>,
        client_identity_pem: Option<&[u8]>,
        client_name: &str,
        client_version: &str,
        surface: RunViewSurface,
    ) -> Result<Self, ProtocolError> {
        let ca_bundle = match ca_pem {
            Some(pem) => ClientCaBundle::from_pem(pem)?,
            None => ClientCaBundle::default(),
        };
        Self::connect_with_trust(
            endpoint,
            bearer_token,
            &ca_bundle,
            client_identity_pem,
            client_name,
            client_version,
            surface,
        )
        .await
    }

    async fn connect_with_trust(
        endpoint: &str,
        bearer_token: &str,
        ca_bundle: &ClientCaBundle,
        client_identity_pem: Option<&[u8]>,
        client_name: &str,
        client_version: &str,
        surface: RunViewSurface,
    ) -> Result<Self, ProtocolError> {
        let base_url = normalize_base_url(endpoint)?;
        let http = build_http_client(ca_bundle, client_identity_pem)?;
        let surface_header = surface_wire_name(surface);
        let placeholder_info = InitializeResult {
            supports_criterion_scopes: false,
            can_link_accounts: false,
            protocol_version: PROTOCOL_VERSION,
            server_version: String::new(),
            capabilities: Vec::new(),
            actor_id: String::new(),
            role: Role::Viewer,
            build_id: None,
            exe_path: None,
            exe_fingerprint: None,
            maintenance_reason: None,
        };
        let mut core = ClientCore::new(client_name, client_version, surface);
        let init_req = core.build_initialize()?;
        let mut client = Self {
            next_id: AtomicI64::new(FIRST_POST_INIT_RPC_ID),
            base_url,
            bearer_token: bearer_token.to_string(),
            surface_header,
            server_info: placeholder_info,
            http,
        };
        let init_resp = client.send_raw(init_req).await?;
        let parsed: InitializeResult = serde_json::from_value(init_resp).map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("decode"),
                "Remote server returned an invalid initialize response.",
            )
            .with_fix("Verify the server URL points to a compatible Yunta server.")
        })?;
        client.server_info = parsed;
        Ok(client)
    }

    /// Server capabilities negotiated during `initialize`.
    pub fn capabilities(&self) -> &[Capability] {
        &self.server_info.capabilities
    }

    /// Full server metadata returned by the initial `initialize` handshake.
    #[must_use]
    pub fn server_info(&self) -> &InitializeResult {
        &self.server_info
    }

    /// Authenticated RBAC role negotiated during `initialize`.
    #[must_use]
    pub fn role(&self) -> Role {
        self.server_info.role
    }

    /// Returns the normalized base URL (`https://...` or `http://...`).
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Calls `method` with typed `params` and deserializes the typed response `R`.
    pub async fn call<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<R, ProtocolError> {
        let raw_params = serde_json::to_value(params).map_err(|_| {
            ProtocolError::invalid(
                "serialize_params",
                "Failed to encode RPC request parameters.",
            )
        })?;
        let req = self.build_request(method, raw_params);
        let val = self.send_raw(req).await?;
        serde_json::from_value(val).map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("decode"),
                "Remote server returned a response with an unexpected shape.",
            )
        })
    }

    /// Calls `method` with raw JSON params and returns the raw JSON result value.
    pub async fn call_raw(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, ProtocolError> {
        let req = self.build_request(method, params);
        self.send_raw(req).await
    }

    fn build_request(&self, method: &str, params: serde_json::Value) -> RpcRequest {
        let id = RpcId::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
        RpcRequest::new(id, method, params)
    }

    /// Queries `GET /healthz` on the remote server and returns the parsed JSON body.
    pub async fn get_healthz(&self) -> Result<serde_json::Value, ProtocolError> {
        let (status, headers, body) = self.raw_get("/healthz").await?;
        if !(200..300).contains(&status) {
            return Err(map_http_status_error(status, Some(&headers), &body));
        }
        serde_json::from_slice(&body).map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("decode"),
                "Remote server returned invalid health JSON.",
            )
        })
    }

    /// Queries `GET /metrics` on the remote server and returns the OpenMetrics text payload.
    pub async fn get_metrics(&self) -> Result<String, ProtocolError> {
        let (status, headers, body) = self.raw_get("/metrics").await?;
        if !(200..300).contains(&status) {
            return Err(map_http_status_error(status, Some(&headers), &body));
        }
        String::from_utf8(body).map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("utf8"),
                "Remote server returned non-UTF-8 metrics output.",
            )
        })
    }

    async fn raw_get(&self, path: &str) -> Result<(u16, http::HeaderMap, Vec<u8>), ProtocolError> {
        let url = format!("{}{path}", self.base_url);
        let mut req = self.http.get(&url);
        if !self.bearer_token.is_empty() {
            req = req.bearer_auth(&self.bearer_token);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| classify_reqwest_error(&self.base_url, &e))?;
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let body = resp
            .bytes()
            .await
            .map_err(|e| classify_reqwest_error(&self.base_url, &e))?
            .to_vec();
        Ok((status, headers, body))
    }

    async fn send_raw(
        &self,
        req: yunta_protocol::rpc::RpcRequest,
    ) -> Result<serde_json::Value, ProtocolError> {
        let body = serde_json::to_vec(&req).map_err(|_| {
            ProtocolError::invalid("serialize_request", "Failed to encode JSON-RPC request.")
        })?;
        let url = format!("{}/rpc", self.base_url);
        let mut builder = self
            .http
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("x-yunta-surface", self.surface_header)
            .body(body);
        if !self.bearer_token.is_empty() {
            builder = builder.bearer_auth(&self.bearer_token);
        }
        let resp = builder
            .send()
            .await
            .map_err(|e| classify_reqwest_error(&self.base_url, &e))?;
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let resp_body = resp
            .bytes()
            .await
            .map_err(|e| classify_reqwest_error(&self.base_url, &e))?;

        if !(200..300).contains(&status) {
            return Err(map_http_status_error(status, Some(&headers), &resp_body));
        }
        match parse_frame(&resp_body) {
            Ok(RpcFrame::Response(reply))
                if reply.id == req.id || (reply.id == RpcId::Null && reply.error.is_some()) =>
            {
                ClientCore::unwrap_response(reply)
            }
            _ => Err(unreadable_response()),
        }
    }
}

pub(crate) async fn load_env_pem(var_name: &str) -> Result<Option<Vec<u8>>, ProtocolError> {
    let Ok(raw_path) = std::env::var(var_name) else {
        return Ok(None);
    };
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let bytes = tokio::fs::read(trimmed).await.map_err(|err| {
        ProtocolError::invalid(
            rule::TLS_PEM_IO,
            format!(
                "Cannot read `{var_name}` file `{trimmed}` ({}).",
                crate::io_kind_description(err.kind())
            ),
        )
        .with_fix(format!(
            "Check that `{trimmed}` exists and is readable, or unset `{var_name}`."
        ))
    })?;
    Ok(Some(bytes))
}

pub(crate) fn build_http_client(
    ca_bundle: &ClientCaBundle,
    client_identity_pem: Option<&[u8]>,
) -> Result<reqwest::Client, ProtocolError> {
    let init_failed = |_| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("http_client_init"),
            "Failed to initialize HTTP/TLS client.",
        )
        .with_fix("Verify your system TLS trust store and `YUNTA_CA_CERT` configuration.")
    };
    let mut builder = http_client_builder(ca_bundle)
        .map_err(init_failed)?
        .connect_timeout(Duration::from_secs(DEFAULT_HTTP_CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(DEFAULT_HTTP_REQUEST_TIMEOUT_SECS))
        .tcp_nodelay(true)
        .min_tls_version(reqwest::tls::Version::TLS_1_3)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    if let Some(id_pem) = client_identity_pem {
        let identity = reqwest::Identity::from_pem(id_pem).map_err(|_| {
            ProtocolError::invalid(
                rule::INVALID_CLIENT_IDENTITY,
                "Client TLS identity PEM is invalid or incomplete.",
            )
            .with_fix("Verify `YUNTA_CLIENT_IDENTITY_PEM` contains a valid certificate and private key in PEM format.")
        })?;
        builder = builder.identity(identity);
    }
    builder.build().map_err(init_failed)
}

pub(crate) fn rustls_error_in<'a>(
    err: &'a (dyn std::error::Error + 'static),
) -> Option<&'a rustls::Error> {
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

fn io_error_kind_in(err: &(dyn std::error::Error + 'static)) -> Option<std::io::ErrorKind> {
    let mut current = Some(err);
    while let Some(e) = current {
        if let Some(io_err) = e.downcast_ref::<std::io::Error>() {
            return Some(io_err.kind());
        }
        current = e.source();
    }
    None
}

pub(crate) fn tls_error_to_protocol(target: &str, tls: &rustls::Error) -> ProtocolError {
    let problem = match tls {
        rustls::Error::InvalidCertificate(
            rustls::CertificateError::Expired | rustls::CertificateError::NotValidYet,
        ) => format!("TLS certificate for `{target}` is expired or not yet valid."),
        rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer) => {
            format!("TLS certificate for `{target}` is not trusted by this device.")
        }
        rustls::Error::InvalidCertificate(_) => {
            format!("TLS certificate verification failed for `{target}`.")
        }
        _ => format!("TLS handshake with `{target}` failed."),
    };
    ProtocolError::new(ErrorCode::Unavailable, Some(rule::TLS_UNTRUSTED), problem).with_fix(
        format!(
            "Verify the server's TLS certificate or set `{CA_CERT_ENV}` to the server's root CA PEM file."
        ),
    )
}

pub(crate) fn classify_reqwest_error(base_url: &str, err: &reqwest::Error) -> ProtocolError {
    if let Some(tls) = rustls_error_in(err) {
        return tls_error_to_protocol(base_url, tls);
    }
    if matches!(
        io_error_kind_in(err),
        Some(std::io::ErrorKind::NetworkUnreachable | std::io::ErrorKind::HostUnreachable)
    ) {
        return ProtocolError::new(
            ErrorCode::Unavailable,
            Some(rule::NETWORK_UNREACHABLE),
            format!("Network is unreachable when connecting to `{base_url}`."),
        )
        .with_fix("Check your network connection and server address.");
    }
    if err.is_connect() {
        let problem = if err.is_timeout() {
            format!("Timed out connecting to server `{base_url}`.")
        } else {
            format!("Cannot connect to server `{base_url}`.")
        };
        return ProtocolError::new(
            ErrorCode::Unavailable,
            Some(rule::SERVER_UNREACHABLE),
            problem,
        )
        .with_fix("Verify the server is running and reachable.");
    }
    if err.is_timeout() {
        return ProtocolError::new(
            ErrorCode::Unavailable,
            Some(rule::REQUEST_TIMEOUT),
            format!("Request to server `{base_url}` timed out."),
        )
        .with_fix("Check server load and network connectivity before retrying.");
    }
    if err.is_body() || err.is_decode() {
        return unreadable_response();
    }
    // A connection can close after the daemon reads the request but before any headers arrive.
    ProtocolError::new(
        ErrorCode::Unavailable,
        Some(rule::DAEMON_DISCONNECTED),
        "The connection closed before the server replied.",
    )
    .with_fix("Check whether the operation took effect before retrying.")
}

fn unreadable_response() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Unavailable,
        Some(rule::HTTP_BODY),
        "The server response could not be read.",
    )
    .with_fix("Check whether the operation took effect before retrying.")
}

pub(crate) fn parse_retry_after_ms(headers: &http::HeaderMap, now: jiff::Timestamp) -> Option<u64> {
    let raw = headers
        .get(http::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(secs.saturating_mul(1_000));
    }
    let parsed = jiff::fmt::rfc2822::DateTimeParser::new()
        .parse_timestamp(raw)
        .ok()
        .or_else(|| {
            jiff::fmt::strtime::parse("%a, %d %b %Y %H:%M:%S GMT", raw)
                .ok()
                .and_then(|tm| tm.to_datetime().ok())
                .and_then(|dt| jiff::tz::Offset::UTC.to_timestamp(dt).ok())
        })?;
    let delta_ms = parsed.as_millisecond().saturating_sub(now.as_millisecond());
    Some(u64::try_from(delta_ms.max(0)).unwrap_or(0))
}

pub(crate) fn format_retry_wait(ms: u64) -> String {
    if ms == 0 {
        return "a moment".to_string();
    }
    if ms < 1_000 {
        return format!("{ms} ms");
    }
    if ms.is_multiple_of(1_000) {
        let secs = ms / 1_000;
        return if secs == 1 {
            "1 second".to_string()
        } else {
            format!("{secs} seconds")
        };
    }
    format!("{:.1} seconds", (ms as f64) / 1_000.0)
}

pub(crate) fn try_parse_protocol_error_body(body: &[u8]) -> Option<ProtocolError> {
    if let Ok(RpcFrame::Response(rpc_resp)) = parse_frame(body) {
        if let Some(rpc_err) = rpc_resp.error {
            return Some(rpc_err.data);
        }
    }
    if let Ok(proto) = serde_json::from_slice::<ProtocolError>(body) {
        return Some(proto);
    }
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_slice::<serde_json::Value>(body) {
        if let Some(err_val) = map.get("error") {
            if let Ok(proto) = serde_json::from_value::<ProtocolError>(err_val.clone()) {
                return Some(proto);
            }
        }
    }
    None
}

pub(crate) fn looks_like_html(text: &str) -> bool {
    let lower = text.trim_start().to_ascii_lowercase();
    lower.starts_with("<!doctype")
        || lower.starts_with("<html")
        || lower.contains("<head>")
        || lower.contains("<body>")
        || lower.contains("<h1>")
        || lower.contains("<title>")
}

pub(crate) fn bounded_plain_text_body(body: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    if trimmed.is_empty() || looks_like_html(trimmed) || trimmed.contains("</") {
        return None;
    }
    let collapsed: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    if collapsed.chars().count() <= MAX_HTTP_PLAIN_TEXT_BODY_CHARS {
        return Some(collapsed);
    }
    let mut end_byte = 0usize;
    for (idx, (byte_idx, ch)) in collapsed.char_indices().enumerate() {
        if idx >= MAX_HTTP_PLAIN_TEXT_BODY_CHARS.saturating_sub(3) {
            break;
        }
        end_byte = byte_idx + ch.len_utf8();
    }
    let prefix = collapsed.get(..end_byte).unwrap_or("");
    Some(format!("{prefix}..."))
}

pub(crate) fn map_http_status_error(
    status: u16,
    headers: Option<&http::HeaderMap>,
    body: &[u8],
) -> ProtocolError {
    if let Some(mut proto) = try_parse_protocol_error_body(body) {
        if status == 429 && proto.retry_after_ms.is_none() {
            if let Some(ms) = headers.and_then(|h| parse_retry_after_ms(h, jiff::Timestamp::now()))
            {
                proto = proto.with_retry_after_ms(ms);
            }
        }
        return proto;
    }

    match status {
        401 => ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some(rule::HTTP_STATUS),
            "Authentication failed or your session token expired (HTTP 401).",
        )
        .with_fix("Sign in again with `yunta login` or set a valid `YUNTA_TOKEN`."),
        403 => ProtocolError::new(
            ErrorCode::Forbidden,
            Some(rule::HTTP_STATUS),
            "Access denied by the remote server (HTTP 403).",
        )
        .with_fix(
            "Verify your account permissions or token scope, or sign in again with `yunta login`.",
        ),
        429 => {
            let retry_after_ms =
                headers.and_then(|h| parse_retry_after_ms(h, jiff::Timestamp::now()));
            let err = ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::RATE_LIMITED),
                "Remote server rate limit exceeded (HTTP 429).",
            );
            if let Some(ms) = retry_after_ms {
                err.with_retry_after_ms(ms)
                    .with_fix(format!("Wait {} before retrying.", format_retry_wait(ms)))
            } else {
                err.with_fix("Wait briefly before retrying.")
            }
        }
        408 | 504 => ProtocolError::new(
            ErrorCode::Unavailable,
            Some(rule::REQUEST_TIMEOUT),
            format!("Remote server request timed out (HTTP {status})."),
        )
        .with_fix("Retry the request, or check network connectivity and server load."),
        500 => ProtocolError::new(
            ErrorCode::Unavailable,
            Some(rule::HTTP_STATUS),
            "Remote server failed to process the request (HTTP 500).",
        )
        .with_fix("Retry in a moment, or inspect the remote server logs."),
        502 | 503 => ProtocolError::new(
            ErrorCode::Unavailable,
            Some(rule::SERVER_UNREACHABLE),
            format!("Remote server is temporarily unavailable (HTTP {status})."),
        )
        .with_fix("Retry in a moment, or verify the remote server and proxy are running."),
        400 | 413 => {
            let problem = match bounded_plain_text_body(body) {
                Some(snippet) => {
                    format!("Remote server rejected the request (HTTP {status}): {snippet}")
                }
                None => format!("Remote server rejected the request (HTTP {status})."),
            };
            ProtocolError::new(ErrorCode::Invalid, Some(rule::HTTP_STATUS), problem)
        }
        404 => ProtocolError::new(
            ErrorCode::NotFound,
            Some(rule::HTTP_STATUS),
            "Requested endpoint was not found on the remote server (HTTP 404).",
        )
        .with_fix("Verify the configured server URL points to a compatible Yunta server."),
        409 => ProtocolError::new(
            ErrorCode::Conflict,
            Some(rule::HTTP_STATUS),
            "Remote server reported a resource conflict (HTTP 409).",
        )
        .with_fix("Refresh the state and retry."),
        _ => {
            let problem = match bounded_plain_text_body(body) {
                Some(snippet) => format!("Remote server returned HTTP {status}: {snippet}"),
                None => format!("Remote server returned HTTP {status}."),
            };
            ProtocolError::new(ErrorCode::Unavailable, Some(rule::HTTP_STATUS), problem)
        }
    }
}

pub(crate) fn normalize_base_url(raw: &str) -> Result<String, ProtocolError> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(ProtocolError::invalid(
            "invalid_server_url",
            "Remote server endpoint cannot be empty.",
        )
        .with_fix("Specify an `https://` or `http://` server URL."));
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = url::Url::parse(&candidate).map_err(|_| {
        ProtocolError::invalid(
            "invalid_server_url",
            format!("Server URL `{trimmed}` is not valid."),
        )
        .with_fix("Use an `https://` or `http://` server URL.")
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(ProtocolError::invalid(
            "unsupported_scheme",
            format!("Unsupported server URL scheme `{trimmed}`."),
        )
        .with_fix("Use an `https://` or `http://` server URL."));
    }
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

pub(crate) const fn surface_wire_name(surface: RunViewSurface) -> &'static str {
    match surface {
        RunViewSurface::Cli => "cli",
        RunViewSurface::Mcp => "mcp",
        RunViewSurface::Tui => "tui",
        RunViewSurface::Web => "web",
        RunViewSurface::Desktop => "desktop",
        RunViewSurface::Bridge => "bridge",
        RunViewSurface::Engine => "cli",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_base_url_preserves_https_and_normalizes_bare_host_port() {
        assert_eq!(
            normalize_base_url("http://127.0.0.1:8443/").ok().as_deref(),
            Some("http://127.0.0.1:8443")
        );
        assert_eq!(
            normalize_base_url("https://yunta.internal:9443/")
                .ok()
                .as_deref(),
            Some("https://yunta.internal:9443")
        );
        assert_eq!(
            normalize_base_url("HTTPS://yunta.internal:9443/")
                .ok()
                .as_deref(),
            Some("https://yunta.internal:9443")
        );
        assert_eq!(
            normalize_base_url("127.0.0.1:8080").ok().as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert!(normalize_base_url("ftp://yunta.internal:21").is_err());
        assert!(normalize_base_url("   ").is_err());
    }

    /// A server address nothing listens at is a daemon no call reached.
    #[tokio::test]
    async fn an_address_nothing_listens_at_is_a_daemon_no_call_reached() {
        let err = HttpClient::connect_with_tls_pem(
            "http://127.0.0.1:1",
            "",
            None,
            None,
            "yunta",
            "test",
            RunViewSurface::Cli,
        )
        .await
        .err()
        .expect("nothing listens at the address");
        assert_eq!(err.rule.as_deref(), Some("server_unreachable"), "{err:?}");
        assert!(crate::reached_no_daemon(&err));
    }

    #[test]
    fn client_ca_bundle_rejects_empty_or_comment_only_ca_pem_bundle() {
        let err = ClientCaBundle::from_pem(b"# comment only, no PEM blocks\n").unwrap_err();
        assert_eq!(err.code, ErrorCode::Invalid);
        assert_eq!(err.rule.as_deref(), Some("invalid_ca_cert"));
    }

    /// A peer that reads the request and then drops or corrupts its reply may already
    /// have acted on the request.
    #[tokio::test]
    async fn a_lost_or_unrelated_reply_is_not_a_failure_to_connect() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        for (body, expected_rule) in [
            (None, rule::DAEMON_DISCONNECTED),
            (Some("{"), rule::HTTP_BODY),
            (
                Some(r#"{"jsonrpc":"2.0","id":99,"result":null}"#),
                rule::HTTP_BODY,
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let peer = async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(stream);
                let mut length = None;
                loop {
                    let mut header = String::new();
                    assert!(socket.read_line(&mut header).await.unwrap() > 0);
                    if header == "\r\n" {
                        break;
                    }
                    if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        length = Some(value.trim().parse().unwrap());
                    }
                }
                socket
                    .read_exact(&mut vec![0; length.unwrap()])
                    .await
                    .unwrap();
                if let Some(body) = body {
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    socket.get_mut().write_all(reply.as_bytes()).await.unwrap();
                }
            };
            let connect = HttpClient::connect_with_tls_pem(
                &endpoint,
                "",
                None,
                None,
                "test",
                "test",
                RunViewSurface::Cli,
            );
            let (result, ()) = tokio::join!(connect, peer);
            let error = result.err().expect("the daemon never confirms the request");
            assert!(!crate::reached_no_daemon(&error), "{error}");
            assert_eq!(error.rule.as_deref(), Some(expected_rule), "{error}");
            assert!(error.fix.is_some());
        }
    }

    #[test]
    fn map_http_status_error_parses_protocol_json_suppresses_html_and_maps_statuses() {
        // 1. Structured ProtocolError JSON is preserved directly.
        let proto = ProtocolError::refused(rule::POLICY_DENIED, "Org policy blocked this run.")
            .with_fix("Request an override.");
        let proto_bytes = serde_json::to_vec(&proto).unwrap();
        let parsed = map_http_status_error(403, None, &proto_bytes);
        assert_eq!(parsed.code, ErrorCode::Refused);
        assert_eq!(parsed.rule.as_deref(), Some(rule::POLICY_DENIED));
        assert_eq!(parsed.problem, "Org policy blocked this run.");
        assert_eq!(parsed.fix.as_deref(), Some("Request an override."));

        // 2. Raw 502 HTML gateway page is completely suppressed.
        let html_502 = b"<!DOCTYPE html><html><head><title>502 Bad Gateway</title></head><body><h1>502 Bad Gateway</h1><p>nginx/1.25</p></body></html>";
        let err_502 = map_http_status_error(502, None, html_502);
        assert_eq!(err_502.code, ErrorCode::Unavailable);
        assert_eq!(err_502.rule.as_deref(), Some(rule::SERVER_UNREACHABLE));
        assert!(!err_502.problem.contains('<'));
        assert!(!err_502.problem.contains("nginx"));
        assert!(err_502.fix.is_some());

        // 3. 401 and 403 advise `yunta login` / `YUNTA_TOKEN`.
        let err_401 = map_http_status_error(401, None, b"unauthorized");
        assert_eq!(err_401.code, ErrorCode::Unauthenticated);
        let fix_401 = err_401.fix.as_deref().unwrap();
        assert!(fix_401.contains("yunta login") && fix_401.contains("YUNTA_TOKEN"));

        let err_403 = map_http_status_error(403, None, b"forbidden");
        assert_eq!(err_403.code, ErrorCode::Forbidden);
        assert!(err_403.fix.as_deref().unwrap().contains("yunta login"));

        // 4. 429 parses integer `Retry-After` seconds into `retry_after_ms`.
        let mut headers = http::HeaderMap::new();
        headers.insert(http::header::RETRY_AFTER, "45".parse().unwrap());
        let err_429 = map_http_status_error(429, Some(&headers), b"rate limited");
        assert_eq!(err_429.code, ErrorCode::Unavailable);
        assert_eq!(err_429.rule.as_deref(), Some(rule::RATE_LIMITED));
        assert_eq!(err_429.retry_after_ms, Some(45_000));
        assert!(err_429.fix.as_deref().unwrap().contains("45 seconds"));

        // 5. 429 HTTP-date `Retry-After` parses into `retry_after_ms` relative to `now`.
        let now = "2026-12-29T06:00:00Z".parse::<jiff::Timestamp>().unwrap();
        let mut date_headers = http::HeaderMap::new();
        date_headers.insert(
            http::header::RETRY_AFTER,
            "Tue, 29 Dec 2026 06:00:30 GMT".parse().unwrap(),
        );
        assert_eq!(parse_retry_after_ms(&date_headers, now), Some(30_000));
        let mut past_headers = http::HeaderMap::new();
        past_headers.insert(
            http::header::RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(parse_retry_after_ms(&past_headers, now), Some(0));

        // 6. 408/504 -> REQUEST_TIMEOUT; 500 -> Unavailable/HTTP_STATUS.
        let err_504 = map_http_status_error(504, None, b"gateway timeout");
        assert_eq!(err_504.code, ErrorCode::Unavailable);
        assert_eq!(err_504.rule.as_deref(), Some(rule::REQUEST_TIMEOUT));

        let err_500 = map_http_status_error(500, None, b"internal error");
        assert_eq!(err_500.code, ErrorCode::Unavailable);
        assert_eq!(err_500.rule.as_deref(), Some(rule::HTTP_STATUS));
    }

    #[test]
    fn tls_error_classifier_advises_yunta_ca_cert_without_raw_rustls_debug() {
        let err = tls_error_to_protocol(
            "https://yunta.internal",
            &rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
        );
        assert_eq!(err.code, ErrorCode::Unavailable);
        assert_eq!(err.rule.as_deref(), Some(rule::TLS_UNTRUSTED));
        assert!(crate::reached_no_daemon(&err));
        assert!(err.fix.as_deref().unwrap().contains("YUNTA_CA_CERT"));
        assert!(!err.problem.contains("UnknownIssuer"));
    }

    #[tokio::test]
    async fn classify_reqwest_error_maps_timeout_to_request_timeout_without_raw_reqwest_text() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("local addr");
        let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
        let accept_task = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.expect("accept");
            let _ = hold_rx.await;
        });

        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(50))
            .no_proxy()
            .build()
            .expect("build reqwest client");
        let base_url = format!("http://{addr}");
        let reqwest_err = client
            .post(format!("{base_url}/rpc"))
            .body("{}")
            .send()
            .await
            .expect_err("stalled server must time out");
        let classified = classify_reqwest_error(&base_url, &reqwest_err);
        assert_eq!(classified.code, ErrorCode::Unavailable);
        assert_eq!(classified.rule.as_deref(), Some(rule::REQUEST_TIMEOUT));
        assert!(!crate::reached_no_daemon(&classified));
        assert!(!classified.problem.contains("reqwest"));
        assert!(!classified.problem.contains("error sending request"));

        let _ = hold_tx.send(());
        let _ = accept_task.await;
    }
}
