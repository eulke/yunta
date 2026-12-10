//! Bearer token storage (SHA-256 hashed at rest), caller identity context,
//! and role-based access enforcement for remote server connections.

use std::collections::BTreeMap;
use std::sync::Mutex;

use sha2::{Digest as Sha2Digest, Sha256};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    Method, Role, TokenCreateParams, TokenCreatedView, TokenPurpose, TokenView,
};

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
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        guard.next_id = guard.next_id.saturating_add(1);
        let id = format!("tok-{}", guard.next_id);
        let secret = format!(
            "ytk_{}_{}_{}",
            id,
            params.name.replace(' ', "_"),
            sha256_hex(format!("{}:{}:{}", id, params.name, role_name(params.role)).as_bytes())
        );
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
            },
        );
        Ok(TokenCreatedView {
            token: secret,
            meta: view,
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

    /// Authenticates a bearer token at `now_ms`, returning its [`AuthContext`].
    /// Single-use `TokenPurpose::Web` tokens are consumed on first successful check.
    pub fn authenticate(&self, raw_token: &str, now_ms: i64) -> Result<AuthContext, ProtocolError> {
        let hash = sha256_hex(raw_token.as_bytes());
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let Some(entry) = guard.tokens.values_mut().find(|t| t.hash_hex == hash) else {
            return Err(ProtocolError::new(
                ErrorCode::Unauthenticated,
                Some("invalid_token"),
                "provide a valid bearer token via `Authorization: Bearer <token>`",
            ));
        };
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
        if entry.view.purpose == TokenPurpose::Web {
            if entry.used_once {
                return Err(ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some("token_spent"),
                    "single-use web token was already redeemed",
                ));
            }
            entry.used_once = true;
        }
        Ok(AuthContext {
            actor_id: entry.view.name.clone(),
            role: entry.view.role,
            project: entry.view.project.clone(),
            remote: true,
        })
    }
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
