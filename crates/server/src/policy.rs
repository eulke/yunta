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
use std::sync::Mutex;

use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use yunta_domain::config::Config;
use yunta_domain::policy::{
    verify_policy_bundle, ExecutionMode, OrgPolicy, PolicyKeyPair, SignedPolicyBundle,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::PolicyStatusView;

use crate::auth::sha256_hex;

/// Default lifetime for newly signed policy bundles (1 hour in milliseconds).
pub const DEFAULT_POLICY_TTL_MS: i64 = 3_600_000;

/// Sliding window size for per-actor request rate limiting (60 seconds in milliseconds).
const RATE_WINDOW_MS: i64 = 60_000;

/// Number of raw bytes in an Ed25519 private signing seed (256 bits).
const SIGNING_SEED_BYTES: usize = 32;

/// Number of hex characters of the SHA-256 public-key fingerprint embedded in generated key ids.
const KEY_ID_FINGERPRINT_HEX_LEN: usize = 16;

/// Restrictive POSIX permission mode (`0600`) applied to persisted Ed25519 signing keys.
#[cfg(unix)]
const SIGNING_KEY_FILE_MODE: u32 = 0o600;

/// Filename inside the daemon data directory storing the persisted Ed25519 signing seed.
const SIGNING_KEY_FILENAME: &str = "signing.key";

#[derive(Default)]
struct PolicyInner {
    bundle: Option<SignedPolicyBundle>,
    daily_spend_cents: u64,
    monthly_spend_cents: u64,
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

    /// Signs and installs a new in-memory policy bundle at `now_ms`.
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
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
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

    /// Records realized project spend in USD cents for ceiling enforcement.
    pub fn record_spend_cents(&self, cents: u64) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.daily_spend_cents = guard.daily_spend_cents.saturating_add(cents);
            guard.monthly_spend_cents = guard.monthly_spend_cents.saturating_add(cents);
        }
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

    /// Evaluates active organization policy ceilings before starting a run (zero network calls).
    pub fn check_run_start(
        &self,
        config: &Config,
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

        for runner in config.runners.values() {
            if let Err((rule, msg)) =
                policy.check_provider_and_model(runner.provider.as_str(), &runner.model)
            {
                return Err(ProtocolError::new(ErrorCode::Refused, Some(rule), msg));
            }
        }

        if let Some(daily) = policy.daily_spend_ceiling_cents {
            if guard.daily_spend_cents >= daily {
                return Err(ProtocolError::new(
                    ErrorCode::Refused,
                    Some("policy_spend_ceiling"),
                    format!(
                        "daily spend ceiling reached ({} / {daily} cents)",
                        guard.daily_spend_cents
                    ),
                ));
            }
        }

        if let Some(monthly) = policy.monthly_spend_ceiling_cents {
            if guard.monthly_spend_cents >= monthly {
                return Err(ProtocolError::new(
                    ErrorCode::Refused,
                    Some("policy_spend_ceiling"),
                    format!(
                        "monthly spend ceiling reached ({} / {monthly} cents)",
                        guard.monthly_spend_cents
                    ),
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
