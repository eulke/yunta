//! Cross-platform OIDC client login implementing RFC 7636 PKCE Authorization
//! Code Flow (with an ephemeral loopback `axum` callback listener) and RFC 8628
//! Device Authorization Grant Flow (`--device`), using `url`, `reqwest`, `axum`,
//! `subtle`, `zeroize`, and `jiff`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Html;
use axum::routing::get;
use axum::Router;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::Deserialize;
use sha2::{Digest as Sha2Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use url::Url;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use zeroize::Zeroizing;

use crate::http::{
    bounded_plain_text_body, build_http_client, classify_reqwest_error, normalize_base_url,
    ClientCaBundle,
};

/// Random byte length for the PKCE `code_verifier` (256 bits -> 43 base64url chars).
const PKCE_VERIFIER_BYTES: usize = 32;

/// Random byte length for the OAuth2 CSRF `state` nonce (128 bits).
const OAUTH_STATE_BYTES: usize = 16;

/// Default timeout in seconds waiting for the interactive browser OIDC callback (5 minutes).
pub const DEFAULT_PKCE_CALLBACK_TIMEOUT_SECS: u64 = 300;

/// Default device-flow polling interval in seconds when the provider omits `interval`.
const DEFAULT_DEVICE_POLL_INTERVAL_SECS: u64 = 5;

/// Default device-code lifetime in seconds when the provider omits `expires_in`.
const DEFAULT_DEVICE_EXPIRES_IN_SECS: u64 = 300;

/// Extra seconds added to polling interval when the provider responds with `slow_down`.
const DEVICE_SLOW_DOWN_INCREMENT_SECS: u64 = 5;

/// Parameters controlling an interactive OIDC login session (`yunta login`).
#[derive(Debug, Clone)]
pub struct OidcLoginOptions {
    /// Target remote Yunta server URL (`https://...` or `http://...`).
    pub server: String,
    /// Optional explicit OIDC issuer URL (discovered from `<server>/.well-known/yunta-oidc` if omitted).
    pub issuer: Option<String>,
    /// Optional explicit OIDC public client id (discovered from `<server>/.well-known/yunta-oidc` if omitted).
    pub client_id: Option<String>,
    /// Requested OAuth2 scopes (defaults to `"openid profile email"`).
    pub scope: Option<String>,
    /// Use RFC 8628 Device Authorization Grant instead of loopback PKCE redirect.
    pub device_flow: bool,
    /// Maximum wait time for the user to finish interactive authorization.
    pub callback_timeout: Duration,
}

impl OidcLoginOptions {
    /// Builds default login options targeting `server`.
    #[must_use]
    pub fn new(server: impl Into<String>) -> Self {
        Self {
            server: server.into(),
            issuer: None,
            client_id: None,
            scope: None,
            device_flow: false,
            callback_timeout: Duration::from_secs(DEFAULT_PKCE_CALLBACK_TIMEOUT_SECS),
        }
    }
}

/// User-facing prompt details emitted during RFC 8628 Device Authorization Grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceAuthPrompt {
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
}

/// Completed OIDC login result ready to persist in [`crate::credentials`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcLoginResult {
    pub server: String,
    pub issuer: String,
    pub client_id: String,
    pub token: String,
    pub expires_at_ms: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct ServerOidcDiscovery {
    enabled: bool,
    #[serde(default)]
    issuer: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ProviderMetadata {
    issuer: String,
    #[serde(default)]
    authorization_endpoint: Option<String>,
    token_endpoint: String,
    #[serde(default)]
    device_authorization_endpoint: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TokenEndpointResponse {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DeviceAuthResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    #[serde(default)]
    verification_uri_complete: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    interval: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct CallbackQuery {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

type CallbackResultSender = oneshot::Sender<Result<String, ProtocolError>>;

#[derive(Clone)]
struct CallbackState {
    expected_state: Arc<String>,
    result_tx: Arc<Mutex<Option<CallbackResultSender>>>,
}

/// Performs an end-to-end OIDC login (PKCE Authorization Code or Device Code Flow)
/// against the server's advertised issuer (or explicit `--issuer` / `--client-id`).
pub async fn run_oidc_login<FAuth, FDev>(
    opts: OidcLoginOptions,
    on_authorize_url: FAuth,
    on_device_prompt: FDev,
) -> Result<OidcLoginResult, ProtocolError>
where
    FAuth: FnOnce(&str),
    FDev: FnOnce(&DeviceAuthPrompt),
{
    let server_base = normalize_base_url(&opts.server)?;
    let http = build_http_client(&ClientCaBundle::from_env().await?, None)?;

    let (raw_issuer, client_id) = resolve_issuer_and_client(
        &http,
        &server_base,
        opts.issuer.as_deref(),
        opts.client_id.as_deref(),
    )
    .await?;
    let issuer = validate_oidc_url(&raw_issuer, &server_base, "issuer")?
        .as_str()
        .trim_end_matches('/')
        .to_string();

    let meta = fetch_provider_metadata(&http, &issuer).await?;
    let scope = opts
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("openid profile email");

    if opts.device_flow {
        run_device_flow(
            &http,
            &server_base,
            &issuer,
            &client_id,
            &meta,
            scope,
            opts.callback_timeout,
            on_device_prompt,
        )
        .await
    } else {
        run_pkce_flow(
            &http,
            &server_base,
            &issuer,
            &client_id,
            &meta,
            scope,
            opts.callback_timeout,
            on_authorize_url,
        )
        .await
    }
}

async fn resolve_issuer_and_client(
    http: &reqwest::Client,
    server_base: &str,
    explicit_issuer: Option<&str>,
    explicit_client_id: Option<&str>,
) -> Result<(String, String), ProtocolError> {
    let mut issuer = explicit_issuer
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty());
    let mut client_id = explicit_client_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if issuer.is_none() || client_id.is_none() {
        let disc_url = format!("{server_base}/.well-known/yunta-oidc");
        let resp = http
            .get(&disc_url)
            .send()
            .await
            .map_err(|err| classify_reqwest_error(server_base, &err))?;
        if resp.status().is_success() {
            let disc: ServerOidcDiscovery = resp.json().await.map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("oidc_discovery_invalid"),
                    "Server returned an invalid OIDC discovery response.",
                )
            })?;
            if disc.enabled {
                if issuer.is_none() {
                    issuer = disc
                        .issuer
                        .map(|s| s.trim().trim_end_matches('/').to_string())
                        .filter(|s| !s.is_empty());
                }
                if client_id.is_none() {
                    client_id = disc
                        .client_id
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                }
            }
        }
    }

    let issuer = issuer.ok_or_else(|| {
        ProtocolError::invalid(
            "missing_oidc_issuer",
            "Server does not advertise an OIDC issuer.",
        )
        .with_fix("Pass `--issuer <url>` or configure OIDC on the server.")
    })?;
    let client_id = client_id.unwrap_or_else(|| "yunta-cli".to_string());
    Ok((issuer, client_id))
}

async fn fetch_provider_metadata(
    http: &reqwest::Client,
    issuer: &str,
) -> Result<ProviderMetadata, ProtocolError> {
    let url = format!("{issuer}/.well-known/openid-configuration");
    let resp = http
        .get(&url)
        .send()
        .await
        .map_err(|err| classify_reqwest_error(issuer, &err))?;
    if !resp.status().is_success() {
        return Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("oidc_metadata_failed"),
            format!(
                "OIDC configuration `{url}` returned HTTP {}.",
                resp.status().as_u16()
            ),
        )
        .with_fix("Verify the OIDC issuer URL is reachable and properly configured."));
    }
    let mut meta: ProviderMetadata = resp.json().await.map_err(|_| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("oidc_metadata_invalid"),
            "OIDC provider returned invalid metadata JSON.",
        )
    })?;
    if meta.issuer.trim().trim_end_matches('/') != issuer {
        return Err(ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("oidc_issuer_mismatch"),
            format!(
                "OIDC metadata issuer `{}` does not match `{issuer}`.",
                meta.issuer
            ),
        )
        .with_fix("Verify `--issuer` matches the identity provider's configured issuer URL."));
    }
    meta.token_endpoint =
        validate_oidc_url(&meta.token_endpoint, issuer, "token_endpoint")?.to_string();
    if let Some(ref auth_ep) = meta.authorization_endpoint {
        meta.authorization_endpoint =
            Some(validate_oidc_url(auth_ep, issuer, "authorization_endpoint")?.to_string());
    }
    if let Some(ref dev_ep) = meta.device_authorization_endpoint {
        meta.device_authorization_endpoint =
            Some(validate_oidc_url(dev_ep, issuer, "device_authorization_endpoint")?.to_string());
    }
    Ok(meta)
}

fn validate_oidc_url(raw: &str, reference_url: &str, field: &str) -> Result<Url, ProtocolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(ProtocolError::invalid(
            "oidc_invalid_url",
            format!("OIDC `{field}` URL is empty or contains invalid characters."),
        ));
    }
    let parsed = Url::parse(trimmed).map_err(|_| {
        ProtocolError::invalid(
            "oidc_invalid_url",
            format!("OIDC `{field}` URL `{trimmed}` is not a valid URL."),
        )
    })?;
    let allow_http = reference_url.starts_with("http://");
    let scheme_ok = parsed.scheme() == "https" || (allow_http && parsed.scheme() == "http");
    if !scheme_ok || parsed.host_str().is_none() {
        return Err(ProtocolError::invalid(
            "oidc_invalid_url",
            format!("OIDC `{field}` URL `{trimmed}` uses an unsupported scheme."),
        )
        .with_fix("Use an `https://` URL matching the server scheme."));
    }
    Ok(parsed)
}

#[allow(clippy::too_many_arguments)]
async fn run_pkce_flow<FAuth>(
    http: &reqwest::Client,
    server_base: &str,
    issuer: &str,
    client_id: &str,
    meta: &ProviderMetadata,
    scope: &str,
    callback_timeout: Duration,
    on_authorize_url: FAuth,
) -> Result<OidcLoginResult, ProtocolError>
where
    FAuth: FnOnce(&str),
{
    let Some(ref auth_endpoint) = meta.authorization_endpoint else {
        return Err(ProtocolError::invalid(
            "oidc_no_auth_endpoint",
            "OIDC provider metadata does not advertise an authorization endpoint.",
        )
        .with_fix("Retry with `--device`."));
    };

    let code_verifier = Zeroizing::new(random_base64url(PKCE_VERIFIER_BYTES)?);
    let challenge_hash = Sha256::digest(code_verifier.as_bytes());
    let code_challenge = URL_SAFE_NO_PAD.encode(challenge_hash);
    let expected_state = random_base64url(OAUTH_STATE_BYTES)?;

    let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|err| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("callback_bind"),
            format!(
                "Cannot bind local OIDC callback listener ({}).",
                crate::io_kind_description(err.kind())
            ),
        )
        .with_fix(
            "Ensure loopback port binding is permitted on this device or retry with `--device`.",
        )
    })?;
    let port = listener
        .local_addr()
        .map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("callback_addr"),
                "Cannot determine local OIDC callback port.",
            )
        })?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");

    let mut auth_url = validate_oidc_url(auth_endpoint, issuer, "authorization_endpoint")?;
    auth_url
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("scope", scope)
        .append_pair("state", &expected_state)
        .append_pair("code_challenge", &code_challenge)
        .append_pair("code_challenge_method", "S256");

    let (result_tx, result_rx) = oneshot::channel::<Result<String, ProtocolError>>();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let state = CallbackState {
        expected_state: Arc::new(expected_state),
        result_tx: Arc::new(Mutex::new(Some(result_tx))),
    };
    let app = Router::new()
        .route("/callback", get(handle_pkce_callback))
        .with_state(state);
    let mut server_task = tokio::spawn(async move {
        // best-effort: serve the single-use loopback OIDC callback listener until shutdown.
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                // best-effort: wait for shutdown signal from the awaiting PKCE flow.
                let _ = shutdown_rx.await;
            })
            .await;
    });

    on_authorize_url(auth_url.as_str());

    let code = match tokio::time::timeout(callback_timeout, result_rx).await {
        Ok(Ok(res)) => {
            // best-effort: signal loopback callback server shutdown after receiving redirect.
            let _ = shutdown_tx.send(());
            if tokio::time::timeout(Duration::from_secs(2), &mut server_task)
                .await
                .is_err()
            {
                server_task.abort();
            }
            res?
        }
        Ok(Err(_)) => {
            // best-effort: stop loopback callback listener on channel close.
            let _ = shutdown_tx.send(());
            server_task.abort();
            return Err(ProtocolError::new(
                ErrorCode::Internal,
                Some("callback_closed"),
                "Loopback OIDC callback listener exited unexpectedly.",
            )
            .with_fix("Retry `yunta login`."));
        }
        Err(_) => {
            // best-effort: stop loopback callback listener after login timeout.
            let _ = shutdown_tx.send(());
            server_task.abort();
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("oidc_timeout"),
                "Timed out waiting for OIDC browser sign-in.",
            )
            .with_fix("Retry `yunta login` and finish sign-in in your browser."));
        }
    };

    let form_fields = [
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
        ("client_id", client_id),
        ("code_verifier", code_verifier.as_str()),
    ];
    let tok = exchange_token(http, &meta.token_endpoint, &form_fields).await?;
    finish_token_result(server_base, issuer, client_id, tok)
}

async fn handle_pkce_callback(
    State(state): State<CallbackState>,
    Query(query): Query<CallbackQuery>,
) -> (StatusCode, Html<&'static str>) {
    let outcome = if let Some(err_code) = query.error {
        let msg = query.error_description.unwrap_or_else(|| err_code.clone());
        Err((
            "Yunta login failed. You may close this tab.",
            ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("oidc_auth_error"),
                format!("OIDC authorization failed ({err_code}): {msg}."),
            )
            .with_fix("Retry `yunta login` and authorize access."),
        ))
    } else {
        let state_ok = query.state.as_deref().is_some_and(|got| {
            got.len() == state.expected_state.len()
                && bool::from(got.as_bytes().ct_eq(state.expected_state.as_bytes()))
        });
        if !state_ok {
            Err((
                "State verification failed. You may close this tab.",
                ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some("oidc_state_mismatch"),
                    "OIDC callback state parameter did not match request.",
                )
                .with_fix("Retry `yunta login`."),
            ))
        } else if let Some(auth_code) = query.code.filter(|c| !c.is_empty()) {
            Ok(auth_code)
        } else {
            Err((
                "Missing authorization code. You may close this tab.",
                ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some("oidc_missing_code"),
                    "OIDC callback did not contain an authorization code.",
                )
                .with_fix("Retry `yunta login`."),
            ))
        }
    };

    let (status, html, send_val) = match outcome {
        Ok(code) => (
            StatusCode::OK,
            Html(
                "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Yunta Login</title></head><body><p>Yunta login complete. You may close this tab and return to your terminal.</p></body></html>",
            ),
            Ok(code),
        ),
        Err((msg, err)) => (
            StatusCode::BAD_REQUEST,
            Html(match msg {
                "State verification failed. You may close this tab." => "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Yunta Login</title></head><body><p>State verification failed. You may close this tab.</p></body></html>",
                "Missing authorization code. You may close this tab." => "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Yunta Login</title></head><body><p>Missing authorization code. You may close this tab.</p></body></html>",
                _ => "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Yunta Login</title></head><body><p>Yunta login failed. You may close this tab.</p></body></html>",
            }),
            Err(err),
        ),
    };

    if let Ok(mut guard) = state.result_tx.lock() {
        if let Some(tx) = guard.take() {
            // best-effort: deliver callback result to awaiting `run_pkce_flow` caller.
            let _ = tx.send(send_val);
        }
    }
    (status, html)
}

#[allow(clippy::too_many_arguments)]
async fn run_device_flow<FDev>(
    http: &reqwest::Client,
    server_base: &str,
    issuer: &str,
    client_id: &str,
    meta: &ProviderMetadata,
    scope: &str,
    callback_timeout: Duration,
    on_device_prompt: FDev,
) -> Result<OidcLoginResult, ProtocolError>
where
    FDev: FnOnce(&DeviceAuthPrompt),
{
    let Some(ref dev_endpoint) = meta.device_authorization_endpoint else {
        return Err(ProtocolError::invalid(
            "oidc_no_device_endpoint",
            "OIDC provider metadata does not advertise a device authorization endpoint.",
        )
        .with_fix("Retry without `--device` to use browser sign-in."));
    };

    let resp = http
        .post(dev_endpoint)
        .form(&[("client_id", client_id), ("scope", scope)])
        .send()
        .await
        .map_err(|err| classify_reqwest_error(issuer, &err))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let body = resp.bytes().await.unwrap_or_default();
        let problem = match bounded_plain_text_body(&body) {
            Some(snippet) => format!("Device authorization returned HTTP {code}: {snippet}"),
            None => format!("Device authorization returned HTTP {code}."),
        };
        return Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("oidc_device_auth_failed"),
            problem,
        )
        .with_fix("Verify your OIDC client configuration and retry."));
    }
    let dev: DeviceAuthResponse = resp.json().await.map_err(|_| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("oidc_device_auth_invalid"),
            "OIDC provider returned an invalid device authorization response.",
        )
    })?;
    let verification_uri =
        validate_oidc_url(&dev.verification_uri, issuer, "verification_uri")?.to_string();
    let verification_uri_complete = match dev.verification_uri_complete.as_deref() {
        Some(raw) => Some(validate_oidc_url(raw, issuer, "verification_uri_complete")?.to_string()),
        None => None,
    };

    on_device_prompt(&DeviceAuthPrompt {
        user_code: dev.user_code.clone(),
        verification_uri,
        verification_uri_complete,
    });

    let mut poll_secs = dev.interval.unwrap_or(DEFAULT_DEVICE_POLL_INTERVAL_SECS);
    let expires_in = Duration::from_secs(dev.expires_in.unwrap_or(DEFAULT_DEVICE_EXPIRES_IN_SECS));
    let deadline = tokio::time::Instant::now() + callback_timeout.min(expires_in);
    let poll_fields = [
        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ("device_code", dev.device_code.as_str()),
        ("client_id", client_id),
    ];

    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("oidc_device_expired"),
                "Device authorization code expired before approval.",
            )
            .with_fix("Run `yunta login --device` again."));
        }
        let resp = http
            .post(&meta.token_endpoint)
            .form(&poll_fields)
            .send()
            .await
            .map_err(|err| classify_reqwest_error(issuer, &err))?;
        let status = resp.status();
        let parsed: TokenEndpointResponse = resp.json().await.map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("oidc_token_invalid"),
                "OIDC provider returned an invalid token response.",
            )
        })?;
        if status.is_success() && parsed.error.is_none() {
            return finish_token_result(server_base, issuer, client_id, parsed);
        }
        match parsed.error.as_deref() {
            Some("authorization_pending") => {}
            Some("slow_down") => {
                poll_secs = poll_secs.saturating_add(DEVICE_SLOW_DOWN_INCREMENT_SECS);
            }
            Some("expired_token") => {
                return Err(ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some("oidc_device_expired"),
                    "Device authorization code expired.",
                )
                .with_fix("Run `yunta login --device` again."));
            }
            Some("access_denied") => {
                return Err(ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some("oidc_access_denied"),
                    "User denied device authorization request.",
                ));
            }
            other => {
                let raw_desc = parsed
                    .error_description
                    .unwrap_or_else(|| other.unwrap_or("unknown_error").to_string());
                let desc = bounded_plain_text_body(raw_desc.as_bytes())
                    .unwrap_or_else(|| "authorization error".to_string());
                return Err(ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some("oidc_token_error"),
                    format!("OIDC token endpoint rejected login: {desc}"),
                ));
            }
        }
        let wait_dur = if poll_secs == 0 {
            Duration::from_millis(25)
        } else {
            Duration::from_secs(poll_secs)
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("oidc_device_expired"),
                "Device authorization code expired before approval.",
            )
            .with_fix("Run `yunta login --device` again."));
        }
        tokio::time::sleep(wait_dur.min(remaining)).await;
    }
}

async fn exchange_token(
    http: &reqwest::Client,
    token_endpoint: &str,
    form_fields: &[(&str, &str)],
) -> Result<TokenEndpointResponse, ProtocolError> {
    let resp = http
        .post(token_endpoint)
        .form(form_fields)
        .send()
        .await
        .map_err(|err| classify_reqwest_error(token_endpoint, &err))?;
    let status = resp.status();
    let body_bytes = resp
        .bytes()
        .await
        .map_err(|err| classify_reqwest_error(token_endpoint, &err))?;
    let parsed: TokenEndpointResponse = serde_json::from_slice(&body_bytes).map_err(|_| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("oidc_token_invalid"),
            format!(
                "OIDC provider returned an invalid token response (HTTP {}).",
                status.as_u16()
            ),
        )
    })?;
    if !status.is_success() || parsed.error.is_some() {
        let raw_detail = parsed
            .error_description
            .or(parsed.error)
            .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
        let detail = bounded_plain_text_body(raw_detail.as_bytes())
            .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
        return Err(ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("oidc_token_error"),
            format!("OIDC token exchange rejected: {detail}"),
        ));
    }
    Ok(parsed)
}

fn finish_token_result(
    server_base: &str,
    issuer: &str,
    client_id: &str,
    tok: TokenEndpointResponse,
) -> Result<OidcLoginResult, ProtocolError> {
    let selected = match (tok.access_token.as_deref(), tok.id_token.as_deref()) {
        (Some(at), _) if looks_like_jwt(at) => Some(at.to_string()),
        (_, Some(idt)) if looks_like_jwt(idt) => Some(idt.to_string()),
        (Some(at), _) if !at.trim().is_empty() => Some(at.to_string()),
        (_, Some(idt)) if !idt.trim().is_empty() => Some(idt.to_string()),
        _ => None,
    };
    let Some(token) = selected else {
        return Err(ProtocolError::new(
            ErrorCode::Internal,
            Some("oidc_missing_token"),
            "OIDC token response contained neither `access_token` nor `id_token`.",
        ));
    };
    let expires_at_ms = tok.expires_in.map(|secs| {
        let now_ms = jiff::Timestamp::now().as_millisecond();
        now_ms.saturating_add(i64::try_from(secs).unwrap_or(0).saturating_mul(1_000))
    });
    Ok(OidcLoginResult {
        server: server_base.to_string(),
        issuer: issuer.to_string(),
        client_id: client_id.to_string(),
        token,
        expires_at_ms,
    })
}

fn looks_like_jwt(token: &str) -> bool {
    let mut parts = token.split('.');
    parts.next().is_some_and(|s| !s.is_empty())
        && parts.next().is_some_and(|s| !s.is_empty())
        && parts.next().is_some_and(|s| !s.is_empty())
        && parts.next().is_none()
}

fn random_base64url(len: usize) -> Result<String, ProtocolError> {
    let mut bytes = Zeroizing::new(vec![0u8; len]);
    getrandom::fill(&mut bytes).map_err(|_| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("entropy_unavailable"),
            "Operating system random number generator is unavailable for OIDC sign-in.",
        )
    })?;
    Ok(URL_SAFE_NO_PAD.encode(&*bytes))
}
