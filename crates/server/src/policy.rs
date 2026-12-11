//! In-memory signed organization policy enforcement, spend ceiling tracking,
//! and per-actor request rate limiting.
//!
//! Policy is completely inactive when no policy bundle is configured. Once
//! installed, every check evaluates directly against the verified in-memory
//! bundle with zero per-step network calls.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use yunta_domain::config::Config;
use yunta_domain::policy::{
    verify_policy_bundle, ExecutionMode, OrgPolicy, PolicyKeyPair, PolicyVerifyError,
    SignedPolicyBundle,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::PolicyStatusView;
use yunta_store::sqlite::SqliteStore;

use crate::auth::sha256_hex;

/// Default lifetime for newly signed policy bundles (1 hour in milliseconds).
pub const DEFAULT_POLICY_TTL_MS: i64 = 3_600_000;

/// Sliding window size for per-actor request rate limiting (60 seconds in milliseconds).
const RATE_WINDOW_MS: i64 = 60_000;

/// Number of raw bytes in an Ed25519 private signing seed (256 bits).
const SIGNING_SEED_BYTES: usize = 32;

/// Number of hex characters of the SHA-256 public-key fingerprint embedded in generated key ids.
const KEY_ID_FINGERPRINT_HEX_LEN: usize = 16;

/// Default weighted tokens corresponding to 1 USD cent (`1_000` weighted tokens ≈ $0.01)
/// when converting realized run token usage into spend ceiling accounting.
pub const DEFAULT_WEIGHTED_TOKENS_PER_CENT: u64 = 1_000;

/// Restrictive POSIX permission mode (`0600`) applied to persisted Ed25519 signing keys.
#[cfg(unix)]
const SIGNING_KEY_FILE_MODE: u32 = 0o600;

/// Filename inside the daemon data directory storing the persisted Ed25519 signing seed.
const SIGNING_KEY_FILENAME: &str = "signing.key";

#[derive(Default)]
struct PolicyInner {
    bundle: Option<SignedPolicyBundle>,
    store: Option<Arc<Mutex<SqliteStore>>>,
    /// In-memory fallback spend buckets keyed by `(project_id, bucket_kind, bucket_key)` when no SQLite store is attached.
    spend_buckets: BTreeMap<(String, String, String), u64>,
    rate_windows: BTreeMap<String, Vec<i64>>,
}

/// Manages the server's Ed25519 signing key, active in-memory policy bundle,
/// spend ceilings, and per-actor rate limits.
pub struct PolicyManager {
    keypair: PolicyKeyPair,
    inner: Mutex<PolicyInner>,
    /// Counter of remote policy fetches performed during run steps (always 0).
    step_network_calls: AtomicU64,
}

impl PolicyManager {
    /// Creates a new inactive policy manager with an explicit 32-byte Ed25519 signing seed.
    #[must_use]
    pub fn new(key_id: impl Into<String>, seed: [u8; 32]) -> Self {
        Self {
            keypair: PolicyKeyPair::from_seed(key_id, seed),
            inner: Mutex::new(PolicyInner::default()),
            step_network_calls: AtomicU64::new(0),
        }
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
        Ok(Self::from_seed_with_derived_id(seed))
    }

    fn from_seed_with_derived_id(seed: [u8; SIGNING_SEED_BYTES]) -> Self {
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
        Self::new(key_id, seed)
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

    /// Attaches a durable [`SqliteStore`] and rehydrates any previously persisted signed
    /// policy bundle after verifying its Ed25519 signature against this server's public key.
    pub fn attach_store(&self, store: Arc<Mutex<SqliteStore>>) -> Result<(), ProtocolError> {
        let persisted_json = store
            .lock()
            .map_err(|_| lock_err())?
            .load_policy_bundle_json()
            .map_err(store_err)?;
        let loaded_bundle = if let Some(raw) = persisted_json {
            let bundle: SignedPolicyBundle = serde_json::from_str(&raw).map_err(|err| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("policy_bundle_corrupt"),
                    format!("persisted organization policy bundle is invalid JSON: {err}"),
                )
            })?;
            if bundle.issued_at_ms >= bundle.expires_at_ms {
                return Err(ProtocolError::new(
                    ErrorCode::Refused,
                    Some("policy_bundle_invalid"),
                    "persisted organization policy bundle has invalid validity window",
                ));
            }
            // Verify signature cryptographically (allowing expired bundles to reload so
            // `check_run_start` refuses new runs with `policy_expired` until renewed).
            match verify_policy_bundle(
                &bundle,
                &self.keypair.public_key_bytes(),
                bundle.issued_at_ms,
            ) {
                Ok(()) | Err(PolicyVerifyError::Expired { .. }) => Some(bundle),
                Err(err) => {
                    return Err(ProtocolError::new(
                        ErrorCode::Refused,
                        Some("policy_bundle_invalid"),
                        format!(
                            "persisted organization policy signature verification failed: {err}"
                        ),
                    ));
                }
            }
        } else {
            None
        };

        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        guard.store = Some(store);
        if guard.bundle.is_none() {
            guard.bundle = loaded_bundle;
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
        let ttl = ttl_ms.unwrap_or(DEFAULT_POLICY_TTL_MS).max(1);
        let expires_at_ms = now_ms.saturating_add(ttl);
        let bundle = self.keypair.sign_bundle(policy, now_ms, expires_at_ms);
        let bundle_json = serde_json::to_string(&bundle)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string()))?;
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        if let Some(ref db) = guard.store {
            db.lock()
                .map_err(|_| lock_err())?
                .save_policy_bundle_json(&bundle_json, now_ms)
                .map_err(store_err)?;
        }
        guard.bundle = Some(bundle);
        Ok(self.build_status_view(&guard, gateway_enabled))
    }

    /// Installs an externally signed policy bundle after verifying its Ed25519 signature and expiry.
    pub fn install_verified_bundle(
        &self,
        bundle: SignedPolicyBundle,
        public_key_bytes: &[u8; 32],
        now_ms: i64,
    ) -> Result<(), ProtocolError> {
        verify_policy_bundle(&bundle, public_key_bytes, now_ms).map_err(|err| {
            ProtocolError::new(
                ErrorCode::Refused,
                Some("policy_bundle_invalid"),
                err.to_string(),
            )
        })?;
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        guard.bundle = Some(bundle);
        Ok(())
    }

    /// Returns the current [`PolicyStatusView`] for `policy.status`.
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

    /// Converts realized cost-weighted token usage into USD cents (rounded up when positive).
    #[must_use]
    pub fn estimate_spend_cents(weighted_tokens: u64) -> u64 {
        weighted_tokens.div_ceil(DEFAULT_WEIGHTED_TOKENS_PER_CENT)
    }

    /// Records realized project spend in USD cents for `"default"` at the current UTC time.
    pub fn record_spend_cents(&self, cents: u64) {
        // best-effort: record spend against default project at current wall clock.
        let _ = self.record_spend_cents_for_project("default", cents, current_epoch_ms());
    }

    /// Records realized project spend in USD cents into UTC daily (`YYYY-MM-DD`) and monthly
    /// (`YYYY-MM`) buckets, persisting to SQLite when attached and rolling over automatically
    /// across UTC midnight and month boundaries.
    pub fn record_spend_cents_for_project(
        &self,
        project_id: &str,
        cents: u64,
        now_ms: i64,
    ) -> Result<(u64, u64), ProtocolError> {
        let (day_key, month_key) = utc_day_and_month_keys(now_ms);
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        if let Some(ref db) = guard.store {
            return db
                .lock()
                .map_err(|_| lock_err())?
                .record_spend_cents(project_id, &day_key, &month_key, cents)
                .map_err(store_err);
        }
        let day_entry = guard
            .spend_buckets
            .entry((project_id.to_string(), "day".to_string(), day_key))
            .or_insert(0);
        *day_entry = day_entry.saturating_add(cents);
        let day_total = *day_entry;

        let month_entry = guard
            .spend_buckets
            .entry((project_id.to_string(), "month".to_string(), month_key))
            .or_insert(0);
        *month_entry = month_entry.saturating_add(cents);
        let month_total = *month_entry;
        Ok((day_total, month_total))
    }

    /// Reads current UTC daily and monthly spend totals in USD cents for `project_id` at `now_ms`.
    pub fn spend_cents_for_project(
        &self,
        project_id: &str,
        now_ms: i64,
    ) -> Result<(u64, u64), ProtocolError> {
        let (day_key, month_key) = utc_day_and_month_keys(now_ms);
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        read_spend_totals(&guard, project_id, &day_key, &month_key)
    }

    /// Checks per-actor rate limiting when `policy.rate_limit_per_minute` is configured.
    pub fn check_rate_limit(&self, actor_id: &str, now_ms: i64) -> Result<(), ProtocolError> {
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let Some(limit) = guard
            .bundle
            .as_ref()
            .and_then(|b| b.policy.rate_limit_per_minute)
        else {
            return Ok(());
        };
        let window_start = now_ms.saturating_sub(RATE_WINDOW_MS);
        let stamps = guard.rate_windows.entry(actor_id.to_string()).or_default();
        stamps.retain(|&ts| ts > window_start);
        if stamps.len() >= usize::try_from(limit).unwrap_or(usize::MAX) {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("rate_limited"),
                format!(
                    "actor `{actor_id}` exceeded organization rate limit ({limit} requests/min)"
                ),
            ));
        }
        stamps.push(now_ms);
        Ok(())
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

    /// Evaluates active organization spend ceilings for `project_id` at `now_ms`.
    pub fn check_spend_ceiling_for_project(
        &self,
        project_id: &str,
        now_ms: i64,
    ) -> Result<(), ProtocolError> {
        let (day_key, month_key) = utc_day_and_month_keys(now_ms);
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        let Some(bundle) = &guard.bundle else {
            return Ok(());
        };
        let policy = &bundle.policy;
        let (daily_spend, monthly_spend) =
            read_spend_totals(&guard, project_id, &day_key, &month_key)?;
        if let Some(daily) = policy.daily_spend_ceiling_cents {
            if daily_spend >= daily {
                return Err(ProtocolError::new(
                    ErrorCode::Refused,
                    Some("policy_spend_ceiling"),
                    format!("daily spend ceiling reached ({daily_spend} / {daily} cents)"),
                ));
            }
        }
        if let Some(monthly) = policy.monthly_spend_ceiling_cents {
            if monthly_spend >= monthly {
                return Err(ProtocolError::new(
                    ErrorCode::Refused,
                    Some("policy_spend_ceiling"),
                    format!("monthly spend ceiling reached ({monthly_spend} / {monthly} cents)"),
                ));
            }
        }
        Ok(())
    }

    /// Checks whether `runner_name` (when declared in `config.runners`) satisfies
    /// `providers_allow` and `models_allow` in the active organization policy.
    pub fn check_runner_allowed(
        &self,
        config: &Config,
        runner_name: &str,
    ) -> Result<(), ProtocolError> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        let Some(bundle) = &guard.bundle else {
            return Ok(());
        };
        if let Some((_, runner)) = config
            .runners
            .iter()
            .find(|(k, _)| k.as_str() == runner_name)
        {
            if let Err((rule, msg)) = bundle
                .policy
                .check_provider_and_model(runner.provider.as_str(), &runner.model)
            {
                return Err(ProtocolError::new(ErrorCode::Refused, Some(rule), msg));
            }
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
        self.check_run_start_for_project_with_runners(project_id, config, None, is_remote, now_ms)
    }

    /// Evaluates active organization policy ceilings for `project_id` before starting or resuming a run.
    ///
    /// When `runner_names` is `Some(names)`, only the runners actually selected for the run
    /// are validated against `providers_allow` and `models_allow` (preventing unrelated
    /// configured runners from blocking valid runs).
    pub fn check_run_start_for_project_with_runners(
        &self,
        project_id: &str,
        config: &Config,
        runner_names: Option<&[String]>,
        is_remote: bool,
        now_ms: i64,
    ) -> Result<(), ProtocolError> {
        let (day_key, month_key) = utc_day_and_month_keys(now_ms);
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        let Some(bundle) = &guard.bundle else {
            return Ok(());
        };
        if now_ms >= bundle.expires_at_ms {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("policy_expired"),
                "signed organization policy bundle expired; refresh policy before starting new runs",
            ));
        }
        let policy = &bundle.policy;

        if policy.execution == ExecutionMode::RemoteOnly && !is_remote {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("policy_remote_only"),
                "project requires `execution: remote_only`; re-run with `--server <host:port>`",
            ));
        }

        match runner_names {
            Some(names) => {
                for name in names {
                    if let Some((_, runner)) =
                        config.runners.iter().find(|(k, _)| k.as_str() == name)
                    {
                        if let Err((rule, msg)) =
                            policy.check_provider_and_model(runner.provider.as_str(), &runner.model)
                        {
                            return Err(ProtocolError::new(ErrorCode::Refused, Some(rule), msg));
                        }
                    }
                }
            }
            None => {
                for runner in config.runners.values() {
                    if let Err((rule, msg)) =
                        policy.check_provider_and_model(runner.provider.as_str(), &runner.model)
                    {
                        return Err(ProtocolError::new(ErrorCode::Refused, Some(rule), msg));
                    }
                }
            }
        }

        let (daily_spend, monthly_spend) =
            read_spend_totals(&guard, project_id, &day_key, &month_key)?;

        if let Some(daily) = policy.daily_spend_ceiling_cents {
            if daily_spend >= daily {
                return Err(ProtocolError::new(
                    ErrorCode::Refused,
                    Some("policy_spend_ceiling"),
                    format!("daily spend ceiling reached ({daily_spend} / {daily} cents)"),
                ));
            }
        }

        if let Some(monthly) = policy.monthly_spend_ceiling_cents {
            if monthly_spend >= monthly {
                return Err(ProtocolError::new(
                    ErrorCode::Refused,
                    Some("policy_spend_ceiling"),
                    format!("monthly spend ceiling reached ({monthly_spend} / {monthly} cents)"),
                ));
            }
        }

        Ok(())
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
                active: true,
                policy: bundle.policy.clone(),
                key_id: Some(bundle.key_id.clone()),
                public_key_hex: Some(self.keypair.public_key_hex()),
                expires_at_ms: Some(bundle.expires_at_ms),
                bundle: Some(bundle.clone()),
                gateway_enabled,
            }
        } else {
            PolicyStatusView {
                active: false,
                policy: OrgPolicy::default(),
                key_id: Some(self.keypair.key_id().to_string()),
                public_key_hex: Some(self.keypair.public_key_hex()),
                expires_at_ms: None,
                bundle: None,
                gateway_enabled,
            }
        }
    }
}

fn read_spend_totals(
    guard: &PolicyInner,
    project_id: &str,
    day_key: &str,
    month_key: &str,
) -> Result<(u64, u64), ProtocolError> {
    if let Some(ref db) = guard.store {
        return db
            .lock()
            .map_err(|_| lock_err())?
            .get_spend_cents(project_id, day_key, month_key)
            .map_err(store_err);
    }
    let day = guard
        .spend_buckets
        .get(&(
            project_id.to_string(),
            "day".to_string(),
            day_key.to_string(),
        ))
        .copied()
        .unwrap_or(0);
    let month = guard
        .spend_buckets
        .get(&(
            project_id.to_string(),
            "month".to_string(),
            month_key.to_string(),
        ))
        .copied()
        .unwrap_or(0);
    Ok((day, month))
}

/// Computes UTC daily (`YYYY-MM-DD`) and monthly (`YYYY-MM`) bucket keys from Unix epoch milliseconds.
#[must_use]
pub fn utc_day_and_month_keys(epoch_ms: i64) -> (String, String) {
    let ts = jiff::Timestamp::from_millisecond(epoch_ms).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    let date = ts.to_zoned_datetime(jiff::tz::TimeZone::UTC).date();
    (
        format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day()),
        format!("{:04}-{:02}", date.year(), date.month()),
    )
}

fn current_epoch_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn store_err(err: yunta_store::traits::StoreError) -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, Some("store"), err.to_string())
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
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("signing_key_io"),
                    format!(
                        "cannot read YUNTA_SIGNING_KEY_FILE `{}`: {err}",
                        path.display()
                    ),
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
        ProtocolError::new(
            ErrorCode::Internal,
            Some("signing_key_io"),
            format!(
                "cannot create data directory `{}` for signing key: {err}",
                data_dir.display()
            ),
        )
    })?;

    let seed = random_signing_seed()?;
    let encoded = format!("{}\n", encode_hex(&seed));
    match write_signing_key_atomic(data_dir, &key_path, encoded.as_bytes()) {
        Ok(()) => Ok(seed),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            read_persisted_signing_key(&key_path)
        }
        Err(err) => Err(ProtocolError::new(
            ErrorCode::Internal,
            Some("signing_key_io"),
            format!("cannot write signing key `{}`: {err}", key_path.display()),
        )),
    }
}

fn read_persisted_signing_key(key_path: &Path) -> Result<[u8; SIGNING_SEED_BYTES], ProtocolError> {
    let text = std::fs::read_to_string(key_path).map_err(|err| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("signing_key_io"),
            format!("cannot read signing key `{}`: {err}", key_path.display()),
        )
    })?;
    parse_signing_seed_text(text.trim()).ok_or_else(|| {
        ProtocolError::invalid(
            "invalid_signing_key",
            format!(
                "persisted signing key `{}` is corrupted; remove or replace with a valid 64-char hex or base64 Ed25519 seed",
                key_path.display()
            ),
        )
    })
}

fn write_signing_key_atomic(data_dir: &Path, key_path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(|err| {
        std::io::Error::other(format!("cannot generate temp filename nonce: {err}"))
    })?;
    let tmp_path = data_dir.join(format!(
        "{SIGNING_KEY_FILENAME}.tmp.{}.{}",
        std::process::id(),
        encode_hex(&nonce)
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(SIGNING_KEY_FILE_MODE);
    }
    let write_res = (|| -> std::io::Result<()> {
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        // best-effort: remove partially written temporary key file on error.
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    // Atomically publish only if `key_path` does not yet exist; never expose a 0-byte key file.
    let link_res = std::fs::hard_link(&tmp_path, key_path);
    // best-effort: always remove staging temp path after hard_link completes.
    let _ = std::fs::remove_file(&tmp_path);
    link_res
}

fn random_signing_seed() -> Result<[u8; SIGNING_SEED_BYTES], ProtocolError> {
    let mut seed = [0u8; SIGNING_SEED_BYTES];
    getrandom::fill(&mut seed).map_err(|err| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("entropy_unavailable"),
            format!("OS cryptographic randomness unavailable for signing key: {err}"),
        )
    })?;
    Ok(seed)
}

fn parse_signing_seed_text(text: &str) -> Option<[u8; SIGNING_SEED_BYTES]> {
    let trimmed = text.trim();
    if let Some(hex_bytes) = decode_hex_32(trimmed) {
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

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn decode_hex_32(text: &str) -> Option<[u8; SIGNING_SEED_BYTES]> {
    if text.len() != SIGNING_SEED_BYTES * 2 {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = [0u8; SIGNING_SEED_BYTES];
    for (idx, slot) in out.iter_mut().enumerate() {
        let hi = from_hex_nibble(*bytes.get(idx * 2)?)?;
        let lo = from_hex_nibble(*bytes.get(idx * 2 + 1)?)?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn from_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signing_seed_text_parser_accepts_hex_and_base64_and_rejects_32_char_ascii_typo() {
        let seed = [0x42u8; 32];
        let hex = encode_hex(&seed);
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
}
