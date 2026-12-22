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

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use rustls_pki_types::pem::PemObject;
use rustls_pki_types::CertificateDer;
use serde::{de::DeserializeOwned, Serialize};
use yunta_domain::id::DecisionId;
use yunta_protocol::error::{ErrorCode, ProtocolError};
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
            let der = cert.map_err(|err| {
                ProtocolError::invalid("invalid_ca_cert", format!("invalid root CA PEM: {err}"))
            })?;
            store.add(der.clone()).map_err(|err| {
                ProtocolError::invalid("invalid_ca_cert", format!("cannot trust root CA: {err}"))
            })?;
            extra_roots.push(der);
        }
        if extra_roots.is_empty() {
            return Err(ProtocolError::invalid(
                "invalid_ca_cert",
                "root CA PEM bundle contains no certificates",
            ));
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
        let parsed: InitializeResult = serde_json::from_value(init_resp)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string()))?;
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

    /// Queries canonical decision review places opened on Web or bridges for `decision_id`,
    /// optionally resolving an external bridge account `(provider, external_user_id)` via
    /// the daemon's identity mappings.
    pub async fn get_opened_places(
        &self,
        decision_id: &DecisionId,
        provider: Option<&str>,
        external_user_id: Option<&str>,
    ) -> Result<BTreeSet<String>, ProtocolError> {
        let mut url = reqwest::Url::parse(&format!("{}/internal/opened-places", self.base_url))
            .map_err(|e| ProtocolError::internal(format!("invalid opened-places URL: {e}")))?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("decision_id", decision_id.as_str());
            if let Some(p) = provider.map(str::trim).filter(|s| !s.is_empty()) {
                qp.append_pair("provider", p);
            }
            if let Some(u) = external_user_id.map(str::trim).filter(|s| !s.is_empty()) {
                qp.append_pair("external_user_id", u);
            }
        }
        let resp = self
            .http
            .get(url)
            .header("authorization", format!("Bearer {}", self.bearer_token))
            .header("x-yunta-surface", self.surface_header)
            .send()
            .await
            .map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("http"),
                    format!("failed querying opened places: {e}"),
                )
            })?;
        if !resp.status().is_success() {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("http"),
                format!("opened-places query returned HTTP {}", resp.status()),
            ));
        }
        let val: serde_json::Value = resp.json().await.map_err(|e| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("decode"),
                format!("invalid opened-places JSON: {e}"),
            )
        })?;
        Ok(val
            .get("places")
            .and_then(serde_json::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Records a canonical decision review `place` opened on a bridge for `decision_id` so
    /// Web and bridge confirmation modals share consistent inspection state.
    pub async fn record_opened_place(
        &self,
        decision_id: &DecisionId,
        place: &str,
        provider: Option<&str>,
        external_user_id: Option<&str>,
    ) -> Result<BTreeSet<String>, ProtocolError> {
        let url = format!("{}/internal/opened-places", self.base_url);
        let body = serde_json::json!({
            "decision_id": decision_id.as_str(),
            "place": place,
            "provider": provider,
            "external_user_id": external_user_id,
        });
        let resp = self
            .http
            .post(url)
            .header("authorization", format!("Bearer {}", self.bearer_token))
            .header("x-yunta-surface", self.surface_header)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("http"),
                    format!("failed recording opened place: {e}"),
                )
            })?;
        if !resp.status().is_success() {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("http"),
                format!("opened-places update returned HTTP {}", resp.status()),
            ));
        }
        let val: serde_json::Value = resp.json().await.map_err(|e| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("decode"),
                format!("invalid opened-places response JSON: {e}"),
            )
        })?;
        Ok(val
            .get("places")
            .and_then(serde_json::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Calls `method` with typed `params` and deserializes the typed response `R`.
    pub async fn call<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<R, ProtocolError> {
        let raw_params = serde_json::to_value(params)
            .map_err(|e| ProtocolError::invalid("serialize_params", e.to_string()))?;
        let req = self.build_request(method, raw_params);
        let val = self.send_raw(req).await?;
        serde_json::from_value(val)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string()))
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
        let (status, body) = self.raw_get("/healthz").await?;
        if !(200..300).contains(&status) {
            return Err(map_http_status_error(status, &body));
        }
        serde_json::from_slice(&body)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string()))
    }

    /// Queries `GET /metrics` on the remote server and returns the OpenMetrics text payload.
    pub async fn get_metrics(&self) -> Result<String, ProtocolError> {
        let (status, body) = self.raw_get("/metrics").await?;
        if !(200..300).contains(&status) {
            return Err(map_http_status_error(status, &body));
        }
        String::from_utf8(body)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("utf8"), e.to_string()))
    }

    async fn raw_get(&self, path: &str) -> Result<(u16, Vec<u8>), ProtocolError> {
        let url = format!("{}{path}", self.base_url);
        let mut req = self.http.get(&url);
        if !self.bearer_token.is_empty() {
            req = req.bearer_auth(&self.bearer_token);
        }
        let resp = req.send().await.map_err(|e| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("server_unreachable"),
                format!("cannot reach server `{}`: {e}", self.base_url),
            )
        })?;
        let status = resp.status().as_u16();
        let body = resp
            .bytes()
            .await
            .map_err(|e| {
                ProtocolError::new(ErrorCode::Unavailable, Some("http_body"), e.to_string())
            })?
            .to_vec();
        Ok((status, body))
    }

    async fn send_raw(
        &self,
        req: yunta_protocol::rpc::RpcRequest,
    ) -> Result<serde_json::Value, ProtocolError> {
        let body = serde_json::to_vec(&req)
            .map_err(|e| ProtocolError::invalid("serialize_request", e.to_string()))?;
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
        let resp = builder.send().await.map_err(|e| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("server_unreachable"),
                format!("cannot connect to server `{}`: {e}", self.base_url),
            )
        })?;
        let status = resp.status().as_u16();
        let resp_body = resp.bytes().await.map_err(|e| {
            ProtocolError::new(ErrorCode::Unavailable, Some("http_body"), e.to_string())
        })?;

        if let Ok(RpcFrame::Response(rpc_resp)) = parse_frame(&resp_body) {
            return ClientCore::unwrap_response(rpc_resp);
        }
        if !(200..300).contains(&status) {
            return Err(map_http_status_error(status, &resp_body));
        }
        match parse_frame(&resp_body)? {
            RpcFrame::Response(rpc_resp) => ClientCore::unwrap_response(rpc_resp),
            _ => Err(ProtocolError::new(
                ErrorCode::Internal,
                Some("unexpected_frame"),
                "expected JSON-RPC response frame",
            )),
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
            "tls_pem_io",
            format!("cannot read `{var_name}` file `{trimmed}`: {err}"),
        )
    })?;
    Ok(Some(bytes))
}

pub(crate) fn build_http_client(
    ca_bundle: &ClientCaBundle,
    client_identity_pem: Option<&[u8]>,
) -> Result<reqwest::Client, ProtocolError> {
    let init_failed = |err: reqwest::Error| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("http_client_init"),
            format!("failed to initialize HTTP/TLS client: {err}"),
        )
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
        let identity = reqwest::Identity::from_pem(id_pem).map_err(|err| {
            ProtocolError::invalid(
                "invalid_client_identity",
                format!("invalid mTLS client identity PEM: {err}"),
            )
        })?;
        builder = builder.identity(identity);
    }
    builder.build().map_err(init_failed)
}

fn map_http_status_error(status: u16, body: &[u8]) -> ProtocolError {
    let text = String::from_utf8_lossy(body).trim().to_string();
    let msg = if text.is_empty() {
        format!("remote server returned HTTP {status}")
    } else {
        format!("remote server returned HTTP {status}: {text}")
    };
    let code = match status {
        401 => ErrorCode::Unauthenticated,
        403 => ErrorCode::Forbidden,
        400 | 413 => ErrorCode::Invalid,
        404 => ErrorCode::NotFound,
        409 => ErrorCode::Conflict,
        _ => ErrorCode::Unavailable,
    };
    ProtocolError::new(code, Some("http_status"), msg)
}

pub(crate) fn normalize_base_url(raw: &str) -> Result<String, ProtocolError> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(ProtocolError::invalid(
            "invalid_server_url",
            "remote server endpoint cannot be empty",
        ));
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = url::Url::parse(&candidate).map_err(|err| {
        ProtocolError::invalid(
            "invalid_server_url",
            format!("invalid server URL `{trimmed}`: {err}"),
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(ProtocolError::invalid(
            "unsupported_scheme",
            format!("unsupported server URL scheme `{trimmed}`; expected `https://` or `http://`"),
        ));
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
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let err = HttpClient::connect_with_tls_pem(
            &format!("http://127.0.0.1:{port}"),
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
}
