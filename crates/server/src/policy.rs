//! In-memory signed organization policy enforcement, what each project may use in a day and in a
//! month, and per-actor request rate limiting.
//!
//! Policy is completely inactive when no policy bundle is configured. Once
//! installed, every check evaluates directly against the verified in-memory
//! bundle with zero per-step network calls.
//!
//! The limits of a day and of a month hold for each project, never for all of them together, so
//! one that uses a lot stops nobody else. A project is counted by every turn that ends in it, in
//! what the turn cost and in its tokens, and one function ([`PolicyManager::project_limit_reached`])
//! says whether it reached a limit: a start is refused by it, and the engine asks it before each
//! turn. It counts under each of its names (`project_names`). Days and months are of UTC, because
//! the servers and the people of an organization are in several places and share one count.

use std::collections::BTreeMap;
use std::io::Write;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use governor::clock::{Clock, FakeRelativeClock};
use governor::middleware::NoOpMiddleware;
use governor::nanos::Nanos;
use governor::state::keyed::DefaultKeyedStateStore;
use governor::{Quota, RateLimiter};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use yunta_blocking::Mutex;
use yunta_domain::config::Config;
use yunta_domain::id::{ProviderId, Timestamp};
use yunta_domain::meter::{Meter, Metered};
use yunta_domain::model::Candidate;
use yunta_domain::policy::{
    verify_policy_bundle, ExecutionMode, OrgPolicy, PolicyKeyPair, PolicyVerifyError,
    SignedPolicyBundle,
};
use yunta_domain::project_limit::{LimitPeriod, ProjectLimit};
use yunta_domain::spend::{Prices, SpendLimit, Used};
use yunta_engine::limit_stops::project_stop;
use yunta_protocol::error::{rule, ErrorCode, ProtocolError};
use yunta_protocol::methods::{PolicyStatusView, ProjectUsageView};
use yunta_store::backend::ControlStore;

use crate::auth::sha256_hex;
use crate::project_names::ProjectNames;

/// Default lifetime for newly signed policy bundles (1 hour in milliseconds).
pub const DEFAULT_POLICY_TTL_MS: i64 = 3_600_000;

/// Maximum distinct actor keys retained inside the `governor` keyed rate limiter
/// before expiring idle entries to bound memory under high-cardinality traffic.
const MAX_TRACKED_RATE_ACTORS: usize = 1_024;

/// Number of raw bytes in an Ed25519 private signing seed (256 bits).
const SIGNING_SEED_BYTES: usize = 32;

/// Number of hex characters of the SHA-256 public-key fingerprint embedded in generated key ids.
const KEY_ID_FINGERPRINT_HEX_LEN: usize = 16;

/// The rule that refuses a project which used all the organization lets it use in a day or a month.
pub(crate) const PROJECT_LIMIT: &str = "project_limit";

/// Restrictive POSIX permission mode (`0600`) applied to persisted Ed25519 signing keys.
#[cfg(unix)]
const SIGNING_KEY_FILE_MODE: u32 = 0o600;

/// Length of one rate-limiting window in milliseconds (60 seconds).
const RATE_LIMIT_WINDOW_MS: i64 = 60_000;

/// Filename inside the daemon data directory storing the persisted Ed25519 signing seed.
const SIGNING_KEY_FILENAME: &str = "signing.key";

struct PolicyRateLimiter {
    limit_per_minute: u32,
    last_now_ms: i64,
    clock: FakeRelativeClock,
    limiter: RateLimiter<
        String,
        DefaultKeyedStateStore<String>,
        FakeRelativeClock,
        NoOpMiddleware<Nanos>,
    >,
}

impl PolicyRateLimiter {
    fn new(limit_per_minute: NonZeroU32, now_ms: i64) -> Self {
        let clock = FakeRelativeClock::default();
        let quota = Quota::per_minute(limit_per_minute);
        let limiter = RateLimiter::new(quota, DefaultKeyedStateStore::default(), clock.clone());
        Self {
            limit_per_minute: limit_per_minute.get(),
            last_now_ms: now_ms,
            clock,
            limiter,
        }
    }

    fn check(&mut self, actor_id: &str, now_ms: i64) -> Result<(), Duration> {
        if now_ms > self.last_now_ms {
            let delta = u64::try_from(now_ms.saturating_sub(self.last_now_ms)).unwrap_or(0);
            self.clock.advance(Duration::from_millis(delta));
            self.last_now_ms = now_ms;
        }
        if self.limiter.len() >= MAX_TRACKED_RATE_ACTORS {
            self.limiter.retain_recent();
            self.limiter.shrink_to_fit();
        }
        self.limiter
            .check_key(&actor_id.to_string())
            .map_err(|until| until.wait_time_from(self.clock.now()))
    }
}

#[derive(Default)]
struct PolicyInner {
    bundle: Option<SignedPolicyBundle>,
    /// Optional upper-scope ceiling policy enforced via `OrgPolicy::clamp_lower` on policy updates.
    ceiling: Option<OrgPolicy>,
    store: Option<Arc<ControlStore>>,
    /// The canonical path of the folder the daemon started in, which comes with the store.
    started_in: PathBuf,
    rate_limiter: Option<PolicyRateLimiter>,
    /// Deferred `(data_dir, seed)` persisted atomically as `<data_dir>/signing.key` (`0600`)
    /// the first time `save_policy` writes a durable `policy_state` bundle.
    pending_key_persist: Option<(PathBuf, [u8; SIGNING_SEED_BYTES])>,
}

/// Typed classification of errors encountered when verifying or attaching a persisted
/// organization policy bundle against the server's Ed25519 signing key.
#[derive(Debug)]
pub enum PolicyAttachError {
    /// Persisted `policy_state` exists, but the local signing key is missing or has a different `key_id`.
    KeyMismatch {
        bundle_key_id: String,
        local_key_id: Option<String>,
    },
    /// Same `key_id` as the local signing key, but the Ed25519 signature or validity window failed verification.
    SignatureInvalid { detail: String },
    /// Persisted `policy_state` row is not valid `SignedPolicyBundle` JSON.
    Corrupt { detail: String },
    /// Underlying control store failure while reading `policy_state`.
    Store(ProtocolError),
}

impl PolicyAttachError {
    /// Converts this typed attach failure into a fail-closed [`ProtocolError`].
    #[must_use]
    pub fn into_protocol_error(self) -> ProtocolError {
        match self {
            Self::KeyMismatch {
                bundle_key_id,
                local_key_id,
            } => {
                let detail = match local_key_id {
                    Some(local) => format!(
                        "persisted organization policy bundle was signed by key `{bundle_key_id}`, which does not match local signing key `{local}`"
                    ),
                    None => format!(
                        "persisted organization policy bundle was signed by key `{bundle_key_id}`, but local signing key is missing"
                    ),
                };
                ProtocolError::new(ErrorCode::Refused, Some("policy_bundle_invalid"), detail)
            }
            Self::SignatureInvalid { detail } => {
                ProtocolError::new(ErrorCode::Refused, Some("policy_bundle_invalid"), detail)
            }
            Self::Corrupt { detail } => {
                ProtocolError::new(ErrorCode::Internal, Some("policy_bundle_corrupt"), detail)
            }
            Self::Store(err) => err,
        }
    }
}

/// Inspects an optional persisted `policy_state` JSON payload against an optional existing
/// local [`PolicyKeyPair`], distinguishing key-id mismatch / missing key ([`PolicyAttachError::KeyMismatch`])
/// from same-key signature tampering ([`PolicyAttachError::SignatureInvalid`]).
pub fn inspect_persisted_policy_bundle(
    bundle_json: Option<&str>,
    existing_keypair: Option<&PolicyKeyPair>,
) -> Result<Option<SignedPolicyBundle>, PolicyAttachError> {
    let Some(raw) = bundle_json else {
        return Ok(None);
    };
    let bundle =
        SignedPolicyBundle::from_stored(raw).map_err(|err| PolicyAttachError::Corrupt {
            detail: format!("persisted organization policy bundle is invalid JSON: {err}"),
        })?;
    let Some(kp) = existing_keypair else {
        return Err(PolicyAttachError::KeyMismatch {
            bundle_key_id: bundle.key_id,
            local_key_id: None,
        });
    };
    if bundle.key_id != kp.key_id() {
        return Err(PolicyAttachError::KeyMismatch {
            bundle_key_id: bundle.key_id,
            local_key_id: Some(kp.key_id().to_string()),
        });
    }
    match verify_policy_bundle(&bundle, &kp.public_key_bytes(), bundle.issued_at_ms) {
        Ok(()) | Err(PolicyVerifyError::Expired { .. }) => {
            if bundle.issued_at_ms >= bundle.expires_at_ms {
                return Err(PolicyAttachError::SignatureInvalid {
                    detail: "persisted organization policy bundle has invalid validity window"
                        .to_string(),
                });
            }
            Ok(Some(bundle))
        }
        Err(err) => Err(PolicyAttachError::SignatureInvalid {
            detail: format!("persisted organization policy signature verification failed: {err}"),
        }),
    }
}

/// Manages the server's Ed25519 signing key, active in-memory policy bundle,
/// the limits of each project, and per-actor rate limits.
pub struct PolicyManager {
    keypair: PolicyKeyPair,
    inner: Mutex<PolicyInner>,
    /// Serializes store reload, save, and engine propagation so concurrent peer notifications
    /// cannot overwrite a newer saved policy with a stale persisted snapshot.
    sync_lock: Mutex<()>,
    /// Counter of remote policy fetches performed during run steps (always 0).
    step_network_calls: AtomicU64,
}

impl PolicyManager {
    /// Creates a new inactive policy manager with an explicit 32-byte Ed25519 signing seed.
    #[must_use]
    pub fn new(key_id: impl Into<String>, seed: [u8; 32]) -> Self {
        Self::from_keypair(PolicyKeyPair::from_seed(key_id, seed))
    }

    /// Creates a new inactive policy manager from an already-loaded [`PolicyKeyPair`].
    #[must_use]
    pub fn from_keypair(keypair: PolicyKeyPair) -> Self {
        Self {
            keypair,
            inner: Mutex::new(PolicyInner::default()),
            sync_lock: Mutex::new(()),
            step_network_calls: AtomicU64::new(0),
        }
    }

    /// Reads an existing signing keypair from environment configuration or `<data_dir>/signing.key`
    /// strictly read-only, returning `Ok(None)` when absent without creating any directory or file.
    pub fn load_existing_keypair(data_dir: &Path) -> Result<Option<PolicyKeyPair>, ProtocolError> {
        let seed_opt = if let Ok(raw) = std::env::var("YUNTA_SIGNING_KEY") {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                load_existing_from_file_or_data_dir(data_dir)?
            } else {
                Some(parse_signing_seed_text(trimmed).ok_or_else(|| {
                    ProtocolError::invalid(
                        "invalid_signing_key",
                        "YUNTA_SIGNING_KEY must be a 32-byte Ed25519 seed encoded as 64 hex chars or base64",
                    )
                })?)
            }
        } else {
            load_existing_from_file_or_data_dir(data_dir)?
        };
        Ok(seed_opt.map(derive_keypair_from_seed))
    }

    /// Loads an existing signing keypair when configured or present on disk, otherwise creates
    /// an ephemeral OS-random Ed25519 keypair in memory without writing `<data_dir>/signing.key`.
    ///
    /// Keeps local solo data directories free of an unused `signing.key` while preserving
    /// gateway token signing and JWKS. The first [`PolicyManager::save_policy`] call persists
    /// `<data_dir>/signing.key` (`0600` on Unix) atomically before writing `policy_state`.
    pub fn load_or_ephemeral(data_dir: &Path) -> Result<Self, ProtocolError> {
        if let Some(kp) = Self::load_existing_keypair(data_dir)? {
            return Ok(Self::from_keypair(kp));
        }
        let seed = random_signing_seed()?;
        let keypair = derive_keypair_from_seed(seed);
        let inner = PolicyInner {
            pending_key_persist: Some((data_dir.to_path_buf(), seed)),
            ..PolicyInner::default()
        };
        Ok(Self {
            keypair,
            inner: Mutex::new(inner),
            sync_lock: Mutex::new(()),
            step_network_calls: AtomicU64::new(0),
        })
    }

    /// Loads the server Ed25519 signing keypair from environment configuration or `<data_dir>/signing.key`,
    /// generating and persisting a fresh cryptographically random key (`0600` on Unix) when absent.
    ///
    /// Resolution order:
    /// 1. `YUNTA_SIGNING_KEY` (64-char hex or base64 encoding 32 seed bytes)
    /// 2. `YUNTA_SIGNING_KEY_FILE` (path to hex, base64, or raw 32-byte seed file)
    /// 3. `<data_dir>/signing.key` (created atomically with OS entropy on first boot)
    pub fn load_or_create(data_dir: &Path) -> Result<Self, ProtocolError> {
        let seed = if let Ok(raw) = std::env::var("YUNTA_SIGNING_KEY") {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                load_from_file_or_data_dir(data_dir)?
            } else {
                parse_signing_seed_text(trimmed).ok_or_else(|| {
                    ProtocolError::invalid(
                        "invalid_signing_key",
                        "YUNTA_SIGNING_KEY must be a 32-byte Ed25519 seed encoded as 64 hex chars or base64",
                    )
                })?
            }
        } else {
            load_from_file_or_data_dir(data_dir)?
        };
        Ok(Self::from_keypair(derive_keypair_from_seed(seed)))
    }

    /// Returns the server's Ed25519 key pair (shared with the run-token gateway and JWKS).
    #[must_use]
    pub fn keypair(&self) -> &PolicyKeyPair {
        &self.keypair
    }

    /// Returns how many remote policy network queries occurred during run steps (always 0).
    #[must_use]
    pub fn step_network_calls(&self) -> u64 {
        self.step_network_calls.load(Ordering::Relaxed)
    }

    /// Attaches the durable [`ControlStore`] of a daemon that started in `started_in` and
    /// rehydrates any previously persisted signed policy bundle, returning a typed
    /// [`PolicyAttachError`] distinguishing key mismatch from signature tampering.
    pub fn attach_store_typed(
        &self,
        store: Arc<ControlStore>,
        started_in: &Path,
    ) -> Result<(), PolicyAttachError> {
        let _sync_guard = self
            .sync_lock
            .lock()
            .map_err(|_| PolicyAttachError::Store(lock_err()))?;
        let persisted_json = store
            .load_policy_bundle_json()
            .map_err(|err| PolicyAttachError::Store(store_err(err)))?;
        let loaded_bundle =
            inspect_persisted_policy_bundle(persisted_json.as_deref(), Some(&self.keypair))?;

        let mut guard = self
            .inner
            .lock()
            .map_err(|_| PolicyAttachError::Store(lock_err()))?;
        guard.store = Some(store);
        guard.started_in =
            std::fs::canonicalize(started_in).unwrap_or_else(|_| started_in.to_path_buf());
        if guard.bundle.is_none() {
            guard.bundle = loaded_bundle;
        }
        Ok(())
    }

    /// Attaches the durable [`ControlStore`] of a daemon that started in `started_in` and
    /// rehydrates any previously persisted signed policy bundle after verifying its Ed25519
    /// signature against this server's public key.
    pub fn attach_store(
        &self,
        store: Arc<ControlStore>,
        started_in: &Path,
    ) -> Result<(), ProtocolError> {
        self.attach_store_typed(store, started_in)
            .map_err(PolicyAttachError::into_protocol_error)
    }

    /// Installs an optional upper-scope ceiling policy that clamps lower-scope `save_policy`
    /// updates so lower layers can only tighten ceilings.
    pub fn set_ceiling_policy(&self, ceiling: Option<OrgPolicy>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.ceiling = ceiling;
            let upper = guard.ceiling.clone();
            if let (Some(ref upper), Some(ref mut bundle)) = (upper, &mut guard.bundle) {
                bundle.policy = OrgPolicy::clamp_lower(upper, &bundle.policy);
            }
        }
    }

    /// Reloads the persisted signed policy bundle from the attached [`ControlStore`]
    /// (for example after receiving a cross-pod PostgreSQL invalidation notification).
    pub fn reload_from_store(&self) -> Result<(), ProtocolError> {
        self.reload_from_store_and_apply(|_| {})
    }

    /// Serializes store reload + verification + engine propagation under the policy lock,
    /// refusing to regress an already-installed newer `issued_at_ms` bundle or accept a
    /// conflicting bundle at an equal `issued_at_ms`.
    pub fn reload_from_store_and_apply<F>(&self, apply: F) -> Result<(), ProtocolError>
    where
        F: FnOnce(Option<OrgPolicy>),
    {
        let _sync_guard = self.sync_lock.lock().map_err(|_| lock_err())?;
        let store = {
            let guard = self.inner.lock().map_err(|_| lock_err())?;
            guard.store.clone()
        };
        let Some(db) = store else {
            return Ok(());
        };
        let persisted_json = db.load_policy_bundle_json().map_err(store_err)?;
        let loaded =
            inspect_persisted_policy_bundle(persisted_json.as_deref(), Some(&self.keypair))
                .map_err(PolicyAttachError::into_protocol_error)?;
        let active_pol = {
            let mut guard = self.inner.lock().map_err(|_| lock_err())?;
            let should_install = match (&loaded, &guard.bundle) {
                (Some(new_b), Some(cur_b)) => {
                    if new_b.issued_at_ms > cur_b.issued_at_ms {
                        true
                    } else if new_b.issued_at_ms == cur_b.issued_at_ms {
                        let clamped_new = match guard.ceiling {
                            Some(ref upper) => OrgPolicy::clamp_lower(upper, &new_b.policy),
                            None => new_b.policy.clone(),
                        };
                        if new_b.signature_hex != cur_b.signature_hex || clamped_new != cur_b.policy
                        {
                            return Err(ProtocolError::conflict(
                                "policy_revision_conflict",
                                serde_json::json!({ "issued_at_ms": cur_b.issued_at_ms }),
                                format!(
                                    "persisted organization policy bundle conflicts with installed policy at equal issued_at_ms ({})",
                                    cur_b.issued_at_ms
                                ),
                            ));
                        }
                        false
                    } else {
                        false
                    }
                }
                (Some(_), None) => true,
                (None, None) | (None, Some(_)) => false,
            };
            if should_install {
                guard.bundle = loaded.map(|mut b| {
                    if let Some(ref upper) = guard.ceiling {
                        b.policy = OrgPolicy::clamp_lower(upper, &b.policy);
                    }
                    b
                });
                guard.rate_limiter = None;
                Some(guard.bundle.as_ref().map(|b| b.policy.clone()))
            } else {
                None
            }
        };
        if let Some(active_pol) = active_pol {
            apply(active_pol);
        }
        Ok(())
    }

    /// Signs, installs, and durably persists a new policy bundle at `now_ms`.
    pub fn save_policy(
        &self,
        policy: OrgPolicy,
        now_ms: i64,
        ttl_ms: Option<i64>,
        gateway_enabled: bool,
    ) -> Result<PolicyStatusView, ProtocolError> {
        self.save_policy_and_apply(policy, now_ms, ttl_ms, gateway_enabled, |_| {})
    }

    /// Signs, durably persists, installs, and propagates a new policy bundle atomically under
    /// the policy lock, enforcing monotonic `issued_at_ms` across both local state and any
    /// competing replicas sharing the control store.
    pub fn save_policy_and_apply<F>(
        &self,
        policy: OrgPolicy,
        now_ms: i64,
        ttl_ms: Option<i64>,
        gateway_enabled: bool,
        apply: F,
    ) -> Result<PolicyStatusView, ProtocolError>
    where
        F: FnOnce(Option<OrgPolicy>),
    {
        self.save_policy_and_apply_with_notify(policy, now_ms, ttl_ms, gateway_enabled, None, apply)
    }

    /// Signs, durably persists monotonically with an optional transactional PostgreSQL
    /// `pg_notify(channel, payload)`, installs, and propagates a new policy bundle atomically
    /// under the policy lock.
    pub fn save_policy_and_apply_with_notify<F>(
        &self,
        policy: OrgPolicy,
        now_ms: i64,
        ttl_ms: Option<i64>,
        gateway_enabled: bool,
        notify: Option<(&str, &str)>,
        apply: F,
    ) -> Result<PolicyStatusView, ProtocolError>
    where
        F: FnOnce(Option<OrgPolicy>),
    {
        /// Maximum monotonic CAS retries when competing control-plane replicas save policies concurrently.
        const MAX_POLICY_SAVE_RETRIES: usize = 4;

        let _sync_guard = self.sync_lock.lock().map_err(|_| lock_err())?;
        let ttl = ttl_ms.unwrap_or(DEFAULT_POLICY_TTL_MS).max(1);
        for _attempt in 0..MAX_POLICY_SAVE_RETRIES {
            let store_opt = {
                let guard = self.inner.lock().map_err(|_| lock_err())?;
                guard.store.clone()
            };
            let persisted_issued_ms = if let Some(ref db) = store_opt {
                let raw = db.load_policy_bundle_json().map_err(store_err)?;
                inspect_persisted_policy_bundle(raw.as_deref(), Some(&self.keypair))
                    .map_err(PolicyAttachError::into_protocol_error)?
                    .map(|b| b.issued_at_ms)
            } else {
                None
            };

            let mut guard = self.inner.lock().map_err(|_| lock_err())?;
            let clamped = if let Some(ref upper) = guard.ceiling {
                OrgPolicy::clamp_lower(upper, &policy)
            } else {
                policy.clone()
            };
            let mut effective_issued_ms = guard.bundle.as_ref().map_or(now_ms, |prev| {
                now_ms.max(prev.issued_at_ms.saturating_add(1))
            });
            if let Some(db_ts) = persisted_issued_ms {
                effective_issued_ms = effective_issued_ms.max(db_ts.saturating_add(1));
            }
            let expires_at_ms = effective_issued_ms.saturating_add(ttl);
            let bundle = self
                .keypair
                .sign_bundle(clamped, effective_issued_ms, expires_at_ms);
            let bundle_json = serde_json::to_string(&bundle).map_err(|e| {
                tracing::error!(error = %e, "failed serializing policy bundle");
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("serde"),
                    "failed serializing policy bundle",
                )
            })?;
            if let Some((ref data_dir, seed)) = guard.pending_key_persist {
                persist_ephemeral_signing_seed(data_dir, seed)?;
                guard.pending_key_persist = None;
            }
            if let Some(ref db) = guard.store {
                let persisted = db
                    .save_policy_bundle_monotonic_with_notify(
                        &bundle_json,
                        effective_issued_ms,
                        notify,
                    )
                    .map_err(store_err)?;
                if !persisted {
                    drop(guard);
                    continue;
                }
            }
            let active = Some(bundle.policy.clone());
            guard.bundle = Some(bundle);
            guard.rate_limiter = None;
            let view = self.build_status_view(&guard, gateway_enabled);
            drop(guard);
            apply(active);
            return Ok(view);
        }
        Err(ProtocolError::conflict(
            "policy_save_conflict",
            serde_json::json!({}),
            "concurrent organization policy updates superseded this save; retry policy.save",
        ))
    }

    /// Installs an externally signed policy bundle after verifying its Ed25519 signature and expiry.
    pub fn install_verified_bundle(
        &self,
        bundle: SignedPolicyBundle,
        public_key_bytes: &[u8; 32],
        now_ms: i64,
    ) -> Result<(), ProtocolError> {
        let _sync_guard = self.sync_lock.lock().map_err(|_| lock_err())?;
        verify_policy_bundle(&bundle, public_key_bytes, now_ms).map_err(|err| {
            tracing::warn!(error = %err, "policy bundle verification failed");
            ProtocolError::new(
                ErrorCode::Refused,
                Some("policy_bundle_invalid"),
                "signed organization policy bundle verification failed",
            )
            .with_fix(
                "Ensure the policy bundle signature matches the trusted signing key and has not expired.",
            )
        })?;
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        guard.bundle = Some(bundle);
        Ok(())
    }

    /// Returns the current [`PolicyStatusView`] for `policy.status`, before
    /// [`Self::closest_to_a_limit`] says what the projects its reader may see used.
    pub fn status(&self, gateway_enabled: bool) -> Result<PolicyStatusView, ProtocolError> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        Ok(self.build_status_view(&guard, gateway_enabled))
    }

    /// Returns the active [`OrgPolicy`] if a policy bundle is installed.
    #[must_use]
    pub fn active_policy(&self) -> Option<OrgPolicy> {
        self.inner
            .lock()
            .ok()
            .and_then(|g| g.bundle.as_ref().map(|b| b.policy.clone()))
    }

    /// Whether people may see what things cost, which they may under no policy.
    #[must_use]
    pub fn prices(&self) -> Prices {
        (self.active_policy()).map_or(Prices::Shown, |policy| policy.prices())
    }

    /// Counts what a turn of `project` used in the day and the month it ended in. A manager with no
    /// store has nowhere to count it, which no daemon is: it attaches one before it takes requests.
    pub fn record_spend(
        &self,
        project: &str,
        used: &Used,
        now_ms: i64,
    ) -> Result<(), ProtocolError> {
        let counts = Counts::of(&*self.inner.lock().map_err(|_| lock_err())?);
        let Some(counts) = counts else {
            return Ok(());
        };
        let names = counts.names()?;
        let [day, month] = Period::both_at(now_ms);
        (counts.store)
            .record_spend(names.counted_as(project), &day.key, &month.key, used)
            .map_err(store_err)?;
        Ok(())
    }

    /// The limit of a day or of a month that `project` reached. With both reached, the month's:
    /// the next day makes no room.
    pub fn project_limit_reached(
        &self,
        project: &str,
        now_ms: i64,
    ) -> Result<Option<ProjectLimit>, ProtocolError> {
        let Some(limits) = self.project_limits()? else {
            return Ok(None);
        };
        let [day, month] = Period::both_at(now_ms);
        let (mut today, mut this_month) = (Used::default(), Used::default());
        for name in limits.counts.names()?.all_of(project) {
            let (of_day, of_month) = (limits.counts.store)
                .get_spend(name, &day.key, &month.key)
                .map_err(store_err)?;
            (today, this_month) = (today.plus(of_day), this_month.plus(of_month));
        }
        let of_month = month.limit_reached(this_month, limits.per_month);
        Ok(of_month.or_else(|| day.limit_reached(today, limits.per_day)))
    }

    /// The project closest to its limit of a day, and the one closest to that of a month, of the
    /// ones `may_see` lets the reader know of, each by a name they may see. `in_progress` is what
    /// turns that did not end used, by the name their run started under.
    pub fn closest_to_a_limit(
        &self,
        in_progress: BTreeMap<String, Used>,
        may_see: impl Fn(&str) -> bool,
        now_ms: i64,
    ) -> Result<[Option<ProjectUsageView>; 2], ProtocolError> {
        let Some(limits) = self.project_limits()? else {
            return Ok([None, None]);
        };
        let names = limits.counts.names()?;
        let in_progress = names.added_up(in_progress);
        let closest = |period: &Period, limit: SpendLimit| -> Result<_, ProtocolError> {
            if limit.is_none() {
                return Ok(None);
            }
            let ended = (limits.counts.store)
                .spend_by_project(period.of, &period.key)
                .map_err(store_err)?;
            let mut used = names.added_up(ended);
            for project in in_progress.keys() {
                used.entry(project.clone()).or_default();
            }
            let metered = used.into_iter().filter_map(|(project, spent)| {
                let seen_as = names.all_of(&project).into_iter().find(|it| may_see(it))?;
                let in_progress = in_progress.get(&project).copied().unwrap_or_default();
                let percent = limit.percent(&spent.plus(in_progress))?;
                let meter = Meter::read(Metered {
                    spent,
                    in_progress,
                    limit,
                    ..Metered::default()
                })?;
                let project = seen_as.to_owned();
                Some((percent, ProjectUsageView { project, meter }))
            });
            // Of two as close as each other, the first by name.
            let closest = metered.reduce(|one, next| if next.0 > one.0 { next } else { one });
            Ok(closest.map(|(_, usage)| usage))
        };
        let [day, month] = Period::both_at(now_ms);
        Ok([
            closest(&day, limits.per_day)?,
            closest(&month, limits.per_month)?,
        ])
    }

    /// `None` when the organization limits neither a day nor a month.
    fn project_limits(&self) -> Result<Option<ProjectLimits>, ProtocolError> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        let limits = guard.bundle.as_ref().map(|bundle| &bundle.policy);
        let limits = limits.filter(|it| !(it.per_day.is_none() && it.per_month.is_none()));
        Ok(limits
            .zip(Counts::of(&guard))
            .map(|(policy, counts)| ProjectLimits {
                per_day: policy.per_day,
                per_month: policy.per_month,
                counts,
            }))
    }

    /// Checks per-actor rate limiting when `policy.rate_limit_per_minute` is configured,
    /// using durable control-store rate-limit windows whenever a store is attached (SQLite or
    /// PostgreSQL) and local in-memory `governor` GCRA state only when operating detached.
    pub fn check_rate_limit(&self, actor_id: &str, now_ms: i64) -> Result<(), ProtocolError> {
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let Some(limit) = guard
            .bundle
            .as_ref()
            .and_then(|b| b.policy.rate_limit_per_minute)
        else {
            guard.rate_limiter = None;
            return Ok(());
        };
        let Some(quota) = NonZeroU32::new(limit) else {
            return Err(ProtocolError::refused(
                rule::RATE_LIMITED,
                "The organization allows no requests.",
            )
            .with_fix("Ask an administrator to raise the request limit."));
        };
        let wait_ms = if let Some(db) = guard.store.clone() {
            drop(guard);
            let minute = now_ms.div_euclid(RATE_LIMIT_WINDOW_MS);
            if db
                .check_and_increment_rate_limit(actor_id, minute, limit)
                .map_err(store_err)?
            {
                return Ok(());
            }
            (RATE_LIMIT_WINDOW_MS - now_ms.rem_euclid(RATE_LIMIT_WINDOW_MS)).unsigned_abs()
        } else {
            let limiter = match &mut guard.rate_limiter {
                Some(limiter) if limiter.limit_per_minute == limit => limiter,
                slot => slot.insert(PolicyRateLimiter::new(quota, now_ms)),
            };
            let Err(wait) = limiter.check(actor_id, now_ms) else {
                return Ok(());
            };
            // Round up so a retry never falls just short of the next available slot.
            u64::try_from(wait.as_nanos().div_ceil(1_000_000)).unwrap_or(u64::MAX)
        };
        let seconds = wait_ms.div_ceil(1_000);
        let unit = if seconds == 1 { "second" } else { "seconds" };
        Err(ProtocolError::refused(
            rule::RATE_LIMITED,
            format!("You reached the organization's request limit ({limit} per minute)."),
        )
        .with_retry_after_ms(wait_ms)
        .with_fix(format!("Wait {seconds} {unit} before trying again.")))
    }

    /// Evaluates active organization policy ceilings for the default project before starting a run.
    pub fn check_run_start(
        &self,
        config: &Config,
        is_remote: bool,
        now_ms: i64,
    ) -> Result<(), ProtocolError> {
        self.check_run_start_for_project("default", config, is_remote, now_ms)
    }

    /// Refuses permanent run deletion or pruning when an active organization policy
    /// enforces `immutable_run_retention: true`.
    pub fn check_run_deletion_allowed(&self) -> Result<(), ProtocolError> {
        if let Some(policy) = self.active_policy() {
            if policy.immutable_run_retention {
                return Err(ProtocolError::refused(
                    "policy_immutable_run_retention",
                    "organization policy enforces immutable run retention; disable `immutable_run_retention` as an admin to authorize deletion",
                ));
            }
        }
        Ok(())
    }

    /// Evaluates active organization policy ceilings before executing `box.run`
    /// (`policy_expired`, `execution: remote_only`, `sandbox_external_forbid`, `guards_required`).
    pub fn check_box_run_allowed(
        &self,
        config: &Config,
        external_sandbox: bool,
        is_remote: bool,
        now_ms: i64,
    ) -> Result<(), ProtocolError> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        let Some(bundle) = &guard.bundle else {
            return Ok(());
        };
        if now_ms >= bundle.expires_at_ms {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("policy_expired"),
                "signed organization policy bundle has expired",
            )
            .with_fix("Refresh the organization policy before running commands."));
        }
        let policy = &bundle.policy;
        if policy.execution == ExecutionMode::RemoteOnly && !is_remote {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("policy_remote_only"),
                "project requires remote execution (`execution: remote_only`)",
            )
            .with_fix("Re-run with `--server <host:port>`."));
        }
        if policy.sandbox_external_forbid && external_sandbox {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("policy_sandbox_external"),
                "organization policy forbids running on a machine declaring `sandbox: external`",
            ));
        }
        for req_guard in &policy.guards_required {
            let in_guards = config
                .run
                .guards
                .iter()
                .any(|g| g.as_str() == req_guard.as_str());
            let in_cmds = config
                .run
                .commands
                .keys()
                .any(|k| k.as_str() == req_guard.as_str());
            if !in_guards || !in_cmds {
                return Err(ProtocolError::new(
                    ErrorCode::Refused,
                    Some("policy_guards_required"),
                    format!(
                        "organization policy requires guard `{req_guard}` to be declared in `guards:` and `commands:`"
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Evaluates active organization policy before executing `provider.probe`, enforcing
    /// policy expiration, `execution: remote_only`, and `sandbox_external_forbid` without
    /// requiring project workflow guards (`guards_required`).
    pub fn check_provider_probe_allowed(
        &self,
        external_sandbox: bool,
        is_remote: bool,
        now_ms: i64,
    ) -> Result<(), ProtocolError> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        let Some(bundle) = &guard.bundle else {
            return Ok(());
        };
        if now_ms >= bundle.expires_at_ms {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("policy_expired"),
                "signed organization policy bundle has expired",
            )
            .with_fix("Refresh the organization policy before running provider probes."));
        }
        let policy = &bundle.policy;
        if policy.execution == ExecutionMode::RemoteOnly && !is_remote {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("policy_remote_only"),
                "project requires remote execution (`execution: remote_only`)",
            )
            .with_fix("Re-run with `--server <host:port>`."));
        }
        if policy.sandbox_external_forbid && external_sandbox {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("policy_sandbox_external"),
                "organization policy forbids running on a machine declaring `sandbox: external`",
            ));
        }
        Ok(())
    }

    /// Evaluates active organization policy ceilings for `project_id` before starting a run (zero network calls).
    pub fn check_run_start_for_project(
        &self,
        project_id: &str,
        config: &Config,
        is_remote: bool,
        now_ms: i64,
    ) -> Result<(), ProtocolError> {
        self.check_run_start_for_project_with_launches(project_id, config, None, is_remote, now_ms)
    }

    /// Evaluates active organization policy ceilings for `project_id` before starting or resuming a run.
    ///
    /// `launches` are the models the run's sessions can launch with, a person's picks and the
    /// agent profiles' fallbacks among them, so an agent profile no session takes never blocks a run. With
    /// `None`, when nobody knows them, every configured agent profile is judged as it is written.
    pub fn check_run_start_for_project_with_launches(
        &self,
        project_id: &str,
        config: &Config,
        launches: Option<&[Candidate]>,
        is_remote: bool,
        now_ms: i64,
    ) -> Result<(), ProtocolError> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        let Some(bundle) = &guard.bundle else {
            return Ok(());
        };
        if now_ms >= bundle.expires_at_ms {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("policy_expired"),
                "signed organization policy bundle has expired",
            )
            .with_fix("Refresh the organization policy before starting new runs."));
        }
        let policy = &bundle.policy;

        if policy.execution == ExecutionMode::RemoteOnly && !is_remote {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("policy_remote_only"),
                "project requires remote execution (`execution: remote_only`)",
            )
            .with_fix("Re-run with `--server <host:port>`."));
        }

        let host = &config.host;
        let judge = |provider: &ProviderId, model: Option<&str>| {
            let id = host.launches_as(provider);
            policy
                .check_provider_and_model(id.as_str(), host.cli_of(provider), model)
                .map_err(|(rule, message)| ProtocolError::refused(rule, message))
        };
        match launches {
            Some(launches) => (launches.iter())
                .try_for_each(|each| judge(&each.provider, each.model.as_deref()))?,
            None => (config.run.agent_profiles.values()).try_for_each(|agent_profile| {
                judge(&agent_profile.provider, agent_profile.model.as_deref())
            })?,
        }

        let prices = policy.prices();
        drop(guard);
        match self.project_limit_reached(project_id, now_ms)? {
            Some(limit) => Err(ProtocolError::refused(
                PROJECT_LIMIT,
                project_stop(&limit, prices),
            )),
            None => Ok(()),
        }
    }

    /// Enforces `approvals.no_self_approval` when resolving a decision gate.
    pub fn check_decision_approver(
        &self,
        starter_actor_id: Option<&str>,
        approver_actor_id: &str,
    ) -> Result<(), ProtocolError> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        let Some(bundle) = &guard.bundle else {
            return Ok(());
        };
        if bundle.policy.no_self_approval {
            if let Some(starter) = starter_actor_id {
                if starter == approver_actor_id {
                    return Err(ProtocolError::new(
                        ErrorCode::Forbidden,
                        Some("no_self_approval"),
                        format!(
                            "actor `{approver_actor_id}` started this run and cannot approve its own gate under organization policy"
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    fn build_status_view(&self, guard: &PolicyInner, gateway_enabled: bool) -> PolicyStatusView {
        if let Some(bundle) = &guard.bundle {
            PolicyStatusView {
                prices_hidden: false,
                active: true,
                policy: bundle.policy.clone(),
                key_id: Some(bundle.key_id.clone()),
                public_key_hex: Some(self.keypair.public_key_hex()),
                expires_at_ms: Some(bundle.expires_at_ms),
                bundle: Some(bundle.clone()),
                gateway_enabled,
                today: None,
                this_month: None,
            }
        } else {
            PolicyStatusView {
                prices_hidden: false,
                active: false,
                policy: OrgPolicy::default(),
                key_id: Some(self.keypair.key_id().to_string()),
                public_key_hex: Some(self.keypair.public_key_hex()),
                expires_at_ms: None,
                bundle: None,
                gateway_enabled,
                today: None,
                this_month: None,
            }
        }
    }
}

/// Where what the projects use is counted.
struct Counts {
    store: Arc<ControlStore>,
    started_in: PathBuf,
}

impl Counts {
    fn of(inner: &PolicyInner) -> Option<Self> {
        Some(Self {
            store: inner.store.clone()?,
            started_in: inner.started_in.clone(),
        })
    }

    fn names(&self) -> Result<ProjectNames, ProtocolError> {
        ProjectNames::read(&self.store, &self.started_in)
    }
}

/// What the organization lets each project use, and where what it used is counted.
struct ProjectLimits {
    per_day: SpendLimit,
    per_month: SpendLimit,
    counts: Counts,
}

/// A day or a month of UTC.
struct Period {
    of: LimitPeriod,
    /// What its totals are kept under: `2026-12-27`, `2026-12`.
    key: String,
    next_starts_at: Timestamp,
}

impl Period {
    /// The day and the month that `now_ms` is in.
    fn both_at(now_ms: i64) -> [Self; 2] {
        let now = jiff::Timestamp::from_millisecond(now_ms).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
        let today = now.to_zoned_datetime(TimeZone::UTC).date();
        let starts_after = |last: Date| {
            let first = last.tomorrow();
            let start = first.and_then(|first| first.to_zoned_datetime(TimeZone::UTC));
            // Only the last day the calendar can name has none after it.
            start.map_or(now, |start| start.timestamp())
        };
        let period = |of, key: String, last| Self {
            of,
            key,
            next_starts_at: Timestamp::from_millis(starts_after(last).as_millisecond()),
        };
        let month = format!("{:04}-{:02}", today.year(), today.month());
        let day = format!("{month}-{:02}", today.day());
        [
            period(LimitPeriod::Day, day, today),
            period(LimitPeriod::Month, month, today.last_of_month()),
        ]
    }

    fn limit_reached(&self, used: Used, limit: SpendLimit) -> Option<ProjectLimit> {
        ProjectLimit::reached(self.of, used, limit, self.next_starts_at)
    }
}

fn store_err(err: yunta_store::traits::StoreError) -> ProtocolError {
    yunta_engine::engine::store_error_to_protocol(err)
}

fn derive_keypair_from_seed(seed: [u8; SIGNING_SEED_BYTES]) -> PolicyKeyPair {
    let provisional = PolicyKeyPair::from_seed("provisional", seed);
    let key_id = std::env::var("YUNTA_SIGNING_KEY_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let fp = sha256_hex(&provisional.public_key_bytes());
            let short = fp.get(..KEY_ID_FINGERPRINT_HEX_LEN).unwrap_or(&fp);
            format!("yunta-key-{short}")
        });
    PolicyKeyPair::from_seed(key_id, seed)
}

fn load_existing_from_file_or_data_dir(
    data_dir: &Path,
) -> Result<Option<[u8; SIGNING_SEED_BYTES]>, ProtocolError> {
    if let Ok(key_file) = std::env::var("YUNTA_SIGNING_KEY_FILE") {
        let trimmed = key_file.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            let raw = std::fs::read(&path).map_err(|err| {
                tracing::error!(path = %path.display(), error = %err, "cannot read YUNTA_SIGNING_KEY_FILE");
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("signing_key_io"),
                    format!("cannot read YUNTA_SIGNING_KEY_FILE `{}`", path.display()),
                )
            })?;
            let seed = parse_signing_seed_file(&raw).ok_or_else(|| {
                ProtocolError::invalid(
                    "invalid_signing_key",
                    format!(
                        "YUNTA_SIGNING_KEY_FILE `{}` must contain a 32-byte Ed25519 seed (raw, 64-char hex, or base64)",
                        path.display()
                    ),
                )
            })?;
            return Ok(Some(seed));
        }
    }

    let key_path = data_dir.join(SIGNING_KEY_FILENAME);
    if key_path.exists() {
        return read_persisted_signing_key(&key_path).map(Some);
    }
    Ok(None)
}

fn lock_err() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Internal,
        Some("lock"),
        "policy manager mutex poisoned",
    )
}

fn load_from_file_or_data_dir(data_dir: &Path) -> Result<[u8; SIGNING_SEED_BYTES], ProtocolError> {
    if let Ok(key_file) = std::env::var("YUNTA_SIGNING_KEY_FILE") {
        let trimmed = key_file.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            let raw = std::fs::read(&path).map_err(|err| {
                tracing::error!(path = %path.display(), error = %err, "cannot read YUNTA_SIGNING_KEY_FILE");
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("signing_key_io"),
                    format!("cannot read YUNTA_SIGNING_KEY_FILE `{}`", path.display()),
                )
            })?;
            return parse_signing_seed_file(&raw).ok_or_else(|| {
                ProtocolError::invalid(
                    "invalid_signing_key",
                    format!(
                        "YUNTA_SIGNING_KEY_FILE `{}` must contain a 32-byte Ed25519 seed (raw, 64-char hex, or base64)",
                        path.display()
                    ),
                )
            });
        }
    }

    let key_path = data_dir.join(SIGNING_KEY_FILENAME);
    if key_path.exists() {
        return read_persisted_signing_key(&key_path);
    }

    std::fs::create_dir_all(data_dir).map_err(|err| {
        tracing::error!(path = %data_dir.display(), error = %err, "cannot create data directory for signing key");
        ProtocolError::new(
            ErrorCode::Internal,
            Some("signing_key_io"),
            format!("cannot create data directory `{}` for signing key", data_dir.display()),
        )
    })?;

    let seed = random_signing_seed()?;
    let encoded = format!("{}\n", const_hex::encode(seed));
    match write_signing_key_atomic(data_dir, &key_path, encoded.as_bytes()) {
        Ok(()) => Ok(seed),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            read_persisted_signing_key(&key_path)
        }
        Err(err) => {
            tracing::error!(path = %key_path.display(), error = %err, "cannot write signing key");
            Err(ProtocolError::new(
                ErrorCode::Internal,
                Some("signing_key_io"),
                format!("cannot write signing key `{}`", key_path.display()),
            ))
        }
    }
}

fn persist_ephemeral_signing_seed(
    data_dir: &Path,
    seed: [u8; SIGNING_SEED_BYTES],
) -> Result<(), ProtocolError> {
    let key_path = data_dir.join(SIGNING_KEY_FILENAME);
    std::fs::create_dir_all(data_dir).map_err(|err| {
        tracing::error!(path = %data_dir.display(), error = %err, "cannot create data directory for signing key");
        ProtocolError::new(
            ErrorCode::Internal,
            Some("signing_key_io"),
            format!("cannot create data directory `{}` for signing key", data_dir.display()),
        )
    })?;
    let encoded = format!("{}\n", const_hex::encode(seed));
    match write_signing_key_atomic(data_dir, &key_path, encoded.as_bytes()) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = read_persisted_signing_key(&key_path)?;
            if existing == seed {
                Ok(())
            } else {
                Err(ProtocolError::new(
                    ErrorCode::Conflict,
                    Some("signing_key_conflict"),
                    format!(
                        "signing key `{}` already exists with a different key",
                        key_path.display()
                    ),
                )
                .with_fix("Restart the daemon before saving policy."))
            }
        }
        Err(err) => {
            tracing::error!(path = %key_path.display(), error = %err, "cannot write signing key");
            Err(ProtocolError::new(
                ErrorCode::Internal,
                Some("signing_key_io"),
                format!("cannot write signing key `{}`", key_path.display()),
            ))
        }
    }
}

fn read_persisted_signing_key(key_path: &Path) -> Result<[u8; SIGNING_SEED_BYTES], ProtocolError> {
    let text = std::fs::read_to_string(key_path).map_err(|err| {
        tracing::error!(path = %key_path.display(), error = %err, "cannot read signing key");
        ProtocolError::new(
            ErrorCode::Internal,
            Some("signing_key_io"),
            format!("cannot read signing key `{}`", key_path.display()),
        )
    })?;
    parse_signing_seed_text(text.trim()).ok_or_else(|| {
        ProtocolError::invalid(
            "invalid_signing_key",
            format!(
                "persisted signing key `{}` is corrupted",
                key_path.display()
            ),
        )
        .with_fix("Remove or replace it with a valid 64-char hex or base64 Ed25519 seed.")
    })
}

fn write_signing_key_atomic(data_dir: &Path, key_path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let prefix = format!("{SIGNING_KEY_FILENAME}.tmp.");
    let mut builder = tempfile::Builder::new();
    builder.prefix(&prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(SIGNING_KEY_FILE_MODE));
    }
    let mut tmp = builder.tempfile_in(data_dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    // Atomically publish only if `key_path` does not yet exist; never expose a 0-byte key file.
    tmp.persist_noclobber(key_path).map_err(|err| err.error)?;
    Ok(())
}

fn random_signing_seed() -> Result<[u8; SIGNING_SEED_BYTES], ProtocolError> {
    let mut seed = [0u8; SIGNING_SEED_BYTES];
    getrandom::fill(&mut seed).map_err(|err| {
        tracing::error!(error = %err, "OS cryptographic randomness unavailable for signing key");
        ProtocolError::new(
            ErrorCode::Internal,
            Some("entropy_unavailable"),
            "OS cryptographic randomness unavailable for signing key",
        )
    })?;
    Ok(seed)
}

fn parse_signing_seed_text(text: &str) -> Option<[u8; SIGNING_SEED_BYTES]> {
    let trimmed = text.trim();
    let mut hex_bytes = [0u8; SIGNING_SEED_BYTES];
    if const_hex::decode_to_slice(trimmed, &mut hex_bytes).is_ok() {
        return Some(hex_bytes);
    }
    for bytes in [
        URL_SAFE_NO_PAD.decode(trimmed),
        BASE64_STANDARD.decode(trimmed),
    ]
    .into_iter()
    .flatten()
    {
        if bytes.len() == SIGNING_SEED_BYTES {
            let mut out = [0u8; SIGNING_SEED_BYTES];
            out.copy_from_slice(&bytes);
            return Some(out);
        }
    }
    None
}

fn parse_signing_seed_file(raw: &[u8]) -> Option<[u8; SIGNING_SEED_BYTES]> {
    if let Ok(text) = std::str::from_utf8(raw) {
        if let Some(parsed) = parse_signing_seed_text(text) {
            return Some(parsed);
        }
    }
    if raw.len() == SIGNING_SEED_BYTES {
        let mut out = [0u8; SIGNING_SEED_BYTES];
        out.copy_from_slice(raw);
        return Some(out);
    }
    None
}

#[cfg(test)]
mod tests {
    use yunta_domain::config::{parse_config, resolve_layers, ConfigScope};
    use yunta_domain::spend::Measure;

    use super::*;

    #[test]
    fn signing_seed_text_parser_accepts_hex_and_base64_and_rejects_32_char_ascii_typo() {
        let seed = [0x42u8; 32];
        let hex = const_hex::encode(seed);
        assert_eq!(parse_signing_seed_text(&hex), Some(seed));

        let b64_url = URL_SAFE_NO_PAD.encode(seed);
        assert_eq!(parse_signing_seed_text(&b64_url), Some(seed));

        let b64_std = BASE64_STANDARD.encode(seed);
        assert_eq!(parse_signing_seed_text(&b64_std), Some(seed));

        // Truncated 32-char ASCII hex typo MUST be rejected as text (never coerced to raw bytes).
        assert_eq!(
            parse_signing_seed_text("0123456789abcdef0123456789abcdef"),
            None
        );
        assert_eq!(parse_signing_seed_text("not-a-valid-seed"), None);

        // Raw 32-byte binary key files remain supported for YUNTA_SIGNING_KEY_FILE.
        assert_eq!(parse_signing_seed_file(&seed), Some(seed));
        assert_eq!(parse_signing_seed_file(hex.as_bytes()), Some(seed));
    }

    #[test]
    fn governor_rate_limiter_enforces_quota_replenishes_and_adapts_limit() {
        let mgr = PolicyManager::new("kid-rl", [3u8; 32]);
        let pub_key = mgr.keypair().public_key_bytes();
        let policy = OrgPolicy {
            rate_limit_per_minute: Some(2),
            ..Default::default()
        };
        let bundle = mgr.keypair().sign_bundle(policy, 1_000, 10_000_000);
        mgr.install_verified_bundle(bundle, &pub_key, 2_000)
            .expect("install");

        // Burst of 2 allowed at t=10_000ms, 3rd rejected.
        assert!(mgr.check_rate_limit("alice", 10_000).is_ok());
        assert!(mgr.check_rate_limit("alice", 10_000).is_ok());
        let err = mgr.check_rate_limit("alice", 10_000).unwrap_err();
        assert_eq!(err.rule.as_deref(), Some("rate_limited"));
        assert_eq!(err.retry_after_ms, Some(30_000));
        assert!(err.fix.is_some());

        // Distinct actor has independent bucket.
        assert!(mgr.check_rate_limit("bob", 10_000).is_ok());

        // After 30s (half a minute for quota 2/min), one cell replenishes for alice.
        assert!(mgr.check_rate_limit("alice", 40_000).is_ok());
        assert!(mgr.check_rate_limit("alice", 40_000).is_err());

        // Tightening policy limit to 0 immediately refuses all requests.
        let zero_policy = OrgPolicy {
            rate_limit_per_minute: Some(0),
            ..Default::default()
        };
        let zero_bundle = mgr.keypair().sign_bundle(zero_policy, 1_000, 10_000_000);
        mgr.install_verified_bundle(zero_bundle, &pub_key, 50_000)
            .expect("install 0");
        let blocked = mgr.check_rate_limit("charlie", 50_000).unwrap_err();
        assert_eq!(blocked.rule.as_deref(), Some("rate_limited"));
        assert_eq!(blocked.retry_after_ms, None);
        assert!(blocked.fix.as_deref().unwrap().contains("administrator"));
    }

    /// A shared counter opens on the minute, even when the first request arrived late.
    #[test]
    fn stored_rate_limit_reports_the_time_until_the_window_opens() {
        let (_tmp, manager) = under(OrgPolicy {
            rate_limit_per_minute: Some(1),
            ..Default::default()
        });
        manager.check_rate_limit("alice", 45_000).unwrap();
        let error = manager.check_rate_limit("alice", 58_999).unwrap_err();
        assert_eq!(error.retry_after_ms, Some(1_001));
        assert!(error.fix.is_some());
        assert!(manager.check_rate_limit("alice", 60_000).is_ok());
    }

    /// An agent profile can write the name of the CLI a profile binds, or that of the CLI's program. The
    /// policy has each provider by the name it is listed by.
    /// Reached by: `crates/domain/src/config.rs`
    #[test]
    fn a_start_is_judged_by_the_name_its_provider_is_listed_by() {
        let mgr = PolicyManager::new("kid-names", [4u8; 32]);
        let policy = OrgPolicy {
            providers_allow: vec!["antigravity".into(), "claude-corp".into()],
            ..Default::default()
        };
        let bundle = mgr.keypair().sign_bundle(policy, 1_000, 10_000_000);
        mgr.install_verified_bundle(bundle, &mgr.keypair().public_key_bytes(), 2_000)
            .unwrap();
        for (provider, refused) in [
            ("agy", None),
            ("claude", None),
            ("codex", Some("policy_provider_denied")),
        ] {
            let yaml = format!(
                "version: 1\nproviders: {{claude-corp: {{cli: claude, gateway: 'https://gateway.example.test'}}}}\nagent_profiles: {{build: {{provider: {provider}}}}}\n"
            );
            let layer = parse_config(&yaml, ConfigScope::Machine).unwrap();
            let checked = mgr.check_run_start(&resolve_layers(&[layer]), false, 3_000);
            let rule = checked.err().and_then(|refusal| refusal.into_inner().rule);
            assert_eq!(rule.as_deref(), refused, "{provider}");
        }
    }

    /// The rule that stops a run, a command in a box and a provider probe at `now_ms`, and what its
    /// reader can do about it.
    fn stops(manager: &PolicyManager, now_ms: i64) -> [Option<(String, String)>; 3] {
        let config = Config::default();
        [
            manager.check_run_start(&config, false, now_ms),
            manager.check_box_run_allowed(&config, false, false, now_ms),
            manager.check_provider_probe_allowed(false, false, now_ms),
        ]
        .map(|checked| {
            let refusal = checked.err()?.into_inner();
            Some((refusal.rule?.into(), refusal.fix.unwrap_or_default()))
        })
    }

    /// Nobody renews a policy, so one that ended by itself would stop every project of the server.
    #[test]
    fn a_policy_saved_with_no_lifetime_holds_until_another_replaces_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = Arc::new(ControlStore::open_sqlite(tmp.path().join("yunta.db")).unwrap());
        let manager = || {
            let manager = PolicyManager::new("kid-lasting", [6u8; 32]);
            manager
                .attach_store(Arc::clone(&store), tmp.path())
                .unwrap();
            manager
        };
        let signed_it = manager();
        let saved = signed_it.save_policy(OrgPolicy::default(), 1_000, None, false);
        assert_eq!(saved.unwrap().expires_at_ms, None);
        for manager in [signed_it, manager()] {
            assert_eq!(stops(&manager, i64::MAX), [None, None, None]);
        }
    }

    #[test]
    fn a_policy_past_its_lifetime_stops_work_until_it_is_saved_again() {
        let (_tmp, manager) = under(OrgPolicy::default());
        let save = |now_ms, ttl_ms| {
            (manager.save_policy(OrgPolicy::default(), now_ms, ttl_ms, false)).unwrap()
        };
        assert_eq!(save(2_000, Some(500)).expires_at_ms, Some(2_500));
        assert_eq!(stops(&manager, 2_499), [None, None, None]);
        for stop in stops(&manager, 2_500) {
            let (rule, fix) = stop.expect("a policy that ended stops all three");
            assert_eq!(rule, "policy_expired");
            assert!(fix.contains("yunta policy save"), "{fix}");
        }
        save(3_000, None);
        assert_eq!(stops(&manager, i64::MAX), [None, None, None]);
        // Each save reads the one before it, whose end is as exact as JSON keeps a number.
        save(4_000, Some(i64::MAX));
        save(5_000, None);
    }

    /// A manager that signed `policy`, with a store to count in.
    fn under(policy: OrgPolicy) -> (tempfile::TempDir, PolicyManager) {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = ControlStore::open_sqlite(tmp.path().join("yunta.db")).unwrap();
        let mgr = PolicyManager::new("kid-limits", [5u8; 32]);
        mgr.attach_store(Arc::new(store), tmp.path()).unwrap();
        mgr.save_policy(policy, 1_000, Some(i64::MAX / 2), false)
            .unwrap();
        (tmp, mgr)
    }

    fn at(moment: &str) -> i64 {
        moment.parse::<jiff::Timestamp>().unwrap().as_millisecond()
    }

    fn used(cost: &str, tokens: u64) -> Used {
        Used {
            cost: cost.parse().unwrap(),
            tokens,
            unpriced_tokens: 0,
        }
    }

    fn fifty_a_day_and_80m_a_month() -> OrgPolicy {
        OrgPolicy {
            per_day: SpendLimit::only(Measure::Cost, 50_000_000),
            per_month: SpendLimit::only(Measure::Tokens, 80_000_000),
            ..OrgPolicy::default()
        }
    }

    #[test]
    fn a_project_at_a_limit_starts_nothing_until_the_next_day_or_month_and_stops_no_other() {
        let (_tmp, mgr) = under(fifty_a_day_and_80m_a_month());
        let config = resolve_layers(&[]);
        let refusal = |project: &str, moment: &str| {
            let checked = mgr.check_run_start_for_project(project, &config, false, at(moment));
            let refused = checked.err()?;
            assert_eq!(refused.rule.as_deref(), Some(PROJECT_LIMIT));
            Some(refused.into_inner().problem)
        };
        let evening = "2026-12-30T21:30:00Z";
        mgr.record_spend("shop", &used("49.99", 30_000_000), at(evening))
            .unwrap();
        assert_eq!(refusal("shop", evening), None);
        mgr.record_spend("shop", &used("0.21", 0), at(evening))
            .unwrap();
        assert_eq!(
            refusal("shop", evening).unwrap(),
            "The project reached its daily limit: $50.20, over the project's limit of $50 a day. It starts again 2026-12-31 00:00 UTC."
        );
        assert_eq!(refusal("billing", evening), None);

        // The day is new. The month counts both, and reaches its own limit of tokens with a day
        // that has dollars left.
        let last_day = "2026-12-31T00:00:00Z";
        assert_eq!(refusal("shop", last_day), None);
        mgr.record_spend("shop", &used("1", 50_000_000), at(last_day))
            .unwrap();
        assert_eq!(
            refusal("shop", last_day).unwrap(),
            "The project reached its monthly limit: 80.0M tokens, at the project's limit of 80M a month. It starts again 2027-01-01 00:00 UTC."
        );
        // At both, the month's: the next day makes no room.
        mgr.record_spend("shop", &used("90", 0), at(last_day))
            .unwrap();
        assert!(refusal("shop", last_day).unwrap().contains("monthly"));
        assert_eq!(refusal("shop", "2027-01-01T00:00:00Z"), None);
    }

    #[test]
    fn who_may_not_see_prices_is_refused_without_an_amount_of_dollars() {
        let (_tmp, mgr) = under(OrgPolicy {
            metrics_groups_deny: vec!["economics".into()],
            ..fifty_a_day_and_80m_a_month()
        });
        let now = at("2026-12-30T21:30:00Z");
        mgr.record_spend("shop", &used("60", 9), now).unwrap();
        let config = resolve_layers(&[]);
        let refused = mgr.check_run_start_for_project("shop", &config, false, now);
        let says = refused.unwrap_err().into_inner().problem;
        assert_eq!(
            says,
            "The project reached its daily limit: 120% of the project's limit for a day. It starts again 2026-12-31 00:00 UTC."
        );
    }

    #[test]
    fn the_status_has_the_project_closest_to_each_limit_that_its_reader_may_see() {
        let (_tmp, mgr) = under(fifty_a_day_and_80m_a_month());
        let now = at("2026-12-30T21:30:00Z");
        let closest = |in_progress: &[(&str, Used)], hidden: &str| {
            let in_progress = in_progress.iter();
            let in_progress = in_progress.map(|(project, used)| (project.to_string(), *used));
            let may_see = |project: &str| project != hidden;
            mgr.closest_to_a_limit(in_progress.collect(), may_see, now)
                .unwrap()
                .map(|closest| closest.map(|it| (it.project, it.meter.amount)))
        };
        let says = |project: &str, amount: &str| Some((project.to_string(), amount.to_string()));
        assert_eq!(closest(&[], ""), [None, None]);

        mgr.record_spend("shop", &used("20", 1_000_000), now)
            .unwrap();
        mgr.record_spend("billing", &used("10", 40_000_000), now)
            .unwrap();
        assert_eq!(
            closest(&[], ""),
            [
                says("shop", "$20.00 of $50"),
                says("billing", "40.0M of 80M tokens")
            ]
        );
        // A turn under way counts, also in a project where none ended yet.
        let going = [("docs", used("21", 0))];
        assert_eq!(closest(&going, "")[0], says("docs", "$21.00 of $50"));
        assert_eq!(
            closest(&going, "docs")[0],
            says("shop", "$20.00 of $50"),
            "a project its reader may not see is never named"
        );
    }

    /// What the daemon's own folder used before somebody registered it is of the project it has
    /// been since, and a reader who may see only one of its names reads all of it under that one.
    #[test]
    fn the_status_has_the_folder_of_the_daemon_once_by_a_name_its_reader_may_see() {
        let (tmp, mgr) = under(fifty_a_day_and_80m_a_month());
        let now = at("2026-12-30T21:30:00Z");
        mgr.record_spend("default", &used("20", 0), now).unwrap();
        let folder = tmp.path().display().to_string();
        let store = mgr.inner.lock().unwrap().store.clone().unwrap();
        store.upsert_project("shop", &folder).unwrap();
        mgr.record_spend("shop", &used("5", 0), now).unwrap();
        mgr.record_spend("default", &used("5", 0), now).unwrap();
        let today = |hidden: &str| {
            let going = BTreeMap::from([("default".to_owned(), used("1", 0))]);
            let may_see = |name: &str| name != hidden;
            let [today, _] = mgr.closest_to_a_limit(going, may_see, now).unwrap();
            let today = today.unwrap();
            (today.project, today.meter.amount)
        };
        let all = || "$31.00 of $50".to_owned();
        assert_eq!(today(""), ("shop".to_owned(), all()));
        assert_eq!(today("shop"), ("default".to_owned(), all()));
    }

    #[test]
    fn load_or_ephemeral_defers_signing_key_until_policy_save_and_preserves_recovery() {
        let tmp = tempfile::TempDir::new().unwrap();
        let data_dir = tmp.path().join("data");
        let key_path = data_dir.join(SIGNING_KEY_FILENAME);

        // 1. Ephemeral startup writes ZERO signing.key on disk while still providing an Ed25519 keypair.
        let pm = PolicyManager::load_or_ephemeral(&data_dir).unwrap();
        assert!(
            !key_path.exists(),
            "load_or_ephemeral must not create signing.key on disk before policy.save"
        );
        let pub_bytes = pm.keypair().public_key_bytes();
        let kid = pm.keypair().key_id().to_string();

        let store = Arc::new(ControlStore::open_sqlite(data_dir.join("yunta.db")).unwrap());
        pm.attach_store(Arc::clone(&store), tmp.path()).unwrap();
        assert!(
            !key_path.exists(),
            "attaching store with no policy_state must not create signing.key"
        );

        // 2. Saving a policy lazily persists signing.key (0600) matching the ephemeral keypair.
        let policy = OrgPolicy {
            rate_limit_per_minute: Some(30),
            ..Default::default()
        };
        pm.save_policy(policy, 10_000, None, false).unwrap();
        assert!(
            key_path.is_file(),
            "policy.save must lazily persist signing.key"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "lazily persisted signing.key must be 0600");
        }

        // 3. Subsequent restart loads the persisted signing.key and verifies persisted policy_state.
        let reloaded = PolicyManager::load_or_ephemeral(&data_dir).unwrap();
        assert_eq!(reloaded.keypair().public_key_bytes(), pub_bytes);
        assert_eq!(reloaded.keypair().key_id(), kid);
        reloaded
            .attach_store(Arc::clone(&store), tmp.path())
            .unwrap();
        assert!(reloaded.active_policy().is_some());

        // 4. Deleting signing.key while policy_state exists still triggers PolicyAttachError::KeyMismatch.
        std::fs::remove_file(&key_path).unwrap();
        let existing_kp = PolicyManager::load_existing_keypair(&data_dir).unwrap();
        assert!(existing_kp.is_none());
        let bundle_json = store.load_policy_bundle_json().unwrap();
        let attach_err =
            inspect_persisted_policy_bundle(bundle_json.as_deref(), existing_kp.as_ref())
                .unwrap_err();
        assert!(
            matches!(
                attach_err,
                PolicyAttachError::KeyMismatch {
                    local_key_id: None,
                    ..
                }
            ),
            "missing signing.key with persisted policy_state must yield KeyMismatch, got {attach_err:?}"
        );
    }
}
