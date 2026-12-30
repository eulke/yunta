//! Bearer token storage (SHA-256 hashed at rest), caller identity context,
//! and role-based access enforcement for remote server connections.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde::{Deserialize, Serialize};
use sha2::{Digest as Sha2Digest, Sha256};
use yunta_domain::event::{Actor, ActorKind, Surface};
use yunta_domain::id::BridgeName;
use yunta_domain::ingestion::WorkItemSource;
use yunta_domain::organizations::Principal;
use yunta_protocol::bridges::rule;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    Method, Role, TokenCreateParams, TokenCreatedView, TokenPurpose, TokenView,
};
use yunta_store::backend::ControlStore;
use yunta_store::server_state::{PersistedTokenRow, PersistedWebSessionRow};

/// Single-use local `web` token lifetime in milliseconds (`60` seconds).
pub const WEB_TOKEN_TTL_MS: i64 = 60_000;

/// Single-use OIDC `gate_link` deep-link token default and maximum lifetime in milliseconds (`15` minutes).
pub const GATE_LINK_TOKEN_TTL_MS: i64 = 15 * 60 * 1_000;

/// Number of cryptographically random OS bytes drawn for every bearer token and web session (256 bits).
const TOKEN_ENTROPY_BYTES: usize = 32;

/// Web session inactivity timeout in milliseconds after the last browser connection closes (`10` minutes).
pub const DEFAULT_WEB_SESSION_IDLE_MS: i64 = 10 * 60 * 1_000;

/// Maximum simultaneous in-memory browser sessions retained before evicting oldest idle entries.
const MAX_WEB_SESSIONS: usize = 4_096;

/// HTTP cookie name carrying the browser session secret (`HttpOnly; SameSite=Strict` locally, `SameSite=Lax` remotely).
pub const WEB_SESSION_COOKIE_NAME: &str = "yunta_session";

/// The bridge that carries a request for a person of its tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relayed {
    pub bridge: BridgeName,
    /// The linked account that asks, so a later confirmation can check the same link.
    pub account: String,
    /// What names the event of the tool the request comes from.
    pub delivery: Option<String>,
}

impl Relayed {
    /// The key the store keeps the delivery under once a request uses it up. Two bridges can name
    /// an event of theirs the same.
    #[must_use]
    pub fn delivery_key(&self) -> Option<String> {
        let delivery = self.delivery.as_ref()?;
        Some(format!("{}:{delivery}", self.bridge))
    }
}

/// Transport facts for this request only. Neither a bearer nor a stored browser session tells
/// whether this connection can carry credentials or belongs to a managed program.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) enum Transport {
    #[default]
    Network,
    Protected,
    Connector {
        revision: u64,
        source: Option<String>,
    },
}

/// Authenticated caller context attached to every RPC request.
///
/// It is always whoever the request is for. When a bridge asks for a person, it is that person with
/// their own access and the bridge in `relayed`, so nothing that checks a caller has to know that
/// there are bridges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthContext {
    #[serde(skip)]
    pub(crate) transport: Transport,
    /// Binds an in-flight browser consent to its original login, including across sockets.
    #[serde(skip)]
    pub(crate) web_session: Option<String>,
    pub actor_id: String,
    pub role: Role,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub remote: bool,
    #[serde(default)]
    pub groups: Vec<String>,
    /// Raw OIDC bearer JWT held only in memory for downstream RAG forwarding; never persisted to `web_sessions`.
    #[serde(skip)]
    pub oidc_token: Option<String>,
    /// Absent for whoever calls by themselves. Never persisted: what a person starts through a
    /// bridge goes on in their own name.
    #[serde(skip)]
    pub relayed: Option<Relayed>,
}

impl AuthContext {
    /// Local `0600` Unix-socket caller holding full `Admin` privileges.
    #[must_use]
    pub fn local_admin(actor_id: String) -> Self {
        Self {
            transport: Transport::Protected,
            web_session: None,
            actor_id,
            role: Role::Admin,
            project: None,
            remote: false,
            groups: Vec::new(),
            oidc_token: None,
            relayed: None,
        }
    }

    /// Constructs a remote authenticated caller context with no OIDC groups or bearer token.
    #[must_use]
    pub fn remote_principal(actor_id: String, role: Role, project: Option<String>) -> Self {
        Self {
            transport: Transport::Network,
            web_session: None,
            actor_id,
            role,
            project,
            remote: true,
            groups: Vec::new(),
            oidc_token: None,
            relayed: None,
        }
    }

    /// The person `subject`, for whom the bridge that holds this token asks: what they can do is
    /// their own, and never more than the project the token is for.
    #[must_use]
    pub fn for_person(&self, subject: String, role: Role, relayed: Relayed) -> Self {
        Self {
            relayed: Some(relayed),
            transport: self.transport.clone(),
            ..Self::remote_principal(subject, role, self.project.clone())
        }
    }

    /// Whoever calls, to look for them among the members of a workspace or a team.
    #[must_use]
    pub fn principal(&self) -> Principal<'_> {
        if self.role == Role::BridgeRelay {
            Principal::Bridge(&self.actor_id)
        } else {
            Principal::Actor {
                id: &self.actor_id,
                groups: &self.groups,
            }
        }
    }

    /// Whoever calls, as an event keeps them.
    #[must_use]
    pub fn actor(&self, surface: Surface) -> Actor {
        let itself = if self.role == Role::BridgeRelay {
            ActorKind::Bridge
        } else {
            ActorKind::Person
        };
        Actor {
            kind: itself,
            id: self.actor_id.clone(),
            via: surface,
            relayed_by: self.relayed.as_ref().map(|by| by.bridge.to_string()),
        }
    }

    /// Where what they ask for comes from.
    #[must_use]
    pub fn source(&self) -> WorkItemSource {
        self.relayed
            .as_ref()
            .map_or(WorkItemSource::Workspace, |by| by.bridge.clone().into())
    }

    /// Refuses an approval that a bridge brings to an organization that takes none that way. What an
    /// approval of somebody else needs is for whoever asks to check.
    pub fn authorize_approval(&self) -> Result<(), ProtocolError> {
        if self.relayed.is_none() || self.role.can_invoke(Method::DecisionResolve) {
            return Ok(());
        }
        Err(ProtocolError::new(
            ErrorCode::Forbidden,
            Some(rule::TRUSTED_IDENTITY_MAPPING),
            "an approval, a note or more of a limit through a bridge needs `trusted_identity_mapping: true` in the signed policy of the organization; without it, do it in Yunta",
        ))
    }

    /// Checks whether this caller's role and project scope are authorized to invoke `method`.
    pub fn authorize(&self, method: Method) -> Result<(), ProtocolError> {
        if !self.role.can_invoke(method) {
            if Role::Approver.can_invoke(method) {
                self.authorize_approval()?;
            }
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("role_denied"),
                format!(
                    "role `{}` cannot call `{}` (requires `{}`)",
                    role_name(self.role),
                    method.name(),
                    role_name(method.min_role())
                ),
            ));
        }
        if method.requires_unscoped_operator() {
            if let Some(scoped) = self.project.as_deref() {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("project_scope_denied"),
                    format!(
                        "token is scoped to project `{scoped}`; organization-wide method `{}` requires an unscoped operator token",
                        method.name()
                    ),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct StoredToken {
    hash_hex: String,
    view: TokenView,
    used_once: bool,
    local_person: bool,
}

/// SHA-256 hashed token registry with one-time `web`/`gate_link` token support,
/// backed durably by a [`ControlStore`] or operating ephemerally in memory during Maintenance Mode.
pub struct TokenStore {
    store: Option<Arc<ControlStore>>,
    inner: yunta_blocking::Mutex<TokenStoreInner>,
}

#[derive(Default)]
struct TokenStoreInner {
    next_id: u64,
    tokens: BTreeMap<String, StoredToken>,
    by_hash: HashMap<String, String>,
}

impl Default for TokenStore {
    fn default() -> Self {
        Self::new()
    }
}

impl TokenStore {
    /// Creates an ephemeral in-memory token registry opening zero storage handles
    /// (used for local single-use `web` tokens while the daemon is in Maintenance Mode).
    #[must_use]
    pub fn new() -> Self {
        Self {
            store: None,
            inner: yunta_blocking::Mutex::new(TokenStoreInner::default()),
        }
    }

    /// Creates a store-backed token registry seeded from persisted tokens and sequence numbers.
    pub fn with_store(store: Arc<ControlStore>) -> Result<Self, ProtocolError> {
        let max_seq = store.max_token_seq().map_err(store_err)?;
        let persisted_rows = store.list_tokens().map_err(store_err)?;
        let mut tokens = BTreeMap::new();
        let mut by_hash = HashMap::with_capacity(persisted_rows.len());
        for row in persisted_rows {
            let entry = stored_token_from_row(row);
            by_hash.insert(entry.hash_hex.clone(), entry.view.id.clone());
            tokens.insert(entry.view.id.clone(), entry);
        }
        Ok(Self {
            store: Some(store),
            inner: yunta_blocking::Mutex::new(TokenStoreInner {
                next_id: max_seq,
                tokens,
                by_hash,
            }),
        })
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
        /// Maximum retry attempts when allocating a sequential token ID across concurrent
        /// stateless Control Plane pods sharing one PostgreSQL database.
        const MAX_TOKEN_INSERT_ATTEMPTS: usize = 8;

        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        for attempt in 0..MAX_TOKEN_INSERT_ATTEMPTS {
            if let Some(ref db) = self.store {
                if let Ok(remote_max) = db.max_token_seq() {
                    guard.next_id = guard.next_id.max(remote_max);
                }
            }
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
            if let Some(ref db) = self.store {
                let row = PersistedTokenRow {
                    id: id.clone(),
                    name: params.name.clone(),
                    hash_hex: hash_hex.clone(),
                    role: role_name(params.role).to_string(),
                    project: params.project.clone(),
                    purpose: purpose_name(params.purpose).to_string(),
                    revoked: false,
                    used_once: false,
                    local_person,
                    expires_at_ms: params.expires_at_ms,
                };
                if let Err(err) = db.insert_token(&row) {
                    let msg = err.to_string();
                    let is_pk_collision = msg.contains("23505")
                        || msg.contains("duplicate key")
                        || msg.contains("tokens_pkey")
                        || msg.contains("UNIQUE constraint");
                    if is_pk_collision && attempt + 1 < MAX_TOKEN_INSERT_ATTEMPTS {
                        continue;
                    }
                    return Err(store_err(err));
                }
            }
            guard.by_hash.insert(hash_hex.clone(), id.clone());
            guard.tokens.insert(
                id,
                StoredToken {
                    hash_hex,
                    view: view.clone(),
                    used_once: false,
                    local_person,
                },
            );
            return Ok(TokenCreatedView {
                token: secret,
                meta: view,
                web_url: None,
                web_bundle_available: None,
            });
        }
        Err(ProtocolError::new(
            ErrorCode::Conflict,
            Some("token_id_conflict"),
            "failed to allocate unique token id after retries",
        ))
    }

    /// Returns `true` when at least one unredeemed, non-revoked, unexpired `TokenPurpose::Web` token exists.
    #[must_use]
    pub fn has_pending_web_tokens(&self, now_ms: i64) -> bool {
        if let Some(ref db) = self.store {
            if db.is_postgres() {
                let Ok(rows) = db.list_tokens() else {
                    return true;
                };
                return rows.iter().any(|r| {
                    parse_purpose_str(&r.purpose) == TokenPurpose::Web
                        && !r.revoked
                        && !r.used_once
                        && r.expires_at_ms.is_none_or(|exp| now_ms < exp)
                });
            }
        }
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
        if let Some(ref db) = self.store {
            let rows = db.list_tokens().map_err(store_err)?;
            return Ok(rows.into_iter().map(token_view_from_row).collect());
        }
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        Ok(guard.tokens.values().map(|t| t.view.clone()).collect())
    }

    /// Revokes a token by id.
    pub fn revoke(&self, id: &str) -> Result<(), ProtocolError> {
        if let Some(ref db) = self.store {
            let changed = db.revoke_token(id).map_err(store_err)?;
            if !changed {
                return Err(ProtocolError::not_found("token", id));
            }
            if let Ok(mut guard) = self.inner.lock() {
                if let Some(tok) = guard.tokens.get_mut(id) {
                    tok.view.revoked = true;
                }
            }
            return Ok(());
        }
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
        let entry = self.lookup_by_hash(&hash)?.ok_or_else(|| {
            ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("invalid_token"),
                "provide a valid bearer token via `Authorization: Bearer <token>`",
            )
        })?;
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
        check_token_active(&entry, now_ms)?;
        Ok(AuthContext::remote_principal(
            entry.view.name.clone(),
            entry.view.role,
            entry.view.project.clone(),
        ))
    }

    /// Redeems a single-use `TokenPurpose::GateLink` deep-link token at `now_ms`, marking it spent atomically.
    pub fn authenticate_gate_link(
        &self,
        raw_token: &str,
        now_ms: i64,
    ) -> Result<AuthContext, ProtocolError> {
        let hash = sha256_hex(raw_token.as_bytes());
        let Some(entry) = self.lookup_by_hash_fresh(&hash)? else {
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
        check_token_active(&entry, now_ms)?;
        if !self.mark_used_once(&entry.view.id)? {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("token_spent"),
                "single-use gate_link token was already redeemed",
            ));
        }
        Ok(AuthContext::remote_principal(
            entry.view.name,
            entry.view.role,
            entry.view.project,
        ))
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
        let Some(entry) = self.lookup_by_hash_fresh(&hash)? else {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("invalid_token"),
                "invalid web login token; run `yunta open` to mint a new one",
            ));
        };
        validate_web_login_entry(&entry, now_ms, require_local)?;
        if !self.mark_used_once(&entry.view.id)? {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("token_spent"),
                "single-use web token was already redeemed",
            ));
        }
        if entry.local_person {
            return Ok(AuthContext::local_admin(entry.view.name));
        }
        Ok(AuthContext::remote_principal(
            entry.view.name,
            entry.view.role,
            entry.view.project,
        ))
    }

    fn lookup_by_hash_fresh(&self, hash_hex: &str) -> Result<Option<StoredToken>, ProtocolError> {
        if let Some(ref db) = self.store {
            let row = db.find_token_by_hash(hash_hex).map_err(store_err)?;
            return Ok(row.map(stored_token_from_row));
        }
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        Ok(guard
            .by_hash
            .get(hash_hex)
            .and_then(|id| guard.tokens.get(id))
            .cloned())
    }

    fn mark_used_once(&self, id: &str) -> Result<bool, ProtocolError> {
        if let Some(ref db) = self.store {
            if !db.mark_token_used_once(id).map_err(store_err)? {
                return Ok(false);
            }
            if let Ok(mut guard) = self.inner.lock() {
                if let Some(tok) = guard.tokens.get_mut(id) {
                    tok.used_once = true;
                }
            }
            return Ok(true);
        }
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let Some(tok) = guard.tokens.get_mut(id) else {
            return Ok(false);
        };
        if tok.used_once || tok.view.revoked {
            return Ok(false);
        }
        tok.used_once = true;
        Ok(true)
    }

    fn lookup_by_hash(&self, hash_hex: &str) -> Result<Option<StoredToken>, ProtocolError> {
        if let Some(ref db) = self.store {
            if db.is_postgres() {
                // Always consult the shared PostgreSQL control store so revocations committed
                // by another stateless API pod take effect immediately.
                let row = db.find_token_by_hash(hash_hex).map_err(store_err)?;
                return Ok(row.map(stored_token_from_row));
            }
        }
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        Ok(guard
            .by_hash
            .get(hash_hex)
            .and_then(|id| guard.tokens.get(id))
            .cloned())
    }
}

fn validate_web_login_entry(
    entry: &StoredToken,
    now_ms: i64,
    require_local: bool,
) -> Result<(), ProtocolError> {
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
    check_token_active(entry, now_ms)
}

fn token_view_from_row(row: PersistedTokenRow) -> TokenView {
    TokenView {
        id: row.id,
        name: row.name,
        role: parse_role_str(&row.role),
        project: row.project,
        purpose: parse_purpose_str(&row.purpose),
        revoked: row.revoked,
        expires_at_ms: row.expires_at_ms,
    }
}

fn stored_token_from_row(row: PersistedTokenRow) -> StoredToken {
    let hash_hex = row.hash_hex.clone();
    let used_once = row.used_once;
    let local_person = row.local_person;
    StoredToken {
        hash_hex,
        view: token_view_from_row(row),
        used_once,
        local_person,
    }
}

const fn purpose_name(purpose: TokenPurpose) -> &'static str {
    match purpose {
        TokenPurpose::Service => "service",
        TokenPurpose::Web => "web",
        TokenPurpose::GateLink => "gate_link",
    }
}

fn parse_purpose_str(raw: &str) -> TokenPurpose {
    match raw {
        "web" => TokenPurpose::Web,
        "gate_link" => TokenPurpose::GateLink,
        _ => TokenPurpose::Service,
    }
}

fn parse_role_str(raw: &str) -> Role {
    match raw {
        "admin" => Role::Admin,
        "approver" => Role::Approver,
        "runner" => Role::Runner,
        "worker" => Role::Worker,
        "bridge_relay" => Role::BridgeRelay,
        "deployer" => Role::Deployer,
        _ => Role::Viewer,
    }
}

fn store_err(err: yunta_store::traits::StoreError) -> ProtocolError {
    yunta_engine::engine::store_error_to_protocol(err)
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

impl WebSocketSessionGuard {
    /// Returns the SHA-256 session hash tracked by this active WebSocket guard.
    #[must_use]
    pub fn session_hash(&self) -> &str {
        &self.session_hash
    }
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
        if let Some(db) = self.store.attached_store().as_ref() {
            let new_expires_at_ms = now_ms.saturating_add(self.store.idle_timeout_ms());
            // best-effort: refresh durable web session activity timestamp after WS disconnect.
            let _ = db.touch_web_session(&self.session_hash, now_ms, new_expires_at_ms);
        }
    }
}

/// Broadcast channel capacity for live WebSocket session-revocation notifications.
const MAX_WEB_SESSION_REVOCATION_QUEUE: usize = 256;

/// Browser session store backing `HttpOnly` session cookies exchanged from
/// single-use `web`/`gate_link` tokens or interactive OIDC login.
///
/// Starts detached during Maintenance Mode (executing zero SQLite reads or writes)
/// and attaches a durable [`ControlStore`] once the daemon enters Ready mode, flushing
/// live Maintenance-mode sessions so cookies survive transitions and multi-pod fan-out.
pub struct WebSessionStore {
    sessions: Mutex<BTreeMap<String, StoredWebSession>>,
    idle_timeout_ms: AtomicU64,
    store: RwLock<Option<Arc<ControlStore>>>,
    revoked_tx: tokio::sync::broadcast::Sender<String>,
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
        let (revoked_tx, _) = tokio::sync::broadcast::channel(MAX_WEB_SESSION_REVOCATION_QUEUE);
        Self {
            sessions: Mutex::new(BTreeMap::new()),
            idle_timeout_ms: AtomicU64::new(clamped),
            store: RwLock::new(None),
            revoked_tx,
        }
    }

    /// Subscribes to revoked session hashes so established WebSocket connections terminate
    /// immediately upon local logout or peer-pod `SessionRevoked` synchronization.
    #[must_use]
    pub fn subscribe_revocations(&self) -> tokio::sync::broadcast::Receiver<String> {
        self.revoked_tx.subscribe()
    }

    /// Attaches a durable [`ControlStore`] once the daemon is Ready and flushes any
    /// live sessions minted during Maintenance Mode so browser cookies survive transition
    /// and multi-pod deployments without a `401`.
    pub fn attach_store(&self, store: Arc<ControlStore>) -> Result<(), ProtocolError> {
        let mut slot = self.store.write().map_err(|_| lock_err())?;
        if slot.is_some() {
            return Ok(());
        }
        let timeout_ms = self.idle_timeout_ms();
        let sessions = self.sessions.lock().map_err(|_| lock_err())?;
        let mut rows = Vec::with_capacity(sessions.len());
        for (hash, session) in sessions.iter() {
            let auth_json = serde_json::to_string(&session.auth).map_err(|err| {
                tracing::error!(error = %err, "failed serializing web session context");
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("serde"),
                    "failed serializing web session context",
                )
            })?;
            rows.push(PersistedWebSessionRow {
                session_hash: hash.clone(),
                auth_json,
                created_at_ms: session.last_active_ms,
                last_active_ms: session.last_active_ms,
                expires_at_ms: session.last_active_ms.saturating_add(timeout_ms),
            });
        }
        if !rows.is_empty() {
            store.upsert_web_sessions(&rows).map_err(store_err)?;
        }
        *slot = Some(store);
        Ok(())
    }

    // Hold this guard across memory and database access. Attachment cannot
    // split a logout or authentication between the two modes.
    fn attached_store(&self) -> std::sync::RwLockReadGuard<'_, Option<Arc<ControlStore>>> {
        self.store
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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

    /// Creates a new browser session for `auth`, pruning expired sessions and enforcing
    /// a hard in-memory capacity cap so long-running remote daemons never leak memory.
    pub fn create_session(&self, auth: AuthContext, now_ms: i64) -> Result<String, ProtocolError> {
        let attached = self.attached_store();
        let secret = format!("yws_{}", csprng_hex()?);
        let hash = sha256_hex(secret.as_bytes());
        let timeout_ms = self.idle_timeout_ms();
        let mut guard = self.sessions.lock().map_err(|_| lock_err())?;
        guard
            .retain(|_, s| s.active_ws > 0 || now_ms.saturating_sub(s.last_active_ms) < timeout_ms);
        while guard.len() >= MAX_WEB_SESSIONS {
            let oldest_idle = guard
                .iter()
                .filter(|(_, s)| s.active_ws == 0)
                .min_by_key(|(_, s)| s.last_active_ms)
                .map(|(k, _)| k.clone());
            let Some(victim) = oldest_idle else {
                return Err(ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("web_session_capacity"),
                    "maximum active browser web sessions reached",
                ));
            };
            guard.remove(&victim);
        }
        guard.insert(
            hash.clone(),
            StoredWebSession {
                auth: auth.clone(),
                last_active_ms: now_ms,
                active_ws: 0,
            },
        );
        drop(guard);
        if let Some(db) = attached.as_ref() {
            let auth_json = serde_json::to_string(&auth).map_err(|err| {
                tracing::error!(error = %err, "failed serializing web session context");
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("serde"),
                    "failed serializing web session context",
                )
            })?;
            let expires_at_ms = now_ms.saturating_add(timeout_ms);
            let row = PersistedWebSessionRow {
                session_hash: hash.clone(),
                auth_json,
                created_at_ms: now_ms,
                last_active_ms: now_ms,
                expires_at_ms,
            };
            if let Err(err) = db.upsert_web_sessions(&[row]) {
                if let Ok(mut guard) = self.sessions.lock() {
                    guard.remove(&hash);
                }
                return Err(store_err(err));
            }
        }
        Ok(secret)
    }

    /// Validates an already-extracted `yunta_session` cookie value without listener-mode filtering,
    /// refreshes its durable sliding expiry, and returns `(session_hash, AuthContext)`.
    pub fn authenticate_session_id(
        &self,
        raw_sid: &str,
        now_ms: i64,
    ) -> Result<(String, AuthContext), ProtocolError> {
        self.authenticate_session_id_inner(raw_sid, now_ms, None)
    }

    /// Validates an already-extracted `yunta_session` cookie value for a specific HTTP/WS listener
    /// (`remote_listener == true` for remote servers, `false` for local loopback web),
    /// rejecting cross-listener session replay (`local` cookie on remote listener or vice versa),
    /// verifying durable non-revocation, and extending its sliding inactivity window.
    pub fn authenticate_session_id_for_listener(
        &self,
        raw_sid: &str,
        now_ms: i64,
        remote_listener: bool,
    ) -> Result<(String, AuthContext), ProtocolError> {
        self.authenticate_session_id_inner(raw_sid, now_ms, Some(remote_listener))
    }

    fn authenticate_session_id_inner(
        &self,
        raw_sid: &str,
        now_ms: i64,
        expected_remote: Option<bool>,
    ) -> Result<(String, AuthContext), ProtocolError> {
        if raw_sid.is_empty() {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("missing_web_session"),
                "web session missing; run `yunta open` to authenticate",
            ));
        }
        let hash = sha256_hex(raw_sid.as_bytes());
        let timeout_ms = self.idle_timeout_ms();
        let new_expires_at_ms = now_ms.saturating_add(timeout_ms);
        let attached_db = self.attached_store();

        let cached = {
            let mut guard = self.sessions.lock().map_err(|_| lock_err())?;
            if let Some(sess) = guard.get(&hash) {
                if sess.active_ws == 0 && now_ms.saturating_sub(sess.last_active_ms) >= timeout_ms {
                    // Evict locally stale cache entry; when a durable store is attached, fall
                    // through to consult it because a peer pod may have extended this session.
                    guard.remove(&hash);
                    Some(Err(()))
                } else {
                    Some(Ok(sess.auth.clone()))
                }
            } else {
                None
            }
        };

        if let Some(Ok(auth)) = cached {
            if expected_remote.is_some_and(|want_remote| auth.remote != want_remote) {
                return Err(ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some("session_listener_mismatch"),
                    "web session cookie is not valid for this listener mode",
                ));
            }
            if let Some(db) = attached_db.as_ref() {
                // Always validate against the durable store so logout/revocation on a peer pod
                // takes effect immediately and sliding `expires_at_ms` advances atomically.
                let still_valid = db
                    .touch_web_session(&hash, now_ms, new_expires_at_ms)
                    .map_err(store_err)?;
                if !still_valid {
                    self.evict_session_hash_local(&hash);
                    return Err(ProtocolError::new(
                        ErrorCode::Unauthenticated,
                        Some("session_expired"),
                        "web session expired or revoked; sign in again",
                    ));
                }
            }
            if let Ok(mut guard) = self.sessions.lock() {
                if let Some(sess) = guard.get_mut(&hash) {
                    sess.last_active_ms = sess.last_active_ms.max(now_ms);
                }
            }
            return Ok((hash, auth));
        }

        if let Some(db) = attached_db.as_ref() {
            if let Some(row) = db.get_web_session(&hash).map_err(store_err)? {
                if now_ms >= row.expires_at_ms
                    || now_ms.saturating_sub(row.last_active_ms) >= timeout_ms
                {
                    // best-effort: delete only if still expired so a concurrent peer refresh survives.
                    let _ = db.delete_web_session_if_expired(&hash, now_ms);
                    self.evict_session_hash_local(&hash);
                    return Err(ProtocolError::new(
                        ErrorCode::Unauthenticated,
                        Some("session_expired"),
                        "web session expired; sign in again",
                    ));
                }
                if let Ok(auth) = serde_json::from_str::<AuthContext>(&row.auth_json) {
                    if expected_remote.is_some_and(|want_remote| auth.remote != want_remote) {
                        return Err(ProtocolError::new(
                            ErrorCode::Unauthenticated,
                            Some("session_listener_mismatch"),
                            "web session cookie is not valid for this listener mode",
                        ));
                    }
                    let still_valid = db
                        .touch_web_session(&hash, now_ms, new_expires_at_ms)
                        .map_err(store_err)?;
                    if !still_valid {
                        self.evict_session_hash_local(&hash);
                        return Err(ProtocolError::new(
                            ErrorCode::Unauthenticated,
                            Some("session_expired"),
                            "web session expired or revoked; sign in again",
                        ));
                    }
                    if let Ok(mut guard) = self.sessions.lock() {
                        if guard.len() >= MAX_WEB_SESSIONS {
                            if let Some(victim) = guard
                                .iter()
                                .filter(|(_, s)| s.active_ws == 0)
                                .min_by_key(|(_, s)| s.last_active_ms)
                                .map(|(k, _)| k.clone())
                            {
                                guard.remove(&victim);
                            }
                        }
                        if guard.len() < MAX_WEB_SESSIONS {
                            guard.insert(
                                hash.clone(),
                                StoredWebSession {
                                    auth: auth.clone(),
                                    last_active_ms: now_ms,
                                    active_ws: 0,
                                },
                            );
                        }
                    }
                    return Ok((hash, auth));
                }
            }
        }
        Err(ProtocolError::new(
            ErrorCode::Unauthenticated,
            Some("session_expired"),
            "web session expired; run `yunta open` again",
        ))
    }

    /// Evicts a revoked session hash from this process's in-memory cache and notifies active
    /// WebSocket connections bound to that session so they disconnect immediately.
    pub fn evict_session_hash_local(&self, session_hash: &str) {
        if let Ok(mut guard) = self.sessions.lock() {
            guard.remove(session_hash);
        }
        // best-effort: notify live WebSockets subscribed to local or peer-pod session revocations.
        let _ = self.revoked_tx.send(session_hash.to_string());
    }

    /// Validates that `session_hash` has not been revoked or expired and advances its durable
    /// sliding expiry (used by live WebSocket RPCs and periodic keepalive heartbeats).
    pub fn validate_and_touch_hash(
        &self,
        session_hash: &str,
        now_ms: i64,
    ) -> Result<bool, ProtocolError> {
        let attached = self.attached_store();
        let timeout_ms = self.idle_timeout_ms();
        let new_expires_at_ms = now_ms.saturating_add(timeout_ms);
        if let Some(db) = attached.as_ref() {
            let still_valid = db
                .touch_web_session(session_hash, now_ms, new_expires_at_ms)
                .map_err(store_err)?;
            if !still_valid {
                self.evict_session_hash_local(session_hash);
                return Ok(false);
            }
            if let Ok(mut guard) = self.sessions.lock() {
                if let Some(sess) = guard.get_mut(session_hash) {
                    sess.last_active_ms = sess.last_active_ms.max(now_ms);
                }
            }
            return Ok(true);
        }
        let mut guard = self.sessions.lock().map_err(|_| lock_err())?;
        let Some(sess) = guard.get_mut(session_hash) else {
            return Ok(false);
        };
        if sess.active_ws == 0 && now_ms.saturating_sub(sess.last_active_ms) >= timeout_ms {
            guard.remove(session_hash);
            drop(guard);
            // best-effort: notify live WebSockets subscribed to expired session eviction.
            let _ = self.revoked_tx.send(session_hash.to_string());
            return Ok(false);
        }
        sess.last_active_ms = sess.last_active_ms.max(now_ms);
        Ok(true)
    }

    /// Revokes a browser session cookie in the attached durable store first, then evicts it
    /// from memory and terminates active WebSockets on this process. Propagates durable store
    /// errors so logout never reports success while the persisted row remains usable.
    pub fn revoke_session_id(&self, raw_sid: &str) -> Result<Option<String>, ProtocolError> {
        let attached = self.attached_store();
        if raw_sid.is_empty() {
            return Ok(None);
        }
        let hash = sha256_hex(raw_sid.as_bytes());
        if let Some(db) = attached.as_ref() {
            db.delete_web_session(&hash).map_err(store_err)?;
        }
        self.evict_session_hash_local(&hash);
        Ok(Some(hash))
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
    ///
    /// Refreshes durable rows for sessions carrying live WebSocket connections before running
    /// durable expiry pruning (evicting locally if a peer pod already revoked the row) so
    /// active WebSocket tabs are not deleted during HTTP-idle intervals.
    #[must_use]
    pub fn prune_and_count(&self, now_ms: i64) -> usize {
        let attached = self.attached_store();
        let timeout_ms = self.idle_timeout_ms();
        if let Some(db) = attached.as_ref() {
            let active_ws_hashes: Vec<String> = self
                .sessions
                .lock()
                .map(|guard| {
                    guard
                        .iter()
                        .filter(|(_, s)| s.active_ws > 0)
                        .map(|(h, _)| h.clone())
                        .collect()
                })
                .unwrap_or_default();
            let new_expires_at_ms = now_ms.saturating_add(timeout_ms);
            for hash in active_ws_hashes {
                match db.touch_web_session(&hash, now_ms, new_expires_at_ms) {
                    Ok(true) => {
                        if let Ok(mut guard) = self.sessions.lock() {
                            if let Some(sess) = guard.get_mut(&hash) {
                                sess.last_active_ms = sess.last_active_ms.max(now_ms);
                            }
                        }
                    }
                    Ok(false) => {
                        self.evict_session_hash_local(&hash);
                    }
                    Err(_) => {}
                }
            }
            let idle_cutoff_ms = now_ms.saturating_sub(timeout_ms);
            // best-effort: prune expired web sessions from durable store.
            let _ = db.prune_expired_web_sessions(now_ms, idle_cutoff_ms);
        }
        let Ok(mut guard) = self.sessions.lock() else {
            return 0;
        };
        guard
            .retain(|_, s| s.active_ws > 0 || now_ms.saturating_sub(s.last_active_ms) < timeout_ms);
        guard.len()
    }
}

fn current_epoch_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn csprng_hex() -> Result<String, ProtocolError> {
    let mut rnd = [0u8; TOKEN_ENTROPY_BYTES];
    getrandom::fill(&mut rnd).map_err(|err| {
        tracing::error!(error = %err, "OS cryptographic randomness unavailable");
        ProtocolError::new(
            ErrorCode::Internal,
            Some("entropy_unavailable"),
            "OS cryptographic randomness unavailable",
        )
    })?;
    Ok(const_hex::encode(rnd))
}

/// Computes lowercase hex SHA-256 of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    const_hex::encode(Sha256::digest(bytes))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_session_store_bounds_capacity_and_prunes_expired_entries() {
        let store = WebSessionStore::default();
        let base_ms = 1_700_000_000_000i64;
        // Fill past MAX_WEB_SESSIONS: oldest idle sessions are evicted and cap holds strictly.
        let first_sid = store
            .create_session(AuthContext::local_admin("user-0".into()), base_ms)
            .unwrap();
        for i in 1..=(MAX_WEB_SESSIONS + 5) {
            let _ = store
                .create_session(
                    AuthContext::local_admin(format!("user-{i}")),
                    base_ms + i64::try_from(i).unwrap_or(0),
                )
                .unwrap();
        }
        let check_ms = base_ms + i64::try_from(MAX_WEB_SESSIONS + 10).unwrap_or(0);
        assert_eq!(store.prune_and_count(check_ms), MAX_WEB_SESSIONS);
        assert!(
            store.authenticate_session_id(&first_sid, check_ms).is_err(),
            "oldest idle web session must be evicted when capacity cap is reached"
        );
        // Advancing past idle timeout prunes every inactive session.
        assert_eq!(
            store.prune_and_count(base_ms + DEFAULT_WEB_SESSION_IDLE_MS + 100_000),
            0
        );
    }

    #[test]
    fn in_memory_mark_used_once_rejects_revoked_token() {
        let store = TokenStore::new();
        let created = store
            .create(&TokenCreateParams {
                name: "gate-link-revoked".into(),
                role: Role::Viewer,
                purpose: TokenPurpose::GateLink,
                project: Some("proj-a".into()),
                expires_at_ms: Some(current_epoch_ms().saturating_add(60_000)),
            })
            .unwrap();
        store.revoke(&created.meta.id).unwrap();
        assert!(
            !store.mark_used_once(&created.meta.id).unwrap(),
            "revoked gate_link token must never be consumed by in-memory mark_used_once"
        );
    }
}
