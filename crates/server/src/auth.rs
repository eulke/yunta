//! Bearer token storage (SHA-256 hashed at rest), caller identity context,
//! and role-based access enforcement for remote server connections.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use sha2::{Digest as Sha2Digest, Sha256};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    Method, Role, TokenCreateParams, TokenCreatedView, TokenPurpose, TokenView,
};

/// Single-use local `web` token lifetime in milliseconds (`60` seconds).
pub const WEB_TOKEN_TTL_MS: i64 = 60_000;

/// Single-use OIDC `gate_link` deep-link token default and maximum lifetime in milliseconds (`15` minutes).
pub const GATE_LINK_TOKEN_TTL_MS: i64 = 15 * 60 * 1_000;

/// Number of cryptographically random OS bytes drawn for every bearer token and web session (256 bits).
const TOKEN_ENTROPY_BYTES: usize = 32;

/// Web session inactivity timeout in milliseconds after the last browser connection closes (`10` minutes).
pub const DEFAULT_WEB_SESSION_IDLE_MS: i64 = 10 * 60 * 1_000;

/// HTTP cookie name carrying the browser session secret (`HttpOnly; SameSite=Strict`).
pub const WEB_SESSION_COOKIE_NAME: &str = "yunta_session";

/// Authenticated caller context attached to every RPC request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthContext {
    pub actor_id: String,
    pub role: Role,
    pub project: Option<String>,
    pub remote: bool,
}

impl AuthContext {
    /// Local `0600` Unix-socket caller holding full `Admin` privileges.
    #[must_use]
    pub fn local_admin(actor_id: String) -> Self {
        Self {
            actor_id,
            role: Role::Admin,
            project: None,
            remote: false,
        }
    }

    /// Checks whether this caller's role is authorized to invoke `method`.
    pub fn authorize(&self, method: Method) -> Result<(), ProtocolError> {
        if self.role.can_invoke(method) {
            return Ok(());
        }
        Err(ProtocolError::new(
            ErrorCode::Forbidden,
            Some("role_denied"),
            format!(
                "role `{}` cannot call `{}` (requires `{}`)",
                role_name(self.role),
                method.name(),
                role_name(method.min_role())
            ),
        ))
    }
}

#[derive(Debug, Clone)]
struct StoredToken {
    hash_hex: String,
    view: TokenView,
    used_once: bool,
    local_person: bool,
}

/// In-memory SHA-256 hashed token registry with one-time `web` token support.
#[derive(Default)]
pub struct TokenStore {
    inner: Mutex<TokenStoreInner>,
}

#[derive(Default)]
struct TokenStoreInner {
    next_id: u64,
    tokens: BTreeMap<String, StoredToken>,
}

impl TokenStore {
    /// Creates an empty token store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a new bearer token, stores only its SHA-256 hash, and returns
    /// the plaintext token once alongside its public [`TokenView`].
    pub fn create(&self, params: &TokenCreateParams) -> Result<TokenCreatedView, ProtocolError> {
        self.create_with_locality(params, false)
    }

    /// Creates a new bearer token, recording whether a `TokenPurpose::Web` token
    /// represents the local Unix-socket person (`remote == false`, `Role::Admin`).
    pub fn create_with_locality(
        &self,
        params: &TokenCreateParams,
        local_person: bool,
    ) -> Result<TokenCreatedView, ProtocolError> {
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let entropy = csprng_hex()?;
        guard.next_id = guard.next_id.saturating_add(1);
        let id = format!("tok-{}", guard.next_id);
        let secret = format!("ytk_{id}_{entropy}");
        let hash_hex = sha256_hex(secret.as_bytes());
        let view = TokenView {
            id: id.clone(),
            name: params.name.clone(),
            role: params.role,
            project: params.project.clone(),
            purpose: params.purpose,
            revoked: false,
            expires_at_ms: params.expires_at_ms,
        };
        guard.tokens.insert(
            id,
            StoredToken {
                hash_hex,
                view: view.clone(),
                used_once: false,
                local_person,
            },
        );
        Ok(TokenCreatedView {
            token: secret,
            meta: view,
            web_url: None,
        })
    }

    /// Returns `true` when at least one unredeemed, non-revoked, unexpired `TokenPurpose::Web` token exists.
    #[must_use]
    pub fn has_pending_web_tokens(&self, now_ms: i64) -> bool {
        let Ok(guard) = self.inner.lock() else {
            return true;
        };
        guard.tokens.values().any(|t| {
            t.view.purpose == TokenPurpose::Web
                && !t.view.revoked
                && !t.used_once
                && t.view.expires_at_ms.is_none_or(|exp| now_ms < exp)
        })
    }

    /// Lists public token metadata (never includes raw secrets).
    pub fn list(&self) -> Result<Vec<TokenView>, ProtocolError> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        Ok(guard.tokens.values().map(|t| t.view.clone()).collect())
    }

    /// Revokes a token by id.
    pub fn revoke(&self, id: &str) -> Result<(), ProtocolError> {
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let Some(tok) = guard.tokens.get_mut(id) else {
            return Err(ProtocolError::not_found("token", id));
        };
        tok.view.revoked = true;
        Ok(())
    }

    /// Authenticates a bearer API service token (`TokenPurpose::Service`) at `now_ms`.
    /// Rejects single-use `TokenPurpose::Web` and `TokenPurpose::GateLink` tokens so they
    /// cannot be replayed as persistent API credentials.
    pub fn authenticate(&self, raw_token: &str, now_ms: i64) -> Result<AuthContext, ProtocolError> {
        let hash = sha256_hex(raw_token.as_bytes());
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        let Some(entry) = guard.tokens.values().find(|t| t.hash_hex == hash) else {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("invalid_token"),
                "provide a valid bearer token via `Authorization: Bearer <token>`",
            ));
        };
        match entry.view.purpose {
            TokenPurpose::Service => {}
            TokenPurpose::Web => {
                return Err(ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some("invalid_token_purpose"),
                    "single-use web tokens must be redeemed at `/?t=<token>`, not sent as Bearer tokens",
                ));
            }
            TokenPurpose::GateLink => {
                return Err(ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some("invalid_token_purpose"),
                    "single-use gate_link tokens must be redeemed via the gate link flow, not sent as Bearer API tokens",
                ));
            }
        }
        check_token_active(entry, now_ms)?;
        Ok(AuthContext {
            actor_id: entry.view.name.clone(),
            role: entry.view.role,
            project: entry.view.project.clone(),
            remote: true,
        })
    }

    /// Redeems a single-use `TokenPurpose::GateLink` deep-link token at `now_ms`, marking it spent atomically.
    pub fn authenticate_gate_link(
        &self,
        raw_token: &str,
        now_ms: i64,
    ) -> Result<AuthContext, ProtocolError> {
        let hash = sha256_hex(raw_token.as_bytes());
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let Some(entry) = guard.tokens.values_mut().find(|t| t.hash_hex == hash) else {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("invalid_token"),
                "invalid gate_link token",
            ));
        };
        if entry.view.purpose != TokenPurpose::GateLink {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("invalid_token_purpose"),
                "expected a single-use `gate_link` token",
            ));
        }
        check_token_active(entry, now_ms)?;
        if entry.used_once {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("token_spent"),
                "single-use gate_link token was already redeemed",
            ));
        }
        entry.used_once = true;
        Ok(AuthContext {
            actor_id: entry.view.name.clone(),
            role: entry.view.role,
            project: entry.view.project.clone(),
            remote: true,
        })
    }

    /// Redeems a single-use `TokenPurpose::Web` token at `now_ms`, marking it spent atomically.
    /// Rejects non-`Web` tokens (`service`, `gate_link`) and, when `require_local` is `true`,
    /// rejects any token not minted by the local Unix-socket person.
    pub fn authenticate_web_login(
        &self,
        raw_token: &str,
        now_ms: i64,
        require_local: bool,
    ) -> Result<AuthContext, ProtocolError> {
        let hash = sha256_hex(raw_token.as_bytes());
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let Some(entry) = guard.tokens.values_mut().find(|t| t.hash_hex == hash) else {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("invalid_token"),
                "invalid web login token; run `yunta open` to mint a new one",
            ));
        };
        if entry.view.purpose != TokenPurpose::Web {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("invalid_token_purpose"),
                "only single-use `web` tokens can start a browser session",
            ));
        }
        if require_local && !entry.local_person {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("local_only"),
                "local web sessions require a token minted over the local daemon socket",
            ));
        }
        if !require_local && entry.local_person {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("local_only"),
                "local web login tokens can only be redeemed on the local loopback web listener",
            ));
        }
        check_token_active(entry, now_ms)?;
        if entry.used_once {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("token_spent"),
                "single-use web token was already redeemed",
            ));
        }
        entry.used_once = true;
        if entry.local_person {
            return Ok(AuthContext::local_admin(entry.view.name.clone()));
        }
        Ok(AuthContext {
            actor_id: entry.view.name.clone(),
            role: entry.view.role,
            project: entry.view.project.clone(),
            remote: true,
        })
    }
}

fn check_token_active(entry: &StoredToken, now_ms: i64) -> Result<(), ProtocolError> {
    if entry.view.revoked {
        return Err(ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("token_revoked"),
            "token has been revoked; mint a new token with `yunta token create`",
        ));
    }
    if let Some(exp) = entry.view.expires_at_ms {
        if now_ms >= exp {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("token_expired"),
                "token has expired; renew login or mint a new service token",
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct StoredWebSession {
    auth: AuthContext,
    last_active_ms: i64,
    active_ws: usize,
}

/// RAII guard tracking one active browser WebSocket connection on a web session.
pub struct WebSocketSessionGuard {
    store: Arc<WebSessionStore>,
    session_hash: String,
}

impl Drop for WebSocketSessionGuard {
    fn drop(&mut self) {
        let now_ms = current_epoch_ms();
        if let Ok(mut guard) = self.store.sessions.lock() {
            if let Some(sess) = guard.get_mut(&self.session_hash) {
                sess.active_ws = sess.active_ws.saturating_sub(1);
                sess.last_active_ms = now_ms;
            }
        }
    }
}

/// In-memory browser session store backing `HttpOnly; SameSite=Strict` cookies
/// exchanged from single-use `web` tokens, with idle expiry after the last
/// WebSocket/HTTP connection closes.
pub struct WebSessionStore {
    sessions: Mutex<BTreeMap<String, StoredWebSession>>,
    idle_timeout_ms: AtomicU64,
}

impl Default for WebSessionStore {
    fn default() -> Self {
        Self::new(DEFAULT_WEB_SESSION_IDLE_MS)
    }
}

impl WebSessionStore {
    /// Creates a new web session store with `idle_timeout_ms` inactivity expiry.
    #[must_use]
    pub fn new(idle_timeout_ms: i64) -> Self {
        let clamped = u64::try_from(idle_timeout_ms.max(1)).unwrap_or(600_000);
        Self {
            sessions: Mutex::new(BTreeMap::new()),
            idle_timeout_ms: AtomicU64::new(clamped),
        }
    }

    /// Overrides the inactivity timeout in milliseconds (primarily for integration tests).
    pub fn set_idle_timeout_ms(&self, idle_timeout_ms: i64) {
        let clamped = u64::try_from(idle_timeout_ms.max(1)).unwrap_or(1);
        self.idle_timeout_ms.store(clamped, Ordering::Release);
    }

    /// Returns the configured inactivity timeout in milliseconds.
    #[must_use]
    pub fn idle_timeout_ms(&self) -> i64 {
        i64::try_from(self.idle_timeout_ms.load(Ordering::Acquire))
            .unwrap_or(DEFAULT_WEB_SESSION_IDLE_MS)
    }

    /// Creates a new browser session for `auth`, storing only its SHA-256 hash
    /// and returning the plaintext cookie value once.
    pub fn create_session(&self, auth: AuthContext, now_ms: i64) -> Result<String, ProtocolError> {
        let secret = format!("yws_{}", csprng_hex()?);
        let hash = sha256_hex(secret.as_bytes());
        let mut guard = self.sessions.lock().map_err(|_| lock_err())?;
        guard.insert(
            hash,
            StoredWebSession {
                auth,
                last_active_ms: now_ms,
                active_ws: 0,
            },
        );
        Ok(secret)
    }

    /// Validates a `Cookie` header containing `yunta_session=<sid>`, updates
    /// activity timestamp, and returns `(session_hash, AuthContext)`.
    pub fn authenticate_cookie_header(
        &self,
        cookie_header: &str,
        now_ms: i64,
    ) -> Result<(String, AuthContext), ProtocolError> {
        let Some(raw_sid) = extract_cookie(cookie_header, WEB_SESSION_COOKIE_NAME) else {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("missing_web_session"),
                "web session missing; run `yunta open` to authenticate",
            ));
        };
        let hash = sha256_hex(raw_sid.as_bytes());
        let timeout_ms = self.idle_timeout_ms();
        let mut guard = self.sessions.lock().map_err(|_| lock_err())?;
        let Some(sess) = guard.get_mut(&hash) else {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("session_expired"),
                "web session expired; run `yunta open` again",
            ));
        };
        if sess.active_ws == 0 && now_ms.saturating_sub(sess.last_active_ms) >= timeout_ms {
            guard.remove(&hash);
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("session_expired"),
                "web session expired; run `yunta open` again",
            ));
        }
        sess.last_active_ms = now_ms;
        Ok((hash, sess.auth.clone()))
    }

    /// Registers one live WebSocket connection on `session_hash` until the returned guard drops.
    pub fn track_ws(self: &Arc<Self>, session_hash: String) -> Option<WebSocketSessionGuard> {
        let mut guard = self.sessions.lock().ok()?;
        let sess = guard.get_mut(&session_hash)?;
        sess.active_ws = sess.active_ws.saturating_add(1);
        sess.last_active_ms = current_epoch_ms();
        Some(WebSocketSessionGuard {
            store: Arc::clone(self),
            session_hash,
        })
    }

    /// Prunes expired sessions and returns the number of remaining active sessions.
    #[must_use]
    pub fn prune_and_count(&self, now_ms: i64) -> usize {
        let timeout_ms = self.idle_timeout_ms();
        let Ok(mut guard) = self.sessions.lock() else {
            return 0;
        };
        guard
            .retain(|_, s| s.active_ws > 0 || now_ms.saturating_sub(s.last_active_ms) < timeout_ms);
        guard.len()
    }
}

/// Extracts a named cookie value from an HTTP `Cookie` header string.
#[must_use]
pub fn extract_cookie<'a>(cookie_header: &'a str, name: &str) -> Option<&'a str> {
    for part in cookie_header.split(';') {
        if let Some((k, v)) = part.trim().split_once('=') {
            if k.trim() == name {
                let val = v.trim();
                if !val.is_empty() {
                    return Some(val);
                }
            }
        }
    }
    None
}

fn current_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0)
}

fn csprng_hex() -> Result<String, ProtocolError> {
    let mut rnd = [0u8; TOKEN_ENTROPY_BYTES];
    getrandom::fill(&mut rnd).map_err(|err| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("entropy_unavailable"),
            format!("OS cryptographic randomness unavailable: {err}"),
        )
    })?;
    Ok(encode_hex(&rnd))
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Computes lowercase hex SHA-256 of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Returns the lowercase wire name for `role`.
#[must_use]
pub const fn role_name(role: Role) -> &'static str {
    match role {
        Role::Viewer => "viewer",
        Role::Runner => "runner",
        Role::Approver => "approver",
        Role::Admin => "admin",
        Role::Worker => "worker",
        Role::BridgeRelay => "bridge_relay",
        Role::Deployer => "deployer",
    }
}

fn lock_err() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Internal,
        Some("lock"),
        "token store mutex poisoned",
    )
}
