//! In-memory signed organization policy enforcement, spend ceiling tracking,
//! and per-actor request rate limiting.
//!
//! Policy is completely inactive when no policy bundle is configured. Once
//! installed, every check evaluates directly against the verified in-memory
//! bundle with zero per-step network calls.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use yunta_domain::config::Config;
use yunta_domain::policy::{
    verify_policy_bundle, ExecutionMode, OrgPolicy, PolicyKeyPair, SignedPolicyBundle,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::PolicyStatusView;

/// Default lifetime for newly signed policy bundles (1 hour in milliseconds).
pub const DEFAULT_POLICY_TTL_MS: i64 = 3_600_000;

/// Sliding window size for per-actor request rate limiting (60 seconds in milliseconds).
const RATE_WINDOW_MS: i64 = 60_000;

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
    /// Creates a new inactive policy manager with a deterministic server signing key.
    #[must_use]
    pub fn new(key_id: impl Into<String>, seed: [u8; 32]) -> Self {
        Self {
            keypair: PolicyKeyPair::from_seed(key_id, seed),
            inner: Mutex::new(PolicyInner::default()),
            step_network_calls: AtomicU64::new(0),
        }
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
