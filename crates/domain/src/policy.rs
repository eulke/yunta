//! Organization policy ceilings, monotonic layer clamping, and Ed25519 signed
//! policy bundle verification.
//!
//! Policy is completely inactive when no policy bundle is configured. When active,
//! ceilings can only tighten (never widen) when descending from organization to
//! project layers, and signed bundles are verified in memory without per-step
//! network calls.

use std::collections::{BTreeMap, BTreeSet};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ed25519_compact::{KeyPair, PublicKey, Seed, Signature};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::ingestion::{UntrustedMode, MAX_ADOPTION_LEVEL};
use crate::metrics::ActorAttributionCeiling;

/// Default maximum retention window in days for organization metrics (`90` days).
pub const DEFAULT_METRICS_RETENTION_DAYS: u32 = 90;

/// Default maximum retention window in days for learning signals (`90` days).
pub const DEFAULT_LEARNING_RETENTION_DAYS: u32 = 90;

/// Execution placement policy for a project.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    #[default]
    Local,
    RemoteOnly,
}

/// Maximum network reach permitted by policy (ordered from strictest to broadest).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum NetworkCeiling {
    None,
    Allowlist,
    #[default]
    Open,
}

/// Organization policy ceilings enforced across config resolution, preflight,
/// run start, gate resolution, redaction, and gateway routing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OrgPolicy {
    /// Allowed provider ids (empty means all providers permitted).
    #[serde(default)]
    pub providers_allow: Vec<String>,
    /// Allowed model ids (empty means all models permitted).
    #[serde(default)]
    pub models_allow: Vec<String>,
    /// Allowed pack publishers (empty means any publisher permitted).
    #[serde(default)]
    pub packs_publishers_allow: Vec<String>,
    /// Broadest network mode permitted (`none < allowlist < open`).
    #[serde(default)]
    pub network_ceiling: NetworkCeiling,
    /// Hostnames denied across every run.
    #[serde(default)]
    pub network_hosts_deny: Vec<String>,
    /// Repository paths denied for writes.
    #[serde(default)]
    pub permissions_paths_deny: Vec<String>,
    /// Commands every project must keep as a guard.
    #[serde(default)]
    pub guards_required: Vec<String>,
    /// Local vs `remote_only` execution requirement.
    #[serde(default)]
    pub execution: ExecutionMode,
    /// When `true`, whoever started a run cannot resolve its approval gates.
    #[serde(default)]
    pub no_self_approval: bool,
    /// Gate ids whose `ask` floor is raised to `always`.
    #[serde(default)]
    pub ask_floor: Vec<String>,
    /// Maximum cost-weighted tokens permitted per run.
    #[serde(default)]
    pub max_tokens_per_run: Option<u64>,
    /// Daily currency spend ceiling in USD cents per project.
    #[serde(default)]
    pub daily_spend_ceiling_cents: Option<u64>,
    /// Monthly currency spend ceiling in USD cents per project.
    #[serde(default)]
    pub monthly_spend_ceiling_cents: Option<u64>,
    /// Maximum RPC requests per actor per minute.
    #[serde(default)]
    pub rate_limit_per_minute: Option<u32>,
    /// Additional regex patterns masked by the secret filter on every output.
    #[serde(default)]
    pub redaction_patterns: Vec<String>,
    /// When `true`, refuses to run on machines declaring `sandbox: external`.
    #[serde(default)]
    pub sandbox_external_forbid: bool,
    /// Governs aggregate organization metrics (`false` disables collection and `/metrics`).
    #[serde(default = "default_true")]
    pub metrics_allowed: bool,
    /// Governs the learning loop independently from metrics.
    #[serde(default = "default_true")]
    pub learning_allowed: bool,
    /// Opt-in flag allowing `bridge_relay` actors to resolve decisions via `identity_mappings`.
    #[serde(default)]
    pub trusted_identity_mapping: bool,
    /// Enforcement mode for `ContentTrust::ExternalUntrusted` work items.
    #[serde(default)]
    pub untrusted_mode: UntrustedMode,
    /// Allowlist of workflows permitted under `UntrustedMode::UntrustedSafeWorkflow`.
    #[serde(default)]
    pub untrusted_allowed_workflows: Vec<String>,
    /// When `true`, every pack in `packs.lock` must carry a valid Ed25519 signature.
    #[serde(default)]
    pub packs_require_signature: bool,
    /// Map of trusted publisher name to hex-encoded Ed25519 public key.
    #[serde(default)]
    pub packs_publisher_keys: BTreeMap<String, String>,
    /// Upper ceiling for gradual adoption level (`0..=3`).
    #[serde(default = "default_max_adoption")]
    pub adoption_max_level: u8,
    /// Whether individual projects may set `metrics.enabled: false`.
    #[serde(default = "default_true")]
    pub metrics_allow_project_opt_out: bool,
    /// Metric quadrant names hidden from non-authorized viewers (e.g. `["economics"]`).
    #[serde(default)]
    pub metrics_groups_deny: Vec<String>,
    /// Maximum retention days for organization metrics.
    #[serde(default = "default_retention_days")]
    pub metrics_retention_max_days: u32,
    /// Privacy ceiling for actor attribution in metrics and learning signals.
    #[serde(default)]
    pub actor_attribution_ceiling: ActorAttributionCeiling,
    /// Maximum retention days for learning signals.
    #[serde(default = "default_retention_days")]
    pub learning_retention_max_days: u32,
    /// Whether raw PR/review comments may enter learning signals (default `false`).
    #[serde(default)]
    pub learning_raw_comments_allowed: bool,
    /// Allowlist of knowledge source ids that automated learning proposals may write to (empty means any source marked writable).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub learning_writable_allow: Vec<String>,
    /// Whether `trust_level: external_untrusted` RAG sources are allowed on edit nodes.
    #[serde(default)]
    pub rag_allow_untrusted_with_edit: bool,
    /// Approved container image registries for ephemeral environments (e.g. `["ghcr.io"]`).
    #[serde(default)]
    pub environments_registries_allow: Vec<String>,
    /// Whether direct `git push` to protected target branches is permitted (default `false`).
    #[serde(default)]
    pub merge_queue_direct_push_allowed: bool,
    /// When `true`, refuses permanent run deletion or pruning (`run.delete`, `run.prune`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub immutable_run_retention: bool,
    /// Governs whether personal (`person` scope) `access: private` provider gateways are permitted.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub allow_personal_private_gateways: bool,
}

const fn default_true() -> bool {
    true
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_true(v: &bool) -> bool {
    *v
}

const fn default_max_adoption() -> u8 {
    MAX_ADOPTION_LEVEL
}

const fn default_retention_days() -> u32 {
    DEFAULT_METRICS_RETENTION_DAYS
}

impl Default for OrgPolicy {
    fn default() -> Self {
        Self {
            providers_allow: Vec::new(),
            models_allow: Vec::new(),
            packs_publishers_allow: Vec::new(),
            network_ceiling: NetworkCeiling::Open,
            network_hosts_deny: Vec::new(),
            permissions_paths_deny: Vec::new(),
            guards_required: Vec::new(),
            execution: ExecutionMode::Local,
            no_self_approval: false,
            ask_floor: Vec::new(),
            max_tokens_per_run: None,
            daily_spend_ceiling_cents: None,
            monthly_spend_ceiling_cents: None,
            rate_limit_per_minute: None,
            redaction_patterns: Vec::new(),
            sandbox_external_forbid: false,
            metrics_allowed: true,
            learning_allowed: true,
            trusted_identity_mapping: false,
            untrusted_mode: UntrustedMode::GateBeforeAnyAgent,
            untrusted_allowed_workflows: Vec::new(),
            packs_require_signature: false,
            packs_publisher_keys: BTreeMap::new(),
            adoption_max_level: MAX_ADOPTION_LEVEL,
            metrics_allow_project_opt_out: true,
            metrics_groups_deny: Vec::new(),
            metrics_retention_max_days: DEFAULT_METRICS_RETENTION_DAYS,
            actor_attribution_ceiling: ActorAttributionCeiling::None,
            learning_retention_max_days: DEFAULT_LEARNING_RETENTION_DAYS,
            learning_raw_comments_allowed: false,
            learning_writable_allow: Vec::new(),
            rag_allow_untrusted_with_edit: false,
            environments_registries_allow: Vec::new(),
            merge_queue_direct_push_allowed: false,
            immutable_run_retention: false,
            allow_personal_private_gateways: true,
        }
    }
}

impl OrgPolicy {
    /// Clamps a lower layer (`lower`) against this upper ceiling (`self`) so
    /// no ceiling can ever widen when moving down from organization to project.
    #[must_use]
    pub fn clamp_lower(&self, lower: &Self) -> Self {
        Self {
            providers_allow: intersect_allowlist(&self.providers_allow, &lower.providers_allow),
            models_allow: intersect_allowlist(&self.models_allow, &lower.models_allow),
            packs_publishers_allow: intersect_allowlist(
                &self.packs_publishers_allow,
                &lower.packs_publishers_allow,
            ),
            network_ceiling: self.network_ceiling.min(lower.network_ceiling),
            network_hosts_deny: union_lists(&self.network_hosts_deny, &lower.network_hosts_deny),
            permissions_paths_deny: union_lists(
                &self.permissions_paths_deny,
                &lower.permissions_paths_deny,
            ),
            guards_required: union_lists(&self.guards_required, &lower.guards_required),
            execution: self.execution.max(lower.execution),
            no_self_approval: self.no_self_approval || lower.no_self_approval,
            ask_floor: union_lists(&self.ask_floor, &lower.ask_floor),
            max_tokens_per_run: min_opt_u64(self.max_tokens_per_run, lower.max_tokens_per_run),
            daily_spend_ceiling_cents: min_opt_u64(
                self.daily_spend_ceiling_cents,
                lower.daily_spend_ceiling_cents,
            ),
            monthly_spend_ceiling_cents: min_opt_u64(
                self.monthly_spend_ceiling_cents,
                lower.monthly_spend_ceiling_cents,
            ),
            rate_limit_per_minute: min_opt_u32(
                self.rate_limit_per_minute,
                lower.rate_limit_per_minute,
            ),
            redaction_patterns: union_lists(&self.redaction_patterns, &lower.redaction_patterns),
            sandbox_external_forbid: self.sandbox_external_forbid || lower.sandbox_external_forbid,
            metrics_allowed: self.metrics_allowed && lower.metrics_allowed,
            learning_allowed: self.learning_allowed && lower.learning_allowed,
            trusted_identity_mapping: self.trusted_identity_mapping
                && lower.trusted_identity_mapping,
            untrusted_mode: self.untrusted_mode.min(lower.untrusted_mode),
            untrusted_allowed_workflows: intersect_allowlist(
                &self.untrusted_allowed_workflows,
                &lower.untrusted_allowed_workflows,
            ),
            packs_require_signature: self.packs_require_signature || lower.packs_require_signature,
            packs_publisher_keys: if self.packs_publisher_keys.is_empty() {
                lower.packs_publisher_keys.clone()
            } else {
                self.packs_publisher_keys.clone()
            },
            adoption_max_level: self.adoption_max_level.min(lower.adoption_max_level),
            metrics_allow_project_opt_out: self.metrics_allow_project_opt_out
                && lower.metrics_allow_project_opt_out,
            metrics_groups_deny: union_lists(&self.metrics_groups_deny, &lower.metrics_groups_deny),
            metrics_retention_max_days: self
                .metrics_retention_max_days
                .min(lower.metrics_retention_max_days),
            actor_attribution_ceiling: self
                .actor_attribution_ceiling
                .min(lower.actor_attribution_ceiling),
            learning_retention_max_days: self
                .learning_retention_max_days
                .min(lower.learning_retention_max_days),
            learning_raw_comments_allowed: self.learning_raw_comments_allowed
                && lower.learning_raw_comments_allowed,
            learning_writable_allow: intersect_allowlist(
                &self.learning_writable_allow,
                &lower.learning_writable_allow,
            ),
            rag_allow_untrusted_with_edit: self.rag_allow_untrusted_with_edit
                && lower.rag_allow_untrusted_with_edit,
            environments_registries_allow: intersect_allowlist(
                &self.environments_registries_allow,
                &lower.environments_registries_allow,
            ),
            merge_queue_direct_push_allowed: self.merge_queue_direct_push_allowed
                && lower.merge_queue_direct_push_allowed,
            immutable_run_retention: self.immutable_run_retention || lower.immutable_run_retention,
            allow_personal_private_gateways: self.allow_personal_private_gateways
                && lower.allow_personal_private_gateways,
        }
    }

    /// Checks whether `provider` is permitted by `providers_allow` without requiring a model pin.
    ///
    /// Used by provider-only entrypoints such as `box.run --provider` and `provider.models`
    /// catalog discovery that do not run a model turn.
    pub fn check_provider(&self, provider: &str) -> Result<(), (&'static str, String)> {
        if !self.providers_allow.is_empty() && !self.providers_allow.iter().any(|p| p == provider) {
            return Err((
                "policy_provider_denied",
                format!(
                    "provider `{provider}` is not allowed by organization policy (allowed: {})",
                    self.providers_allow.join(", ")
                ),
            ));
        }
        Ok(())
    }

    /// Checks whether `provider` and optional `model` pin are permitted by `providers_allow`
    /// and `models_allow`. When `models_allow` is non-empty, `model: None` (automatic) is refused
    /// fail-closed with `policy_model_pin_required`.
    pub fn check_provider_and_model(
        &self,
        provider: &str,
        model: Option<&str>,
    ) -> Result<(), (&'static str, String)> {
        self.check_provider(provider)?;
        if !self.models_allow.is_empty() {
            let Some(pinned) = model.map(str::trim).filter(|m| !m.is_empty()) else {
                return Err((
                    "policy_model_pin_required",
                    format!(
                        "organization policy restricts allowed models ({}); pin an explicit `model:` on this runner",
                        self.models_allow.join(", ")
                    ),
                ));
            };
            if !self.models_allow.iter().any(|m| m == pinned) {
                return Err((
                    "policy_model_denied",
                    format!(
                        "model `{pinned}` is not allowed by organization policy (allowed: {})",
                        self.models_allow.join(", ")
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Returns `true` when `host` matches any exact or wildcard entry in `network_hosts_deny`.
    #[must_use]
    pub fn is_host_denied(&self, host: &str) -> bool {
        self.network_hosts_deny
            .iter()
            .any(|pattern| host_matches_deny_pattern(host, pattern))
    }
}

/// Returns `true` when `host` matches a policy deny `pattern` (exact match, `*`, `*.suffix`,
/// or glob `*` wildcard, case-insensitive with surrounding IPv6 brackets and trailing DNS dots
/// stripped).
#[must_use]
pub fn host_matches_deny_pattern(host: &str, pattern: &str) -> bool {
    let normalize = |raw: &str| {
        let trimmed = raw.trim().trim_end_matches('.');
        let unbracketed = trimmed
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(trimmed);
        unbracketed.trim_end_matches('.').to_ascii_lowercase()
    };
    let h = normalize(host);
    let p = normalize(pattern);
    if h.is_empty() || p.is_empty() {
        return false;
    }
    if p == "*" {
        return true;
    }
    let h_stripped = h.strip_prefix("*.").unwrap_or(h.as_str());
    if let Some(suffix) = p.strip_prefix("*.") {
        if suffix.is_empty() {
            return false;
        }
        if !suffix.contains('*') {
            return h == suffix
                || h.ends_with(&format!(".{suffix}"))
                || h_stripped == suffix
                || h_stripped.ends_with(&format!(".{suffix}"));
        }
    }
    if p.contains('*') {
        return wildcard_match(&h, &p) || wildcard_match(h_stripped, &p);
    }
    h == p || h_stripped == p
}

fn wildcard_match(text: &str, pattern: &str) -> bool {
    let mut parts = pattern.split('*');
    let Some(first) = parts.next() else {
        return false;
    };
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let remaining: Vec<&str> = parts.collect();
    let Some((last, middle)) = remaining.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        if part.is_empty() {
            continue;
        }
        let Some(pos) = rest.find(part) else {
            return false;
        };
        let Some(next) = rest.get(pos.saturating_add(part.len())..) else {
            return false;
        };
        rest = next;
    }
    rest.ends_with(last)
}

/// Ed25519-signed short-lived policy bundle held strictly in memory by daemons.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SignedPolicyBundle {
    pub policy: OrgPolicy,
    pub issued_at_ms: i64,
    pub expires_at_ms: i64,
    pub key_id: String,
    pub signature_hex: String,
    /// Exact canonical JSON envelope that was signed, preserving signature verification across
    /// schema-added defaulted fields on `OrgPolicy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_payload_json: Option<String>,
}

/// Failure when verifying a [`SignedPolicyBundle`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PolicyVerifyError {
    #[error("policy bundle expired at {expires_at_ms} (now {now_ms})")]
    Expired { expires_at_ms: i64, now_ms: i64 },
    #[error("policy bundle validity window is invalid (issued {issued_at_ms} >= expires {expires_at_ms})")]
    InvalidWindow {
        issued_at_ms: i64,
        expires_at_ms: i64,
    },
    #[error("invalid policy bundle signature encoding")]
    InvalidEncoding,
    #[error("policy bundle Ed25519 signature verification failed")]
    InvalidSignature,
}

/// Ed25519 key pair used by policy servers to sign policy bundles and run tokens.
#[derive(Clone)]
pub struct PolicyKeyPair {
    key_id: String,
    pair: KeyPair,
}

impl PolicyKeyPair {
    /// Creates a deterministic Ed25519 signing key from a 32-byte `seed`.
    #[must_use]
    pub fn from_seed(key_id: impl Into<String>, seed: [u8; 32]) -> Self {
        let pair = KeyPair::from_seed(Seed::new(seed));
        Self {
            key_id: key_id.into(),
            pair,
        }
    }

    /// Signs arbitrary raw bytes and returns the 64-byte Ed25519 signature.
    #[must_use]
    pub fn sign_raw(&self, payload: &[u8]) -> [u8; 64] {
        let sig = self.pair.sk.sign(payload, None);
        let mut out = [0u8; 64];
        out.copy_from_slice(sig.as_ref());
        out
    }

    /// Returns the JWK key identifier (`kid`).
    #[must_use]
    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    /// Returns the raw 32-byte Ed25519 public key.
    #[must_use]
    pub fn public_key_bytes(&self) -> [u8; 32] {
        *self.pair.pk
    }

    /// Encodes the Ed25519 private signing seed as a 48-byte RFC 8410 PKCS#8 DER
    /// `PrivateKeyInfo` structure suitable for standard JWT encoders.
    #[must_use]
    pub fn ed25519_pkcs8_der(&self) -> [u8; 48] {
        /// Fixed 16-byte RFC 8410 ASN.1 PKCS#8 prefix for a 32-byte Ed25519 private seed.
        const ED25519_PKCS8_PREFIX: [u8; 16] = [
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        /// Total byte length of an RFC 8410 PKCS#8 Ed25519 private key (16-byte header + 32-byte seed).
        const ED25519_PKCS8_LEN: usize = 48;
        let mut der = [0u8; ED25519_PKCS8_LEN];
        if let Some(head) = der.get_mut(..ED25519_PKCS8_PREFIX.len()) {
            head.copy_from_slice(&ED25519_PKCS8_PREFIX);
        }
        if let Some(tail) = der.get_mut(ED25519_PKCS8_PREFIX.len()..) {
            tail.copy_from_slice(self.pair.sk.seed().as_ref());
        }
        der
    }

    /// Returns lowercase hex encoding of the Ed25519 public key.
    #[must_use]
    pub fn public_key_hex(&self) -> String {
        const_hex::encode(self.public_key_bytes())
    }

    /// Returns base64url (no padding) encoding of the Ed25519 public key for JWKS `x`.
    #[must_use]
    pub fn public_key_jwk_x(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.public_key_bytes())
    }

    /// Signs arbitrary bytes with Ed25519 and returns lowercase hex signature.
    #[must_use]
    pub fn sign_hex(&self, msg: &[u8]) -> String {
        let sig = self.pair.sk.sign(msg, None);
        const_hex::encode(sig.as_ref())
    }

    /// Signs `policy` with validity window `[issued_at_ms, expires_at_ms)`.
    #[must_use]
    pub fn sign_bundle(
        &self,
        policy: OrgPolicy,
        issued_at_ms: i64,
        expires_at_ms: i64,
    ) -> SignedPolicyBundle {
        let canonical =
            canonical_bundle_payload_string(&policy, issued_at_ms, expires_at_ms, &self.key_id);
        let signature_hex = self.sign_hex(canonical.as_bytes());
        SignedPolicyBundle {
            policy,
            issued_at_ms,
            expires_at_ms,
            key_id: self.key_id.clone(),
            signature_hex,
            signed_payload_json: Some(canonical),
        }
    }
}

/// Verifies the Ed25519 signature first, then checks the expiration timestamp of `bundle`.
///
/// Checking the cryptographic signature before expiry ensures a forged or tampered
/// bundle with manipulated timestamps never short-circuits as `Expired`.
pub fn verify_policy_bundle(
    bundle: &SignedPolicyBundle,
    public_key_bytes: &[u8; 32],
    now_ms: i64,
) -> Result<(), PolicyVerifyError> {
    if let Some(raw) = bundle.signed_payload_json.as_deref() {
        if !verify_ed25519_hex(raw.as_bytes(), &bundle.signature_hex, public_key_bytes)? {
            return Err(PolicyVerifyError::InvalidSignature);
        }
        let parsed: CanonicalPolicyEnvelopeOwned =
            serde_json::from_str(raw).map_err(|_| PolicyVerifyError::InvalidSignature)?;
        if parsed.domain != POLICY_BUNDLE_DOMAIN
            || parsed.key_id != bundle.key_id
            || parsed.issued_at_ms != bundle.issued_at_ms
            || parsed.expires_at_ms != bundle.expires_at_ms
            || parsed.policy != bundle.policy
        {
            return Err(PolicyVerifyError::InvalidSignature);
        }
    } else {
        let payload = canonical_bundle_payload(
            &bundle.policy,
            bundle.issued_at_ms,
            bundle.expires_at_ms,
            &bundle.key_id,
        );
        let verified = verify_ed25519_hex(&payload, &bundle.signature_hex, public_key_bytes)?;
        if !verified {
            let compat_ok = if bundle.policy.learning_writable_allow.is_empty() {
                canonical_bundle_payload_with_empty_learning_allow(
                    &bundle.policy,
                    bundle.issued_at_ms,
                    bundle.expires_at_ms,
                    &bundle.key_id,
                )
                .is_some_and(|alt| {
                    verify_ed25519_hex(&alt, &bundle.signature_hex, public_key_bytes)
                        .unwrap_or(false)
                })
            } else {
                false
            };
            if !compat_ok {
                return Err(PolicyVerifyError::InvalidSignature);
            }
        }
    }
    if bundle.issued_at_ms >= bundle.expires_at_ms {
        return Err(PolicyVerifyError::InvalidWindow {
            issued_at_ms: bundle.issued_at_ms,
            expires_at_ms: bundle.expires_at_ms,
        });
    }
    if now_ms >= bundle.expires_at_ms {
        return Err(PolicyVerifyError::Expired {
            expires_at_ms: bundle.expires_at_ms,
            now_ms,
        });
    }
    Ok(())
}

/// Verifies a raw 64-byte Ed25519 signature over `message` against `public_key_bytes`.
pub fn verify_ed25519_raw(
    message: &[u8],
    signature_bytes: &[u8],
    public_key_bytes: &[u8; 32],
) -> Result<bool, PolicyVerifyError> {
    let sig =
        Signature::from_slice(signature_bytes).map_err(|_| PolicyVerifyError::InvalidEncoding)?;
    let pk = PublicKey::new(*public_key_bytes);
    Ok(pk.verify(message, &sig).is_ok())
}

/// Verifies a hex-encoded Ed25519 signature over `message` against `public_key_bytes`.
pub fn verify_ed25519_hex(
    message: &[u8],
    signature_hex: &str,
    public_key_bytes: &[u8; 32],
) -> Result<bool, PolicyVerifyError> {
    let sig_bytes =
        const_hex::decode(signature_hex).map_err(|_| PolicyVerifyError::InvalidEncoding)?;
    verify_ed25519_raw(message, &sig_bytes, public_key_bytes)
}

const POLICY_BUNDLE_DOMAIN: &str = "yunta-policy-bundle";

#[derive(Deserialize)]
struct CanonicalPolicyEnvelopeOwned {
    domain: String,
    key_id: String,
    issued_at_ms: i64,
    expires_at_ms: i64,
    policy: OrgPolicy,
}

fn canonical_bundle_payload_string(
    policy: &OrgPolicy,
    issued_at_ms: i64,
    expires_at_ms: i64,
    key_id: &str,
) -> String {
    #[derive(Serialize)]
    struct CanonicalPolicyEnvelope<'a> {
        domain: &'static str,
        key_id: &'a str,
        issued_at_ms: i64,
        expires_at_ms: i64,
        policy: &'a OrgPolicy,
    }
    let env = CanonicalPolicyEnvelope {
        domain: POLICY_BUNDLE_DOMAIN,
        key_id,
        issued_at_ms,
        expires_at_ms,
        policy,
    };
    serde_json_canonicalizer::to_string(&env).unwrap_or_default()
}

fn canonical_bundle_payload(
    policy: &OrgPolicy,
    issued_at_ms: i64,
    expires_at_ms: i64,
    key_id: &str,
) -> Vec<u8> {
    canonical_bundle_payload_string(policy, issued_at_ms, expires_at_ms, key_id).into_bytes()
}

fn canonical_bundle_payload_with_empty_learning_allow(
    policy: &OrgPolicy,
    issued_at_ms: i64,
    expires_at_ms: i64,
    key_id: &str,
) -> Option<Vec<u8>> {
    let mut policy_val = serde_json::to_value(policy).ok()?;
    let obj = policy_val.as_object_mut()?;
    obj.insert(
        "learning_writable_allow".to_string(),
        serde_json::Value::Array(Vec::new()),
    );
    let env = serde_json::json!({
        "domain": POLICY_BUNDLE_DOMAIN,
        "key_id": key_id,
        "issued_at_ms": issued_at_ms,
        "expires_at_ms": expires_at_ms,
        "policy": policy_val,
    });
    serde_json_canonicalizer::to_vec(&env).ok()
}

fn intersect_allowlist(upper: &[String], lower: &[String]) -> Vec<String> {
    if upper.is_empty() {
        return lower.to_vec();
    }
    if lower.is_empty() {
        return upper.to_vec();
    }
    let lower_set: BTreeSet<&str> = lower.iter().map(String::as_str).collect();
    upper
        .iter()
        .filter(|item| lower_set.contains(item.as_str()))
        .cloned()
        .collect()
}

fn union_lists(a: &[String], b: &[String]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for item in a.iter().chain(b.iter()) {
        set.insert(item.clone());
    }
    set.into_iter().collect()
}

fn min_opt_u64(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn min_opt_u32(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ceilings_never_grow_when_clamping_lower_layer() {
        let org = OrgPolicy {
            providers_allow: vec!["claude".into(), "codex".into()],
            models_allow: vec!["claude-sonnet-4-6".into(), "gpt-5.3-codex".into()],
            network_ceiling: NetworkCeiling::Allowlist,
            network_hosts_deny: vec!["evil.invalid".into()],
            execution: ExecutionMode::RemoteOnly,
            no_self_approval: true,
            max_tokens_per_run: Some(100_000),
            daily_spend_ceiling_cents: Some(5_000),
            rate_limit_per_minute: Some(60),
            sandbox_external_forbid: true,
            metrics_allowed: false,
            learning_allowed: false,
            ..OrgPolicy::default()
        };

        // Attempt to widen every ceiling in the project layer.
        let project_try_widen = OrgPolicy {
            providers_allow: vec!["claude".into(), "antigravity".into()],
            models_allow: vec!["claude-sonnet-4-6".into(), "gemini-2.5-pro".into()],
            network_ceiling: NetworkCeiling::Open,
            network_hosts_deny: vec!["other.invalid".into()],
            execution: ExecutionMode::Local,
            no_self_approval: false,
            max_tokens_per_run: Some(999_999),
            daily_spend_ceiling_cents: Some(50_000),
            rate_limit_per_minute: Some(600),
            sandbox_external_forbid: false,
            metrics_allowed: true,
            learning_allowed: true,
            ..OrgPolicy::default()
        };

        let clamped = org.clamp_lower(&project_try_widen);
        assert_eq!(clamped.providers_allow, vec!["claude"]);
        assert_eq!(clamped.models_allow, vec!["claude-sonnet-4-6"]);
        assert_eq!(clamped.network_ceiling, NetworkCeiling::Allowlist);
        assert_eq!(clamped.network_hosts_deny.len(), 2);
        assert_eq!(clamped.execution, ExecutionMode::RemoteOnly);
        assert!(clamped.no_self_approval);
        assert_eq!(clamped.max_tokens_per_run, Some(100_000));
        assert_eq!(clamped.daily_spend_ceiling_cents, Some(5_000));
        assert_eq!(clamped.rate_limit_per_minute, Some(60));
        assert!(clamped.sandbox_external_forbid);
        assert!(!clamped.metrics_allowed);
        assert!(!clamped.learning_allowed);
    }

    #[test]
    fn signed_policy_bundle_rejects_tampering_and_expiry() {
        let kp = PolicyKeyPair::from_seed("org-k1", [7u8; 32]);
        let policy = OrgPolicy {
            models_allow: vec!["claude-sonnet-4-6".into()],
            ..OrgPolicy::default()
        };
        let bundle = kp.sign_bundle(policy, 1_000, 2_000);
        let pk = kp.public_key_bytes();

        assert!(verify_policy_bundle(&bundle, &pk, 1_500).is_ok());

        // Expired bundle must fail.
        assert_eq!(
            verify_policy_bundle(&bundle, &pk, 2_000),
            Err(PolicyVerifyError::Expired {
                expires_at_ms: 2_000,
                now_ms: 2_000,
            })
        );

        // Tampered policy must fail verification.
        let mut tampered = bundle.clone();
        tampered.policy.models_allow.push("gpt-5.3-codex".into());
        assert_eq!(
            verify_policy_bundle(&tampered, &pk, 1_500),
            Err(PolicyVerifyError::InvalidSignature)
        );

        // Default `immutable_run_retention: false` is omitted from canonical JSON so
        // pre-existing signed bundles continue to verify identically, while enabling it
        // (`true`) is cryptographically bound into the signature.
        let raw_json = serde_json::to_value(&bundle.policy).unwrap();
        assert!(raw_json.get("immutable_run_retention").is_none());
        let mut flipped = bundle;
        flipped.policy.immutable_run_retention = true;
        assert_eq!(
            verify_policy_bundle(&flipped, &pk, 1_500),
            Err(PolicyVerifyError::InvalidSignature)
        );
        let retained_bundle = kp.sign_bundle(flipped.policy.clone(), 1_000, 2_000);
        assert!(verify_policy_bundle(&retained_bundle, &pk, 1_500).is_ok());

        // Lower layer cannot weaken `immutable_run_retention: true`.
        let clamped = retained_bundle.policy.clamp_lower(&OrgPolicy::default());
        assert!(clamped.immutable_run_retention);
    }

    #[test]
    fn signed_policy_bundle_survives_schema_evolution_and_rejects_raw_tampering() {
        let kp = PolicyKeyPair::from_seed("org-k1", [9u8; 32]);
        let pk = kp.public_key_bytes();
        let policy = OrgPolicy {
            models_allow: vec!["claude-sonnet-4-6".into()],
            ..OrgPolicy::default()
        };

        // 1. Pre-existing persisted bundle omitting `learning_writable_allow` and `signed_payload_json`.
        let mut policy_without_learning = serde_json::to_value(&policy).unwrap();
        policy_without_learning
            .as_object_mut()
            .unwrap()
            .remove("learning_writable_allow");
        let env_without_learning = serde_json::json!({
            "domain": POLICY_BUNDLE_DOMAIN,
            "key_id": "org-k1",
            "issued_at_ms": 1_000,
            "expires_at_ms": 5_000,
            "policy": policy_without_learning,
        });
        let raw_without = serde_json_canonicalizer::to_vec(&env_without_learning).unwrap();
        let sig_without = kp.sign_hex(&raw_without);
        let bundle_without: SignedPolicyBundle = serde_json::from_value(serde_json::json!({
            "policy": policy_without_learning,
            "issued_at_ms": 1_000,
            "expires_at_ms": 5_000,
            "key_id": "org-k1",
            "signature_hex": sig_without,
        }))
        .unwrap();
        assert!(bundle_without.signed_payload_json.is_none());
        assert!(verify_policy_bundle(&bundle_without, &pk, 2_000).is_ok());

        // 2. Persisted bundle explicitly including `"learning_writable_allow":[]` without `signed_payload_json`.
        let mut policy_with_empty_learning = serde_json::to_value(&policy).unwrap();
        policy_with_empty_learning
            .as_object_mut()
            .unwrap()
            .insert("learning_writable_allow".into(), serde_json::json!([]));
        let env_with_empty = serde_json::json!({
            "domain": POLICY_BUNDLE_DOMAIN,
            "key_id": "org-k1",
            "issued_at_ms": 1_000,
            "expires_at_ms": 5_000,
            "policy": policy_with_empty_learning,
        });
        let raw_with_empty = serde_json_canonicalizer::to_vec(&env_with_empty).unwrap();
        let sig_with_empty = kp.sign_hex(&raw_with_empty);
        let bundle_with_empty: SignedPolicyBundle = serde_json::from_value(serde_json::json!({
            "policy": policy_with_empty_learning,
            "issued_at_ms": 1_000,
            "expires_at_ms": 5_000,
            "key_id": "org-k1",
            "signature_hex": sig_with_empty,
        }))
        .unwrap();
        assert!(bundle_with_empty.signed_payload_json.is_none());
        assert!(verify_policy_bundle(&bundle_with_empty, &pk, 2_000).is_ok());

        // 3. Bundle carrying `signed_payload_json` omitting additional #[serde(default)] fields verifies,
        //    while tampered outer fields or malformed `signed_payload_json` fail with `InvalidSignature`.
        let mut minimal_policy_obj = serde_json::json!({
            "models_allow": ["claude-sonnet-4-6"]
        });
        let minimal_env = serde_json::json!({
            "domain": POLICY_BUNDLE_DOMAIN,
            "key_id": "org-k1",
            "issued_at_ms": 1_000,
            "expires_at_ms": 5_000,
            "policy": minimal_policy_obj,
        });
        let raw_minimal = serde_json_canonicalizer::to_string(&minimal_env).unwrap();
        let sig_minimal = kp.sign_hex(raw_minimal.as_bytes());
        let bundle_raw = SignedPolicyBundle {
            policy: serde_json::from_value(minimal_policy_obj.take()).unwrap(),
            issued_at_ms: 1_000,
            expires_at_ms: 5_000,
            key_id: "org-k1".into(),
            signature_hex: sig_minimal,
            signed_payload_json: Some(raw_minimal),
        };
        assert!(verify_policy_bundle(&bundle_raw, &pk, 2_000).is_ok());

        let mut tampered_outer = bundle_raw.clone();
        tampered_outer.policy.no_self_approval = true;
        assert_eq!(
            verify_policy_bundle(&tampered_outer, &pk, 2_000),
            Err(PolicyVerifyError::InvalidSignature)
        );

        let malformed_raw = "{not-valid-json".to_string();
        let malformed_sig = kp.sign_hex(malformed_raw.as_bytes());
        let malformed_bundle = SignedPolicyBundle {
            signature_hex: malformed_sig,
            signed_payload_json: Some(malformed_raw),
            ..bundle_raw
        };
        assert_eq!(
            verify_policy_bundle(&malformed_bundle, &pk, 2_000),
            Err(PolicyVerifyError::InvalidSignature)
        );
    }

    #[test]
    fn org_policy_check_provider_and_model_enforces_pin_when_models_allow_non_empty() {
        let open_policy = OrgPolicy::default();
        assert!(open_policy.check_provider_and_model("claude", None).is_ok());

        let pinned_policy = OrgPolicy {
            providers_allow: vec!["claude".into()],
            models_allow: vec!["claude-sonnet-5-5".into()],
            ..OrgPolicy::default()
        };
        let (rule, msg) = pinned_policy
            .check_provider_and_model("claude", None)
            .unwrap_err();
        assert_eq!(rule, "policy_model_pin_required");
        assert!(msg.contains("claude-sonnet-5-5"));

        let (rule_denied, _) = pinned_policy
            .check_provider_and_model("claude", Some("other-model"))
            .unwrap_err();
        assert_eq!(rule_denied, "policy_model_denied");

        assert!(pinned_policy
            .check_provider_and_model("claude", Some("claude-sonnet-5-5"))
            .is_ok());
    }

    #[test]
    fn host_matches_deny_pattern_supports_exact_subdomain_and_glob_wildcards() {
        assert!(host_matches_deny_pattern("evil.example", "evil.example"));
        assert!(host_matches_deny_pattern("EVIL.EXAMPLE.", "evil.example"));
        assert!(host_matches_deny_pattern(
            "sub.evil.example",
            "*.evil.example"
        ));
        assert!(host_matches_deny_pattern(
            "a.b.evil.example",
            "*.evil.example"
        ));
        assert!(host_matches_deny_pattern("evil.example", "*.evil.example"));
        assert!(!host_matches_deny_pattern(
            "notevil.example",
            "*.evil.example"
        ));
        assert!(host_matches_deny_pattern(
            "api-prod.corp.internal",
            "api-*.corp.internal"
        ));
        assert!(!host_matches_deny_pattern(
            "web-prod.corp.internal",
            "api-*.corp.internal"
        ));
        assert!(host_matches_deny_pattern("anything.example", "*"));

        let policy = OrgPolicy {
            network_hosts_deny: vec!["*.exfil.invalid".into(), "blocked-*.example".into()],
            ..OrgPolicy::default()
        };
        assert!(policy.is_host_denied("data.exfil.invalid"));
        assert!(policy.is_host_denied("blocked-east.example"));
        assert!(!policy.is_host_denied("api.anthropic.com"));

        // Bracketed IPv6 literals normalize identically to bare IPv6 hosts.
        assert!(host_matches_deny_pattern("::1", "[::1]"));
        assert!(host_matches_deny_pattern("[::1]", "::1"));
        assert!(host_matches_deny_pattern("[::1]", "[::1]"));
    }

    #[test]
    fn allow_personal_private_gateways_preserves_existing_signed_bundles_and_clamps() {
        let org_forbid = OrgPolicy {
            allow_personal_private_gateways: false,
            ..OrgPolicy::default()
        };
        let lower_allow = OrgPolicy {
            allow_personal_private_gateways: true,
            ..OrgPolicy::default()
        };
        assert!(
            !org_forbid
                .clamp_lower(&lower_allow)
                .allow_personal_private_gateways
        );
        assert!(
            !lower_allow
                .clamp_lower(&org_forbid)
                .allow_personal_private_gateways
        );
        assert!(
            lower_allow
                .clamp_lower(&OrgPolicy::default())
                .allow_personal_private_gateways
        );

        // Default `true` is omitted from serialized JSON so pre-existing bundles signed without
        // this field keep identical canonical JSON and valid Ed25519 signatures.
        let default_json = serde_json::to_value(OrgPolicy::default()).expect("serialize default");
        assert!(default_json
            .as_object()
            .expect("object")
            .get("allow_personal_private_gateways")
            .is_none());

        let kp = PolicyKeyPair::from_seed("k-existing", [0x24; 32]);
        let pk = kp.public_key_bytes();
        let existing_bundle = kp.sign_bundle(OrgPolicy::default(), 1_000, 9_000);
        assert!(!existing_bundle
            .signed_payload_json
            .as_deref()
            .unwrap_or("")
            .contains("allow_personal_private_gateways"));
        let stripped = SignedPolicyBundle {
            signed_payload_json: None,
            ..existing_bundle
        };
        assert!(verify_policy_bundle(&stripped, &pk, 2_000).is_ok());

        let restricted_bundle = kp.sign_bundle(org_forbid, 1_000, 9_000);
        assert!(restricted_bundle
            .signed_payload_json
            .as_deref()
            .unwrap_or("")
            .contains("\"allow_personal_private_gateways\":false"));
        assert!(verify_policy_bundle(&restricted_bundle, &pk, 2_000).is_ok());
    }
}
