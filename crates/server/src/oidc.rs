//! External OIDC JWT verification against issuer discovery and JWKS (`RS256`,
//! `ES256`, `EdDSA`) backed by `jsonwebtoken` (`aws-lc-rs`) and `url`.
//!
//! Enforces strict algorithm-to-key-type binding (`alg: none` and HMAC
//! algorithms are always rejected), validates `iss`, `aud`, `exp`, `nbf`, and
//! `sub`, coalesces concurrent JWKS refreshes without holding the read/write
//! cache lock across network I/O, and maps OIDC group claims to Yunta [`Role`]
//! privileges.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use jsonwebtoken::jwk::{AlgorithmParameters, EllipticCurve, Jwk, JwkSet, PublicKeyUse};
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use sha2::{Digest as Sha2Digest, Sha256};
use tokio::sync::RwLock;
use url::{Host, Url};
use yunta_domain::rag::{is_cloud_metadata_ip, is_non_global_ip};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::Role;

use crate::auth::AuthContext;

/// Re-exported standard JWK type used for static test fixtures and JWKS caching.
pub use jsonwebtoken::jwk::Jwk as JwkKey;

/// Maximum accepted JWT bearer token length in bytes (16 KiB) to bound parsing cost.
const MAX_JWT_BYTES: usize = 16 * 1024;

/// Default JWKS cache lifetime in milliseconds (5 minutes).
const JWKS_CACHE_TTL_MS: i64 = 300_000;

/// Minimum interval in milliseconds between forced JWKS refreshes on unknown `kid` (5 seconds).
const JWKS_REFRESH_COOLDOWN_MS: i64 = 5_000;

/// HTTP timeout in seconds for OIDC discovery and JWKS fetches.
const OIDC_HTTP_TIMEOUT_SECS: u64 = 10;

/// Default allowed clock skew in seconds when validating `exp` and `nbf` JWT timestamps.
const DEFAULT_CLOCK_SKEW_SECS: i64 = 30;

/// Number of cryptographically random bytes used to build OIDC PKCE code verifiers (256 bits).
const PKCE_VERIFIER_ENTROPY_BYTES: usize = 32;

/// Server-side OIDC verification configuration.
#[derive(Debug, Clone)]
pub struct OidcConfig {
    /// Expected OIDC issuer URL (exact match against JWT `iss` and discovery `issuer`).
    pub issuer: String,
    /// Expected JWT `aud` value.
    pub audience: String,
    /// Public OIDC client identifier advertised via `/.well-known/yunta-oidc` for `yunta login`.
    pub client_id: Option<String>,
    /// Claim name holding the user's group memberships (defaults to `"groups"`).
    pub groups_claim: String,
    /// Mapping from OIDC group name to Yunta [`Role`].
    pub role_map: BTreeMap<String, Role>,
    /// Role assigned when an authenticated OIDC token matches no entry in `role_map`.
    pub default_role: Role,
    /// Optional PEM root CA bundle trusted when fetching discovery/JWKS over HTTPS.
    pub ca_cert_pem: Option<Vec<u8>>,
    /// Allowed clock skew in seconds for `exp` and `nbf` checks.
    pub clock_skew_secs: i64,
}

impl OidcConfig {
    /// Builds a new [`OidcConfig`] with secure defaults (`groups`, `Role::Viewer`, 30s skew).
    #[must_use]
    pub fn new(issuer: impl Into<String>, audience: impl Into<String>) -> Self {
        Self {
            issuer: issuer.into().trim().trim_end_matches('/').to_string(),
            audience: audience.into().trim().to_string(),
            client_id: None,
            groups_claim: "groups".to_string(),
            role_map: BTreeMap::new(),
            default_role: Role::Viewer,
            ca_cert_pem: None,
            clock_skew_secs: DEFAULT_CLOCK_SKEW_SECS,
        }
    }

    /// Loads optional OIDC configuration from environment variables (`YUNTA_OIDC_*`).
    ///
    /// Returns `Ok(None)` when `YUNTA_OIDC_ISSUER` is unset or empty.
    pub fn from_env() -> Result<Option<Self>, ProtocolError> {
        let Ok(raw_issuer) = std::env::var("YUNTA_OIDC_ISSUER") else {
            return Ok(None);
        };
        let issuer = raw_issuer.trim().trim_end_matches('/').to_string();
        if issuer.is_empty() {
            return Ok(None);
        }
        let client_id = std::env::var("YUNTA_OIDC_CLIENT_ID")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let audience = std::env::var("YUNTA_OIDC_AUDIENCE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| client_id.clone())
            .unwrap_or_else(|| "yunta".to_string());
        let groups_claim = std::env::var("YUNTA_OIDC_GROUPS_CLAIM")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "groups".to_string());
        let role_map = match std::env::var("YUNTA_OIDC_ROLE_MAP") {
            Ok(raw) if !raw.trim().is_empty() => parse_role_map(&raw)?,
            _ => BTreeMap::new(),
        };
        let default_role = match std::env::var("YUNTA_OIDC_DEFAULT_ROLE") {
            Ok(raw) if !raw.trim().is_empty() => parse_role_name(raw.trim())?,
            _ => Role::Viewer,
        };
        let ca_path = std::env::var("YUNTA_OIDC_CA_CERT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("YUNTA_CA_CERT")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });
        let ca_cert_pem = match ca_path {
            Some(path) => Some(std::fs::read(path.trim()).map_err(|err| {
                ProtocolError::invalid(
                    "invalid_oidc_ca_cert",
                    format!("cannot read OIDC CA certificate `{}`: {err}", path.trim()),
                )
            })?),
            None => None,
        };
        Ok(Some(Self {
            issuer,
            audience,
            client_id,
            groups_claim,
            role_map,
            default_role,
            ca_cert_pem,
            clock_skew_secs: DEFAULT_CLOCK_SKEW_SECS,
        }))
    }

    /// Public discovery metadata exposed by `GET /.well-known/yunta-oidc`.
    #[must_use]
    pub fn discovery_view(&self) -> OidcDiscoveryView {
        OidcDiscoveryView {
            enabled: true,
            issuer: Some(self.issuer.clone()),
            client_id: self.client_id.clone(),
            audience: Some(self.audience.clone()),
        }
    }
}

/// JSON metadata returned by `GET /.well-known/yunta-oidc`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OidcDiscoveryView {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
}

impl OidcDiscoveryView {
    /// Returns the disabled discovery payload when OIDC is not configured on the server.
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            issuer: None,
            client_id: None,
            audience: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct OpenIdProviderMetadata {
    issuer: String,
    jwks_uri: String,
    #[serde(default)]
    authorization_endpoint: Option<String>,
    #[serde(default)]
    token_endpoint: Option<String>,
}

/// Discovered OIDC endpoints required for interactive browser authorization-code + PKCE login.
#[derive(Debug, Clone)]
pub struct OidcBrowserEndpoints {
    pub authorization_endpoint: String,
    pub token_endpoint: String,
}

#[derive(Debug, Deserialize)]
struct OidcTokenResponse {
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    access_token: Option<String>,
}

#[derive(Default)]
struct CachedJwks {
    jwks_uri: Option<String>,
    authorization_endpoint: Option<String>,
    token_endpoint: Option<String>,
    discovered_at_ms: i64,
    keys: Vec<Jwk>,
    fetched_at_ms: i64,
    static_keys: bool,
}

/// External OIDC bearer JWT verifier backed by `jsonwebtoken` with cached JWKS fetching.
pub struct OidcVerifier {
    config: OidcConfig,
    http: reqwest::Client,
    cache: RwLock<CachedJwks>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl OidcVerifier {
    /// Creates an [`OidcVerifier`] that discovers and caches keys from `config.issuer`.
    pub fn new(config: OidcConfig) -> Result<Self, ProtocolError> {
        let allow_loopback = issuer_is_loopback(&config.issuer);
        let allow_private_issuer = issuer_is_private_literal(&config.issuer);
        let issuer_host_name = issuer_host(&config.issuer);
        let http = build_oidc_http_client(
            config.ca_cert_pem.as_deref(),
            allow_loopback,
            issuer_host_name,
            allow_private_issuer,
        )?;
        Ok(Self {
            config,
            http,
            cache: RwLock::new(CachedJwks::default()),
            refresh_lock: tokio::sync::Mutex::new(()),
        })
    }

    /// Creates an [`OidcVerifier`] backed by a static in-memory JWK set (for deterministic tests).
    pub fn with_static_jwks(config: OidcConfig, keys: Vec<Jwk>) -> Result<Self, ProtocolError> {
        let allow_loopback = issuer_is_loopback(&config.issuer);
        let allow_private_issuer = issuer_is_private_literal(&config.issuer);
        let issuer_host_name = issuer_host(&config.issuer);
        let http = build_oidc_http_client(
            config.ca_cert_pem.as_deref(),
            allow_loopback,
            issuer_host_name,
            allow_private_issuer,
        )?;
        Ok(Self {
            config,
            http,
            cache: RwLock::new(CachedJwks {
                jwks_uri: None,
                authorization_endpoint: None,
                token_endpoint: None,
                discovered_at_ms: i64::MAX / 2,
                keys,
                fetched_at_ms: i64::MAX / 2,
                static_keys: true,
            }),
            refresh_lock: tokio::sync::Mutex::new(()),
        })
    }

    /// Returns the OIDC configuration.
    #[must_use]
    pub fn config(&self) -> &OidcConfig {
        &self.config
    }

    /// Generates a cryptographically random PKCE `(code_verifier, code_challenge_s256)` pair.
    pub fn generate_pkce_pair() -> Result<(String, String), ProtocolError> {
        let mut rnd = [0u8; PKCE_VERIFIER_ENTROPY_BYTES];
        getrandom::fill(&mut rnd).map_err(|err| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("entropy_unavailable"),
                format!("OS cryptographic randomness unavailable: {err}"),
            )
        })?;
        let verifier = URL_SAFE_NO_PAD.encode(rnd);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        Ok((verifier, challenge))
    }

    /// Discovers (or returns cached) `authorization_endpoint` and `token_endpoint` for
    /// interactive browser OIDC authorization-code + PKCE login.
    pub async fn discover_browser_endpoints(
        &self,
        now_ms: i64,
    ) -> Result<OidcBrowserEndpoints, ProtocolError> {
        {
            let guard = self.cache.read().await;
            let fresh = guard.static_keys
                || now_ms.saturating_sub(guard.discovered_at_ms) < JWKS_CACHE_TTL_MS;
            if fresh {
                if let (Some(auth), Some(tok)) = (
                    guard.authorization_endpoint.as_ref(),
                    guard.token_endpoint.as_ref(),
                ) {
                    return Ok(OidcBrowserEndpoints {
                        authorization_endpoint: auth.clone(),
                        token_endpoint: tok.clone(),
                    });
                }
            }
        }
        let _refresh_guard = self.refresh_lock.lock().await;
        let (jwks_uri, auth_ep, token_ep) = self.fetch_discovery_metadata().await?;
        let auth_url = auth_ep.ok_or_else(|| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("oidc_discovery_incomplete"),
                "OIDC discovery metadata does not advertise `authorization_endpoint`",
            )
        })?;
        let token_url = token_ep.ok_or_else(|| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("oidc_discovery_incomplete"),
                "OIDC discovery metadata does not advertise `token_endpoint`",
            )
        })?;
        {
            let mut guard = self.cache.write().await;
            guard.jwks_uri = Some(jwks_uri);
            guard.authorization_endpoint = Some(auth_url.clone());
            guard.token_endpoint = Some(token_url.clone());
            guard.discovered_at_ms = now_ms;
        }
        Ok(OidcBrowserEndpoints {
            authorization_endpoint: auth_url,
            token_endpoint: token_url,
        })
    }

    /// Builds the OIDC provider authorization redirect URL using PKCE `S256`.
    pub fn build_authorize_url(
        &self,
        authorization_endpoint: &str,
        redirect_uri: &str,
        state: &str,
        code_challenge: &str,
    ) -> Result<String, ProtocolError> {
        let Some(client_id) = self.config.client_id.as_deref() else {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("oidc_client_id_missing"),
                "configure `YUNTA_OIDC_CLIENT_ID` to enable browser OIDC login",
            ));
        };
        let mut parsed = Url::parse(authorization_endpoint).map_err(|err| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("oidc_discovery_invalid"),
                format!("invalid OIDC `authorization_endpoint`: {err}"),
            )
        })?;
        parsed
            .query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("scope", "openid profile email")
            .append_pair("state", state)
            .append_pair("code_challenge", code_challenge)
            .append_pair("code_challenge_method", "S256");
        Ok(parsed.to_string())
    }

    /// Exchanges an interactive browser authorization `code` + PKCE `code_verifier` at
    /// the provider's `token_endpoint` and verifies the returned JWT into a remote [`AuthContext`].
    pub async fn exchange_authorization_code(
        &self,
        code: &str,
        redirect_uri: &str,
        code_verifier: &str,
        now_ms: i64,
    ) -> Result<AuthContext, ProtocolError> {
        let Some(client_id) = self.config.client_id.as_deref() else {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("oidc_client_id_missing"),
                "configure `YUNTA_OIDC_CLIENT_ID` to enable browser OIDC login",
            ));
        };
        let endpoints = self.discover_browser_endpoints(now_ms).await?;
        let form = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", client_id),
            ("code_verifier", code_verifier),
        ];
        let resp = self
            .http
            .post(&endpoints.token_endpoint)
            .form(&form)
            .send()
            .await
            .map_err(|err| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("oidc_token_exchange_failed"),
                    format!("failed exchanging OIDC authorization code: {err}"),
                )
            })?;
        if !resp.status().is_success() {
            return Err(unauth(
                "oidc_token_exchange_failed",
                format!(
                    "OIDC token endpoint returned HTTP {}",
                    resp.status().as_u16()
                ),
            ));
        }
        let body: OidcTokenResponse = resp.json().await.map_err(|err| {
            unauth(
                "oidc_token_exchange_invalid",
                format!("invalid OIDC token endpoint response: {err}"),
            )
        })?;
        if let Some(id_token) = body
            .id_token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            // OpenID Connect Core 1.0 requires `id_token` `aud` to match the relying-party `client_id`.
            return self
                .verify_jwt_with_audience(id_token, client_id, now_ms)
                .await;
        }
        let access_token = body
            .access_token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| {
                unauth(
                    "oidc_token_missing",
                    "OIDC token endpoint returned neither `id_token` nor `access_token`",
                )
            })?;
        self.verify_jwt_with_audience(access_token, &self.config.audience, now_ms)
            .await
    }

    async fn fetch_discovery_metadata(
        &self,
    ) -> Result<(String, Option<String>, Option<String>), ProtocolError> {
        let discovery_url = format!("{}/.well-known/openid-configuration", self.config.issuer);
        let resp = self.http.get(&discovery_url).send().await.map_err(|err| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("oidc_discovery_failed"),
                format!("failed to fetch OIDC discovery `{discovery_url}`: {err}"),
            )
        })?;
        if !resp.status().is_success() {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("oidc_discovery_failed"),
                format!(
                    "OIDC discovery `{discovery_url}` returned HTTP {}",
                    resp.status().as_u16()
                ),
            ));
        }
        let meta: OpenIdProviderMetadata = resp.json().await.map_err(|err| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("oidc_discovery_invalid"),
                format!("invalid OIDC discovery JSON: {err}"),
            )
        })?;
        if meta.issuer.trim().trim_end_matches('/') != self.config.issuer {
            return Err(unauth(
                "oidc_issuer_mismatch",
                format!(
                    "OIDC discovery issuer `{}` does not match configured issuer `{}`",
                    meta.issuer, self.config.issuer
                ),
            ));
        }
        let jwks_uri = validate_oidc_endpoint_url(&meta.jwks_uri, &self.config.issuer, "jwks_uri")?;
        let authorization_endpoint = match meta.authorization_endpoint.as_deref() {
            Some(ep) if !ep.trim().is_empty() => Some(validate_oidc_endpoint_url(
                ep,
                &self.config.issuer,
                "authorization_endpoint",
            )?),
            _ => None,
        };
        let token_endpoint = match meta.token_endpoint.as_deref() {
            Some(ep) if !ep.trim().is_empty() => Some(validate_oidc_endpoint_url(
                ep,
                &self.config.issuer,
                "token_endpoint",
            )?),
            _ => None,
        };
        Ok((jwks_uri, authorization_endpoint, token_endpoint))
    }

    /// Returns `true` when `token` looks like a three-segment compact JWS (`header.payload.sig`).
    #[must_use]
    pub fn looks_like_jwt(token: &str) -> bool {
        let mut parts = token.split('.');
        let a = parts.next().is_some_and(|s| !s.is_empty());
        let b = parts.next().is_some_and(|s| !s.is_empty());
        let c = parts.next().is_some_and(|s| !s.is_empty());
        let d = parts.next().is_none();
        a && b && c && d
    }

    /// Verifies an external OIDC JWT bearer token via `jsonwebtoken` against the configured API
    /// `audience` and maps it to a remote [`AuthContext`].
    pub async fn verify_bearer(
        &self,
        raw_token: &str,
        now_ms: i64,
    ) -> Result<AuthContext, ProtocolError> {
        self.verify_jwt_with_audience(raw_token, &self.config.audience, now_ms)
            .await
    }

    async fn verify_jwt_with_audience(
        &self,
        raw_token: &str,
        expected_audience: &str,
        now_ms: i64,
    ) -> Result<AuthContext, ProtocolError> {
        if raw_token.len() > MAX_JWT_BYTES {
            return Err(unauth(
                "jwt_too_large",
                "OIDC bearer token exceeds maximum size",
            ));
        }

        let header = decode_header(raw_token).map_err(|err| {
            let unsupported_alg = matches!(
                err.kind(),
                jsonwebtoken::errors::ErrorKind::InvalidAlgorithm
                    | jsonwebtoken::errors::ErrorKind::InvalidAlgorithmName
            ) || matches!(
                err.kind(),
                jsonwebtoken::errors::ErrorKind::Json(se)
                    if se.to_string().contains("unknown variant")
            );
            if unsupported_alg {
                unauth(
                    "unsupported_jwt_alg",
                    "JWT algorithm is not permitted (expected RS256, ES256, or EdDSA)",
                )
            } else {
                unauth("invalid_jwt", "malformed JWT bearer token")
            }
        })?;
        let alg = enforce_allowed_algorithm(header.alg)?;

        let keys = self
            .resolve_candidate_keys(header.kid.as_deref(), now_ms)
            .await?;

        // Delegate cryptographic JWS verification to `jsonwebtoken` (`aws-lc-rs`),
        // validating `exp`/`nbf`/`iss`/`aud` deterministically against `now_ms` afterward.
        let mut validation = Validation::new(alg);
        validation.validate_exp = false;
        validation.validate_nbf = false;
        validation.validate_aud = false;
        validation.required_spec_claims.clear();

        let mut verified_claims: Option<serde_json::Value> = None;
        for jwk in &keys {
            if !jwk_matches_algorithm(alg, jwk) {
                continue;
            }
            let Ok(decoding_key) = DecodingKey::from_jwk(jwk) else {
                continue;
            };
            if let Ok(token_data) =
                decode::<serde_json::Value>(raw_token, &decoding_key, &validation)
            {
                verified_claims = Some(token_data.claims);
                break;
            }
        }

        let Some(claims) = verified_claims else {
            return Err(unauth(
                "invalid_jwt_signature",
                "OIDC JWT signature verification failed",
            ));
        };
        self.validate_claims(&claims, raw_token, expected_audience, now_ms)
    }

    async fn resolve_candidate_keys(
        &self,
        kid: Option<&str>,
        now_ms: i64,
    ) -> Result<Vec<Jwk>, ProtocolError> {
        let (cached_keys, needs_refresh, can_refresh) = {
            let guard = self.cache.read().await;
            let expired = !guard.static_keys
                && (guard.keys.is_empty()
                    || now_ms.saturating_sub(guard.fetched_at_ms) >= JWKS_CACHE_TTL_MS);
            let matched = filter_keys(&guard.keys, kid);
            let unknown_kid = !guard.static_keys && kid.is_some() && matched.is_empty();
            let cooldown_ok = !guard.static_keys
                && now_ms.saturating_sub(guard.fetched_at_ms) >= JWKS_REFRESH_COOLDOWN_MS;
            (matched, expired || unknown_kid, expired || cooldown_ok)
        };

        if !needs_refresh && !cached_keys.is_empty() {
            return Ok(cached_keys);
        }
        if can_refresh {
            self.refresh_jwks(kid, now_ms).await?;
            let guard = self.cache.read().await;
            let matched = filter_keys(&guard.keys, kid);
            if !matched.is_empty() {
                return Ok(matched);
            }
        }
        if !cached_keys.is_empty() {
            return Ok(cached_keys);
        }
        Err(unauth(
            "unknown_jwks_key",
            "no matching signing key found in OIDC issuer JWKS",
        ))
    }

    async fn refresh_jwks(&self, kid: Option<&str>, now_ms: i64) -> Result<(), ProtocolError> {
        let _refresh_guard = self.refresh_lock.lock().await;
        let cached_jwks_uri = {
            let guard = self.cache.read().await;
            if guard.static_keys {
                return Ok(());
            }
            let expired = guard.keys.is_empty()
                || now_ms.saturating_sub(guard.fetched_at_ms) >= JWKS_CACHE_TTL_MS;
            let matched = filter_keys(&guard.keys, kid);
            let unknown_kid = kid.is_some() && matched.is_empty();
            let cooldown_ok =
                now_ms.saturating_sub(guard.fetched_at_ms) >= JWKS_REFRESH_COOLDOWN_MS;
            if !expired && (!unknown_kid || !cooldown_ok) {
                return Ok(());
            }
            let discovery_expired =
                now_ms.saturating_sub(guard.discovered_at_ms) >= JWKS_CACHE_TTL_MS;
            if discovery_expired {
                None
            } else {
                guard.jwks_uri.clone()
            }
        };

        let (jwks_uri, discovered_meta) = if let Some(uri) = cached_jwks_uri {
            (uri, None)
        } else {
            let (validated, auth_ep, token_ep) = self.fetch_discovery_metadata().await?;
            (validated.clone(), Some((validated, auth_ep, token_ep)))
        };

        let resp = match self.http.get(&jwks_uri).send().await {
            Ok(r) => r,
            Err(err) => {
                // Drop cached `jwks_uri` on transport failure so the next refresh re-discovers.
                let mut guard = self.cache.write().await;
                guard.jwks_uri = None;
                return Err(ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("oidc_jwks_failed"),
                    format!("failed to fetch OIDC JWKS `{jwks_uri}`: {err}"),
                ));
            }
        };
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let mut guard = self.cache.write().await;
            guard.jwks_uri = None;
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("oidc_jwks_failed"),
                format!("OIDC JWKS `{jwks_uri}` returned HTTP {status}"),
            ));
        }
        let doc: JwkSet = resp.json().await.map_err(|err| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("oidc_jwks_invalid"),
                format!("invalid OIDC JWKS JSON: {err}"),
            )
        })?;
        let mut guard = self.cache.write().await;
        if let Some((uri, auth_ep, token_ep)) = discovered_meta {
            guard.jwks_uri = Some(uri);
            guard.authorization_endpoint = auth_ep;
            guard.token_endpoint = token_ep;
            guard.discovered_at_ms = now_ms;
        }
        guard.keys = doc.keys;
        guard.fetched_at_ms = now_ms;
        Ok(())
    }

    fn validate_claims(
        &self,
        claims: &serde_json::Value,
        raw_token: &str,
        expected_audience: &str,
        now_ms: i64,
    ) -> Result<AuthContext, ProtocolError> {
        let Some(obj) = claims.as_object() else {
            return Err(unauth(
                "invalid_jwt_claims",
                "JWT payload must be a JSON object",
            ));
        };

        let iss = obj
            .get("iss")
            .and_then(serde_json::Value::as_str)
            .map(|s| s.trim().trim_end_matches('/'))
            .unwrap_or("");
        if iss != self.config.issuer {
            return Err(unauth(
                "invalid_issuer",
                format!(
                    "OIDC token issuer `{iss}` does not match `{}`",
                    self.config.issuer
                ),
            ));
        }

        let aud_matches = match obj.get("aud") {
            Some(serde_json::Value::String(s)) => s == expected_audience,
            Some(serde_json::Value::Array(items)) => items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .any(|s| s == expected_audience),
            _ => false,
        };
        if !aud_matches {
            return Err(unauth(
                "invalid_audience",
                format!("OIDC token audience does not include `{expected_audience}`"),
            ));
        }

        let now_secs = now_ms.div_euclid(1_000);
        let skew = self.config.clock_skew_secs.max(0);
        let Some(exp) = obj.get("exp").and_then(serde_json::Value::as_i64) else {
            return Err(unauth(
                "missing_exp",
                "OIDC token missing required `exp` claim",
            ));
        };
        if now_secs >= exp.saturating_add(skew) {
            return Err(unauth("token_expired", "OIDC token has expired"));
        }
        if let Some(nbf) = obj.get("nbf").and_then(serde_json::Value::as_i64) {
            if now_secs.saturating_add(skew) < nbf {
                return Err(unauth("token_not_yet_valid", "OIDC token is not valid yet"));
            }
        }

        let sub = obj
            .get("sub")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| unauth("missing_sub", "OIDC token missing required `sub` claim"))?;

        let groups = extract_groups(obj, &self.config.groups_claim);
        let role = map_claims_to_role(
            obj,
            &self.config.groups_claim,
            &self.config.role_map,
            self.config.default_role,
        );

        Ok(AuthContext {
            actor_id: sub.to_string(),
            role,
            project: None,
            remote: true,
            groups,
            oidc_token: Some(raw_token.to_string()),
        })
    }
}

fn enforce_allowed_algorithm(alg: Algorithm) -> Result<Algorithm, ProtocolError> {
    match alg {
        Algorithm::RS256 | Algorithm::ES256 | Algorithm::EdDSA => Ok(alg),
        _ => Err(unauth(
            "unsupported_jwt_alg",
            "JWT algorithm is not permitted (expected RS256, ES256, or EdDSA)",
        )),
    }
}

fn filter_keys(keys: &[Jwk], kid: Option<&str>) -> Vec<Jwk> {
    keys.iter()
        .filter(|k| {
            let use_ok = k
                .common
                .public_key_use
                .as_ref()
                .is_none_or(|u| *u == PublicKeyUse::Signature);
            let kid_ok = match kid {
                Some(wanted) => k.common.key_id.as_deref() == Some(wanted),
                None => true,
            };
            use_ok && kid_ok
        })
        .cloned()
        .collect()
}

fn jwk_matches_algorithm(alg: Algorithm, jwk: &Jwk) -> bool {
    if let Some(key_alg) = jwk.common.key_algorithm {
        if key_alg != jsonwebtoken::jwk::KeyAlgorithm::from(alg) {
            return false;
        }
    }
    match (alg, &jwk.algorithm) {
        (Algorithm::RS256, AlgorithmParameters::RSA(_)) => true,
        (Algorithm::ES256, AlgorithmParameters::EllipticCurve(ec)) => {
            ec.curve == EllipticCurve::P256
        }
        (Algorithm::EdDSA, AlgorithmParameters::OctetKeyPair(okp)) => {
            okp.curve == EllipticCurve::Ed25519
        }
        _ => false,
    }
}

fn extract_groups(
    claims: &serde_json::Map<String, serde_json::Value>,
    groups_claim: &str,
) -> Vec<String> {
    match claims.get(groups_claim) {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(ToString::to_string)
            .collect(),
        Some(serde_json::Value::String(single)) => vec![single.clone()],
        _ => Vec::new(),
    }
}

fn map_claims_to_role(
    claims: &serde_json::Map<String, serde_json::Value>,
    groups_claim: &str,
    role_map: &BTreeMap<String, Role>,
    default_role: Role,
) -> Role {
    let Some(groups_val) = claims.get(groups_claim) else {
        return default_role;
    };
    let groups: Vec<&str> = match groups_val {
        serde_json::Value::Array(items) => {
            items.iter().filter_map(serde_json::Value::as_str).collect()
        }
        serde_json::Value::String(single) => vec![single.as_str()],
        _ => Vec::new(),
    };
    let mut best: Option<Role> = None;
    for group in groups {
        if let Some(&mapped) = role_map.get(group) {
            best = Some(match best {
                Some(prev) => higher_privilege(prev, mapped),
                None => mapped,
            });
        }
    }
    best.unwrap_or(default_role)
}

const fn role_rank(role: Role) -> u8 {
    match role {
        Role::Viewer => 1,
        Role::Runner => 2,
        Role::Approver => 3,
        Role::Admin => 4,
        Role::Worker | Role::BridgeRelay | Role::Deployer => 0,
    }
}

const fn higher_privilege(a: Role, b: Role) -> Role {
    if role_rank(b) > role_rank(a) {
        b
    } else {
        a
    }
}

/// Parses comma-separated `group=role` entries (for example `yunta-admins=admin,eng=runner`).
pub fn parse_role_map(raw: &str) -> Result<BTreeMap<String, Role>, ProtocolError> {
    let mut out = BTreeMap::new();
    for pair in raw.split(',') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let Some((group, role_s)) = pair.split_once('=') else {
            return Err(ProtocolError::invalid(
                "invalid_oidc_role_map",
                format!("expected `group=role` entry in OIDC role map, got `{pair}`"),
            ));
        };
        let group = group.trim();
        if group.is_empty() {
            return Err(ProtocolError::invalid(
                "invalid_oidc_role_map",
                "OIDC role map group name cannot be empty",
            ));
        }
        let role = parse_role_name(role_s.trim())?;
        out.insert(group.to_string(), role);
    }
    Ok(out)
}

/// Parses an OIDC role name (`viewer`, `runner`, `approver`, or `admin`).
pub fn parse_role_name(raw: &str) -> Result<Role, ProtocolError> {
    match raw.to_ascii_lowercase().as_str() {
        "viewer" => Ok(Role::Viewer),
        "runner" => Ok(Role::Runner),
        "approver" => Ok(Role::Approver),
        "admin" => Ok(Role::Admin),
        other => Err(ProtocolError::invalid(
            "invalid_oidc_role",
            format!("unsupported OIDC mapped role `{other}` (expected viewer, runner, approver, or admin)"),
        )),
    }
}

fn issuer_is_loopback(issuer: &str) -> bool {
    let Ok(parsed) = Url::parse(issuer) else {
        return false;
    };
    match parsed.host() {
        Some(Host::Ipv4(v4)) => v4.is_loopback(),
        Some(Host::Ipv6(v6)) => v6.is_loopback(),
        Some(Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

fn issuer_host(issuer: &str) -> Option<String> {
    Url::parse(issuer.trim()).ok().and_then(|u| {
        u.host_str()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
    })
}

fn oidc_allow_private_env() -> bool {
    std::env::var("YUNTA_OIDC_ALLOW_PRIVATE")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn issuer_is_private_literal(issuer: &str) -> bool {
    match Url::parse(issuer.trim())
        .ok()
        .and_then(|u| u.host().map(|h| h.to_owned()))
    {
        Some(Host::Ipv4(v4)) => is_rfc1918_or_ula_ip(IpAddr::V4(v4)),
        Some(Host::Ipv6(v6)) => is_rfc1918_or_ula_ip(IpAddr::V6(v6)),
        _ => false,
    }
}

fn is_rfc1918_or_ula_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00,
    }
}

fn is_oidc_ip_forbidden(ip: IpAddr, allow_loopback: bool, allow_private: bool) -> bool {
    if is_cloud_metadata_ip(ip) {
        return true;
    }
    if allow_loopback && ip.is_loopback() {
        return false;
    }
    if allow_private && is_rfc1918_or_ula_ip(ip) {
        return false;
    }
    is_non_global_ip(ip)
}

fn validate_oidc_endpoint_url(
    raw: &str,
    issuer: &str,
    field: &str,
) -> Result<String, ProtocolError> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|err| {
        ProtocolError::new(
            ErrorCode::Unavailable,
            Some("oidc_discovery_invalid"),
            format!("OIDC `{field}` URL `{trimmed}` is invalid: {err}"),
        )
    })?;
    let allow_http = issuer.starts_with("http://");
    let scheme_ok = parsed.scheme() == "https" || (allow_http && parsed.scheme() == "http");
    if !scheme_ok || parsed.host_str().is_none() {
        return Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("oidc_discovery_invalid"),
            format!("OIDC `{field}` URL `{trimmed}` must use https:// (matching issuer scheme)"),
        ));
    }
    let allow_loopback = issuer_is_loopback(issuer);
    let parsed_host = parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase());
    let same_host_as_issuer = parsed_host.is_some() && parsed_host == issuer_host(issuer);
    // Allow private RFC 1918/ULA addresses only when the operator configured a literal
    // private IP issuer (same host) or explicitly set `YUNTA_OIDC_ALLOW_PRIVATE=1`,
    // preventing DNS rebinding on public issuer hostnames.
    let allow_private =
        (same_host_as_issuer && issuer_is_private_literal(issuer)) || oidc_allow_private_env();
    match parsed.host() {
        Some(Host::Ipv4(v4))
            if is_oidc_ip_forbidden(IpAddr::V4(v4), allow_loopback, allow_private) =>
        {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("oidc_ssrf_blocked"),
                format!("OIDC `{field}` URL `{trimmed}` resolves to forbidden IP `{v4}`"),
            ));
        }
        Some(Host::Ipv6(v6))
            if is_oidc_ip_forbidden(IpAddr::V6(v6), allow_loopback, allow_private) =>
        {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("oidc_ssrf_blocked"),
                format!("OIDC `{field}` URL `{trimmed}` resolves to forbidden IP `{v6}`"),
            ));
        }
        Some(Host::Domain(domain)) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            if lower == "metadata.google.internal"
                || lower == "metadata.goog"
                || (!allow_loopback
                    && (lower == "localhost"
                        || lower.ends_with(".localhost")
                        || (!allow_private && lower.ends_with(".local"))))
            {
                return Err(ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("oidc_ssrf_blocked"),
                    format!("OIDC `{field}` host `{domain}` is forbidden by SSRF policy"),
                ));
            }
        }
        _ => {}
    }
    Ok(parsed.to_string())
}

struct OidcSsrfDnsResolver {
    allow_loopback: bool,
    issuer_host: Option<String>,
    issuer_is_private_literal: bool,
    allow_private_env: bool,
}

impl reqwest::dns::Resolve for OidcSsrfDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let allow_loopback = self.allow_loopback;
        let host = name.as_str().to_string();
        let norm_host = host.trim_end_matches('.').to_ascii_lowercase();
        let allow_private = self.allow_private_env
            || (self.issuer_is_private_literal
                && self.issuer_host.as_deref() == Some(norm_host.as_str()));
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|err| Box::new(err) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();
            let mut filtered = Vec::with_capacity(addrs.len());
            for addr in addrs {
                let ip = addr.ip();
                if is_oidc_ip_forbidden(ip, allow_loopback, allow_private) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("OIDC host `{host}` resolved to blocked IP `{ip}`"),
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
                filtered.push(addr);
            }
            if filtered.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    format!("OIDC host `{host}` resolved to zero addresses"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            let iter: reqwest::dns::Addrs = Box::new(filtered.into_iter());
            Ok(iter)
        })
    }
}

fn build_oidc_http_client(
    ca_pem: Option<&[u8]>,
    allow_loopback: bool,
    issuer_host: Option<String>,
    issuer_is_private_literal: bool,
) -> Result<reqwest::Client, ProtocolError> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(OIDC_HTTP_TIMEOUT_SECS))
        .timeout(Duration::from_secs(OIDC_HTTP_TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(Arc::new(OidcSsrfDnsResolver {
            allow_loopback,
            issuer_host,
            issuer_is_private_literal,
            allow_private_env: oidc_allow_private_env(),
        }));
    if let Some(pem) = ca_pem {
        let certs = reqwest::Certificate::from_pem_bundle(pem).map_err(|err| {
            ProtocolError::invalid(
                "invalid_oidc_ca_cert",
                format!("invalid OIDC CA PEM bundle: {err}"),
            )
        })?;
        if certs.is_empty() {
            return Err(ProtocolError::invalid(
                "invalid_oidc_ca_cert",
                "OIDC CA PEM bundle contains no valid certificates",
            ));
        }
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }
    builder.build().map_err(|err| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("oidc_http_init"),
            format!("failed to initialize OIDC HTTP client: {err}"),
        )
    })
}

fn unauth(rule: &'static str, msg: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ErrorCode::Unauthenticated, Some(rule), msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oidc_endpoint_ssrf_guard_blocks_imds_private_and_loopback_on_public_issuer() {
        let public_issuer = "https://idp.example.com";
        for bad in [
            "https://169.254.169.254/latest/meta-data",
            "https://10.0.0.5/jwks.json",
            "https://127.0.0.1/jwks.json",
            "https://localhost/jwks.json",
            "https://metadata.google.internal/computeMetadata/",
        ] {
            let err = validate_oidc_endpoint_url(bad, public_issuer, "jwks_uri")
                .expect_err("public issuer must reject SSRF jwks_uri target");
            assert_eq!(err.rule.as_deref(), Some("oidc_ssrf_blocked"));
        }
        // Loopback issuer permits loopback jwks_uri (for local tests), while STILL blocking IMDS & RFC1918.
        let local_issuer = "http://127.0.0.1:8080";
        assert!(validate_oidc_endpoint_url(
            "http://127.0.0.1:8080/jwks.json",
            local_issuer,
            "jwks_uri"
        )
        .is_ok());
        assert_eq!(
            validate_oidc_endpoint_url(
                "http://169.254.169.254/latest/meta-data",
                local_issuer,
                "jwks_uri"
            )
            .unwrap_err()
            .rule
            .as_deref(),
            Some("oidc_ssrf_blocked")
        );
        assert_eq!(
            validate_oidc_endpoint_url("http://10.0.0.1/jwks.json", local_issuer, "jwks_uri")
                .unwrap_err()
                .rule
                .as_deref(),
            Some("oidc_ssrf_blocked")
        );
        // Operator-configured private RFC 1918 corporate IdP works on its own host, while
        // still rejecting redirects/jwks_uri to OTHER private hosts or cloud metadata.
        let corp_issuer = "https://10.20.30.40/oidc";
        assert!(validate_oidc_endpoint_url(
            "https://10.20.30.40/oidc/jwks.json",
            corp_issuer,
            "jwks_uri"
        )
        .is_ok());
        assert_eq!(
            validate_oidc_endpoint_url("https://10.20.30.99/jwks.json", corp_issuer, "jwks_uri")
                .unwrap_err()
                .rule
                .as_deref(),
            Some("oidc_ssrf_blocked")
        );
        assert_eq!(
            validate_oidc_endpoint_url(
                "https://169.254.169.254/latest/meta-data",
                corp_issuer,
                "jwks_uri"
            )
            .unwrap_err()
            .rule
            .as_deref(),
            Some("oidc_ssrf_blocked")
        );
        assert!(is_oidc_ip_forbidden(
            IpAddr::V4(std::net::Ipv4Addr::new(169, 254, 169, 254)),
            true,
            true
        ));
    }
}
