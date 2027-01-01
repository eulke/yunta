//! Organization policy ceilings, monotonic layer clamping, and Ed25519 signed
//! policy bundle verification.
//!
//! Policy is completely inactive when no policy bundle is configured. When active,
//! ceilings can only tighten (never widen) when descending from organization to
//! project layers, and signed bundles are verified in memory without per-step
//! network calls.
//!
//! An empty allowlist sets no limit, so two layers that share nothing cannot meet in an empty
//! list. They meet in one entry that no name matches.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ed25519_compact::{KeyPair, PublicKey, Seed, Signature};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;
use yunta_provider_catalog::KnownCli;

use crate::config::provider_name;
use crate::id::ProviderId;
use crate::ingestion::{UntrustedMode, MAX_ADOPTION_LEVEL};
use crate::limit_keys::LimitKeys;
use crate::metrics::{ActorAttributionCeiling, MetricsGroup};
use crate::model::{is_of_family, is_written_as, says_default, Model};
use crate::network::LOCALHOST;
use crate::spend::{Prices, SpendLimit, Usd};

/// The one entry of an allowlist that allows nothing. No provider, model, publisher or registry
/// has a name with a parenthesis.
const NOTHING: &str = "(nothing)";

/// The model of a [`ModelEntry`] that allows every one.
const ANY_MODEL: &str = "*";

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

/// Limits for connections that Yunta runs. An empty list permits every bundled provider.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ConnectorLimits {
    pub providers_allow: Vec<String>,
    pub stores_allow: Vec<String>,
    pub require_approval: bool,
    pub forbid_all_projects: bool,
    pub max_credential_age_days: Option<u32>,
}

impl ConnectorLimits {
    fn is_default(&self) -> bool {
        self == &Self::default()
    }

    fn clamp_lower(&self, lower: &Self) -> Self {
        Self {
            providers_allow: intersect_allowlist(&self.providers_allow, &lower.providers_allow),
            stores_allow: intersect_allowlist(&self.stores_allow, &lower.stores_allow),
            require_approval: self.require_approval || lower.require_approval,
            forbid_all_projects: self.forbid_all_projects || lower.forbid_all_projects,
            max_credential_age_days: min_opt_u32(
                self.max_credential_age_days,
                lower.max_credential_age_days,
            ),
        }
    }
}

/// Organization policy ceilings enforced across config resolution, preflight,
/// run start, gate resolution, redaction, and gateway routing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OrgPolicy {
    #[serde(default, skip_serializing_if = "ConnectorLimits::is_default")]
    pub connectors: ConnectorLimits,
    /// Allowed provider ids (empty means all providers permitted).
    #[serde(default)]
    pub providers_allow: Vec<String>,
    /// Allowed models, each `[provider/]<family | exact ID | *>` (empty means all models
    /// permitted). The provider is the ID of a CLI, for every profile that runs it, or the name of
    /// one profile. What stands before the first slash is always the provider, so an ID with a
    /// slash goes after its own: `agent/lab/one`.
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
    /// What one run may use, at most: `max_cost_per_run`, `max_tokens_per_run`.
    #[serde(flatten, with = "BesideOthers::<PerRun>")]
    pub per_run: SpendLimit,
    /// What a project may use in a day of UTC: `max_cost_per_day`, `max_tokens_per_day`.
    #[serde(flatten, with = "BesideOthers::<PerDay>")]
    pub per_day: SpendLimit,
    /// What a project may use in a month of UTC: `max_cost_per_month`, `max_tokens_per_month`.
    #[serde(flatten, with = "BesideOthers::<PerMonth>")]
    pub per_month: SpendLimit,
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
    /// Whether a person linked to an account of a bridge can approve from there, and not only start
    /// and steer runs.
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
    /// Approved container image registries for ephemeral environments (e.g. `["registry.example"]`).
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

/// A limit of the policy, which its file writes as two keys beside the others.
struct BesideOthers<K>(PhantomData<K>);

/// Which limit of the policy it is.
trait PolicyLimit {
    const KEYS: LimitKeys;
    /// The key of its cost in a policy signed before, in cents.
    const IN_CENTS: Option<&'static str> = None;
}

enum PerRun {}
enum PerDay {}
enum PerMonth {}

impl PolicyLimit for PerRun {
    const KEYS: LimitKeys = LimitKeys::POLICY_RUN;
}

impl PolicyLimit for PerDay {
    const KEYS: LimitKeys = LimitKeys::POLICY_DAY;
    const IN_CENTS: Option<&'static str> = Some("daily_spend_ceiling_cents");
}

impl PolicyLimit for PerMonth {
    const KEYS: LimitKeys = LimitKeys::POLICY_MONTH;
    const IN_CENTS: Option<&'static str> = Some("monthly_spend_ceiling_cents");
}

impl<K: PolicyLimit> BesideOthers<K> {
    fn serialize<S: Serializer>(limit: &SpendLimit, policy: S) -> Result<S::Ok, S::Error> {
        K::KEYS.serialize(limit, policy)
    }

    fn deserialize<'de, D: Deserializer<'de>>(policy: D) -> Result<SpendLimit, D::Error> {
        K::KEYS.deserialize(K::IN_CENTS, policy)
    }
}

impl<K: PolicyLimit> JsonSchema for BesideOthers<K> {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        K::KEYS.cost.into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let mut written = Schema::default();
        let properties = serde_json::json!({
            (K::KEYS.cost): generator.subschema_for::<Option<Usd>>(),
            (K::KEYS.tokens): generator.subschema_for::<Option<u64>>(),
        });
        written.insert("type".to_owned(), "object".into());
        written.insert("properties".to_owned(), properties);
        written
    }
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
            connectors: ConnectorLimits::default(),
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
            per_run: SpendLimit::NONE,
            per_day: SpendLimit::NONE,
            per_month: SpendLimit::NONE,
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
            connectors: self.connectors.clamp_lower(&lower.connectors),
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
            per_run: self.per_run.tighter(lower.per_run),
            per_day: self.per_day.tighter(lower.per_day),
            per_month: self.per_month.tighter(lower.per_month),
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

    /// Whether people see what things cost. An organization that keeps the economics of its
    /// metrics from them keeps every other price too.
    #[must_use]
    pub fn prices(&self) -> Prices {
        let economics = MetricsGroup::Economics.as_str();
        if self.metrics_groups_deny.iter().any(|it| it == economics) {
            Prices::Hidden
        } else {
            Prices::Shown
        }
    }

    /// The same for who may not see prices: without its limits in dollars.
    #[must_use]
    pub fn without_prices(self) -> Self {
        Self {
            per_run: self.per_run.without_prices(),
            per_day: self.per_day.without_prices(),
            per_month: self.per_month.without_prices(),
            ..self
        }
    }

    /// The list that leaves `provider`, which runs `cli`, out of every project: the names, when
    /// its own is not among them, or the entries for models, when none speaks of it. `None` when
    /// some session of it may start. What launches a provider and runs no model asks this alone.
    #[must_use]
    pub fn leaving_out(&self, provider: &str, cli: Option<KnownCli>) -> Option<&[String]> {
        let (names, entries) = (&self.providers_allow, &self.models_allow);
        if !names.is_empty() && !names.iter().any(|name| name == provider) {
            return Some(names);
        }
        let speaks = |text: &String| ModelEntry::read(text).speaks_of(provider, cli);
        (!entries.is_empty() && !entries.iter().any(speaks)).then_some(entries)
    }

    /// Checks whether a session of `provider`, which runs `cli`, may run `model`: the ID of a
    /// version, the name of a family whose newest version nobody knows, or `None` when the
    /// provider decides and does not say which one it runs. That last one is refused under any
    /// limit but `*`, because nothing says it is inside.
    pub fn check_provider_and_model(
        &self,
        provider: &str,
        cli: Option<KnownCli>,
        model: Option<&str>,
    ) -> Result<(), (&'static str, String)> {
        if let Some(allowed) = self.leaving_out(provider, cli) {
            return Err((
                "policy_provider_denied",
                format!(
                    "provider `{provider}` is not allowed by organization policy (allowed: {})",
                    allowed.join(", ")
                ),
            ));
        }
        let model = model.map(str::trim).filter(|model| !says_default(model));
        if self.allows_model(provider, cli, model) {
            return Ok(());
        }
        let Some(model) = model else {
            let name = provider_called(provider, cli);
            return Err((
                "policy_model_pin_required",
                format!("The organization allows only some models and {name} does not say which one its default is. Pick a version."),
            ));
        };
        Err((
            "policy_model_denied",
            format!(
                "model `{model}` is not allowed by organization policy (allowed: {})",
                self.models_allow.join(", ")
            ),
        ))
    }

    /// Whether the organization keeps `model` of `provider`, which runs `cli`, from every
    /// session, so a person cannot pick it.
    #[must_use]
    pub fn refuses(&self, provider: &str, cli: Option<KnownCli>, model: &Model) -> bool {
        self.check_provider_and_model(provider, cli, Some(&model.id))
            .is_err()
    }

    /// The entries of `models_allow` that speak of `provider`, which runs `cli`, without the
    /// provider: what a token for one of its sessions carries. Empty when nothing limits them.
    #[must_use]
    pub fn models_allowed_on(&self, provider: &str, cli: Option<KnownCli>) -> Vec<String> {
        if self.allows_model(provider, cli, None) {
            return Vec::new();
        }
        let entries = self.models_allow.iter().map(|text| ModelEntry::read(text));
        let of_provider = entries.filter(|entry| entry.speaks_of(provider, cli));
        let mut models: Vec<String> = of_provider.map(|entry| entry.model.to_owned()).collect();
        if models.is_empty() {
            models.push(NOTHING.to_owned());
        }
        models
    }

    fn allows_model(&self, provider: &str, cli: Option<KnownCli>, model: Option<&str>) -> bool {
        let allows = |text: &String| {
            let entry = ModelEntry::read(text);
            entry.speaks_of(provider, cli) && entry.names(cli, model)
        };
        self.models_allow.is_empty() || self.models_allow.iter().any(allows)
    }

    /// Returns `true` when `host` matches any exact or wildcard entry in `network_hosts_deny`.
    #[must_use]
    pub fn is_host_denied(&self, host: &str) -> bool {
        self.network_hosts_deny
            .iter()
            .any(|pattern| host_matches_deny_pattern(host, pattern))
    }

    /// Whether `network_hosts_deny` names this machine, by any of its names.
    #[must_use]
    pub fn denies_this_machine(&self) -> bool {
        [LOCALHOST, "127.0.0.1", "::1"]
            .iter()
            .any(|name| self.is_host_denied(name))
    }
}

/// One entry of `models_allow`, taken apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ModelEntry<'a> {
    /// Absent when the entry speaks of every provider.
    provider: Option<&'a str>,
    /// A family, an exact ID or [`ANY_MODEL`].
    model: &'a str,
}

impl<'a> ModelEntry<'a> {
    fn read(text: &'a str) -> Self {
        let (provider, model) = match text.split_once('/') {
            Some((provider, model)) => (Some(provider.trim()), model),
            None => (None, text),
        };
        Self {
            provider,
            model: model.trim(),
        }
    }

    /// The ID of a CLI speaks of who runs it and never of an agent that only has its name.
    fn speaks_of(&self, provider: &str, cli: Option<KnownCli>) -> bool {
        self.provider
            .is_none_or(|name| match KnownCli::from_id(name) {
                Some(named) => cli == Some(named),
                None => name == provider,
            })
    }

    /// Whether `model` of a provider that runs `cli` is one the entry names, however a cloud or a
    /// gateway writes its ID. `None` is a model nobody knows, which only an entry for every one
    /// names.
    fn names(&self, cli: Option<KnownCli>, model: Option<&str>) -> bool {
        let is_named = |id| {
            id == self.model
                || is_written_as(cli, id, self.model)
                || is_of_family(cli, id, self.model)
        };
        self.model == ANY_MODEL || model.is_some_and(is_named)
    }
}

/// Whether `allowed`, the models a token of a session on `cli` carries, holds `model`. An empty
/// list holds every one.
#[must_use]
pub fn token_allows_model(allowed: &[String], cli: Option<KnownCli>, model: &str) -> bool {
    let names = |entry: &String| {
        let whole = ModelEntry {
            provider: None,
            model: entry,
        };
        whole.names(cli, Some(model))
    };
    allowed.is_empty() || allowed.iter().any(names)
}

fn provider_called(provider: &str, cli: Option<KnownCli>) -> String {
    ProviderId::parse(provider).map_or_else(
        |_| provider.to_owned(),
        |provider| provider_name(&provider, cli),
    )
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

/// A policy and the Ed25519 signature of the server that holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SignedPolicyBundle {
    pub policy: OrgPolicy,
    pub issued_at_ms: i64,
    /// When the policy ends. One with no end holds until another replaces it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    pub key_id: String,
    pub signature_hex: String,
    /// Exact canonical JSON envelope that was signed, preserving signature verification across
    /// schema-added defaulted fields on `OrgPolicy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_payload_json: Option<String>,
}

impl SignedPolicyBundle {
    /// Reads a bundle as a store keeps it. One from before the signed text was kept beside it was
    /// signed over the canonical form of this same JSON, with the keys that a policy had then.
    pub fn from_stored(json: &str) -> Result<Self, serde_json::Error> {
        let mut bundle: Self = serde_json::from_str(json)?;
        if bundle.signed_payload_json.is_none() {
            #[derive(Deserialize)]
            struct AsSigned {
                policy: serde_json::Value,
            }
            let AsSigned { policy } = serde_json::from_str(json)?;
            bundle.signed_payload_json = Some(canonical_bundle_payload(
                &policy,
                bundle.issued_at_ms,
                bundle.expires_at_ms,
                &bundle.key_id,
            ));
        }
        Ok(bundle)
    }

    /// Whether `now_ms` is past the end of the policy.
    #[must_use]
    pub fn has_ended(&self, now_ms: i64) -> bool {
        self.expires_at_ms.is_some_and(|end| now_ms >= end)
    }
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

    /// Signs `policy`, which holds from `issued_at_ms` and ends at `expires_at_ms`, if it ends.
    #[must_use]
    pub fn sign_bundle(
        &self,
        policy: OrgPolicy,
        issued_at_ms: i64,
        expires_at_ms: Option<i64>,
    ) -> SignedPolicyBundle {
        let canonical =
            canonical_bundle_payload(&policy, issued_at_ms, expires_at_ms, &self.key_id);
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
    let signed = match &bundle.signed_payload_json {
        Some(signed) => Cow::Borrowed(signed.as_str()),
        None => Cow::Owned(canonical_bundle_payload(
            &bundle.policy,
            bundle.issued_at_ms,
            bundle.expires_at_ms,
            &bundle.key_id,
        )),
    };
    if !verify_ed25519_hex(signed.as_bytes(), &bundle.signature_hex, public_key_bytes)? {
        return Err(PolicyVerifyError::InvalidSignature);
    }
    let parsed: CanonicalPolicyEnvelopeOwned =
        serde_json::from_str(&signed).map_err(|_| PolicyVerifyError::InvalidSignature)?;
    if parsed.domain != POLICY_BUNDLE_DOMAIN
        || parsed.key_id != bundle.key_id
        || parsed.issued_at_ms != bundle.issued_at_ms
        || parsed.expires_at_ms != bundle.expires_at_ms
        || parsed.policy != bundle.policy
    {
        return Err(PolicyVerifyError::InvalidSignature);
    }
    let Some(expires_at_ms) = bundle.expires_at_ms else {
        return Ok(());
    };
    if bundle.issued_at_ms >= expires_at_ms {
        return Err(PolicyVerifyError::InvalidWindow {
            issued_at_ms: bundle.issued_at_ms,
            expires_at_ms,
        });
    }
    if bundle.has_ended(now_ms) {
        return Err(PolicyVerifyError::Expired {
            expires_at_ms,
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
    #[serde(default)]
    expires_at_ms: Option<i64>,
    policy: OrgPolicy,
}

/// The text that the signature of `policy` covers.
fn canonical_bundle_payload(
    policy: &impl Serialize,
    issued_at_ms: i64,
    expires_at_ms: Option<i64>,
    key_id: &str,
) -> String {
    #[derive(Serialize)]
    struct CanonicalPolicyEnvelope<'a, P> {
        domain: &'static str,
        key_id: &'a str,
        issued_at_ms: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        expires_at_ms: Option<i64>,
        policy: &'a P,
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

/// The entries both lists write, word for word, which allow no more than either of them.
fn intersect_allowlist(upper: &[String], lower: &[String]) -> Vec<String> {
    if upper.is_empty() {
        return lower.to_vec();
    }
    if lower.is_empty() {
        return upper.to_vec();
    }
    let lower_set: BTreeSet<&str> = lower.iter().map(String::as_str).collect();
    let mut shared: Vec<String> = upper
        .iter()
        .filter(|item| lower_set.contains(item.as_str()))
        .cloned()
        .collect();
    if shared.is_empty() {
        shared.push(NOTHING.to_owned());
    }
    shared
}

fn union_lists(a: &[String], b: &[String]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for item in a.iter().chain(b.iter()) {
        set.insert(item.clone());
    }
    set.into_iter().collect()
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

    fn dollars(cost: &str) -> SpendLimit {
        SpendLimit {
            cost: Some(Usd::parse(cost).unwrap()),
            tokens: None,
        }
    }

    fn tokens(tokens: u64) -> SpendLimit {
        SpendLimit {
            cost: None,
            tokens: Some(tokens),
        }
    }

    /// The keys of a limit sit beside the others in the file and in its schema, and a limit that
    /// is not set writes none.
    #[test]
    fn a_policy_writes_each_limit_as_two_of_its_own_keys() {
        let policy = OrgPolicy {
            no_self_approval: true,
            per_run: SpendLimit {
                tokens: Some(40_000_000),
                ..dollars("$25")
            },
            per_month: dollars("$900.50"),
            ..OrgPolicy::default()
        };
        let written = serde_json::to_value(&policy).unwrap();
        assert_eq!(written["no_self_approval"], true);
        assert_eq!(written["max_cost_per_run"], "25");
        assert_eq!(written["max_tokens_per_run"], 40_000_000);
        assert_eq!(written["max_cost_per_month"], "900.5");
        for absent in ["max_cost_per_day", "max_tokens_per_month", "per_run"] {
            assert!(written.get(absent).is_none(), "{absent}");
        }
        assert_eq!(
            serde_json::from_value::<OrgPolicy>(written).unwrap(),
            policy
        );

        let schema = schemars::schema_for!(OrgPolicy);
        let schema = schema.as_value();
        for period in ["run", "day", "month"] {
            for measure in ["cost", "tokens"] {
                let key = format!("max_{measure}_per_{period}");
                assert!(schema["properties"].get(&key).is_some(), "{key}: {schema}");
            }
        }
        assert!(schema["properties"].get("no_self_approval").is_some());
    }

    #[test]
    fn ceilings_never_grow_when_clamping_lower_layer() {
        let org = OrgPolicy {
            providers_allow: vec!["claude".into(), "codex".into()],
            models_allow: vec!["claude-sonnet-4-6".into(), "gpt-5.3-codex".into()],
            network_ceiling: NetworkCeiling::Allowlist,
            network_hosts_deny: vec!["evil.invalid".into()],
            execution: ExecutionMode::RemoteOnly,
            no_self_approval: true,
            per_run: tokens(100_000),
            per_day: dollars("$50"),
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
            per_run: SpendLimit {
                tokens: Some(999_999),
                ..dollars("$25")
            },
            per_day: dollars("$500"),
            per_month: dollars("$900"),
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
        assert_eq!(
            clamped.per_run,
            SpendLimit {
                tokens: Some(100_000),
                ..dollars("$25")
            }
        );
        assert_eq!(clamped.per_day, dollars("$50"));
        assert_eq!(clamped.per_month, dollars("$900"));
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
        let bundle = kp.sign_bundle(policy, 1_000, Some(2_000));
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
        let retained_bundle = kp.sign_bundle(flipped.policy.clone(), 1_000, Some(2_000));
        assert!(verify_policy_bundle(&retained_bundle, &pk, 1_500).is_ok());

        // Lower layer cannot weaken `immutable_run_retention: true`.
        let clamped = retained_bundle.policy.clamp_lower(&OrgPolicy::default());
        assert!(clamped.immutable_run_retention);
    }

    /// The signature covers the end, so taking it out of the stored policy does not extend it.
    #[test]
    fn a_policy_holds_past_its_end_only_when_it_was_signed_with_none() {
        let kp = PolicyKeyPair::from_seed("org-k1", [7u8; 32]);
        let verified = |bundle: &SignedPolicyBundle| {
            let stored = serde_json::to_string(bundle).unwrap();
            let read = SignedPolicyBundle::from_stored(&stored).unwrap();
            verify_policy_bundle(&read, &kp.public_key_bytes(), i64::MAX)
        };
        let lasting = kp.sign_bundle(OrgPolicy::default(), 1_000, None);
        assert_eq!(verified(&lasting), Ok(()));

        let mut ended = kp.sign_bundle(OrgPolicy::default(), 1_000, Some(2_000));
        ended.expires_at_ms = None;
        assert_eq!(verified(&ended), Err(PolicyVerifyError::InvalidSignature));
    }

    #[test]
    fn signed_policy_bundle_survives_schema_evolution_and_rejects_raw_tampering() {
        let kp = PolicyKeyPair::from_seed("org-k1", [9u8; 32]);
        let pk = kp.public_key_bytes();
        let policy = OrgPolicy {
            models_allow: vec!["claude-sonnet-4-6".into()],
            ..OrgPolicy::default()
        };

        // 1. Bundles stored without the text that was signed, with the keys of their day.
        let of_its_day = |key: &str, value: serde_json::Value| {
            let mut policy = serde_json::to_value(&policy).unwrap();
            policy[key] = value;
            policy
        };
        for (policy, per_day) in [
            (serde_json::to_value(&policy).unwrap(), None),
            (
                of_its_day("learning_writable_allow", serde_json::json!([])),
                None,
            ),
            (
                of_its_day("max_tokens_per_run", serde_json::Value::Null),
                None,
            ),
            (
                of_its_day("daily_spend_ceiling_cents", serde_json::json!(5_000)),
                Some(Usd::from_micros(50_000_000)),
            ),
        ] {
            let signed = serde_json_canonicalizer::to_vec(&serde_json::json!({
                "domain": POLICY_BUNDLE_DOMAIN,
                "key_id": "org-k1",
                "issued_at_ms": 1_000,
                "expires_at_ms": 5_000,
                "policy": policy,
            }))
            .unwrap();
            let mut stored = serde_json::json!({
                "policy": policy,
                "issued_at_ms": 1_000,
                "expires_at_ms": 5_000,
                "key_id": "org-k1",
                "signature_hex": kp.sign_hex(&signed),
            });
            let read = |stored: &serde_json::Value| {
                SignedPolicyBundle::from_stored(&stored.to_string()).unwrap()
            };
            let bundle = read(&stored);
            assert!(
                verify_policy_bundle(&bundle, &pk, 2_000).is_ok(),
                "{stored}"
            );
            assert_eq!(bundle.policy.models_allow, ["claude-sonnet-4-6"]);
            assert_eq!(bundle.policy.per_day.cost, per_day);

            stored["policy"]["no_self_approval"] = serde_json::json!(true);
            assert_eq!(
                verify_policy_bundle(&read(&stored), &pk, 2_000),
                Err(PolicyVerifyError::InvalidSignature)
            );
        }

        // 2. Bundle carrying `signed_payload_json` omitting additional #[serde(default)] fields verifies,
        //    while tampered outer fields or malformed `signed_payload_json` fail with `InvalidSignature`.
        //    An empty key that a policy does not have is one of what was signed, and sets nothing.
        let mut minimal_policy_obj = serde_json::json!({
            "models_allow": ["claude-sonnet-4-6"],
            "daily_spend_ceiling_cents": null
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
            expires_at_ms: Some(5_000),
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

    fn allowing(models: &[&str]) -> OrgPolicy {
        OrgPolicy {
            models_allow: models.iter().map(ToString::to_string).collect(),
            ..OrgPolicy::default()
        }
    }

    const CLAUDE: Option<KnownCli> = Some(KnownCli::Claude);
    const CODEX: Option<KnownCli> = Some(KnownCli::Codex);
    const ANTIGRAVITY: Option<KnownCli> = Some(KnownCli::Antigravity);

    #[test]
    fn an_entry_names_a_family_an_id_or_everything_of_a_provider() {
        let opus = Some("claude-opus-5-6");
        let dated_haiku = "claude-haiku-4-5-20251001";
        let haiku_in_a_cloud = Some("us.anthropic.claude-haiku-4-5-20251001-v1:0");
        for (entry, provider, cli, model, allowed) in [
            ("claude-opus-5-6", "claude", CLAUDE, opus, true),
            ("claude-opus-5-5", "claude", CLAUDE, opus, false),
            ("opus", "claude", CLAUDE, opus, true),
            ("opus", "claude", CLAUDE, Some("opus"), true),
            ("claude-opus-5-6", "claude", CLAUDE, Some("opus"), false),
            ("sonnet", "claude", CLAUDE, opus, false),
            ("claude/opus", "claude", CLAUDE, opus, true),
            ("claude/opus", "team", CLAUDE, opus, true),
            ("team/opus", "team", CLAUDE, opus, true),
            ("team/opus", "claude", CLAUDE, opus, false),
            ("claude/opus", "antigravity", ANTIGRAVITY, opus, false),
            ("claude-opus", "antigravity", ANTIGRAVITY, opus, true),
            ("claude/*", "claude", CLAUDE, opus, true),
            ("claude/*", "claude", CLAUDE, None, true),
            ("*", "antigravity", ANTIGRAVITY, None, true),
            ("claude/*", "antigravity", ANTIGRAVITY, None, false),
            ("opus", "claude", CLAUDE, None, false),
            ("lab/one", "lab", None, Some("one"), true),
            ("lab/one", "agent", None, Some("lab/one"), false),
            ("agent/lab/one", "agent", None, Some("lab/one"), true),
            ("claude/opus", "codex", CODEX, Some("claude/opus"), false),
            ("claude/*", "codex", CODEX, Some("claude/*"), false),
            ("claude/*", "claude", CODEX, Some("gpt-6.3-astra"), false),
            ("claude/*", "claude", None, Some("opus"), false),
            ("haiku", "claude", CLAUDE, haiku_in_a_cloud, true),
            ("opus", "claude", CLAUDE, haiku_in_a_cloud, false),
            (dated_haiku, "claude", CLAUDE, haiku_in_a_cloud, true),
            (
                "opus",
                "claude",
                CLAUDE,
                Some("anthropic/claude-opus-5-6"),
                true,
            ),
            (
                "claude-opus-5-6",
                "claude",
                CLAUDE,
                Some("claude-opus-5-6@20260115"),
                true,
            ),
            (
                "claude-opus-5-5",
                "claude",
                CLAUDE,
                Some("anthropic/claude-opus-5-6"),
                false,
            ),
            (
                "codex/gpt-6.3-astra",
                "codex",
                CODEX,
                Some("openai/gpt-6.3-astra"),
                true,
            ),
        ] {
            let checked = allowing(&[entry]).check_provider_and_model(provider, cli, model);
            assert_eq!(checked.is_ok(), allowed, "{entry} for {provider} {model:?}");
        }
    }

    #[test]
    fn a_default_nobody_knows_is_refused_with_what_to_do() {
        let (rule, message) = allowing(&["opus"])
            .check_provider_and_model("antigravity", ANTIGRAVITY, Some("auto"))
            .unwrap_err();
        assert_eq!(rule, "policy_model_pin_required");
        assert_eq!(message, "The organization allows only some models and Antigravity does not say which one its default is. Pick a version.");
        let (rule, message) = allowing(&["opus", "gpt-6.3-astra"])
            .check_provider_and_model("claude", CLAUDE, Some("claude-haiku-5-5"))
            .unwrap_err();
        assert_eq!(rule, "policy_model_denied");
        assert!(message.contains("`claude-haiku-5-5`") && message.contains("opus, gpt-6.3-astra"));
        let open = OrgPolicy::default();
        assert!(open
            .check_provider_and_model("claude", CLAUDE, None)
            .is_ok());
    }

    #[test]
    fn two_layers_keep_the_entries_both_write_and_allow_nothing_when_they_share_none() {
        let met = |upper: &[&str], lower: &[&str]| allowing(upper).clamp_lower(&allowing(lower));
        for (upper, lower, kept) in [
            (
                &["opus", "codex/*"][..],
                &["codex/*", "haiku"][..],
                "codex/*",
            ),
            (&["opus"], &[], "opus"),
            (&[], &["opus"], "opus"),
            (&["opus"], &["haiku"], NOTHING),
        ] {
            assert_eq!(
                met(upper, lower).models_allow,
                [kept],
                "{upper:?} and {lower:?}"
            );
        }
        let nothing = met(&["opus"], &["haiku"]);
        for model in [None, Some("opus"), Some("haiku"), Some("claude-opus-5-6")] {
            assert!(nothing
                .check_provider_and_model("claude", CLAUDE, model)
                .is_err());
        }
        let below = nothing.clamp_lower(&allowing(&["opus"]));
        assert_eq!(below.models_allow, [NOTHING]);

        let only = |provider: &str| OrgPolicy {
            providers_allow: vec![provider.into()],
            ..OrgPolicy::default()
        };
        let neither = only("claude").clamp_lower(&only("codex"));
        assert!(neither.leaving_out("claude", CLAUDE).is_some());
        assert!(neither.leaving_out("codex", CODEX).is_some());
    }

    #[test]
    fn a_provider_is_left_out_by_the_names_or_when_no_entry_speaks_of_it() {
        let policy = |names: &[&str], models: &[&str]| OrgPolicy {
            providers_allow: names.iter().map(ToString::to_string).collect(),
            ..allowing(models)
        };
        for (names, models, provider, cli, allowed) in [
            (&[][..], &[][..], "codex", CODEX, None),
            (&["claude"], &[], "codex", CODEX, Some("claude")),
            (&["claude"], &[], "team", CLAUDE, Some("claude")),
            (&[], &["claude/opus"], "codex", CODEX, Some("claude/opus")),
            (&[], &["claude/opus"], "team", CLAUDE, None),
            (&[], &["opus"], "codex", CODEX, None),
            (&["codex"], &["claude/*"], "codex", CODEX, Some("claude/*")),
        ] {
            let policy = policy(names, models);
            let left_out = policy.leaving_out(provider, cli);
            let words = left_out.map(|allowed| allowed.join(", "));
            assert_eq!(words.as_deref(), allowed, "{names:?} {models:?} {provider}");
            if let Some(allowed) = allowed {
                let (rule, message) = policy
                    .check_provider_and_model(provider, cli, None)
                    .unwrap_err();
                assert_eq!(rule, "policy_provider_denied");
                assert!(
                    message.contains(&format!("(allowed: {allowed})")),
                    "{message}"
                );
            }
        }
    }

    #[test]
    fn a_token_carries_the_models_of_its_provider_alone() {
        let policy = allowing(&["claude/opus", "sonnet", "codex/*"]);
        assert_eq!(policy.models_allowed_on("team", CLAUDE), ["opus", "sonnet"]);
        assert!(policy.models_allowed_on("codex", CODEX).is_empty());
        let only_codex = allowing(&["codex/gpt-astra"]);
        let none = only_codex.models_allowed_on("claude", CLAUDE);
        assert!(!token_allows_model(&none, CLAUDE, "claude-opus-5-6"));

        let carried = policy.models_allowed_on("claude", CLAUDE);
        assert!(token_allows_model(&carried, CLAUDE, "claude-opus-5-6"));
        assert!(!token_allows_model(&carried, CLAUDE, "claude-haiku-5-5"));
        assert!(token_allows_model(&[], CLAUDE, "claude-haiku-5-5"));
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
    fn connector_limits_only_change_the_signed_policy_when_set_and_only_tighten() {
        assert!(serde_json::to_value(OrgPolicy::default())
            .unwrap()
            .get("connectors")
            .is_none());
        let parent = OrgPolicy {
            connectors: ConnectorLimits {
                providers_allow: vec!["first".into()],
                stores_allow: vec!["shared".into(), "private".into()],
                require_approval: true,
                max_credential_age_days: Some(7),
                ..ConnectorLimits::default()
            },
            ..OrgPolicy::default()
        };
        let encoded = serde_json::to_vec(&parent).unwrap();
        assert_eq!(
            serde_json::from_slice::<OrgPolicy>(&encoded).unwrap(),
            parent
        );
        let child = OrgPolicy {
            connectors: ConnectorLimits {
                providers_allow: vec!["second".into()],
                stores_allow: vec!["private".into()],
                forbid_all_projects: true,
                max_credential_age_days: Some(30),
                ..ConnectorLimits::default()
            },
            ..OrgPolicy::default()
        };
        let effective = parent.clamp_lower(&child).connectors;
        assert!(!effective.providers_allow.is_empty());
        assert!(effective
            .providers_allow
            .iter()
            .all(|id| id != "first" && id != "second"));
        assert_eq!(effective.stores_allow, ["private"]);
        assert!(effective.require_approval && effective.forbid_all_projects);
        assert_eq!(effective.max_credential_age_days, Some(7));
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
        let existing_bundle = kp.sign_bundle(OrgPolicy::default(), 1_000, Some(9_000));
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

        let restricted_bundle = kp.sign_bundle(org_forbid, 1_000, Some(9_000));
        assert!(restricted_bundle
            .signed_payload_json
            .as_deref()
            .unwrap_or("")
            .contains("\"allow_personal_private_gateways\":false"));
        assert!(verify_policy_bundle(&restricted_bundle, &pk, 2_000).is_ok());
    }
}
