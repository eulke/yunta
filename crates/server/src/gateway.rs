//! Included key-through-gateway proxy, Ed25519-signed short-lived run tokens,
//! and `/.well-known/jwks.json` public key publishing.
//!
//! When enabled, sessions receive a short-lived signed token encoding [`RunTokenClaims`] instead of
//! raw provider API keys. The gateway verifies the token signature, expiration,
//! and allowed model list, injects the server-side provider credential, and
//! forwards the HTTP request to the upstream model endpoint.

use std::sync::Mutex;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use yunta_domain::policy::{verify_ed25519_hex, PolicyKeyPair};
use yunta_protocol::error::{ErrorCode, ProtocolError};

/// Claims carried inside a short-lived Ed25519-signed gateway run token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTokenClaims {
    pub run_id: String,
    pub actor_id: String,
    pub project: String,
    pub allowed_models: Vec<String>,
    pub max_tokens: u64,
    pub expires_at_ms: i64,
    pub key_id: String,
}

/// Configuration for the optional included model gateway (`off` by default).
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    pub enabled: bool,
    pub upstream_endpoint: String,
    pub upstream_path: String,
    pub provider_api_key: String,
    pub provider_header: String,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            upstream_endpoint: String::new(),
            upstream_path: "/messages".to_string(),
            provider_api_key: String::new(),
            provider_header: "x-api-key".to_string(),
        }
    }
}

/// Holds gateway configuration and signs/verifies short-lived run tokens.
pub struct GatewayState {
    config: Mutex<GatewayConfig>,
}

impl Default for GatewayState {
    fn default() -> Self {
        Self::new()
    }
}

impl GatewayState {
    /// Creates a disabled gateway state (default).
    #[must_use]
    pub fn new() -> Self {
        Self {
            config: Mutex::new(GatewayConfig::default()),
        }
    }

    /// Configures and enables (or disables) the included model gateway.
    pub fn configure(&self, cfg: GatewayConfig) {
        if let Ok(mut g) = self.config.lock() {
            *g = cfg;
        }
    }

    /// Returns whether the included gateway is currently enabled.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.config.lock().map(|g| g.enabled).unwrap_or(false)
    }

    /// Returns a snapshot of the gateway configuration.
    #[must_use]
    pub fn snapshot(&self) -> GatewayConfig {
        self.config.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// Issues a compact Ed25519-signed run token (`<base64url(claims)>.<sig_hex>`).
    #[must_use]
    pub fn issue_run_token(keypair: &PolicyKeyPair, claims: &RunTokenClaims) -> String {
        let claims_json = serde_json::to_vec(claims).unwrap_or_default();
        let encoded = URL_SAFE_NO_PAD.encode(&claims_json);
        let sig_hex = keypair.sign_hex(encoded.as_bytes());
        format!("{encoded}.{sig_hex}")
    }

    /// Verifies a signed run token against `public_key_bytes` at `now_ms`.
    pub fn verify_run_token(
        token: &str,
        public_key_bytes: &[u8; 32],
        now_ms: i64,
    ) -> Result<RunTokenClaims, ProtocolError> {
        let Some((encoded, sig_hex)) = token.split_once('.') else {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("invalid_run_token"),
                "malformed gateway run token",
            ));
        };
        let valid =
            verify_ed25519_hex(encoded.as_bytes(), sig_hex, public_key_bytes).unwrap_or(false);
        if !valid {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("invalid_run_token_signature"),
                "gateway run token Ed25519 signature verification failed",
            ));
        }
        let raw = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| {
            ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("invalid_run_token"),
                "cannot decode gateway run token claims",
            )
        })?;
        let claims: RunTokenClaims = serde_json::from_slice(&raw).map_err(|_| {
            ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("invalid_run_token"),
                "cannot parse gateway run token claims",
            )
        })?;
        if now_ms >= claims.expires_at_ms {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("run_token_expired"),
                "gateway run token has expired",
            ));
        }
        Ok(claims)
    }

    /// Renders the RFC 8037 Ed25519 public key document for `GET /.well-known/jwks.json`.
    #[must_use]
    pub fn jwks_json(keypair: &PolicyKeyPair) -> Value {
        json!({
            "keys": [
                {
                    "kty": "OKP",
                    "crv": "Ed25519",
                    "use": "sig",
                    "alg": "EdDSA",
                    "kid": keypair.key_id(),
                    "x": keypair.public_key_jwk_x(),
                }
            ]
        })
    }

    /// Verifies `bearer_run_token`, validates requested `model` against token claims,
    /// injects the server-side provider API key, and forwards `body` to the upstream server.
    pub async fn forward_request(
        &self,
        keypair: &PolicyKeyPair,
        bearer_run_token: &str,
        body: &[u8],
        now_ms: i64,
    ) -> Result<(u16, Vec<u8>), ProtocolError> {
        let cfg = self.snapshot();
        if !cfg.enabled {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("gateway_disabled"),
                "model gateway is disabled on this server",
            ));
        }
        let claims = Self::verify_run_token(bearer_run_token, &keypair.public_key_bytes(), now_ms)?;

        if let Ok(parsed) = serde_json::from_slice::<Value>(body) {
            if let Some(model) = parsed.get("model").and_then(|v| v.as_str()) {
                if !claims.allowed_models.is_empty()
                    && !claims.allowed_models.iter().any(|m| m == model)
                {
                    return Err(ProtocolError::new(
                        ErrorCode::Forbidden,
                        Some("gateway_model_denied"),
                        format!("run token does not allow model `{model}`"),
                    ));
                }
            }
        }

        let mut stream = TcpStream::connect(&cfg.upstream_endpoint)
            .await
            .map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("gateway_upstream"),
                    format!(
                        "cannot reach gateway upstream `{}`: {e}",
                        cfg.upstream_endpoint
                    ),
                )
            })?;

        let head = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}: {}\r\nConnection: close\r\n\r\n",
            cfg.upstream_path,
            cfg.upstream_endpoint,
            body.len(),
            cfg.provider_header,
            cfg.provider_api_key,
        );
        stream.write_all(head.as_bytes()).await.map_err(|e| {
            ProtocolError::new(ErrorCode::Unavailable, Some("gateway_write"), e.to_string())
        })?;
        stream.write_all(body).await.map_err(|e| {
            ProtocolError::new(ErrorCode::Unavailable, Some("gateway_write"), e.to_string())
        })?;
        stream.flush().await.map_err(|e| {
            ProtocolError::new(ErrorCode::Unavailable, Some("gateway_flush"), e.to_string())
        })?;

        read_upstream_response(stream).await
    }
}

async fn read_upstream_response(stream: TcpStream) -> Result<(u16, Vec<u8>), ProtocolError> {
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    let n = reader.read_line(&mut status_line).await.map_err(|e| {
        ProtocolError::new(ErrorCode::Unavailable, Some("gateway_read"), e.to_string())
    })?;
    if n == 0 {
        return Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("gateway_closed"),
            "upstream closed connection before replying",
        ));
    }
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(502);

    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        let bytes = reader.read_line(&mut line).await.map_err(|e| {
            ProtocolError::new(ErrorCode::Unavailable, Some("gateway_read"), e.to_string())
        })?;
        if bytes == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.trim().split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().ok();
            }
        }
    }

    let body = if let Some(len) = content_length {
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).await.map_err(|e| {
            ProtocolError::new(ErrorCode::Unavailable, Some("gateway_body"), e.to_string())
        })?;
        buf
    } else {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).await.map_err(|e| {
            ProtocolError::new(ErrorCode::Unavailable, Some("gateway_body"), e.to_string())
        })?;
        buf
    };
    Ok((status, body))
}
