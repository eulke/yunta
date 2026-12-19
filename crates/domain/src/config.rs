//! Layered Yunta configuration model, parsing, and ceiling-preserving resolution.
//!
//! Layers merge from most general to nearest: machine -> organization -> person ->
//! project -> run flags. Ceilings (`limits`, `network`, `permissions`, allowed
//! providers/models) only shrink on the way down, and `ask` only rises.
//!
//! Provider profiles resolve before built-in aliases. The provider catalog
//! supplies the same CLI facts to offline checks and execution.

pub use yunta_provider_catalog::KnownCli;

#[cfg(feature = "full")]
use std::collections::VecDeque;
use std::collections::{BTreeMap, BTreeSet};
#[cfg(feature = "full")]
use std::net::IpAddr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::environment::{
    EnvResetStrategy, EnvServiceReadiness, EnvServiceResources, EnvServiceSpec, EnvironmentSpec,
    DEFAULT_ENV_MAX_TTL_SECS, DEFAULT_SERVICE_READINESS_TIMEOUT_SECS,
};
use crate::id::{
    ByteSize, CommandName, DurationSpec, EnvName, GatewayId, McpServerName, ProviderId, RunnerName,
    SecretName, SkillName, SourceId,
};
use crate::ingestion::{
    IngestionRouteMatch, IngestionRouteRule, WorkItemPriority, WorkItemSource, MAX_ADOPTION_LEVEL,
};
use crate::merge_queue::{
    MergeQueueConfig, MergeQueueMode, StaleApprovalPolicy, DEFAULT_MERGE_QUEUE_MAX_REPAIRS,
};
use crate::yaml::{parse_yaml, reject_unknown_keys, SourceSpan, YamlError, YamlNode, YamlValue};

/// Default cost-weighted token ceiling per run.
pub const DEFAULT_WEIGHTED_TOKENS_PER_RUN: u64 = 2_000_000;
/// Default cost-weighted token ceiling per session.
pub const DEFAULT_WEIGHTED_TOKENS_PER_SESSION: u64 = 600_000;
/// Default inline tool/judgment output cap (8 KiB).
pub const DEFAULT_TOOL_OUTPUT_INLINE_BYTES: u64 = 8 * 1024;
/// Allow a clean build plus tests on a small runner, with a finite deadline per check.
pub const DEFAULT_JUDGMENT_TIMEOUT_SECS: u64 = 600;
/// Default session idle timeout in seconds (10 minutes).
pub const DEFAULT_SESSION_IDLE_SECS: u64 = 600;
/// Default parallel sessions ceiling.
pub const DEFAULT_PARALLEL_SESSIONS: u32 = 3;
/// Default active running runs ceiling (`waiting` runs are exempt).
pub const DEFAULT_PARALLEL_RUNS: u32 = 4;
/// Default concurrent ephemeral environments ceiling.
pub const DEFAULT_PARALLEL_ENVIRONMENTS: u32 = 2;
/// Default concurrent runs per repository ceiling.
pub const DEFAULT_MAX_CONCURRENT_RUNS_PER_REPO: u32 = 2;
/// Default automatic contest return rounds before opening a person decision.
pub const DEFAULT_CONTEST_ROUNDS: u32 = 2;
/// Default total node visit cap per run.
pub const DEFAULT_VISITS_CAP: u32 = 100;
/// Default nested `call` workflow depth ceiling.
pub const DEFAULT_CALL_DEPTH: u32 = 4;
/// Default inline context threshold in bytes.
pub const DEFAULT_INLINE_CONTEXT_BYTES: u64 = 32_000;
/// Default maximum stored object size (4 MiB).
pub const DEFAULT_OBJECT_SIZE_BYTES: u64 = 4 * 1024 * 1024;
/// Default maximum ingestion artifact size (16 MiB).
pub const DEFAULT_ARTIFACT_SIZE_BYTES: u64 = 16 * 1024 * 1024;
/// Default maximum portable checkpoint size (32 MiB).
pub const DEFAULT_CHECKPOINT_SIZE_BYTES: u64 = 32 * 1024 * 1024;
/// Default maximum knowledge tool calls per session.
pub const DEFAULT_KNOWLEDGE_CALLS_PER_SESSION: u32 = 20;
/// Default scope request file ceiling under `rules` mode.
pub const DEFAULT_SCOPE_REQUEST_MAX_FILES: u32 = 5;
/// Default forge polling interval in seconds for `external` gates.
pub const DEFAULT_FORGE_POLL_SECS: u64 = 60;
/// Default hook step timeout in seconds.
pub const DEFAULT_HOOK_TIMEOUT_SECS: u64 = 60;
/// Default weighted tokens corresponding to one USD cent when `pricing:` is not configured.
pub const DEFAULT_WEIGHTED_TOKENS_PER_CENT: u64 = 1_000;
/// Scale factor for per-model `pricing.models` rates (USD cents per one million weighted tokens).
pub const PRICING_MODEL_TOKEN_SCALE: u64 = 1_000_000;

/// Token-to-currency pricing configuration for organization spend ceiling accounting.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct PricingConfig {
    /// Weighted tokens corresponding to one USD cent when no per-model rate matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weighted_tokens_per_cent: Option<u64>,
    /// Optional per-model USD cents per one million weighted tokens.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, u64>,
}

impl PricingConfig {
    /// Returns `true` when no custom pricing override is configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.weighted_tokens_per_cent.is_none() && self.models.is_empty()
    }

    /// Estimates spend in USD cents for `weighted_tokens` using any matching per-model rate
    /// first, then `weighted_tokens_per_cent`, falling back to [`DEFAULT_WEIGHTED_TOKENS_PER_CENT`].
    #[must_use]
    pub fn estimate_spend_cents(&self, weighted_tokens: u64, model: Option<&str>) -> u64 {
        if weighted_tokens == 0 {
            return 0;
        }
        if let Some(m) = model {
            let model_rate = self.models.get(m).copied().or_else(|| {
                self.models
                    .iter()
                    .filter(|(k, _)| !k.is_empty() && m.starts_with(k.as_str()))
                    .max_by_key(|(k, _)| k.len())
                    .map(|(_, v)| *v)
            });
            if let Some(cents_per_million) = model_rate {
                if cents_per_million == 0 {
                    return 0;
                }
                let scale = u128::from(PRICING_MODEL_TOKEN_SCALE);
                let num = u128::from(weighted_tokens)
                    .saturating_mul(u128::from(cents_per_million))
                    .saturating_add(scale - 1);
                let cents = num / scale;
                return u64::try_from(cents).unwrap_or(u64::MAX).max(1);
            }
        }
        let rate = self
            .weighted_tokens_per_cent
            .filter(|&v| v > 0)
            .unwrap_or(DEFAULT_WEIGHTED_TOKENS_PER_CENT);
        weighted_tokens.div_ceil(rate).max(1)
    }
}

/// Configuration layer precedence from most general to nearest.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ConfigScope {
    Machine,
    Organization,
    Person,
    Project,
    RunFlags,
}

/// Gate asking dial (`when_needed` < `always`). Only rises across layers.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AskPolicy {
    #[default]
    WhenNeeded,
    Always,
}

/// Session configuration loading policy (`run` keeps personal CLI config out).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LoadsPolicy {
    #[default]
    Run,
    Person,
}

/// Home read confinement mode ordered from loosest (`Open`) to strictest (`Allowlist`).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum ReadMode {
    Open,
    #[default]
    PrivateHome,
    Allowlist,
}

/// Scope request handling mode ordered from loosest (`Rules`) to strictest (`Deny`).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ScopeRequestMode {
    Rules,
    #[default]
    Ask,
    Deny,
}

/// Configured project command specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommandSpec {
    pub cmd: String,
    #[serde(default)]
    pub network: Vec<String>,
    #[serde(default)]
    pub secrets: Vec<SecretName>,
    #[serde(default)]
    pub repeatable: bool,
    #[serde(default)]
    pub flake_sensitive: bool,
    #[serde(default)]
    pub report: CommandReportFormat,
    #[serde(default)]
    pub environment: Option<EnvName>,
}

/// Optional structured test report format written to `$YUNTA_REPORT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CommandReportFormat {
    #[default]
    None,
    JunitXml,
}

/// Network access class permitted for a configured provider gateway.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GatewayAccess {
    /// Public internet host; refuses RFC1918, loopback, link-local, and `.local` endpoints.
    #[default]
    Public,
    /// Private RFC1918, ULA, internal DNS, or canonical loopback (`localhost`, `127.0.0.1`, `::1`).
    Private,
}

/// Endpoint URL source for a configured provider gateway (literal or host-resolved).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GatewayUrl {
    /// Static `http://` or `https://` endpoint URL.
    Literal(String),
    /// Host environment variable holding the endpoint URL.
    Env(String),
    /// Host file path whose contents hold the endpoint URL.
    File(String),
    /// Host command argv whose stdout prints the endpoint URL.
    Exec(Vec<String>),
}

/// Optional host-resolved authentication token injected for a provider gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GatewayAuthConfig {
    /// Secret name declared in `secrets:` (resolved strictly on the host outside the sandbox).
    pub secret: SecretName,
    /// Target environment variable receiving the secret inside the provider process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// When `true` (default), strips host Keychain and CLI credential files (`.claude/.credentials.json`,
    /// `.claude.json`, `.claude/backups`, `.codex/auth.json`) so personal logins cannot leak.
    #[serde(default = "default_true")]
    pub strip_keychain: bool,
}

/// Top-level entry in `gateways:` routing provider sessions through an enterprise or local gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GatewayConfig {
    /// Gateway endpoint URL (literal string or host-resolved `{ env | file | exec }` source).
    pub url: GatewayUrl,
    /// Network reach class (`public` default, or `private` for RFC1918 / loopback gateways).
    #[serde(default)]
    pub access: GatewayAccess,
    /// Optional host PEM root CA bundle copied into the session directory and exposed via TLS env vars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_bundle: Option<String>,
    /// When `false` (default), suppresses built-in vendor API hosts not explicitly listed on the provider.
    #[serde(default)]
    pub direct_egress: bool,
    /// Optional environment variable name receiving the resolved gateway base URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url_env: Option<String>,
    /// Optional host-resolved gateway authentication token configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<GatewayAuthConfig>,
    /// Internal provenance recorded by `parse_config` / `resolve_layers` (rejected in YAML).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_scope: Option<ConfigScope>,
}

/// Reference binding a configured provider to a named gateway in `gateways:`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderGatewayRef {
    /// Gateway identifier defined in top-level `gateways:`.
    pub id: GatewayId,
    /// Optional leading-`/` URL path prefix joined onto the gateway URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Resolved highest-rank trusted gateway binding for a built-in [`KnownCli`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CliGatewayResolution {
    /// Exactly one gateway-bound profile governs bare references and lower-rank aliases for this CLI.
    Unique {
        provider: ProviderId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_scope: Option<ConfigScope>,
    },
    /// Multiple non-equivalent gateway-bound profiles share this CLI at the highest trusted tier;
    /// runners must select an explicit profile id.
    Ambiguous {
        profiles: Vec<ProviderId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_scope: Option<ConfigScope>,
    },
}

/// Layer-merge gateway trust violation recorded by [`resolve_layers`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigGatewayViolation {
    pub rule: String,
    pub provider: ProviderId,
    pub message: String,
    /// `true` for untrusted `project` bypass attempts (always fails); `false` for lower trusted
    /// alias drops under an `Ambiguous` binding (fails only when referenced or in `config.check`).
    #[serde(default)]
    pub project_scoped: bool,
}

/// Pure domain error returned by [`Config::resolve_provider_config`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProviderLookupError {
    #[error("unknown provider `{0}`; configure it under `providers:` or use a built-in CLI")]
    UnknownProvider(String),
    #[error(
        "bare provider `{cli}` is ambiguous across gateway-bound profiles ({}); name an explicit profile instead",
        .profiles.join(", ")
    )]
    AmbiguousCliGateway { cli: String, profiles: Vec<String> },
}

/// Validated, normalized gateway URL components produced by [`parse_and_validate_gateway_url`].
#[cfg(feature = "full")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedGatewayUrl {
    pub scheme: String,
    /// Normalized host (unbracketed, ASCII lowercase, trailing DNS dot stripped).
    pub host: String,
    pub port: u16,
    pub path: String,
    /// `<scheme>://<host-or-bracketed-ipv6>:<port>`.
    pub origin: String,
    /// Full normalized URL without query or fragment.
    pub base_url: String,
    /// `true` only for canonical loopback endpoints (`localhost`, `127.0.0.1`, `::1`).
    pub is_loopback: bool,
    pub ip: Option<IpAddr>,
}

/// Validation failure returned by [`validate_effective_config_gateways`].
#[cfg(feature = "full")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigGatewayIssue {
    pub rule: &'static str,
    pub message: String,
    pub fix: Option<String>,
    /// Provider identifier associated with the issue, when known.
    pub provider: Option<String>,
    /// Gateway identifier associated with the issue, when known.
    pub gateway: Option<String>,
}

/// A named ACP command takes precedence even if its name matches a built-in.
fn resolve_cli(provider: &str, configured: Option<&ProviderConfig>) -> Option<KnownCli> {
    configured.map_or_else(|| KnownCli::lookup(provider), |p| p.cli)
}

/// Provider entry in `providers:` (either a known CLI or an arbitrary ACP agent command).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderConfig {
    #[serde(default)]
    pub cli: Option<KnownCli>,
    #[serde(default)]
    pub acp: Vec<String>,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub hosts: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub secrets: Vec<SecretName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<ProviderGatewayRef>,
    /// Internal provenance recorded by `parse_config` / `resolve_layers` (rejected in YAML).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_scope: Option<ConfigScope>,
}

impl ProviderConfig {
    /// Configured command takes precedence over the ACP command.
    pub fn launch_command(&self) -> &[String] {
        if self.command.is_empty() {
            &self.acp
        } else {
            &self.command
        }
    }
}

/// Validate the effort against the effective binding, preserving custom ACP values.
pub fn validate_runner_effort(
    provider: &str,
    configured: Option<&ProviderConfig>,
    raw_effort: &str,
) -> Result<String, (String, String)> {
    let trimmed = raw_effort.trim();
    if trimmed.is_empty() {
        return Err((
            "runner `effort` cannot be empty".to_string(),
            "omit `effort` or set a valid reasoning effort level".to_string(),
        ));
    }
    if let Some(cli) = resolve_cli(provider, configured) {
        let allowed = cli.profile().efforts;
        let normalized = trimmed.to_ascii_lowercase();
        if allowed.contains(&normalized.as_str())
            || (normalized == "adaptive" && allowed.contains(&"medium"))
        {
            Ok(normalized)
        } else {
            let options = allowed.join(", ");
            Err((
                format!(
                    "unsupported effort `{trimmed}` for provider `{provider}` (valid options: {options})"
                ),
                format!("set `effort` to one of: {options}"),
            ))
        }
    } else {
        Ok(trimmed.to_string())
    }
}

/// A runner's requested selection, independent of the model reported by a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ModelSelection {
    Auto,
    FamilyAlias {
        model: String,
    },
    ExplicitPin {
        model: String,
        /// Exact starter value match. A match alone cannot establish the user's intent.
        #[serde(default)]
        starter_inherited_pin: bool,
    },
}

impl RunnerConfig {
    /// Resolve named provider profiles before interpreting provider-specific aliases.
    pub fn known_cli(&self, config: &Config) -> Option<KnownCli> {
        let configured = config
            .resolve_provider_config(&self.provider)
            .ok()
            .flatten()
            .map(|(_, cfg)| cfg)
            .or_else(|| config.providers.get(&self.provider));
        resolve_cli(self.provider.as_str(), configured)
    }

    pub fn model_selection(&self, config: &Config) -> ModelSelection {
        match self.model.as_deref() {
            None => ModelSelection::Auto,
            Some(model) if model.eq_ignore_ascii_case("auto") => ModelSelection::Auto,
            Some(model)
                if self
                    .known_cli(config)
                    .is_some_and(|cli| cli.profile().families().contains(&model)) =>
            {
                ModelSelection::FamilyAlias {
                    model: model.into(),
                }
            }
            Some(model) => ModelSelection::ExplicitPin {
                model: model.into(),
                starter_inherited_pin: crate::edit::starter_inherited_pin(model),
            },
        }
    }
}

/// Named runner mapping to a provider, optional model pin (`None` means provider automatic default),
/// optional reasoning effort, and fallback chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunnerConfig {
    pub provider: ProviderId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub fallback: Vec<RunnerName>,
}

/// MCP server definition in `mcp:`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpServerConfig {
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub hosts: Vec<String>,
    #[serde(default)]
    pub secrets: Vec<SecretName>,
}

/// Secret value source resolved only outside the box.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SecretSource {
    Env(String),
    File(String),
    Exec(Vec<String>),
}

/// Hook failure behavior for `before` and `after` hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HookFailPolicy {
    #[default]
    Stop,
    Continue,
}

/// One hook command step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HookStep {
    pub run: CommandName,
    #[serde(default)]
    pub if_fails: HookFailPolicy,
    #[serde(default = "default_hook_timeout")]
    pub timeout: DurationSpec,
}

fn default_hook_timeout() -> DurationSpec {
    DurationSpec(DEFAULT_HOOK_TIMEOUT_SECS)
}

/// Configured hooks across the five lifecycle moments.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct HooksConfig {
    #[serde(default)]
    pub before: Vec<HookStep>,
    #[serde(default)]
    pub after: Vec<HookStep>,
    #[serde(default)]
    pub failed: Vec<HookStep>,
    #[serde(default)]
    pub finished: Vec<HookStep>,
    #[serde(default)]
    pub attention: Vec<HookStep>,
}

/// Resource and execution ceilings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LimitsConfig {
    pub weighted_tokens_per_run: u64,
    /// Weighted tokens unavailable to task workers, for downstream agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub downstream_tokens: Option<u64>,
    /// Require enforceable weighted limits before calling a provider.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strict_token_budget: bool,
    pub weighted_tokens_per_session: u64,
    pub tool_output_inline: ByteSize,
    pub session_idle: DurationSpec,
    /// Per invocation, including proof against the base, live checks and delivery.
    // Receipts hash serialized events. Replaying a configuration without this
    // field must preserve its exact wire representation.
    #[serde(
        default = "default_judgment_timeout",
        skip_serializing_if = "is_default_judgment_timeout"
    )]
    pub judgment_timeout: DurationSpec,
    #[serde(default)]
    pub session_wall: Option<DurationSpec>,
    #[serde(default)]
    pub session_memory: Option<ByteSize>,
    #[serde(default)]
    pub session_processes: Option<u32>,
    pub parallel_sessions: u32,
    pub parallel_runs: u32,
    pub parallel_environments: u32,
    pub max_concurrent_runs_per_repo: u32,
    pub contest_rounds: u32,
    pub visits: u32,
    pub call_depth: u32,
    pub inline_context: ByteSize,
    pub object_size: ByteSize,
    pub artifact_size: ByteSize,
    pub checkpoint_size: ByteSize,
    pub knowledge_calls_per_session: u32,
    #[serde(default)]
    pub disk: Option<ByteSize>,
}

fn default_judgment_timeout() -> DurationSpec {
    DurationSpec(DEFAULT_JUDGMENT_TIMEOUT_SECS)
}

fn is_default_judgment_timeout(value: &DurationSpec) -> bool {
    *value == default_judgment_timeout()
}

impl LimitsConfig {
    /// Budget for a single confined criterion or guard.
    #[must_use]
    pub fn judgment_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.judgment_timeout.0)
    }
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            weighted_tokens_per_run: DEFAULT_WEIGHTED_TOKENS_PER_RUN,
            downstream_tokens: None,
            strict_token_budget: false,
            weighted_tokens_per_session: DEFAULT_WEIGHTED_TOKENS_PER_SESSION,
            tool_output_inline: ByteSize(DEFAULT_TOOL_OUTPUT_INLINE_BYTES),
            session_idle: DurationSpec(DEFAULT_SESSION_IDLE_SECS),
            judgment_timeout: default_judgment_timeout(),
            session_wall: None,
            session_memory: None,
            session_processes: None,
            parallel_sessions: DEFAULT_PARALLEL_SESSIONS,
            parallel_runs: DEFAULT_PARALLEL_RUNS,
            parallel_environments: DEFAULT_PARALLEL_ENVIRONMENTS,
            max_concurrent_runs_per_repo: DEFAULT_MAX_CONCURRENT_RUNS_PER_REPO,
            contest_rounds: DEFAULT_CONTEST_ROUNDS,
            visits: DEFAULT_VISITS_CAP,
            call_depth: DEFAULT_CALL_DEPTH,
            inline_context: ByteSize(DEFAULT_INLINE_CONTEXT_BYTES),
            object_size: ByteSize(DEFAULT_OBJECT_SIZE_BYTES),
            artifact_size: ByteSize(DEFAULT_ARTIFACT_SIZE_BYTES),
            checkpoint_size: ByteSize(DEFAULT_CHECKPOINT_SIZE_BYTES),
            knowledge_calls_per_session: DEFAULT_KNOWLEDGE_CALLS_PER_SESSION,
            disk: None,
        }
    }
}

/// Permissions and read-mode policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PermissionsConfig {
    pub read_mode: ReadMode,
    #[serde(default)]
    pub read_allow: Vec<String>,
    #[serde(default)]
    pub read_deny: Vec<String>,
    #[serde(default)]
    pub paths_deny: Vec<String>,
    /// Organization-mandated protected path patterns that cannot be exempted by `allows_protected_proposal`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub org_paths_deny: Vec<String>,
    #[serde(default)]
    pub commands_allow: Vec<String>,
    #[serde(default)]
    pub commands_deny: Vec<String>,
    pub scope_requests_mode: ScopeRequestMode,
    #[serde(default)]
    pub scope_requests_allow: Vec<String>,
    pub scope_requests_max_files: u32,
}

impl Default for PermissionsConfig {
    fn default() -> Self {
        Self {
            read_mode: ReadMode::PrivateHome,
            read_allow: Vec::new(),
            read_deny: Vec::new(),
            paths_deny: Vec::new(),
            org_paths_deny: Vec::new(),
            commands_allow: Vec::new(),
            commands_deny: Vec::new(),
            scope_requests_mode: ScopeRequestMode::Ask,
            scope_requests_allow: Vec::new(),
            scope_requests_max_files: DEFAULT_SCOPE_REQUEST_MAX_FILES,
        }
    }
}

/// Workspace naming, warm paths, test paths, and ephemeral environment declarations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceConfig {
    #[serde(default)]
    pub warm: Vec<String>,
    #[serde(default)]
    pub vars: BTreeMap<String, String>,
    pub branch_template: String,
    pub edit_branch_template: String,
    pub worktree_template: String,
    #[serde(default)]
    pub test_paths: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_environments_compat")]
    pub environments: BTreeMap<EnvName, EnvironmentSpec>,
}

fn deserialize_environments_compat<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<EnvName, EnvironmentSpec>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum CompatEnvs {
        Map(BTreeMap<EnvName, EnvironmentSpec>),
        NameSet(BTreeSet<EnvName>),
    }
    match CompatEnvs::deserialize(deserializer)? {
        CompatEnvs::Map(map) => Ok(map),
        CompatEnvs::NameSet(set) => Ok(set
            .into_iter()
            .map(|name| {
                let spec = EnvironmentSpec {
                    name: name.as_str().to_string(),
                    max_total_ttl_secs: DEFAULT_ENV_MAX_TTL_SECS,
                    reset_strategy: EnvResetStrategy::default(),
                    seed_command: None,
                    services: BTreeMap::new(),
                };
                (name, spec)
            })
            .collect()),
    }
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            warm: Vec::new(),
            vars: BTreeMap::new(),
            branch_template: "${run.short_id}".to_string(),
            edit_branch_template: "edit/${workflow.name}-${edit.short_id}".to_string(),
            worktree_template: "${project.slug}/${run.short_id}".to_string(),
            test_paths: Vec::new(),
            environments: BTreeMap::new(),
        }
    }
}

/// Forge connection settings (token never enters session `secrets`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ForgeConfig {
    pub kind: String,
    #[serde(default)]
    pub title: Option<String>,
    pub remote: String,
    #[serde(default)]
    pub repo: Option<String>,
    pub poll: DurationSpec,
    #[serde(default)]
    pub token: Option<SecretSource>,
}

impl Default for ForgeConfig {
    fn default() -> Self {
        Self {
            kind: "github".to_string(),
            title: None,
            remote: "origin".to_string(),
            repo: None,
            poll: DurationSpec(DEFAULT_FORGE_POLL_SECS),
            token: None,
        }
    }
}

/// Resolved frozen configuration attached to a run in `run_created`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Config {
    pub project_base: String,
    #[serde(default)]
    pub commands: BTreeMap<CommandName, CommandSpec>,
    #[serde(default)]
    pub guards: Vec<CommandName>,
    #[serde(default)]
    pub judges: Vec<String>,
    #[serde(default)]
    pub silencers: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub gateways: BTreeMap<GatewayId, GatewayConfig>,
    #[serde(default)]
    pub providers: BTreeMap<ProviderId, ProviderConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cli_gateway_bindings: BTreeMap<KnownCli, CliGatewayResolution>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gateway_violations: Vec<ConfigGatewayViolation>,
    #[serde(default)]
    pub runners: BTreeMap<RunnerName, RunnerConfig>,
    pub default_ask: AskPolicy,
    pub default_loads: LoadsPolicy,
    pub limits: LimitsConfig,
    #[serde(default)]
    pub network_hosts: Vec<String>,
    #[serde(default)]
    pub upstream_proxy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_ca_bundle: Option<String>,
    #[serde(default)]
    pub env_pass: Vec<String>,
    #[serde(default)]
    pub secrets: BTreeMap<SecretName, SecretSource>,
    #[serde(default)]
    pub mcp: BTreeMap<McpServerName, McpServerConfig>,
    #[serde(default)]
    pub skills_paths: Vec<String>,
    #[serde(default)]
    pub available_skills: BTreeSet<SkillName>,
    pub permissions: PermissionsConfig,
    pub workspace: WorkspaceConfig,
    pub hooks: HooksConfig,
    pub forge: ForgeConfig,
    #[serde(default)]
    pub knowledge_sources: BTreeSet<SourceId>,
    #[serde(default)]
    pub knowledge_rag_sources: BTreeSet<SourceId>,
    #[serde(default)]
    pub sandbox_external: bool,
    #[serde(default = "default_true")]
    pub metrics_enabled: bool,
    #[serde(default)]
    pub merge_queue: MergeQueueConfig,
    #[serde(default)]
    pub adoption_level: Option<u8>,
    #[serde(default)]
    pub ingestion_routes: Vec<IngestionRouteRule>,
    #[serde(default, skip_serializing_if = "PricingConfig::is_empty")]
    pub pricing: PricingConfig,
}

impl Config {
    /// Single authoritative lookup resolving `id` to its canonical `(ProviderId, ProviderConfig)`
    /// while enforcing trusted CLI-kind gateway lock-in and rejecting unknown provider ids.
    ///
    /// Returns:
    /// - `Ok(Some((canonical_id, cfg)))` for a configured profile or a bare built-in CLI bound to
    ///   a `Unique` gateway profile.
    /// - `Ok(None)` for an unconfigured built-in CLI with no gateway binding.
    /// - `Err(ProviderLookupError::AmbiguousCliGateway { .. })` for a bare built-in CLI with
    ///   multiple non-equivalent gateway-bound profiles at the highest trusted tier.
    /// - `Err(ProviderLookupError::UnknownProvider(_))` for an unknown provider id.
    pub fn resolve_provider_config(
        &self,
        id: &ProviderId,
    ) -> Result<Option<(&ProviderId, &ProviderConfig)>, ProviderLookupError> {
        if let Some(pair) = self.providers.get_key_value(id) {
            return Ok(Some(pair));
        }
        if let Some(cli) = KnownCli::lookup(id.as_str()) {
            return match self.cli_gateway_bindings.get(&cli) {
                Some(CliGatewayResolution::Unique { provider, .. }) => {
                    Ok(self.providers.get_key_value(provider))
                }
                Some(CliGatewayResolution::Ambiguous { profiles, .. }) => {
                    Err(ProviderLookupError::AmbiguousCliGateway {
                        cli: cli.profile().id.to_string(),
                        profiles: profiles.iter().map(|p| p.as_str().to_string()).collect(),
                    })
                }
                None => Ok(None),
            };
        }
        Err(ProviderLookupError::UnknownProvider(
            id.as_str().to_string(),
        ))
    }

    /// Returns a clone safe to expose over RPC or persist in event logs, redacting any
    /// embedded username/password credentials inside `upstream_proxy` or gateway literal URLs.
    #[must_use]
    pub fn redacted_for_wire(&self) -> Self {
        let mut out = self.clone();
        if let Some(ref raw) = out.upstream_proxy {
            out.upstream_proxy = Some(redact_proxy_credentials(raw));
        }
        for gw in out.gateways.values_mut() {
            if let GatewayUrl::Literal(ref raw) = gw.url {
                gw.url = GatewayUrl::Literal(redact_gateway_literal_url(raw));
            }
        }
        out
    }

    /// Returns a clone safe to expose to remote RPC callers (`config.get`, `run.events`),
    /// additionally redacting host-only gateway `ca_bundle` paths and dynamic URL sources.
    #[must_use]
    pub fn redacted_for_remote_wire(&self) -> Self {
        let mut out = self.redacted_for_wire();
        if out.network_ca_bundle.is_some() {
            out.network_ca_bundle = Some("<redacted>".to_string());
        }
        for gw in out.gateways.values_mut() {
            if gw.ca_bundle.is_some() {
                gw.ca_bundle = Some("<redacted>".to_string());
            }
            gw.url = match &gw.url {
                GatewayUrl::Literal(s) => GatewayUrl::Literal(s.clone()),
                GatewayUrl::Env(_) => GatewayUrl::Env("<redacted>".to_string()),
                GatewayUrl::File(_) => GatewayUrl::File("<redacted>".to_string()),
                GatewayUrl::Exec(_) => GatewayUrl::Exec(vec!["<redacted>".to_string()]),
            };
        }
        out
    }
}

/// Strips embedded userinfo, query strings, and fragments from a gateway URL defensively.
#[must_use]
fn redact_gateway_literal_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(mut parsed) = url::Url::parse(trimmed) {
        if !parsed.username().is_empty() || parsed.password().is_some() {
            // best-effort: clear embedded gateway username before serialization.
            let _ = parsed.set_username("");
            // best-effort: clear embedded gateway password before serialization.
            let _ = parsed.set_password(None);
        }
        if parsed.query().is_some() {
            parsed.set_query(None);
        }
        if parsed.fragment().is_some() {
            parsed.set_fragment(None);
        }
        return parsed.to_string();
    }
    redact_proxy_credentials(trimmed)
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .to_string()
}

/// Strips embedded userinfo credentials from a proxy URL before exposing it over RPC or logs.
#[must_use]
pub fn redact_proxy_credentials(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(mut parsed) = url::Url::parse(trimmed) {
        if !parsed.username().is_empty() || parsed.password().is_some() {
            // best-effort: clear embedded proxy username before serialization.
            let _ = parsed.set_username("");
            // best-effort: clear embedded proxy password before serialization.
            let _ = parsed.set_password(None);
        }
        return parsed.to_string();
    }
    // Fail closed even for malformed proxy strings containing an unencoded `@` inside credentials.
    if let Some((prefix, host_part)) = trimmed.rsplit_once('@') {
        if let Some((scheme, _)) = prefix.split_once("://") {
            return format!("{scheme}://<redacted>@{host_part}");
        }
        return format!("<redacted>@{host_part}");
    }
    trimmed.to_string()
}

/// Returns `true` when `raw` is a safe relative repository path for `workspace.warm`:
/// non-empty, relative, contains at least one normal path component, no `..`, and no
/// mount-option separator or control characters (`,`, `:`, `\`, `\0`, `\n`, `\r`, `\t`).
#[must_use]
pub fn is_valid_warm_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed
            .chars()
            .any(|c| matches!(c, ',' | ':' | '\\' | '\0' | '\n' | '\r' | '\t') || c.is_control())
    {
        return false;
    }
    let path = std::path::Path::new(trimmed);
    if path.is_absolute() {
        return false;
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(_) => has_normal = true,
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => return false,
        }
    }
    has_normal
}

const fn default_true() -> bool {
    true
}

impl Default for Config {
    fn default() -> Self {
        Self {
            project_base: "main".to_string(),
            commands: BTreeMap::new(),
            guards: Vec::new(),
            judges: Vec::new(),
            silencers: Vec::new(),
            gateways: BTreeMap::new(),
            providers: BTreeMap::new(),
            cli_gateway_bindings: BTreeMap::new(),
            gateway_violations: Vec::new(),
            runners: BTreeMap::new(),
            default_ask: AskPolicy::WhenNeeded,
            default_loads: LoadsPolicy::Run,
            limits: LimitsConfig::default(),
            network_hosts: Vec::new(),
            upstream_proxy: None,
            network_ca_bundle: None,
            env_pass: Vec::new(),
            secrets: BTreeMap::new(),
            mcp: BTreeMap::new(),
            skills_paths: Vec::new(),
            available_skills: BTreeSet::new(),
            permissions: PermissionsConfig::default(),
            workspace: WorkspaceConfig::default(),
            hooks: HooksConfig::default(),
            forge: ForgeConfig::default(),
            knowledge_sources: BTreeSet::new(),
            knowledge_rag_sources: BTreeSet::new(),
            sandbox_external: false,
            metrics_enabled: true,
            merge_queue: MergeQueueConfig::default(),
            adoption_level: None,
            ingestion_routes: Vec::new(),
            pricing: PricingConfig::default(),
        }
    }
}

/// Partial configuration parsed from one config file layer.
#[derive(Debug, Clone, Default)]
pub struct ConfigLayer {
    pub scope: Option<ConfigScope>,
    pub config: Config,
    pub explicit_limits: BTreeSet<String>,
    pub explicit_network_hosts: bool,
    pub explicit_read_mode: bool,
    pub explicit_read_allow: bool,
    pub explicit_commands_allow: bool,
    pub explicit_scope_requests_mode: bool,
    pub explicit_scope_requests_allow: bool,
    pub explicit_scope_requests_max_files: bool,
    pub explicit_default_ask: bool,
    pub explicit_default_loads: bool,
    pub explicit_env_pass: bool,
    pub explicit_forge_fields: BTreeSet<String>,
    pub explicit_metrics_enabled: bool,
    pub explicit_merge_queue_fields: BTreeSet<String>,
    pub explicit_adoption_level: bool,
    pub explicit_project_base: bool,
    pub explicit_workspace_branch_template: bool,
    pub explicit_workspace_edit_branch_template: bool,
    pub explicit_workspace_worktree_template: bool,
    pub explicit_pricing_weighted_tokens: bool,
}

/// Parses a YAML configuration document with strict key checking and layer scope validation.
pub fn parse_config(src: &str, scope: ConfigScope) -> Result<ConfigLayer, YamlError> {
    let root = parse_yaml(src)?;
    let map = root.as_mapping("config")?;

    const ROOT_KEYS: &[&str] = &[
        "version",
        "sandbox",
        "project",
        "commands",
        "guards",
        "judges",
        "silencers",
        "gateways",
        "providers",
        "runners",
        "defaults",
        "limits",
        "network",
        "env",
        "secrets",
        "mcp",
        "skills",
        "permissions",
        "workspace",
        "hooks",
        "forge",
        "pricing",
        "server",
        "knowledge",
        "merge_queue",
        "adoption",
        "metrics",
    ];
    reject_unknown_keys(map, ROOT_KEYS, "config")?;

    let mut layer = ConfigLayer {
        scope: Some(scope),
        ..ConfigLayer::default()
    };

    if let Some((_, ver)) = map.get("version") {
        let v = ver.as_i64("version")?;
        if v != 1 {
            return Err(YamlError::at(
                "config-version",
                ver.span,
                format!("unsupported config version `{v}`; expected `1`"),
                Some("set `version: 1`".to_string()),
            ));
        }
    }

    if let Some((kspan, sbox)) = map.get("sandbox") {
        let mode = sbox.as_str("sandbox")?;
        if mode == "external" {
            if scope != ConfigScope::Machine {
                return Err(YamlError::at(
                    "sandbox-external-scope",
                    *kspan,
                    "`sandbox: external` is only allowed in the machine layer",
                    Some("remove `sandbox: external` from this config layer".to_string()),
                ));
            }
            layer.config.sandbox_external = true;
        } else {
            return Err(YamlError::at(
                "sandbox-mode",
                sbox.span,
                format!("unknown `sandbox` value `{mode}`; only `external` is accepted"),
                None,
            ));
        }
    }

    if let Some((_, proj)) = map.get("project") {
        let pmap = proj.as_mapping("project")?;
        reject_unknown_keys(pmap, &["base"], "project")?;
        if let Some((_, base)) = pmap.get("base") {
            let base_str = base.as_str("project.base")?.trim();
            if base_str.is_empty()
                || base_str.starts_with('-')
                || base_str.contains("..")
                || base_str.contains("@{")
                || base_str.chars().any(|c| {
                    c.is_whitespace()
                        || c.is_control()
                        || matches!(c, ':' | '~' | '^' | '?' | '*' | '[' | '\\')
                })
            {
                return Err(YamlError::at(
                    "invalid-project-base",
                    base.span,
                    "`project.base` must be a safe git branch or revision name without leading `-`, whitespace, or ref-syntax metacharacters",
                    None,
                ));
            }
            layer.config.project_base = base_str.to_string();
            layer.explicit_project_base = true;
        }
    }

    if let Some((_, cmds)) = map.get("commands") {
        let cmap = cmds.as_mapping("commands")?;
        for (name, (kspan, node)) in cmap {
            let cmd_name = CommandName::parse(name)
                .map_err(|e| YamlError::at("invalid-id", *kspan, e.to_string(), None))?;
            let spec = parse_command_spec(node)?;
            layer.config.commands.insert(cmd_name, spec);
        }
    }

    if let Some((_, guards)) = map.get("guards") {
        for item in guards.as_seq("guards")? {
            let name = CommandName::parse(item.as_str("guards item")?)
                .map_err(|e| YamlError::at("invalid-id", item.span, e.to_string(), None))?;
            layer.config.guards.push(name);
        }
    }

    if let Some((_, judges)) = map.get("judges") {
        for item in judges.as_seq("judges")? {
            layer
                .config
                .judges
                .push(item.as_str("judges item")?.to_string());
        }
    }

    if let Some((_, silencers)) = map.get("silencers") {
        for item in silencers.as_seq("silencers")? {
            layer
                .config
                .silencers
                .push(item.as_str("silencers item")?.to_string());
        }
    }

    if let Some((gw_span, gateways)) = map.get("gateways") {
        if scope == ConfigScope::Project {
            return Err(YamlError::at(
                "config_project_gateway",
                *gw_span,
                "project configuration cannot define `gateways`",
                Some(
                    "configure provider gateways in machine, organization, or person config instead"
                        .to_string(),
                ),
            ));
        }
        let gmap = gateways.as_mapping("gateways")?;
        for (name, (kspan, node)) in gmap {
            let id = GatewayId::parse(name)
                .map_err(|e| YamlError::at("invalid-id", *kspan, e.to_string(), None))?;
            layer
                .config
                .gateways
                .insert(id, parse_gateway_config(node, scope)?);
        }
    }

    if let Some((_, providers)) = map.get("providers") {
        let pmap = providers.as_mapping("providers")?;
        for (name, (kspan, node)) in pmap {
            let id = ProviderId::parse(name)
                .map_err(|e| YamlError::at("invalid-id", *kspan, e.to_string(), None))?;
            layer
                .config
                .providers
                .insert(id, parse_provider_config(node, scope)?);
        }
    }

    if let Some((_, runners)) = map.get("runners") {
        let rmap = runners.as_mapping("runners")?;
        for (name, (kspan, node)) in rmap {
            let id = RunnerName::parse(name)
                .map_err(|e| YamlError::at("invalid-id", *kspan, e.to_string(), None))?;
            let runner = parse_runner_config(node, &layer.config.providers)?;
            layer.config.runners.insert(id, runner);
        }
    }

    if let Some((_, defaults)) = map.get("defaults") {
        let dmap = defaults.as_mapping("defaults")?;
        reject_unknown_keys(dmap, &["ask", "loads"], "defaults")?;
        if let Some((_, ask)) = dmap.get("ask") {
            layer.config.default_ask = parse_ask_policy(ask)?;
            layer.explicit_default_ask = true;
        }
        if let Some((_, loads)) = dmap.get("loads") {
            layer.config.default_loads = parse_loads_policy(loads)?;
            layer.explicit_default_loads = true;
        }
    }

    if let Some((_, limits)) = map.get("limits") {
        parse_limits(limits, &mut layer)?;
    }

    if let Some((_, net)) = map.get("network") {
        let nmap = net.as_mapping("network")?;
        reject_unknown_keys(nmap, &["hosts", "upstream_proxy", "ca_bundle"], "network")?;
        if let Some((_, hosts)) = nmap.get("hosts") {
            layer.explicit_network_hosts = true;
            for item in hosts.as_seq("network.hosts")? {
                layer
                    .config
                    .network_hosts
                    .push(item.as_str("network host")?.to_string());
            }
        }
        if let Some((key_span, proxy)) = nmap.get("upstream_proxy") {
            if scope == ConfigScope::Project {
                return Err(YamlError::at(
                    "config_project_upstream_proxy",
                    *key_span,
                    "project configuration cannot set `network.upstream_proxy`",
                    Some(
                        "configure corporate upstream proxies in machine, organization, or person config instead"
                            .to_string(),
                    ),
                ));
            }
            layer.config.upstream_proxy = Some(proxy.as_str("network.upstream_proxy")?.to_string());
        }
        if let Some((key_span, ca_node)) = nmap.get("ca_bundle") {
            if scope == ConfigScope::Project {
                return Err(YamlError::at(
                    "config_project_ca_bundle",
                    *key_span,
                    "project configuration cannot set `network.ca_bundle`",
                    Some(
                        "configure corporate root CA bundles in machine, organization, or person config instead"
                            .to_string(),
                    ),
                ));
            }
            let raw = ca_node.as_str("network.ca_bundle")?;
            if !is_valid_gateway_ca_bundle_lexical(raw) {
                return Err(YamlError::at(
                    "invalid_network_ca_bundle",
                    ca_node.span,
                    format!(
                        "network `ca_bundle` path `{raw}` must be absolute or `~/`-prefixed without `..`, control chars, or globs"
                    ),
                    Some("point `network.ca_bundle` to an absolute or `~/` PEM file path".to_string()),
                ));
            }
            layer.config.network_ca_bundle = Some(raw.trim().to_string());
        }
    }

    if let Some((_, env_node)) = map.get("env") {
        let emap = env_node.as_mapping("env")?;
        reject_unknown_keys(emap, &["pass"], "env")?;
        if let Some((_, pass)) = emap.get("pass") {
            layer.explicit_env_pass = true;
            for item in pass.as_seq("env.pass")? {
                layer
                    .config
                    .env_pass
                    .push(item.as_str("env.pass item")?.to_string());
            }
        }
    }

    if let Some((_, secrets)) = map.get("secrets") {
        let smap = secrets.as_mapping("secrets")?;
        for (name, (kspan, node)) in smap {
            let id = SecretName::parse(name)
                .map_err(|e| YamlError::at("invalid-id", *kspan, e.to_string(), None))?;
            let source = parse_secret_source(node)?;
            if scope == ConfigScope::Project {
                return Err(YamlError::at(
                    "config_project_secret_source",
                    *kspan,
                    "project configuration cannot define secret sources (`env`, `file`, or `exec`)",
                    Some(
                        "declare secret bindings in machine, organization, or person config and reference them by name in project workflows or commands"
                            .to_string(),
                    ),
                ));
            }
            layer.config.secrets.insert(id, source);
        }
    }

    if let Some((mcp_span, mcp)) = map.get("mcp") {
        let mmap = mcp.as_mapping("mcp")?;
        for (name, (kspan, node)) in mmap {
            let id = McpServerName::parse(name)
                .map_err(|e| YamlError::at("invalid-id", *kspan, e.to_string(), None))?;
            layer.config.mcp.insert(id, parse_mcp_config(node)?);
        }
        return Err(YamlError::at(
            "unsupported-feature",
            *mcp_span,
            "custom `mcp` servers (`command`/`url`) are not executed by provider drivers and are rejected fail-closed",
            Some("remove `mcp` entries from configuration until confined MCP attachment is enabled".to_string()),
        ));
    }

    if let Some((_, skills)) = map.get("skills") {
        let smap = skills.as_mapping("skills")?;
        reject_unknown_keys(smap, &["paths"], "skills")?;
        if let Some((_, paths)) = smap.get("paths") {
            for item in paths.as_seq("skills.paths")? {
                layer
                    .config
                    .skills_paths
                    .push(item.as_str("skills.paths item")?.to_string());
            }
        }
    }

    if let Some((_, perms)) = map.get("permissions") {
        parse_permissions(perms, &mut layer)?;
    }

    if let Some((_, ws)) = map.get("workspace") {
        parse_workspace(ws, &mut layer)?;
    }

    if let Some((hooks_span, hooks)) = map.get("hooks") {
        parse_hooks(hooks, &mut layer.config.hooks)?;
        return Err(YamlError::at(
            "unsupported-feature",
            *hooks_span,
            "lifecycle `hooks` are not executed by the engine and are rejected fail-closed",
            Some(
                "remove `hooks` from configuration until confined hook execution is enabled"
                    .to_string(),
            ),
        ));
    }

    if let Some((_, forge)) = map.get("forge") {
        parse_forge(forge, scope, &mut layer)?;
    }

    if let Some((_, pricing)) = map.get("pricing") {
        parse_pricing_config(pricing, scope, &mut layer)?;
    }

    if let Some((_, knowledge)) = map.get("knowledge") {
        parse_knowledge_sources(knowledge, scope, &mut layer.config)?;
    }

    if let Some((_, metrics)) = map.get("metrics") {
        parse_metrics_config(metrics, &mut layer)?;
    }

    if let Some((_, mq)) = map.get("merge_queue") {
        parse_merge_queue_config(mq, &mut layer)?;
    }

    if let Some((_, adoption)) = map.get("adoption") {
        parse_adoption_config(adoption, &mut layer)?;
    }

    if let Some((_, server)) = map.get("server") {
        parse_server_routing_config(server, &mut layer)?;
    }

    Ok(layer)
}

fn parse_command_spec(node: &YamlNode) -> Result<CommandSpec, YamlError> {
    match &node.value {
        YamlValue::String(cmd) => Ok(CommandSpec {
            cmd: cmd.clone(),
            network: Vec::new(),
            secrets: Vec::new(),
            repeatable: false,
            flake_sensitive: false,
            report: CommandReportFormat::None,
            environment: None,
        }),
        YamlValue::Mapping(map) => {
            reject_unknown_keys(
                map,
                &[
                    "cmd",
                    "network",
                    "secrets",
                    "repeatable",
                    "flake_sensitive",
                    "report",
                    "environment",
                ],
                "command specification",
            )?;
            let cmd = map
                .get("cmd")
                .ok_or_else(|| {
                    YamlError::at("missing-key", node.span, "command requires `cmd`", None)
                })?
                .1
                .as_str("commands.<name>.cmd")?
                .to_string();
            let mut network = Vec::new();
            if let Some((_, n)) = map.get("network") {
                for item in n.as_seq("command network")? {
                    network.push(item.as_str("network host")?.to_string());
                }
            }
            let mut secrets = Vec::new();
            if let Some((_, s)) = map.get("secrets") {
                for item in s.as_seq("command secrets")? {
                    secrets.push(SecretName::parse(item.as_str("secret name")?).map_err(|e| {
                        YamlError::at("invalid-id", item.span, e.to_string(), None)
                    })?);
                }
            }
            let repeatable = match map.get("repeatable") {
                Some((_, b)) => b.as_bool("repeatable")?,
                None => false,
            };
            let flake_sensitive = match map.get("flake_sensitive") {
                Some((_, b)) => b.as_bool("flake_sensitive")?,
                None => false,
            };
            let report = match map.get("report") {
                Some((_, r)) => {
                    match r.as_str("report")? {
                        "none" => CommandReportFormat::None,
                        "junit_xml" => CommandReportFormat::JunitXml,
                        other => {
                            return Err(YamlError::at(
                            "invalid-value",
                            r.span,
                            format!("unknown report format `{other}`; expected `none` or `junit_xml`"),
                            None,
                        ));
                        }
                    }
                }
                None => CommandReportFormat::None,
            };
            let environment = match map.get("environment") {
                Some((_, e)) => {
                    Some(EnvName::parse(e.as_str("environment")?).map_err(|err| {
                        YamlError::at("invalid-id", e.span, err.to_string(), None)
                    })?)
                }
                None => None,
            };
            Ok(CommandSpec {
                cmd,
                network,
                secrets,
                repeatable,
                flake_sensitive,
                report,
                environment,
            })
        }
        _ => Err(YamlError::at(
            "yaml-type",
            node.span,
            "command must be a shell string or mapping",
            None,
        )),
    }
}

/// Returns `true` when `name` is a valid, safe environment variable name for gateway URL or
/// authentication injection, rejecting dynamic-linker, proxy, git-config, trust-store,
/// sandbox-internal, and Claude cloud-redirect control variables.
#[must_use]
pub fn is_safe_gateway_env_var(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_')
        || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return false;
    }
    let upper = name.to_ascii_uppercase();
    if upper.starts_with("LD_")
        || upper.starts_with("DYLD_")
        || upper.starts_with("YUNTA_")
        || upper.starts_with("GIT_CONFIG_KEY_")
        || upper.starts_with("GIT_CONFIG_VALUE_")
        || upper.starts_with("CLAUDE_CODE_USE_")
    {
        return false;
    }
    !matches!(
        upper.as_str(),
        "GCONV_PATH"
            | "GETCONF_DIR"
            | "HOSTALIASES"
            | "LOCALDOMAIN"
            | "LOCPATH"
            | "MALLOC_TRACE"
            | "NIS_PATH"
            | "NLSPATH"
            | "RESOLV_HOST_CONF"
            | "RES_OPTIONS"
            | "HTTP_PROXY"
            | "HTTPS_PROXY"
            | "ALL_PROXY"
            | "NO_PROXY"
            | "GIT_CONFIG_COUNT"
            | "GIT_CONFIG_PARAMETERS"
            | "GIT_CONFIG_GLOBAL"
            | "GIT_CONFIG_NOSYSTEM"
            | "HOME"
            | "USER"
            | "LOGNAME"
            | "SHELL"
            | "LANG"
            | "TERM"
            | "PATH"
            | "TMPDIR"
            | "TEMP"
            | "TMP"
            | "CLAUDE_CODE_TMPDIR"
            | "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST"
            | "CODEX_HOME"
            | "NODE_EXTRA_CA_CERTS"
            | "SSL_CERT_FILE"
            | "SSL_CERT_DIR"
            | "REQUESTS_CA_BUNDLE"
            | "CURL_CA_BUNDLE"
            | "GIT_SSL_CAINFO"
            | "CARGO_HTTP_CAINFO"
            | "CODEX_CA_CERTIFICATE"
    )
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Returns `true` when `raw` is a valid provider gateway path suffix: starts with `/`, non-empty,
/// and contains no `?`, `#`, `@`, `\`, whitespace, control chars, or literal/percent-encoded
/// dot or separator segments (`.`, `..`, `%2f`, `%5c`, `%00`).
#[must_use]
pub fn is_valid_gateway_path(raw: &str) -> bool {
    if raw.is_empty()
        || !raw.starts_with('/')
        || raw
            .chars()
            .any(|c| matches!(c, '?' | '#' | '@' | '\\') || c.is_whitespace() || c.is_control())
    {
        return false;
    }
    for seg in raw.split('/') {
        let mut decoded = Vec::with_capacity(seg.len());
        let mut iter = seg.as_bytes().iter().copied();
        while let Some(b) = iter.next() {
            let byte = if b == b'%' {
                let (Some(hi), Some(lo)) = (
                    iter.next().and_then(hex_nibble),
                    iter.next().and_then(hex_nibble),
                ) else {
                    return false;
                };
                (hi << 4) | lo
            } else {
                b
            };
            if matches!(byte, b'/' | b'\\' | b'?' | b'#' | b'@') || byte < 0x20 || byte == 0x7f {
                return false;
            }
            decoded.push(byte);
        }
        if decoded.as_slice() == b"." || decoded.as_slice() == b".." {
            return false;
        }
    }
    true
}

/// Lexical safety check for `gateways.<id>.ca_bundle`: absolute or `~/`-prefixed, no `..`,
/// no control characters, and no glob metacharacters.
#[must_use]
pub fn is_valid_gateway_ca_bundle_lexical(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || has_unsafe_path_components(trimmed)
        || trimmed
            .chars()
            .any(|c| matches!(c, '*' | '?' | '[' | ']' | '{' | '}'))
    {
        return false;
    }
    trimmed.starts_with('/') || trimmed.starts_with("~/")
}

/// Parses and validates a gateway URL (literal or host-resolved) against `access`.
///
/// Rejects embedded userinfo, query strings, fragments, non-HTTP(S) schemes, cloud metadata /
/// unspecified / link-local IPs, non-global IPs on `GatewayAccess::Public`, and non-canonical
/// loopback forms (such as `127.0.0.2` or `foo.localhost`) on `GatewayAccess::Private`.
#[cfg(feature = "full")]
pub fn parse_and_validate_gateway_url(
    raw: &str,
    access: GatewayAccess,
) -> Result<ParsedGatewayUrl, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("gateway URL cannot be empty".to_string());
    }
    let parsed = url::Url::parse(trimmed).map_err(|e| format!("invalid gateway URL: {e}"))?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!(
            "unsupported gateway URL scheme `{scheme}`; expected `http` or `https`"
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(
            "gateway URL cannot embed username/password credentials; use `auth.secret` instead"
                .to_string(),
        );
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("gateway URL cannot include query strings or fragments".to_string());
    }
    let raw_host = parsed
        .host_str()
        .ok_or_else(|| "gateway URL requires a host".to_string())?;
    let port = parsed
        .port_or_known_default()
        .filter(|&p| p > 0)
        .ok_or_else(|| "gateway URL requires a valid port in 1..=65535".to_string())?;

    let host_parsed = url::Host::parse(raw_host)
        .map_err(|e| format!("invalid gateway host `{raw_host}`: {e}"))?;
    let (host, ip) = match host_parsed {
        url::Host::Domain(d) => {
            let norm = d.trim_end_matches('.').to_ascii_lowercase();
            if norm.is_empty() {
                return Err("gateway URL host cannot be empty".to_string());
            }
            (norm, None)
        }
        url::Host::Ipv4(v4) => (v4.to_string(), Some(IpAddr::V4(v4))),
        url::Host::Ipv6(v6) => (v6.to_string(), Some(IpAddr::V6(v6))),
    };

    if matches!(host.as_str(), "metadata.google.internal" | "metadata.goog")
        || host.ends_with(".metadata.google.internal")
        || host.ends_with(".metadata.goog")
    {
        return Err(format!(
            "gateway host `{host}` targets cloud metadata and is unconditionally forbidden"
        ));
    }
    if let Some(addr) = ip {
        if crate::rag::is_unconditionally_forbidden_ip(addr) {
            return Err(format!(
                "gateway IP `{addr}` is unconditionally forbidden (unspecified, link-local, multicast, broadcast, or cloud metadata)"
            ));
        }
    }

    let is_localhost_domain = host == "localhost" || host.ends_with(".localhost");
    let is_local_domain = host == "local" || host.ends_with(".local");
    let is_loopback = match access {
        GatewayAccess::Public => {
            if is_localhost_domain || is_local_domain {
                return Err(format!(
                    "gateway host `{host}` requires `access: private` (public gateways forbid localhost and `.local` hosts)"
                ));
            }
            if let Some(addr) = ip {
                if crate::rag::is_non_global_ip(addr) {
                    return Err(format!(
                        "gateway IP `{addr}` is non-global and requires `access: private`"
                    ));
                }
            }
            false
        }
        GatewayAccess::Private => {
            let looks_loopback =
                is_localhost_domain || ip.is_some_and(crate::rag::is_any_loopback_ip);
            if looks_loopback {
                if !crate::rag::is_canonical_loopback_host(&host) {
                    return Err(format!(
                        "unsupported_loopback_host: loopback gateway host `{host}` is not supported; use `localhost`, `127.0.0.1`, or `[::1]`"
                    ));
                }
                true
            } else {
                false
            }
        }
    };

    let host_for_url = if matches!(ip, Some(IpAddr::V6(_))) {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let origin = format!("{scheme}://{host_for_url}:{port}");
    let path = parsed.path().to_string();
    let mut normalized_url = parsed;
    normalized_url.set_query(None);
    normalized_url.set_fragment(None);
    let base_url = normalized_url.to_string().trim_end_matches('/').to_string();

    Ok(ParsedGatewayUrl {
        scheme,
        host,
        port,
        path,
        origin,
        base_url,
        is_loopback,
        ip,
    })
}

/// Default base API path suffix appended for Codex gateways whose URL has no explicit path.
#[cfg(feature = "full")]
pub const CODEX_DEFAULT_GATEWAY_PATH: &str = "/v1";

/// Joins a validated gateway URL with an optional provider path override and Codex default API path.
#[cfg(feature = "full")]
pub fn join_gateway_base_url(
    parsed: &ParsedGatewayUrl,
    provider_path: Option<&str>,
    default_codex_path: bool,
) -> Result<String, String> {
    let mut url = url::Url::parse(&parsed.base_url)
        .map_err(|e| format!("failed to parse normalized gateway URL: {e}"))?;
    if let Some(p) = provider_path {
        if !is_valid_gateway_path(p) {
            return Err(format!("invalid provider gateway path `{p}`"));
        }
        let existing = parsed.path.trim_end_matches('/');
        let joined = if existing.is_empty() {
            p.to_string()
        } else {
            format!("{existing}{p}")
        };
        let cleaned = if joined.len() > 1 {
            joined.trim_end_matches('/').to_string()
        } else {
            joined
        };
        url.set_path(&cleaned);
    } else if default_codex_path && (parsed.path.is_empty() || parsed.path == "/") {
        url.set_path(CODEX_DEFAULT_GATEWAY_PATH);
    }
    let out = url.to_string();
    if out.ends_with('/') && url.path() == "/" {
        Ok(out.trim_end_matches('/').to_string())
    } else {
        Ok(out)
    }
}

fn parse_gateway_url_node(
    node: &YamlNode,
    #[cfg_attr(not(feature = "full"), allow(unused_variables))] access: GatewayAccess,
) -> Result<GatewayUrl, YamlError> {
    match &node.value {
        YamlValue::String(raw) => {
            #[cfg(feature = "full")]
            if let Err(msg) = parse_and_validate_gateway_url(raw, access) {
                return Err(YamlError::at("invalid-gateway-url", node.span, msg, None));
            }
            Ok(GatewayUrl::Literal(raw.clone()))
        }
        YamlValue::Mapping(map) => {
            reject_unknown_keys(map, &["env", "file", "exec"], "gateway url source")?;
            if map.len() != 1 {
                return Err(YamlError::at(
                    "gateway-url-source",
                    node.span,
                    "dynamic gateway `url` must declare exactly one of `env`, `file`, or `exec`",
                    None,
                ));
            }
            if let Some((_, e)) = map.get("env") {
                let name = e.as_str("gateway.url.env")?.trim();
                if name.is_empty() {
                    return Err(YamlError::at(
                        "invalid-gateway-url",
                        e.span,
                        "gateway `url.env` variable name cannot be empty",
                        None,
                    ));
                }
                return Ok(GatewayUrl::Env(name.to_string()));
            }
            if let Some((_, f)) = map.get("file") {
                let path = f.as_str("gateway.url.file")?.trim();
                if path.is_empty() {
                    return Err(YamlError::at(
                        "invalid-gateway-url",
                        f.span,
                        "gateway `url.file` path cannot be empty",
                        None,
                    ));
                }
                return Ok(GatewayUrl::File(path.to_string()));
            }
            if let Some((_, x)) = map.get("exec") {
                let mut cmd = Vec::new();
                for item in x.as_seq("gateway.url.exec")? {
                    cmd.push(item.as_str("gateway.url.exec item")?.to_string());
                }
                if cmd.is_empty() {
                    return Err(YamlError::at(
                        "invalid-gateway-url",
                        x.span,
                        "gateway `url.exec` argv cannot be empty",
                        None,
                    ));
                }
                return Ok(GatewayUrl::Exec(cmd));
            }
            Err(YamlError::at(
                "gateway-url-source",
                node.span,
                "invalid gateway `url` source",
                None,
            ))
        }
        _ => Err(YamlError::at(
            "yaml-type",
            node.span,
            "gateway `url` must be a URL string or `{ env | file | exec }` mapping",
            None,
        )),
    }
}

fn parse_gateway_auth_config(node: &YamlNode) -> Result<GatewayAuthConfig, YamlError> {
    let map = node.as_mapping("gateway.auth")?;
    reject_unknown_keys(map, &["secret", "env", "strip_keychain"], "gateway.auth")?;
    let secret_node = map.get("secret").ok_or_else(|| {
        YamlError::at(
            "missing-key",
            node.span,
            "gateway `auth` requires `secret`",
            None,
        )
    })?;
    let secret = SecretName::parse(secret_node.1.as_str("gateway.auth.secret")?)
        .map_err(|e| YamlError::at("invalid-id", secret_node.1.span, e.to_string(), None))?;
    let env = match map.get("env") {
        Some((_, e)) => {
            let name = e.as_str("gateway.auth.env")?;
            if !is_safe_gateway_env_var(name) {
                return Err(YamlError::at(
                    "invalid-gateway-env-var",
                    e.span,
                    format!("unsafe or invalid gateway `auth.env` variable name `{name}`"),
                    Some(
                        "use an uppercase identifier such as `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_API_KEY`, or `OPENAI_API_KEY`"
                            .to_string(),
                    ),
                ));
            }
            Some(name.to_string())
        }
        None => None,
    };
    let strip_keychain = match map.get("strip_keychain") {
        Some((_, b)) => b.as_bool("gateway.auth.strip_keychain")?,
        None => true,
    };
    Ok(GatewayAuthConfig {
        secret,
        env,
        strip_keychain,
    })
}

fn parse_gateway_config(node: &YamlNode, scope: ConfigScope) -> Result<GatewayConfig, YamlError> {
    let map = node.as_mapping("gateway")?;
    reject_unknown_keys(
        map,
        &[
            "url",
            "access",
            "ca_bundle",
            "direct_egress",
            "base_url_env",
            "auth",
        ],
        "gateway",
    )?;
    let access = match map.get("access") {
        Some((_, a)) => match a.as_str("gateway.access")? {
            "public" => GatewayAccess::Public,
            "private" => GatewayAccess::Private,
            other => {
                return Err(YamlError::at(
                    "invalid-value",
                    a.span,
                    format!("unknown gateway `access` `{other}`; expected `public` or `private`"),
                    None,
                ));
            }
        },
        None => GatewayAccess::Public,
    };
    let url_node = map
        .get("url")
        .ok_or_else(|| YamlError::at("missing-key", node.span, "gateway requires `url`", None))?;
    let url = parse_gateway_url_node(&url_node.1, access)?;
    let ca_bundle = match map.get("ca_bundle") {
        Some((_, c)) => {
            let raw = c.as_str("gateway.ca_bundle")?;
            if !is_valid_gateway_ca_bundle_lexical(raw) {
                return Err(YamlError::at(
                    "invalid-gateway-ca-bundle",
                    c.span,
                    format!(
                        "gateway `ca_bundle` path `{raw}` must be absolute or `~/`-prefixed without `..`, control chars, or globs"
                    ),
                    None,
                ));
            }
            Some(raw.trim().to_string())
        }
        None => None,
    };
    let direct_egress = match map.get("direct_egress") {
        Some((_, b)) => b.as_bool("gateway.direct_egress")?,
        None => false,
    };
    let base_url_env = match map.get("base_url_env") {
        Some((_, e)) => {
            let name = e.as_str("gateway.base_url_env")?;
            if !is_safe_gateway_env_var(name) {
                return Err(YamlError::at(
                    "invalid-gateway-env-var",
                    e.span,
                    format!("unsafe or invalid gateway `base_url_env` variable name `{name}`"),
                    Some(
                        "use an identifier such as `ANTHROPIC_BASE_URL` or `OPENAI_BASE_URL`"
                            .to_string(),
                    ),
                ));
            }
            Some(name.to_string())
        }
        None => None,
    };
    let auth = match map.get("auth") {
        Some((_, a)) => Some(parse_gateway_auth_config(a)?),
        None => None,
    };
    Ok(GatewayConfig {
        url,
        access,
        ca_bundle,
        direct_egress,
        base_url_env,
        auth,
        source_scope: Some(scope),
    })
}

fn parse_provider_gateway_ref(node: &YamlNode) -> Result<ProviderGatewayRef, YamlError> {
    match &node.value {
        YamlValue::String(id_str) => {
            let id = GatewayId::parse(id_str)
                .map_err(|e| YamlError::at("invalid-id", node.span, e.to_string(), None))?;
            Ok(ProviderGatewayRef { id, path: None })
        }
        YamlValue::Mapping(map) => {
            reject_unknown_keys(map, &["id", "path"], "provider.gateway")?;
            let id_node = map.get("id").ok_or_else(|| {
                YamlError::at(
                    "missing-key",
                    node.span,
                    "provider `gateway` mapping requires `id`",
                    None,
                )
            })?;
            let id = GatewayId::parse(id_node.1.as_str("provider.gateway.id")?)
                .map_err(|e| YamlError::at("invalid-id", id_node.1.span, e.to_string(), None))?;
            let path = match map.get("path") {
                Some((_, p)) => {
                    let raw = p.as_str("provider.gateway.path")?;
                    if !is_valid_gateway_path(raw) {
                        return Err(YamlError::at(
                            "invalid-gateway-path",
                            p.span,
                            format!(
                                "provider `gateway.path` `{raw}` must start with `/` and contain no `..`, `?`, `#`, `@`, whitespace, or control chars"
                            ),
                            None,
                        ));
                    }
                    Some(raw.to_string())
                }
                None => None,
            };
            Ok(ProviderGatewayRef { id, path })
        }
        _ => Err(YamlError::at(
            "yaml-type",
            node.span,
            "provider `gateway` must be a gateway id string or `{ id, path }` mapping",
            None,
        )),
    }
}

fn parse_provider_config(node: &YamlNode, scope: ConfigScope) -> Result<ProviderConfig, YamlError> {
    let map = node.as_mapping("provider")?;
    reject_unknown_keys(
        map,
        &[
            "cli", "acp", "command", "hosts", "env", "secrets", "gateway",
        ],
        "provider",
    )?;
    let cli = map
        .get("cli")
        .map(|(_, c)| {
            let id = c.as_str("provider.cli")?;
            KnownCli::from_id(id).ok_or_else(|| {
                let choices = KnownCli::ALL
                    .iter()
                    .map(|cli| cli.profile().id)
                    .collect::<Vec<_>>()
                    .join(", ");
                YamlError::at(
                    "unknown-cli",
                    c.span,
                    format!("unknown provider CLI `{id}`, expected one of {choices}"),
                    None,
                )
            })
        })
        .transpose()?;
    let mut acp = Vec::new();
    if let Some((_, a)) = map.get("acp") {
        for item in a.as_seq("provider.acp")? {
            acp.push(item.as_str("acp arg")?.to_string());
        }
    }
    if cli.is_some() == !acp.is_empty() {
        return Err(YamlError::at(
            "provider-kind",
            node.span,
            "provider must declare exactly one of `cli` or `acp`",
            None,
        ));
    }
    let mut command = Vec::new();
    if let Some((_, c)) = map.get("command") {
        for item in c.as_seq("provider.command")? {
            command.push(item.as_str("command arg")?.to_string());
        }
    }
    let mut hosts = Vec::new();
    if let Some((_, h)) = map.get("hosts") {
        for item in h.as_seq("provider.hosts")? {
            hosts.push(item.as_str("host")?.to_string());
        }
    }
    let mut env = BTreeMap::new();
    if let Some((_, e)) = map.get("env") {
        for (k, (_, v)) in e.as_mapping("provider.env")? {
            env.insert(k.clone(), v.as_scalar_string("provider.env value")?);
        }
    }
    let mut secrets = Vec::new();
    if let Some((_, s)) = map.get("secrets") {
        for item in s.as_seq("provider.secrets")? {
            secrets.push(
                SecretName::parse(item.as_str("secret name")?)
                    .map_err(|err| YamlError::at("invalid-id", item.span, err.to_string(), None))?,
            );
        }
    }
    let gateway = match map.get("gateway") {
        Some((kspan, g)) => {
            if scope == ConfigScope::Project {
                return Err(YamlError::at(
                    "config_project_provider_gateway",
                    *kspan,
                    "project configuration cannot set `providers.<id>.gateway`",
                    Some(
                        "bind providers to gateways in machine, organization, or person config instead"
                            .to_string(),
                    ),
                ));
            }
            Some(parse_provider_gateway_ref(g)?)
        }
        None => None,
    };
    Ok(ProviderConfig {
        cli,
        acp,
        command,
        hosts,
        env,
        secrets,
        gateway,
        source_scope: Some(scope),
    })
}

fn parse_runner_config(
    node: &YamlNode,
    providers: &BTreeMap<ProviderId, ProviderConfig>,
) -> Result<RunnerConfig, YamlError> {
    let map = node.as_mapping("runner")?;
    reject_unknown_keys(map, &["provider", "model", "effort", "fallback"], "runner")?;
    let provider_node = map.get("provider").ok_or_else(|| {
        YamlError::at("missing-key", node.span, "runner requires `provider`", None)
    })?;
    let provider = ProviderId::parse(provider_node.1.as_str("runner.provider")?)
        .map_err(|e| YamlError::at("invalid-id", provider_node.1.span, e.to_string(), None))?;
    let model = match map.get("model") {
        None => None,
        Some((_, m)) => {
            let raw = m.as_str("runner.model")?;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(YamlError::at(
                    "invalid-model",
                    m.span,
                    "runner `model` cannot be empty; omit `model` or set `model: auto` to use the provider default",
                    None,
                ));
            }
            if trimmed.eq_ignore_ascii_case("auto") {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
    };
    let effort = match map.get("effort") {
        Some((_, e)) => {
            let raw = e.as_str("runner.effort")?;
            match validate_runner_effort(provider.as_str(), providers.get(&provider), raw) {
                Ok(valid) => Some(valid),
                Err((msg, fix)) => {
                    return Err(YamlError::at("invalid-effort", e.span, msg, Some(fix)));
                }
            }
        }
        None => None,
    };
    let mut fallback = Vec::new();
    if let Some((_, fb)) = map.get("fallback") {
        for item in fb.as_seq("runner.fallback")? {
            fallback.push(
                RunnerName::parse(item.as_str("fallback runner")?)
                    .map_err(|e| YamlError::at("invalid-id", item.span, e.to_string(), None))?,
            );
        }
    }
    Ok(RunnerConfig {
        provider,
        model,
        effort,
        fallback,
    })
}

fn parse_secret_source(node: &YamlNode) -> Result<SecretSource, YamlError> {
    let map = node.as_mapping("secret source")?;
    reject_unknown_keys(map, &["env", "file", "exec"], "secret source")?;
    if map.len() != 1 {
        return Err(YamlError::at(
            "secret-source",
            node.span,
            "secret source must declare exactly one of `env`, `file`, or `exec`",
            None,
        ));
    }
    if let Some((_, e)) = map.get("env") {
        return Ok(SecretSource::Env(e.as_str("secret.env")?.to_string()));
    }
    if let Some((_, f)) = map.get("file") {
        return Ok(SecretSource::File(f.as_str("secret.file")?.to_string()));
    }
    if let Some((_, x)) = map.get("exec") {
        let mut cmd = Vec::new();
        for item in x.as_seq("secret.exec")? {
            cmd.push(item.as_str("secret.exec item")?.to_string());
        }
        return Ok(SecretSource::Exec(cmd));
    }
    Err(YamlError::at(
        "secret-source",
        node.span,
        "invalid secret source",
        None,
    ))
}

fn parse_mcp_config(node: &YamlNode) -> Result<McpServerConfig, YamlError> {
    let map = node.as_mapping("mcp server")?;
    reject_unknown_keys(map, &["command", "url", "hosts", "secrets"], "mcp server")?;
    let mut command = Vec::new();
    if let Some((_, c)) = map.get("command") {
        for item in c.as_seq("mcp.command")? {
            command.push(item.as_str("mcp command arg")?.to_string());
        }
    }
    let url = match map.get("url") {
        Some((_, u)) => Some(u.as_str("mcp.url")?.to_string()),
        None => None,
    };
    if command.is_empty() == url.is_none() {
        return Err(YamlError::at(
            "mcp-server",
            node.span,
            "MCP server must declare exactly one of `command` or `url`",
            None,
        ));
    }
    let mut hosts = Vec::new();
    if let Some((_, h)) = map.get("hosts") {
        for item in h.as_seq("mcp.hosts")? {
            hosts.push(item.as_str("mcp host")?.to_string());
        }
    }
    let mut secrets = Vec::new();
    if let Some((_, s)) = map.get("secrets") {
        for item in s.as_seq("mcp.secrets")? {
            secrets.push(
                SecretName::parse(item.as_str("secret name")?)
                    .map_err(|e| YamlError::at("invalid-id", item.span, e.to_string(), None))?,
            );
        }
    }
    Ok(McpServerConfig {
        command,
        url,
        hosts,
        secrets,
    })
}

pub(crate) fn parse_ask_policy(node: &YamlNode) -> Result<AskPolicy, YamlError> {
    match node.as_str("ask")? {
        "when_needed" => Ok(AskPolicy::WhenNeeded),
        "always" => Ok(AskPolicy::Always),
        other => Err(YamlError::at(
            "invalid-value",
            node.span,
            format!("unknown `ask` value `{other}`; expected `when_needed` or `always`"),
            None,
        )),
    }
}

pub(crate) fn parse_loads_policy(node: &YamlNode) -> Result<LoadsPolicy, YamlError> {
    match node.as_str("loads")? {
        "run" => Ok(LoadsPolicy::Run),
        "person" => Ok(LoadsPolicy::Person),
        other => Err(YamlError::at(
            "invalid-value",
            node.span,
            format!("unknown `loads` value `{other}`; expected `run` or `person`"),
            None,
        )),
    }
}

fn parse_byte_size_node(node: &YamlNode, ctx: &str) -> Result<ByteSize, YamlError> {
    match &node.value {
        YamlValue::Int(i) => u64::try_from(*i).map(ByteSize).map_err(|_| {
            YamlError::at(
                "invalid-size",
                node.span,
                format!("negative size in {ctx}"),
                None,
            )
        }),
        YamlValue::String(s) => ByteSize::parse(s)
            .map_err(|e| YamlError::at("invalid-size", node.span, e.to_string(), None)),
        _ => Err(YamlError::at(
            "yaml-type",
            node.span,
            format!("expected byte size string or integer for {ctx}"),
            None,
        )),
    }
}

pub(crate) fn parse_duration_node(node: &YamlNode, ctx: &str) -> Result<DurationSpec, YamlError> {
    let raw = node.as_str(ctx)?;
    DurationSpec::parse(raw)
        .map_err(|e| YamlError::at("invalid-duration", node.span, e.to_string(), None))
}

fn parse_u32_node(node: &YamlNode, ctx: &str) -> Result<u32, YamlError> {
    let v = node.as_u64(ctx)?;
    u32::try_from(v)
        .map_err(|_| YamlError::at("yaml-type", node.span, format!("{ctx} exceeds u32"), None))
}

fn parse_limits(node: &YamlNode, layer: &mut ConfigLayer) -> Result<(), YamlError> {
    let map = node.as_mapping("limits")?;
    reject_unknown_keys(
        map,
        &[
            "downstream_tokens",
            "strict_token_budget",
            "weighted_tokens_per_run",
            "weighted_tokens_per_session",
            "tool_output_inline",
            "session_idle",
            "judgment_timeout",
            "session_wall",
            "session_memory",
            "session_processes",
            "parallel_sessions",
            "parallel_runs",
            "parallel_environments",
            "max_concurrent_runs_per_repo",
            "contest_rounds",
            "visits",
            "call_depth",
            "inline_context",
            "object_size",
            "artifact_size",
            "checkpoint_size",
            "knowledge_calls_per_session",
            "disk",
        ],
        "limits",
    )?;
    for key in map.keys() {
        layer.explicit_limits.insert(key.clone());
    }
    let lim = &mut layer.config.limits;
    if let Some((_, v)) = map.get("strict_token_budget") {
        lim.strict_token_budget = v.as_bool("limits.strict_token_budget")?;
    }
    if let Some((_, v)) = map.get("downstream_tokens") {
        lim.downstream_tokens = Some(v.as_u64("limits.downstream_tokens")?);
    }
    if let Some((_, v)) = map.get("weighted_tokens_per_run") {
        lim.weighted_tokens_per_run = v.as_u64("limits.weighted_tokens_per_run")?;
    }
    if let Some((_, v)) = map.get("weighted_tokens_per_session") {
        lim.weighted_tokens_per_session = v.as_u64("limits.weighted_tokens_per_session")?;
    }
    if let Some((_, v)) = map.get("tool_output_inline") {
        lim.tool_output_inline = parse_byte_size_node(v, "limits.tool_output_inline")?;
    }
    if let Some((_, v)) = map.get("session_idle") {
        lim.session_idle = parse_duration_node(v, "limits.session_idle")?;
    }
    if let Some((_, v)) = map.get("judgment_timeout") {
        lim.judgment_timeout = parse_duration_node(v, "limits.judgment_timeout")?;
        if lim.judgment_timeout.0 == 0 {
            return Err(YamlError::at(
                "invalid-duration",
                v.span,
                "limits.judgment_timeout must be positive",
                None,
            ));
        }
    }
    if let Some((_, v)) = map.get("session_wall") {
        lim.session_wall = Some(parse_duration_node(v, "limits.session_wall")?);
    }
    if let Some((_, v)) = map.get("session_memory") {
        lim.session_memory = Some(parse_byte_size_node(v, "limits.session_memory")?);
    }
    if let Some((_, v)) = map.get("session_processes") {
        lim.session_processes = Some(parse_u32_node(v, "limits.session_processes")?);
    }
    if let Some((_, v)) = map.get("parallel_sessions") {
        lim.parallel_sessions = parse_u32_node(v, "limits.parallel_sessions")?;
    }
    if let Some((_, v)) = map.get("parallel_runs") {
        lim.parallel_runs = parse_u32_node(v, "limits.parallel_runs")?;
    }
    if let Some((_, v)) = map.get("parallel_environments") {
        lim.parallel_environments = parse_u32_node(v, "limits.parallel_environments")?;
    }
    if let Some((_, v)) = map.get("max_concurrent_runs_per_repo") {
        lim.max_concurrent_runs_per_repo =
            parse_u32_node(v, "limits.max_concurrent_runs_per_repo")?;
    }
    if let Some((_, v)) = map.get("contest_rounds") {
        lim.contest_rounds = parse_u32_node(v, "limits.contest_rounds")?;
    }
    if let Some((_, v)) = map.get("visits") {
        lim.visits = parse_u32_node(v, "limits.visits")?;
    }
    if let Some((_, v)) = map.get("call_depth") {
        lim.call_depth = parse_u32_node(v, "limits.call_depth")?;
    }
    if let Some((_, v)) = map.get("inline_context") {
        lim.inline_context = parse_byte_size_node(v, "limits.inline_context")?;
    }
    if let Some((_, v)) = map.get("object_size") {
        lim.object_size = parse_byte_size_node(v, "limits.object_size")?;
    }
    if let Some((_, v)) = map.get("artifact_size") {
        lim.artifact_size = parse_byte_size_node(v, "limits.artifact_size")?;
    }
    if let Some((_, v)) = map.get("checkpoint_size") {
        lim.checkpoint_size = parse_byte_size_node(v, "limits.checkpoint_size")?;
    }
    if let Some((_, v)) = map.get("knowledge_calls_per_session") {
        lim.knowledge_calls_per_session = parse_u32_node(v, "limits.knowledge_calls_per_session")?;
    }
    if let Some((_, v)) = map.get("disk") {
        lim.disk = Some(parse_byte_size_node(v, "limits.disk")?);
    }
    Ok(())
}

fn parse_permissions(node: &YamlNode, layer: &mut ConfigLayer) -> Result<(), YamlError> {
    let map = node.as_mapping("permissions")?;
    reject_unknown_keys(
        map,
        &["read", "paths", "commands", "scope_requests"],
        "permissions",
    )?;
    if let Some((_, read)) = map.get("read") {
        let rmap = read.as_mapping("permissions.read")?;
        reject_unknown_keys(rmap, &["mode", "allow", "deny"], "permissions.read")?;
        if let Some((_, m)) = rmap.get("mode") {
            layer.explicit_read_mode = true;
            layer.config.permissions.read_mode = match m.as_str("permissions.read.mode")? {
                "private-home" => ReadMode::PrivateHome,
                "open" => ReadMode::Open,
                "allowlist" => ReadMode::Allowlist,
                other => {
                    return Err(YamlError::at(
                        "invalid-value",
                        m.span,
                        format!("unknown `permissions.read.mode` `{other}`"),
                        None,
                    ));
                }
            };
        }
        if let Some((_, a)) = rmap.get("allow") {
            layer.explicit_read_allow = true;
            for item in a.as_seq("permissions.read.allow")? {
                layer
                    .config
                    .permissions
                    .read_allow
                    .push(item.as_str("path")?.to_string());
            }
        }
        if let Some((_, d)) = rmap.get("deny") {
            for item in d.as_seq("permissions.read.deny")? {
                layer
                    .config
                    .permissions
                    .read_deny
                    .push(item.as_str("path")?.to_string());
            }
        }
    }
    if let Some((_, paths)) = map.get("paths") {
        let pmap = paths.as_mapping("permissions.paths")?;
        reject_unknown_keys(pmap, &["deny"], "permissions.paths")?;
        if let Some((_, d)) = pmap.get("deny") {
            for item in d.as_seq("permissions.paths.deny")? {
                layer
                    .config
                    .permissions
                    .paths_deny
                    .push(item.as_str("glob")?.to_string());
            }
        }
    }
    if let Some((_, cmds)) = map.get("commands") {
        let cmap = cmds.as_mapping("permissions.commands")?;
        reject_unknown_keys(cmap, &["allow", "deny"], "permissions.commands")?;
        if let Some((_, a)) = cmap.get("allow") {
            layer.explicit_commands_allow = true;
            for item in a.as_seq("permissions.commands.allow")? {
                layer
                    .config
                    .permissions
                    .commands_allow
                    .push(item.as_str("command pattern")?.to_string());
            }
        }
        if let Some((_, d)) = cmap.get("deny") {
            for item in d.as_seq("permissions.commands.deny")? {
                layer
                    .config
                    .permissions
                    .commands_deny
                    .push(item.as_str("command pattern")?.to_string());
            }
        }
    }
    if let Some((_, sr)) = map.get("scope_requests") {
        let smap = sr.as_mapping("permissions.scope_requests")?;
        reject_unknown_keys(
            smap,
            &["mode", "allow", "max_files"],
            "permissions.scope_requests",
        )?;
        if let Some((_, m)) = smap.get("mode") {
            layer.explicit_scope_requests_mode = true;
            layer.config.permissions.scope_requests_mode =
                match m.as_str("permissions.scope_requests.mode")? {
                    "rules" => ScopeRequestMode::Rules,
                    "ask" => ScopeRequestMode::Ask,
                    "deny" => ScopeRequestMode::Deny,
                    other => {
                        return Err(YamlError::at(
                            "invalid-value",
                            m.span,
                            format!("unknown `permissions.scope_requests.mode` `{other}`"),
                            None,
                        ));
                    }
                };
        }
        if let Some((_, a)) = smap.get("allow") {
            layer.explicit_scope_requests_allow = true;
            for item in a.as_seq("permissions.scope_requests.allow")? {
                layer
                    .config
                    .permissions
                    .scope_requests_allow
                    .push(item.as_str("glob")?.to_string());
            }
        }
        if let Some((_, mf)) = smap.get("max_files") {
            layer.explicit_scope_requests_max_files = true;
            layer.config.permissions.scope_requests_max_files =
                parse_u32_node(mf, "permissions.scope_requests.max_files")?;
        }
    }
    Ok(())
}

fn parse_workspace(node: &YamlNode, layer: &mut ConfigLayer) -> Result<(), YamlError> {
    let ws = &mut layer.config.workspace;
    let map = node.as_mapping("workspace")?;
    reject_unknown_keys(
        map,
        &[
            "warm",
            "vars",
            "branch",
            "worktree",
            "test_paths",
            "environments",
        ],
        "workspace",
    )?;
    if let Some((_, warm)) = map.get("warm") {
        for item in warm.as_seq("workspace.warm")? {
            let raw = item.as_str("warm path")?;
            if !is_valid_warm_path(raw) {
                return Err(YamlError::at(
                    "config_invalid_warm_path",
                    item.span,
                    format!(
                        "invalid `workspace.warm` path `{raw}`: must be a relative path inside the repository without `..`, `,`, `:`, `\\`, or control characters"
                    ),
                    Some("use a clean relative repository directory such as `target` or `node_modules`".to_string()),
                ));
            }
            ws.warm.push(raw.trim().to_string());
        }
    }
    if let Some((_, vars)) = map.get("vars") {
        for (k, (_, v)) in vars.as_mapping("workspace.vars")? {
            ws.vars
                .insert(k.clone(), v.as_str("workspace.vars value")?.to_string());
        }
    }
    if let Some((_, branch)) = map.get("branch") {
        match &branch.value {
            YamlValue::String(s) => {
                ws.branch_template = s.clone();
                layer.explicit_workspace_branch_template = true;
            }
            YamlValue::Mapping(bmap) => {
                reject_unknown_keys(bmap, &["template", "edit_template"], "workspace.branch")?;
                if let Some((_, t)) = bmap.get("template") {
                    ws.branch_template = t.as_str("workspace.branch.template")?.to_string();
                    layer.explicit_workspace_branch_template = true;
                }
                if let Some((_, et)) = bmap.get("edit_template") {
                    ws.edit_branch_template =
                        et.as_str("workspace.branch.edit_template")?.to_string();
                    layer.explicit_workspace_edit_branch_template = true;
                }
            }
            _ => {
                return Err(YamlError::at(
                    "yaml-type",
                    branch.span,
                    "workspace.branch must be a template string or mapping",
                    None,
                ));
            }
        }
    }
    if let Some((_, wt)) = map.get("worktree") {
        ws.worktree_template = wt.as_str("workspace.worktree")?.to_string();
        layer.explicit_workspace_worktree_template = true;
    }
    if let Some((_, tp)) = map.get("test_paths") {
        for item in tp.as_seq("workspace.test_paths")? {
            ws.test_paths
                .push(item.as_str("test path glob")?.to_string());
        }
    }
    if let Some((_, envs)) = map.get("environments") {
        for (name, (kspan, env_node)) in envs.as_mapping("workspace.environments")? {
            let env_name = EnvName::parse(name)
                .map_err(|e| YamlError::at("invalid-id", *kspan, e.to_string(), None))?;
            let spec = parse_environment_spec(name, env_node)?;
            ws.environments.insert(env_name, spec);
        }
    }
    Ok(())
}

fn parse_environment_spec(name: &str, node: &YamlNode) -> Result<EnvironmentSpec, YamlError> {
    let map = node.as_mapping("workspace.environments.<name>")?;
    reject_unknown_keys(
        map,
        &[
            "max_total_ttl",
            "max_total_ttl_secs",
            "reset_strategy",
            "seed_command",
            "services",
        ],
        "workspace.environments.<name>",
    )?;
    let max_total_ttl_secs = if let Some((_, v)) = map.get("max_total_ttl") {
        parse_duration_node(v, "workspace.environments.max_total_ttl")?.0
    } else if let Some((_, v)) = map.get("max_total_ttl_secs") {
        u64::from(parse_u32_node(
            v,
            "workspace.environments.max_total_ttl_secs",
        )?)
    } else {
        DEFAULT_ENV_MAX_TTL_SECS
    };
    let reset_strategy = match map.get("reset_strategy") {
        Some((_, v)) => match v.as_str("workspace.environments.reset_strategy")? {
            "recreate" => EnvResetStrategy::Recreate,
            "template_clone" => EnvResetStrategy::TemplateClone,
            "truncate" => EnvResetStrategy::Truncate,
            other => {
                return Err(YamlError::at(
                    "invalid-value",
                    v.span,
                    format!(
                        "unknown reset_strategy `{other}`; expected `recreate`, `template_clone`, or `truncate`"
                    ),
                    None,
                ));
            }
        },
        None => EnvResetStrategy::Recreate,
    };
    let seed_command = match map.get("seed_command") {
        Some((_, v)) => Some(v.as_str("workspace.environments.seed_command")?.to_string()),
        None => None,
    };
    let mut services = BTreeMap::new();
    if let Some((_, svcs_node)) = map.get("services") {
        for (svc_name, (_, svc_node)) in svcs_node.as_mapping("workspace.environments.services")? {
            let smap = svc_node.as_mapping("workspace.environments.services.<name>")?;
            reject_unknown_keys(
                smap,
                &["image", "port", "env", "readiness", "resources"],
                "workspace.environments.services.<name>",
            )?;
            let image = smap
                .get("image")
                .ok_or_else(|| {
                    YamlError::at(
                        "missing-key",
                        svc_node.span,
                        format!("service `{svc_name}` requires `image`"),
                        None,
                    )
                })?
                .1
                .as_str("service image")?
                .to_string();
            let port_u32 = parse_u32_node(
                &smap
                    .get("port")
                    .ok_or_else(|| {
                        YamlError::at(
                            "missing-key",
                            svc_node.span,
                            format!("service `{svc_name}` requires `port`"),
                            None,
                        )
                    })?
                    .1,
                "service port",
            )?;
            let port = u16::try_from(port_u32).map_err(|_| {
                YamlError::at(
                    "invalid-value",
                    svc_node.span,
                    format!("service `{svc_name}` port `{port_u32}` out of range 1..=65535"),
                    None,
                )
            })?;
            let mut env = BTreeMap::new();
            if let Some((_, env_node)) = smap.get("env") {
                for (k, (_, v)) in env_node.as_mapping("service env")? {
                    let s = match &v.value {
                        YamlValue::String(s) => s.clone(),
                        YamlValue::Int(i) => i.to_string(),
                        YamlValue::Bool(b) => b.to_string(),
                        _ => {
                            return Err(YamlError::at(
                                "yaml-type",
                                v.span,
                                "service env value must be scalar",
                                None,
                            ));
                        }
                    };
                    env.insert(k.clone(), s);
                }
            }
            let readiness = if let Some((_, r_node)) = smap.get("readiness") {
                let rmap = r_node.as_mapping("service readiness")?;
                reject_unknown_keys(
                    rmap,
                    &["tcp", "tcp_port", "timeout", "timeout_secs"],
                    "service readiness",
                )?;
                let tcp_node = rmap
                    .get("tcp")
                    .or_else(|| rmap.get("tcp_port"))
                    .ok_or_else(|| {
                        YamlError::at(
                            "missing-key",
                            r_node.span,
                            "readiness requires `tcp` port",
                            None,
                        )
                    })?;
                let tcp_u32 = parse_u32_node(&tcp_node.1, "readiness.tcp")?;
                let tcp_port = u16::try_from(tcp_u32).map_err(|_| {
                    YamlError::at(
                        "invalid-value",
                        tcp_node.1.span,
                        format!("readiness tcp port `{tcp_u32}` out of range"),
                        None,
                    )
                })?;
                let timeout_secs = if let Some((_, t)) = rmap.get("timeout") {
                    u32::try_from(parse_duration_node(t, "readiness.timeout")?.0)
                        .unwrap_or(u32::MAX)
                } else if let Some((_, t)) = rmap.get("timeout_secs") {
                    parse_u32_node(t, "readiness.timeout_secs")?
                } else {
                    DEFAULT_SERVICE_READINESS_TIMEOUT_SECS
                };
                Some(EnvServiceReadiness {
                    tcp_port,
                    timeout_secs,
                })
            } else {
                None
            };
            let mut resources = EnvServiceResources::default();
            if let Some((_, res_node)) = smap.get("resources") {
                let rmap = res_node.as_mapping("service resources")?;
                reject_unknown_keys(rmap, &["cpu", "memory"], "service resources")?;
                if let Some((_, cpu)) = rmap.get("cpu") {
                    resources.cpu = match &cpu.value {
                        YamlValue::String(s) => s.clone(),
                        YamlValue::Int(i) => i.to_string(),
                        _ => {
                            return Err(YamlError::at(
                                "yaml-type",
                                cpu.span,
                                "resources.cpu must be a string or integer",
                                None,
                            ));
                        }
                    };
                }
                if let Some((_, mem)) = rmap.get("memory") {
                    resources.memory = mem.as_str("resources.memory")?.to_string();
                }
            }
            services.insert(
                svc_name.clone(),
                EnvServiceSpec {
                    image,
                    port,
                    env,
                    readiness,
                    resources,
                },
            );
        }
    }
    Ok(EnvironmentSpec {
        name: name.to_string(),
        max_total_ttl_secs,
        reset_strategy,
        seed_command,
        services,
    })
}

fn parse_metrics_config(node: &YamlNode, layer: &mut ConfigLayer) -> Result<(), YamlError> {
    let map = node.as_mapping("metrics")?;
    reject_unknown_keys(map, &["enabled"], "metrics")?;
    if let Some((_, enabled)) = map.get("enabled") {
        layer.config.metrics_enabled = enabled.as_bool("metrics.enabled")?;
        layer.explicit_metrics_enabled = true;
    }
    Ok(())
}

fn parse_merge_queue_config(node: &YamlNode, layer: &mut ConfigLayer) -> Result<(), YamlError> {
    let map = node.as_mapping("merge_queue")?;
    reject_unknown_keys(
        map,
        &["mode", "on_stale_approval", "max_repairs"],
        "merge_queue",
    )?;
    let mut cfg = MergeQueueConfig {
        max_repairs: DEFAULT_MERGE_QUEUE_MAX_REPAIRS,
        ..MergeQueueConfig::default()
    };
    if let Some((_, mode)) = map.get("mode") {
        cfg.mode = match mode.as_str("merge_queue.mode")? {
            "pr_api_strict" => MergeQueueMode::PrApiStrict,
            "external" => MergeQueueMode::External,
            "manual_pr_merge" => MergeQueueMode::ManualPrMerge,
            other => {
                return Err(YamlError::at(
                    "invalid-value",
                    mode.span,
                    format!(
                        "unknown merge_queue.mode `{other}`; expected `pr_api_strict`, `external`, or `manual_pr_merge`"
                    ),
                    None,
                ));
            }
        };
        layer.explicit_merge_queue_fields.insert("mode".to_string());
    }
    if let Some((_, stale)) = map.get("on_stale_approval") {
        cfg.on_stale_approval = match stale.as_str("merge_queue.on_stale_approval")? {
            "sync_before_approval" => StaleApprovalPolicy::SyncBeforeApproval,
            "require_reapproval" => StaleApprovalPolicy::RequireReapproval,
            other => {
                return Err(YamlError::at(
                    "invalid-value",
                    stale.span,
                    format!(
                        "unknown merge_queue.on_stale_approval `{other}`; expected `sync_before_approval` or `require_reapproval`"
                    ),
                    None,
                ));
            }
        };
        layer
            .explicit_merge_queue_fields
            .insert("on_stale_approval".to_string());
    }
    if let Some((_, mr)) = map.get("max_repairs") {
        cfg.max_repairs = parse_u32_node(mr, "merge_queue.max_repairs")?;
        layer
            .explicit_merge_queue_fields
            .insert("max_repairs".to_string());
    }
    layer.config.merge_queue = cfg;
    Ok(())
}

fn parse_adoption_config(node: &YamlNode, layer: &mut ConfigLayer) -> Result<(), YamlError> {
    let map = node.as_mapping("adoption")?;
    reject_unknown_keys(map, &["level"], "adoption")?;
    if let Some((_, lvl)) = map.get("level") {
        let v = parse_u32_node(lvl, "adoption.level")?;
        if v > u32::from(MAX_ADOPTION_LEVEL) {
            return Err(YamlError::at(
                "invalid-value",
                lvl.span,
                format!("adoption.level `{v}` exceeds maximum `{MAX_ADOPTION_LEVEL}`"),
                None,
            ));
        }
        layer.config.adoption_level = Some(u8::try_from(v).unwrap_or(MAX_ADOPTION_LEVEL));
        layer.explicit_adoption_level = true;
    }
    Ok(())
}

fn parse_server_routing_config(node: &YamlNode, layer: &mut ConfigLayer) -> Result<(), YamlError> {
    let smap = node.as_mapping("server")?;
    reject_unknown_keys(smap, &["ingestion"], "server")?;
    let Some((_, ing)) = smap.get("ingestion") else {
        return Ok(());
    };
    let imap = ing.as_mapping("server.ingestion")?;
    reject_unknown_keys(imap, &["routing"], "server.ingestion")?;
    let Some((_, routing)) = imap.get("routing") else {
        return Ok(());
    };
    for item in routing.as_seq("server.ingestion.routing")? {
        let rmap = item.as_mapping("server.ingestion.routing[]")?;
        reject_unknown_keys(
            rmap,
            &["match", "project_id", "workflow", "priority", "input_map"],
            "server.ingestion.routing[]",
        )?;
        let mut rmatch = IngestionRouteMatch::default();
        if let Some((_, mnode)) = rmap.get("match") {
            let mmap = mnode.as_mapping("server.ingestion.routing[].match")?;
            reject_unknown_keys(
                mmap,
                &["source", "repo_or_project", "labels", "issue_type"],
                "server.ingestion.routing[].match",
            )?;
            if let Some((_, src)) = mmap.get("source") {
                rmatch.source = Some(match src.as_str("match.source")? {
                    "github" => WorkItemSource::Github,
                    "jira" => WorkItemSource::Jira,
                    "sentry" => WorkItemSource::Sentry,
                    "datadog" => WorkItemSource::Datadog,
                    "snyk" => WorkItemSource::Snyk,
                    "zendesk" => WorkItemSource::Zendesk,
                    "schedule" => WorkItemSource::Schedule,
                    other => {
                        return Err(YamlError::at(
                            "invalid-value",
                            src.span,
                            format!("unknown ingestion source `{other}`"),
                            None,
                        ));
                    }
                });
            }
            if let Some((_, rp)) = mmap.get("repo_or_project") {
                rmatch.repo_or_project = Some(rp.as_str("match.repo_or_project")?.to_string());
            }
            if let Some((_, labels)) = mmap.get("labels") {
                for l in labels.as_seq("match.labels")? {
                    rmatch.labels.push(l.as_str("match.labels[]")?.to_string());
                }
            }
            if let Some((_, it)) = mmap.get("issue_type") {
                rmatch.issue_type = Some(it.as_str("match.issue_type")?.to_string());
            }
        }
        let project_id = rmap
            .get("project_id")
            .ok_or_else(|| {
                YamlError::at(
                    "missing-key",
                    item.span,
                    "ingestion route requires `project_id`",
                    None,
                )
            })?
            .1
            .as_str("route.project_id")?
            .to_string();
        let workflow = rmap
            .get("workflow")
            .ok_or_else(|| {
                YamlError::at(
                    "missing-key",
                    item.span,
                    "ingestion route requires `workflow`",
                    None,
                )
            })?
            .1
            .as_str("route.workflow")?
            .to_string();
        let priority = match rmap.get("priority") {
            Some((_, p)) => match p.as_str("route.priority")?.to_ascii_lowercase().as_str() {
                "urgent" | "p0" => WorkItemPriority::Urgent,
                "high" | "p1" => WorkItemPriority::High,
                "normal" | "p2" => WorkItemPriority::Normal,
                "low" | "p3" => WorkItemPriority::Low,
                other => {
                    return Err(YamlError::at(
                        "invalid-value",
                        p.span,
                        format!("unknown ingestion priority `{other}`"),
                        None,
                    ));
                }
            },
            None => WorkItemPriority::Normal,
        };
        let mut input_map = BTreeMap::new();
        if let Some((_, imap_node)) = rmap.get("input_map") {
            for (k, (_, v)) in imap_node.as_mapping("route.input_map")? {
                input_map.insert(k.clone(), v.as_str("route.input_map value")?.to_string());
            }
        }
        layer.config.ingestion_routes.push(IngestionRouteRule {
            r#match: rmatch,
            project_id,
            workflow,
            priority,
            input_map,
        });
    }
    Ok(())
}

fn parse_hooks(node: &YamlNode, hooks: &mut HooksConfig) -> Result<(), YamlError> {
    let map = node.as_mapping("hooks")?;
    reject_unknown_keys(
        map,
        &["before", "after", "failed", "finished", "attention"],
        "hooks",
    )?;
    if let Some((_, s)) = map.get("before") {
        hooks.before = parse_hook_steps(s, true)?;
    }
    if let Some((_, s)) = map.get("after") {
        hooks.after = parse_hook_steps(s, true)?;
    }
    if let Some((_, s)) = map.get("failed") {
        hooks.failed = parse_hook_steps(s, false)?;
    }
    if let Some((_, s)) = map.get("finished") {
        hooks.finished = parse_hook_steps(s, false)?;
    }
    if let Some((_, s)) = map.get("attention") {
        hooks.attention = parse_hook_steps(s, false)?;
    }
    Ok(())
}

fn parse_hook_steps(node: &YamlNode, allow_if_fails: bool) -> Result<Vec<HookStep>, YamlError> {
    let mut out = Vec::new();
    for item in node.as_seq("hook steps")? {
        let map = item.as_mapping("hook step")?;
        if allow_if_fails {
            reject_unknown_keys(map, &["run", "if_fails", "timeout"], "hook step")?;
        } else {
            if let Some((kspan, _)) = map.get("if_fails") {
                return Err(YamlError::at(
                    "hook-if-fails",
                    *kspan,
                    "`if_fails` is only permitted on `before` and `after` hooks",
                    Some("remove `if_fails` from this terminal/attention hook".to_string()),
                ));
            }
            reject_unknown_keys(map, &["run", "timeout"], "hook step")?;
        }
        let run_node = map.get("run").ok_or_else(|| {
            YamlError::at("missing-key", item.span, "hook step requires `run`", None)
        })?;
        let run = CommandName::parse(run_node.1.as_str("hook.run")?)
            .map_err(|e| YamlError::at("invalid-id", run_node.1.span, e.to_string(), None))?;
        let if_fails = match map.get("if_fails") {
            Some((_, f)) => match f.as_str("hook.if_fails")? {
                "stop" => HookFailPolicy::Stop,
                "continue" => HookFailPolicy::Continue,
                other => {
                    return Err(YamlError::at(
                        "invalid-value",
                        f.span,
                        format!(
                            "unknown `if_fails` value `{other}`; expected `stop` or `continue`"
                        ),
                        None,
                    ));
                }
            },
            None => {
                if allow_if_fails {
                    HookFailPolicy::Stop
                } else {
                    HookFailPolicy::Continue
                }
            }
        };
        let timeout = match map.get("timeout") {
            Some((_, t)) => parse_duration_node(t, "hook.timeout")?,
            None => default_hook_timeout(),
        };
        out.push(HookStep {
            run,
            if_fails,
            timeout,
        });
    }
    Ok(out)
}

fn parse_forge(
    node: &YamlNode,
    scope: ConfigScope,
    layer: &mut ConfigLayer,
) -> Result<(), YamlError> {
    let map = node.as_mapping("forge")?;
    reject_unknown_keys(
        map,
        &["kind", "title", "remote", "repo", "poll", "token"],
        "forge",
    )?;
    if let Some((_, k)) = map.get("kind") {
        layer.config.forge.kind = k.as_str("forge.kind")?.to_string();
        layer.explicit_forge_fields.insert("kind".to_string());
    }
    if let Some((_, t)) = map.get("title") {
        layer.config.forge.title = Some(t.as_str("forge.title")?.to_string());
        layer.explicit_forge_fields.insert("title".to_string());
    }
    if let Some((_, r)) = map.get("remote") {
        layer.config.forge.remote = r.as_str("forge.remote")?.to_string();
        layer.explicit_forge_fields.insert("remote".to_string());
    }
    if let Some((_, r)) = map.get("repo") {
        layer.config.forge.repo = Some(r.as_str("forge.repo")?.to_string());
        layer.explicit_forge_fields.insert("repo".to_string());
    }
    if let Some((_, p)) = map.get("poll") {
        layer.config.forge.poll = parse_duration_node(p, "forge.poll")?;
        layer.explicit_forge_fields.insert("poll".to_string());
    }
    if let Some((key_span, tok)) = map.get("token") {
        if scope == ConfigScope::Project {
            return Err(YamlError::at(
                "config_project_forge_token",
                *key_span,
                "project configuration cannot set `forge.token`",
                Some(
                    "configure `forge.token` in machine, organization, or person config instead"
                        .to_string(),
                ),
            ));
        }
        layer.config.forge.token = Some(parse_secret_source(tok)?);
        layer.explicit_forge_fields.insert("token".to_string());
    }
    Ok(())
}

fn parse_pricing_config(
    node: &YamlNode,
    scope: ConfigScope,
    layer: &mut ConfigLayer,
) -> Result<(), YamlError> {
    if scope == ConfigScope::Project {
        return Err(YamlError::at(
            "config_project_pricing",
            node.span,
            "project configuration cannot override `pricing`",
            Some(
                "configure `pricing` in machine, organization, or person config instead"
                    .to_string(),
            ),
        ));
    }
    let map = node.as_mapping("pricing")?;
    reject_unknown_keys(map, &["weighted_tokens_per_cent", "models"], "pricing")?;
    if let Some((_, rate_node)) = map.get("weighted_tokens_per_cent") {
        let rate = rate_node.as_u64("pricing.weighted_tokens_per_cent")?;
        if rate == 0 {
            return Err(YamlError::at(
                "invalid-value",
                rate_node.span,
                "`pricing.weighted_tokens_per_cent` must be greater than zero",
                None,
            ));
        }
        layer.config.pricing.weighted_tokens_per_cent = Some(rate);
        layer.explicit_pricing_weighted_tokens = true;
    }
    if let Some((_, models_node)) = map.get("models") {
        let mmap = models_node.as_mapping("pricing.models")?;
        for (model_id, (kspan, val_node)) in mmap {
            let trimmed = model_id.trim();
            if trimmed.is_empty() {
                return Err(YamlError::at(
                    "invalid-value",
                    *kspan,
                    "pricing model key cannot be empty",
                    None,
                ));
            }
            let cents = val_node.as_u64("pricing.models.<model>")?;
            layer
                .config
                .pricing
                .models
                .insert(trimmed.to_string(), cents);
        }
    }
    Ok(())
}

fn parse_knowledge_sources(
    node: &YamlNode,
    scope: ConfigScope,
    cfg: &mut Config,
) -> Result<(), YamlError> {
    let map = node.as_mapping("knowledge")?;
    reject_unknown_keys(map, &["sources"], "knowledge")?;
    if let Some((sources_span, sources)) = map.get("sources") {
        let smap = sources.as_mapping("knowledge.sources")?;
        let mut first_entry_span = None;
        for (id_s, (kspan, src_node)) in smap {
            let sid = SourceId::parse(id_s)
                .map_err(|e| YamlError::at("invalid-id", *kspan, e.to_string(), None))?;
            let src_map = src_node.as_mapping("knowledge source")?;
            if let Some((kind_span, kind_node)) = src_map.get("kind") {
                let kind = kind_node.as_str("knowledge source kind")?;
                if kind == "local" && scope == ConfigScope::Project {
                    return Err(YamlError::at(
                        "knowledge-local-project",
                        *kind_span,
                        "`kind: local` knowledge sources are forbidden in project `.yunta/config.yaml`",
                        Some("declare `kind: local` in the person config layer or use `kind: git`".to_string()),
                    ));
                }
                if kind == "rag" {
                    cfg.knowledge_rag_sources.insert(sid.clone());
                }
            }
            cfg.knowledge_sources.insert(sid);
            first_entry_span.get_or_insert(*kspan);
        }
        return Err(YamlError::at(
            "unsupported-feature",
            first_entry_span.unwrap_or(*sources_span),
            "YAML `knowledge.sources` declarations are not yet loaded into knowledge or RAG registries and are rejected fail-closed",
            Some("remove `knowledge.sources` from YAML until declarative registry loading is enabled".to_string()),
        ));
    }
    Ok(())
}

/// Returns `true` when `raw` contains a parent-directory (`..`) segment (including inside
/// brace alternations) or control characters.
fn has_unsafe_path_components(raw: &str) -> bool {
    if raw.chars().any(|c| c.is_control()) {
        return true;
    }
    raw.split(['/', '\\', '{', '}', ','])
        .any(|seg| seg.trim() == "..")
}

/// Lexically normalizes a path/glob allowlist entry, rejecting any `..` traversal or control chars.
fn normalize_allow_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || has_unsafe_path_components(trimmed) {
        return None;
    }
    let leading_slash = trimmed.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return if leading_slash {
            Some("/".to_string())
        } else {
            None
        };
    }
    let joined = parts.join("/");
    if leading_slash {
        Some(format!("/{joined}"))
    } else {
        Some(joined)
    }
}

fn has_glob_meta(s: &str) -> bool {
    #[cfg(feature = "full")]
    {
        crate::shell::has_glob_meta(s)
    }
    #[cfg(not(feature = "full"))]
    {
        s.bytes()
            .any(|b| matches!(b, b'*' | b'?' | b'[' | b']' | b'{' | b'}'))
    }
}

/// Returns `true` if `candidate` is equal to or strictly narrower than `upper`
/// for command allowlist rules, rejecting shell chaining/substitutions and
/// wildcard widening (e.g. `cargo ?` -> `cargo *`).
fn command_rule_subsumed_by(candidate: &str, upper: &str) -> bool {
    #[cfg(feature = "full")]
    {
        crate::shell::command_rule_subsumed_by(candidate, upper)
    }
    #[cfg(not(feature = "full"))]
    {
        candidate == upper
    }
}

/// Returns `true` if `candidate` path/glob is equal to or strictly inside `upper`
/// for read/scope allowlist narrowing, rejecting `..` traversals and wildcard widening
/// (such as `src/*` -> `src/**` or `src/a?` -> `src/a*`).
fn path_allow_subsumed_by(candidate: &str, upper: &str) -> bool {
    let (Some(c), Some(u)) = (normalize_allow_path(candidate), normalize_allow_path(upper)) else {
        return false;
    };
    if c == u {
        return true;
    }
    if c.contains("**") && !u.contains("**") {
        return false;
    }
    if !has_glob_meta(&c) {
        if has_glob_meta(&u) {
            return crate::expr::glob_matches_literal_sep(&u, &c).unwrap_or(false);
        }
        if u == "/" {
            return c.starts_with('/');
        }
        return c
            .strip_prefix(u.as_str())
            .is_some_and(|rest| rest.starts_with('/'));
    }
    // Candidate itself contains wildcards: only allow when `u` is a recursive `/**` root,
    // a plain directory prefix, or a single-segment `/*` with the same parent and no nested `/`.
    if u == "**" {
        return true;
    }
    if u == "/" {
        return c.starts_with('/');
    }
    if let Some(prefix) = u.strip_suffix("/**") {
        if !has_glob_meta(prefix) {
            if prefix.is_empty() {
                return c.starts_with('/');
            }
            return c == prefix || c.starts_with(&format!("{prefix}/"));
        }
    }
    if !has_glob_meta(&u) {
        return c.starts_with(&format!("{u}/"));
    }
    if let Some(prefix) = u.strip_suffix("/*") {
        if !has_glob_meta(prefix) {
            if let Some(rest) = c.strip_prefix(&format!("{prefix}/")) {
                return !rest.contains('/') && !rest.contains("**");
            }
        }
    }
    false
}

/// Built-in credential directories denied across all confinement read modes.
pub const KNOWN_CREDENTIAL_DIRS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".config/gh",
    ".config/gcloud",
    ".docker",
    ".gradle/init.d",
    ".yunta",
    "Library/Keychains",
];

/// Built-in home-relative credential files denied across all confinement read modes.
pub const KNOWN_CREDENTIAL_FILES: &[&str] = &[
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".git-credentials",
    ".gradle/gradle.properties",
    ".gradle/init.gradle",
    ".gradle/init.gradle.kts",
    ".m2/settings.xml",
    ".m2/settings-security.xml",
    ".netrc",
    ".npmrc",
    ".pypirc",
];

/// Closed allowlist of home-relative toolchain directories that untrusted project
/// configuration (`ConfigScope::Project`) may list in `permissions.read.allow` when no
/// upper trusted layer (`machine`, `organization`, or `person`) defines a `read.allow` ceiling.
pub const KNOWN_PROJECT_TOOLCHAIN_READ_DIRS: &[&str] = &[
    ".cargo",
    ".rustup",
    ".nvm",
    ".fnm",
    ".pyenv",
    ".volta",
    ".bun",
    ".asdf",
    ".local/share/mise",
    "go",
    ".npm",
    ".pnpm-store",
    ".cache/uv",
    ".cache/pip",
    ".local/bin",
    ".m2",
    ".gradle",
    ".rbenv",
];

fn normalize_home_relative_segments(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("$HOME/"))
        .or_else(|| trimmed.strip_prefix("${HOME}/"))?;
    let mut parts = Vec::new();
    for seg in rest.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn matches_home_subpath(norm: &str, prefix: &str) -> bool {
    norm == prefix
        || norm
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn is_unsafe_project_read_allow(raw: &str) -> bool {
    if has_unsafe_path_components(raw)
        || raw
            .chars()
            .any(|c| matches!(c, '*' | '?' | '[' | ']' | '{' | '}'))
    {
        return true;
    }
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty()
        || trimmed == "/"
        || trimmed == "~"
        || trimmed == "$HOME"
        || trimmed == "${HOME}"
        || trimmed == "."
    {
        return true;
    }
    if let Some(norm) = normalize_home_relative_segments(trimmed) {
        for forbidden in KNOWN_CREDENTIAL_DIRS
            .iter()
            .copied()
            .chain(KNOWN_CREDENTIAL_FILES.iter().copied())
        {
            if matches_home_subpath(&norm, forbidden) {
                return true;
            }
        }
    }
    false
}

/// Returns `true` only when `raw` is a safe home-relative path inside
/// [`KNOWN_PROJECT_TOOLCHAIN_READ_DIRS`] and does not target a credential file such as
/// `~/.cargo/credentials.toml`.
fn is_allowed_unceilinged_project_read_allow(raw: &str) -> bool {
    if is_unsafe_project_read_allow(raw) {
        return false;
    }
    let Some(norm) = normalize_home_relative_segments(raw) else {
        return false;
    };
    KNOWN_PROJECT_TOOLCHAIN_READ_DIRS
        .iter()
        .any(|allowed| matches_home_subpath(&norm, allowed))
}

fn is_safe_project_skill_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || has_unsafe_path_components(trimmed)
        || trimmed.starts_with('~')
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.starts_with("$HOME")
        || trimmed.starts_with("${HOME}")
    {
        return false;
    }
    // Reject Windows drive prefixes such as `C:\...` or `C:/...`.
    let bytes = trimmed.as_bytes();
    !(bytes.len() >= 2
        && bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(1) == Some(&b':'))
}

/// Semantics of `0` for numeric ceiling keys in [`LimitsConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZeroLimitSemantics {
    /// `0` means unbounded or fallback to runtime default; a lower layer passing `0` can never
    /// erase a positive ceiling, while a positive lower value tightens an upper `0`.
    ZeroIsUnbounded,
    /// `0` is the strictest possible cap (for example zero allowed visits, calls, or knowledge
    /// lookups); plain `min` is always monotonic in both directions.
    ZeroIsStrictest,
}

fn merge_u64_ceiling(
    explicit: &BTreeSet<String>,
    had: &mut BTreeSet<String>,
    key: &str,
    dst: &mut u64,
    src: u64,
    semantics: ZeroLimitSemantics,
    is_project: bool,
) {
    if !explicit.contains(key) {
        return;
    }
    let already_capped = !had.insert(key.to_string()) || is_project;
    if !already_capped {
        *dst = src;
        return;
    }
    match semantics {
        ZeroLimitSemantics::ZeroIsUnbounded => {
            if *dst == 0 {
                *dst = src;
            } else if src > 0 {
                *dst = (*dst).min(src);
            }
        }
        ZeroLimitSemantics::ZeroIsStrictest => {
            *dst = (*dst).min(src);
        }
    }
}

fn merge_u32_ceiling(
    explicit: &BTreeSet<String>,
    had: &mut BTreeSet<String>,
    key: &str,
    dst: &mut u32,
    src: u32,
    semantics: ZeroLimitSemantics,
    is_project: bool,
) {
    if !explicit.contains(key) {
        return;
    }
    let already_capped = !had.insert(key.to_string()) || is_project;
    if !already_capped {
        *dst = src;
        return;
    }
    match semantics {
        ZeroLimitSemantics::ZeroIsUnbounded => {
            if *dst == 0 {
                *dst = src;
            } else if src > 0 {
                *dst = (*dst).min(src);
            }
        }
        ZeroLimitSemantics::ZeroIsStrictest => {
            *dst = (*dst).min(src);
        }
    }
}

/// Returns the trust precedence rank of a configuration layer (`Machine(3) > Organization(2) > Person(1) > Project/None(0)`).
#[must_use]
pub const fn scope_rank(scope: Option<ConfigScope>) -> u8 {
    match scope {
        Some(ConfigScope::Machine) => 3,
        Some(ConfigScope::Organization) => 2,
        Some(ConfigScope::Person) => 1,
        Some(ConfigScope::Project | ConfigScope::RunFlags) | None => 0,
    }
}

/// Compares two [`ProviderConfig`] entries excluding their `source_scope` provenance.
#[must_use]
fn provider_config_equivalent(a: &ProviderConfig, b: &ProviderConfig) -> bool {
    a.cli == b.cli
        && a.acp == b.acp
        && a.command == b.command
        && a.hosts == b.hosts
        && a.env == b.env
        && a.secrets == b.secrets
        && a.gateway == b.gateway
}

/// Returns every built-in [`KnownCli`] targeted or aliased by `(id, cfg)` across `cfg.cli`,
/// `KnownCli::lookup(id)`, and the case-insensitive executable basenames of `cfg.command` and
/// `cfg.acp` (stripping `.exe`, `.cmd`, and `.bat`).
#[must_use]
pub fn provider_aliased_clis(id: &ProviderId, cfg: &ProviderConfig) -> Vec<KnownCli> {
    let mut clis = Vec::new();
    let mut push_unique = |cli: KnownCli| {
        if !clis.contains(&cli) {
            clis.push(cli);
        }
    };
    if let Some(cli) = cfg.cli {
        push_unique(cli);
    }
    if let Some(cli) = KnownCli::lookup(&id.as_str().to_ascii_lowercase()) {
        push_unique(cli);
    }
    for argv in [&cfg.command, &cfg.acp] {
        if let Some(first) = argv.first() {
            let base = first
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(first.as_str())
                .trim()
                .to_ascii_lowercase();
            let stem = base
                .strip_suffix(".exe")
                .or_else(|| base.strip_suffix(".cmd"))
                .or_else(|| base.strip_suffix(".bat"))
                .unwrap_or(&base);
            if let Some(cli) = KnownCli::lookup(stem) {
                push_unique(cli);
            }
        }
    }
    clis
}

/// Resolves layers ordered from most general (machine) to nearest (project / run flags),
/// enforcing shrinking ceilings, monotonically rising `ask`, and 4-tier provider gateway lock-in.
pub fn resolve_layers(layers: &[ConfigLayer]) -> Config {
    let mut out = Config::default();
    let mut had_limit_ceiling: BTreeSet<String> = BTreeSet::new();
    let mut had_network_ceiling = false;
    let mut had_env_pass_ceiling = false;
    let mut had_read_mode_ceiling = false;
    let mut had_read_allow_ceiling = false;
    let mut had_commands_allow_ceiling = false;
    let mut had_scope_requests_mode_ceiling = false;
    let mut had_scope_requests_allow_ceiling = false;
    let mut had_scope_requests_max_files_ceiling = false;
    let mut had_org_pricing = false;
    let mut gateway_ranks: BTreeMap<GatewayId, u8> = BTreeMap::new();
    let mut secret_ranks: BTreeMap<SecretName, u8> = BTreeMap::new();
    let mut provider_ranks: BTreeMap<ProviderId, u8> = BTreeMap::new();
    let mut cli_binding_ranks: BTreeMap<KnownCli, u8> = BTreeMap::new();

    for layer in layers {
        let c = &layer.config;
        let layer_scope = layer.scope;
        let layer_rank = scope_rank(layer_scope);
        let is_project_layer = layer_scope == Some(ConfigScope::Project);
        if layer.explicit_project_base || c.project_base != "main" {
            out.project_base = c.project_base.clone();
        }
        out.commands.extend(c.commands.clone());
        if !c.guards.is_empty() {
            out.guards = c.guards.clone();
        }
        if !c.judges.is_empty() {
            out.judges = c.judges.clone();
        }
        if !c.silencers.is_empty() {
            out.silencers = c.silencers.clone();
        }

        // Gateways: project layers cannot define gateways; strictly lower trusted layers cannot
        // overwrite an upper-tier gateway definition.
        if !is_project_layer {
            for (gid, gw) in &c.gateways {
                let eff_scope = gw.source_scope.or(layer_scope);
                let eff_rank = scope_rank(eff_scope);
                if eff_rank == 0 {
                    continue;
                }
                if gateway_ranks
                    .get(gid)
                    .copied()
                    .is_some_and(|existing_rank| existing_rank > eff_rank)
                {
                    continue;
                }
                let mut stored = gw.clone();
                stored.source_scope = eff_scope;
                out.gateways.insert(gid.clone(), stored);
                gateway_ranks.insert(gid.clone(), eff_rank);
            }
        }

        // Secrets: project layers cannot define secret sources; strictly lower trusted layers
        // cannot overwrite a secret already defined at a strictly higher rank and referenced by
        // a higher-rank gateway's `auth.secret` (lower layers may still supply it when absent above).
        if !is_project_layer {
            for (sname, src) in &c.secrets {
                let pinned_above = secret_ranks
                    .get(sname)
                    .copied()
                    .is_some_and(|sr| sr > layer_rank)
                    && out.gateways.iter().any(|(gid, gw)| {
                        gateway_ranks.get(gid).copied().unwrap_or(0) > layer_rank
                            && gw.auth.as_ref().is_some_and(|a| &a.secret == sname)
                    });
                if pinned_above {
                    continue;
                }
                out.secrets.insert(sname.clone(), src.clone());
                secret_ranks.insert(sname.clone(), layer_rank);
            }
        }

        // Providers: enforce same-id gateway lock-in and CLI-kind lower-rank alias/shadowing
        // defense across all four configuration tiers.
        for (id, raw_pcfg) in &c.providers {
            let eff_scope = if is_project_layer {
                Some(ConfigScope::Project)
            } else {
                raw_pcfg.source_scope.or(layer_scope)
            };
            let eff_rank = scope_rank(eff_scope);
            let mut pcfg = raw_pcfg.clone();
            pcfg.source_scope = eff_scope;
            if is_project_layer {
                pcfg.gateway = None;
            }
            let aliased_clis = provider_aliased_clis(id, &pcfg);
            let existing_rank = provider_ranks.get(id).copied().unwrap_or(0);

            // Strictly lower-rank layers cannot mutate an existing gateway-bound provider.
            let same_id_locked = out
                .providers
                .get(id)
                .is_some_and(|existing| existing.gateway.is_some())
                && existing_rank > eff_rank;
            if same_id_locked {
                if is_project_layer {
                    out.gateway_violations.push(ConfigGatewayViolation {
                        rule: "config_project_provider_bypasses_gateway".to_string(),
                        provider: id.clone(),
                        message: format!(
                            "project provider `{id}` cannot override trusted gateway-bound provider `{id}`"
                        ),
                        project_scoped: true,
                    });
                }
                continue;
            }

            // Strictly lower-rank providers targeting any upper gateway-bound CLI inherit the
            // unique upper provider (without deleting an existing higher-rank entry) or record a
            // violation when the upper binding is ambiguous or conflicts across multiple CLIs.
            let bound_upper: Vec<(KnownCli, u8)> = aliased_clis
                .iter()
                .copied()
                .filter_map(|cli| {
                    cli_binding_ranks
                        .get(&cli)
                        .copied()
                        .filter(|&upper_rank| eff_rank < upper_rank)
                        .map(|upper_rank| (cli, upper_rank))
                })
                .collect();
            if let Some(&(first_cli, first_upper_rank)) = bound_upper.first() {
                if is_project_layer {
                    out.gateway_violations.push(ConfigGatewayViolation {
                        rule: "config_project_provider_bypasses_gateway".to_string(),
                        provider: id.clone(),
                        message: format!(
                            "project provider `{id}` aliases trusted gateway-bound CLI `{}`",
                            first_cli.profile().id
                        ),
                        project_scoped: true,
                    });
                    if existing_rank <= eff_rank {
                        if bound_upper.len() == 1 {
                            match out.cli_gateway_bindings.get(&first_cli).cloned() {
                                Some(CliGatewayResolution::Unique {
                                    provider: upper_id, ..
                                }) => {
                                    if let Some(upper_cfg) = out.providers.get(&upper_id).cloned() {
                                        out.providers.insert(id.clone(), upper_cfg);
                                        provider_ranks.insert(id.clone(), first_upper_rank);
                                    }
                                }
                                Some(CliGatewayResolution::Ambiguous { .. }) | None => {
                                    out.providers.remove(id);
                                    provider_ranks.remove(id);
                                }
                            }
                        } else {
                            out.providers.remove(id);
                            provider_ranks.remove(id);
                        }
                    }
                } else if existing_rank > eff_rank {
                    // Preserve an existing higher-rank provider entry when a lower trusted layer
                    // redeclares the same id.
                } else if bound_upper.len() == 1 {
                    match out.cli_gateway_bindings.get(&first_cli).cloned() {
                        Some(CliGatewayResolution::Unique {
                            provider: upper_id, ..
                        }) => {
                            if let Some(upper_cfg) = out.providers.get(&upper_id).cloned() {
                                out.providers.insert(id.clone(), upper_cfg);
                                provider_ranks.insert(id.clone(), first_upper_rank);
                            }
                        }
                        Some(CliGatewayResolution::Ambiguous { profiles, .. }) => {
                            out.providers.remove(id);
                            provider_ranks.remove(id);
                            let profile_list = profiles
                                .iter()
                                .map(|p| p.as_str())
                                .collect::<Vec<_>>()
                                .join(", ");
                            out.gateway_violations.push(ConfigGatewayViolation {
                                rule: "ambiguous_cli_gateway_binding".to_string(),
                                provider: id.clone(),
                                message: format!(
                                    "provider alias `{id}` for CLI `{}` cannot inherit across multiple upper gateway profiles ({profile_list}); select an explicit profile",
                                    first_cli.profile().id
                                ),
                                project_scoped: false,
                            });
                        }
                        None => {}
                    }
                } else {
                    out.providers.remove(id);
                    provider_ranks.remove(id);
                    let clis_list = bound_upper
                        .iter()
                        .map(|(c, _)| c.profile().id)
                        .collect::<Vec<_>>()
                        .join(", ");
                    out.gateway_violations.push(ConfigGatewayViolation {
                        rule: "ambiguous_cli_gateway_binding".to_string(),
                        provider: id.clone(),
                        message: format!(
                            "provider alias `{id}` matches multiple upper gateway-bound CLIs ({clis_list}); select an explicit profile"
                        ),
                        project_scoped: false,
                    });
                }
                continue;
            }

            // Insert/update provider normally and update CLI-kind gateway bindings for trusted layers.
            out.providers.insert(id.clone(), pcfg.clone());
            provider_ranks.insert(id.clone(), eff_rank);

            if eff_rank >= 1 && pcfg.gateway.is_some() {
                for cli in aliased_clis {
                    let canonical_id = cli.profile().id;
                    let existing_rank = cli_binding_ranks.get(&cli).copied();
                    match existing_rank {
                        Some(r_existing) if r_existing > eff_rank => {}
                        None => {
                            out.cli_gateway_bindings.insert(
                                cli,
                                CliGatewayResolution::Unique {
                                    provider: id.clone(),
                                    source_scope: eff_scope,
                                },
                            );
                            cli_binding_ranks.insert(cli, eff_rank);
                        }
                        Some(r_existing) if r_existing < eff_rank => {
                            out.cli_gateway_bindings.insert(
                                cli,
                                CliGatewayResolution::Unique {
                                    provider: id.clone(),
                                    source_scope: eff_scope,
                                },
                            );
                            cli_binding_ranks.insert(cli, eff_rank);
                        }
                        Some(_) => {
                            // Same trusted tier: order-independent canonical-id precedence and
                            // equivalence check before transitioning to `Ambiguous`.
                            let current = out.cli_gateway_bindings.get(&cli).cloned();
                            match current {
                                Some(CliGatewayResolution::Unique {
                                    provider: existing_id,
                                    source_scope: existing_scope,
                                }) => {
                                    if existing_id == *id {
                                        // Same id re-inserted at same rank.
                                    } else if existing_id.as_str() == canonical_id {
                                        // Canonical id already owns this rank.
                                    } else if id.as_str() == canonical_id {
                                        out.cli_gateway_bindings.insert(
                                            cli,
                                            CliGatewayResolution::Unique {
                                                provider: id.clone(),
                                                source_scope: eff_scope,
                                            },
                                        );
                                    } else if out
                                        .providers
                                        .get(&existing_id)
                                        .is_some_and(|e| provider_config_equivalent(e, &pcfg))
                                    {
                                        // Equivalent profiles at the same tier keep `Unique`.
                                    } else {
                                        let mut profiles = vec![existing_id, id.clone()];
                                        profiles.sort();
                                        profiles.dedup();
                                        out.cli_gateway_bindings.insert(
                                            cli,
                                            CliGatewayResolution::Ambiguous {
                                                profiles,
                                                source_scope: existing_scope.or(eff_scope),
                                            },
                                        );
                                    }
                                }
                                Some(CliGatewayResolution::Ambiguous {
                                    mut profiles,
                                    source_scope: existing_scope,
                                }) => {
                                    if id.as_str() == canonical_id {
                                        // Order-independent: canonical id wins even when seen after
                                        // multiple non-canonical profiles at the same tier.
                                        out.cli_gateway_bindings.insert(
                                            cli,
                                            CliGatewayResolution::Unique {
                                                provider: id.clone(),
                                                source_scope: eff_scope,
                                            },
                                        );
                                    } else {
                                        profiles.push(id.clone());
                                        profiles.sort();
                                        profiles.dedup();
                                        out.cli_gateway_bindings.insert(
                                            cli,
                                            CliGatewayResolution::Ambiguous {
                                                profiles,
                                                source_scope: existing_scope.or(eff_scope),
                                            },
                                        );
                                    }
                                }
                                None => {
                                    out.cli_gateway_bindings.insert(
                                        cli,
                                        CliGatewayResolution::Unique {
                                            provider: id.clone(),
                                            source_scope: eff_scope,
                                        },
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        out.runners.extend(c.runners.clone());
        out.mcp.extend(c.mcp.clone());
        out.knowledge_sources
            .extend(c.knowledge_sources.iter().cloned());
        out.knowledge_rag_sources
            .extend(c.knowledge_rag_sources.iter().cloned());

        // `ask` only rises across layers; untrusted project config cannot widen `loads` to `person`.
        if layer.explicit_default_ask {
            out.default_ask = out.default_ask.max(c.default_ask);
        }
        if layer.explicit_default_loads
            && (layer.scope != Some(ConfigScope::Project) || c.default_loads != LoadsPolicy::Person)
        {
            out.default_loads = c.default_loads;
        }

        out.limits.strict_token_budget |= c.limits.strict_token_budget;
        if let Some(tokens) = c.limits.downstream_tokens {
            out.limits.downstream_tokens =
                Some(tokens.max(out.limits.downstream_tokens.unwrap_or_default()));
        }
        // Ceilings: first explicit trusted layer establishes the ceiling; subsequent lower layers
        // and untrusted project layers only shrink (treating built-in defaults as the initial
        // ceiling for project scope when no upper layer set the key).
        merge_u64_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "weighted_tokens_per_run",
            &mut out.limits.weighted_tokens_per_run,
            c.limits.weighted_tokens_per_run,
            ZeroLimitSemantics::ZeroIsUnbounded,
            is_project_layer,
        );
        merge_u64_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "weighted_tokens_per_session",
            &mut out.limits.weighted_tokens_per_session,
            c.limits.weighted_tokens_per_session,
            ZeroLimitSemantics::ZeroIsUnbounded,
            is_project_layer,
        );
        merge_u32_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "visits",
            &mut out.limits.visits,
            c.limits.visits,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        merge_u32_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "call_depth",
            &mut out.limits.call_depth,
            c.limits.call_depth,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        merge_u32_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "parallel_sessions",
            &mut out.limits.parallel_sessions,
            c.limits.parallel_sessions,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        merge_u32_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "parallel_runs",
            &mut out.limits.parallel_runs,
            c.limits.parallel_runs,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        merge_u32_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "contest_rounds",
            &mut out.limits.contest_rounds,
            c.limits.contest_rounds,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        merge_u64_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "tool_output_inline",
            &mut out.limits.tool_output_inline.0,
            c.limits.tool_output_inline.0,
            ZeroLimitSemantics::ZeroIsUnbounded,
            is_project_layer,
        );
        merge_u64_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "judgment_timeout",
            &mut out.limits.judgment_timeout.0,
            c.limits.judgment_timeout.0,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        merge_u64_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "session_idle",
            &mut out.limits.session_idle.0,
            c.limits.session_idle.0,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        if layer.explicit_limits.contains("session_wall") {
            out.limits.session_wall = match (out.limits.session_wall, c.limits.session_wall) {
                (Some(a), Some(b)) => Some(DurationSpec(a.0.min(b.0))),
                (None, Some(b)) => Some(b),
                (a, None) => a,
            };
        }
        if layer.explicit_limits.contains("session_memory") {
            out.limits.session_memory = match (out.limits.session_memory, c.limits.session_memory) {
                (Some(a), Some(b)) => Some(ByteSize(a.0.min(b.0))),
                (None, Some(b)) => Some(b),
                (a, None) => a,
            };
        }
        if layer.explicit_limits.contains("session_processes") {
            out.limits.session_processes =
                match (out.limits.session_processes, c.limits.session_processes) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (None, Some(b)) => Some(b),
                    (a, None) => a,
                };
        }
        merge_u32_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "parallel_environments",
            &mut out.limits.parallel_environments,
            c.limits.parallel_environments,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        merge_u32_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "max_concurrent_runs_per_repo",
            &mut out.limits.max_concurrent_runs_per_repo,
            c.limits.max_concurrent_runs_per_repo,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        merge_u64_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "inline_context",
            &mut out.limits.inline_context.0,
            c.limits.inline_context.0,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        merge_u64_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "object_size",
            &mut out.limits.object_size.0,
            c.limits.object_size.0,
            ZeroLimitSemantics::ZeroIsUnbounded,
            is_project_layer,
        );
        merge_u64_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "artifact_size",
            &mut out.limits.artifact_size.0,
            c.limits.artifact_size.0,
            ZeroLimitSemantics::ZeroIsUnbounded,
            is_project_layer,
        );
        merge_u64_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "checkpoint_size",
            &mut out.limits.checkpoint_size.0,
            c.limits.checkpoint_size.0,
            ZeroLimitSemantics::ZeroIsUnbounded,
            is_project_layer,
        );
        merge_u32_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "knowledge_calls_per_session",
            &mut out.limits.knowledge_calls_per_session,
            c.limits.knowledge_calls_per_session,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        if layer.explicit_limits.contains("disk") {
            out.limits.disk = match (out.limits.disk, c.limits.disk) {
                (Some(a), Some(b)) => Some(ByteSize(a.0.min(b.0))),
                (None, Some(b)) => Some(b),
                (a, None) => a,
            };
        }

        if layer.explicit_read_mode {
            if had_read_mode_ceiling || is_project_layer {
                // Untrusted project config can tighten `read_mode` (e.g. `private-home` -> `allowlist`)
                // but can never loosen the default `private-home` confinement to `open`.
                out.permissions.read_mode = out.permissions.read_mode.max(c.permissions.read_mode);
            } else {
                out.permissions.read_mode = c.permissions.read_mode;
            }
            had_read_mode_ceiling = true;
        }
        if layer.explicit_scope_requests_mode {
            if had_scope_requests_mode_ceiling || is_project_layer {
                // Untrusted project config can tighten `scope_requests` (e.g. `ask` -> `deny`)
                // but can never loosen the default `ask` policy to `rules`.
                out.permissions.scope_requests_mode = out
                    .permissions
                    .scope_requests_mode
                    .max(c.permissions.scope_requests_mode);
            } else {
                out.permissions.scope_requests_mode = c.permissions.scope_requests_mode;
            }
            had_scope_requests_mode_ceiling = true;
        }
        if layer.explicit_scope_requests_max_files {
            if had_scope_requests_max_files_ceiling || is_project_layer {
                out.permissions.scope_requests_max_files = out
                    .permissions
                    .scope_requests_max_files
                    .min(c.permissions.scope_requests_max_files);
            } else {
                out.permissions.scope_requests_max_files = c.permissions.scope_requests_max_files;
            }
            had_scope_requests_max_files_ceiling = true;
        }
        if layer.explicit_scope_requests_allow {
            if had_scope_requests_allow_ceiling {
                out.permissions.scope_requests_allow = c
                    .permissions
                    .scope_requests_allow
                    .iter()
                    .filter(|cand| {
                        out.permissions
                            .scope_requests_allow
                            .iter()
                            .any(|u| path_allow_subsumed_by(cand, u))
                    })
                    .cloned()
                    .collect();
            } else if is_project_layer {
                // Untrusted project configuration cannot establish a fresh `scope_requests.allow`
                // auto-grant list when no trusted upper layer defined one.
                out.permissions.scope_requests_allow.clear();
                had_scope_requests_allow_ceiling = true;
            } else {
                out.permissions.scope_requests_allow = c
                    .permissions
                    .scope_requests_allow
                    .iter()
                    .filter(|p| !has_unsafe_path_components(p))
                    .cloned()
                    .collect();
                had_scope_requests_allow_ceiling = true;
            }
        }
        out.permissions
            .commands_deny
            .extend(c.permissions.commands_deny.iter().cloned());
        if layer.explicit_commands_allow {
            if had_commands_allow_ceiling {
                out.permissions.commands_allow = c
                    .permissions
                    .commands_allow
                    .iter()
                    .filter(|cand| {
                        out.permissions
                            .commands_allow
                            .iter()
                            .any(|u| command_rule_subsumed_by(cand, u))
                    })
                    .cloned()
                    .collect();
                if out.permissions.commands_allow.is_empty() {
                    // Disjoint allowlists narrow to deny-all rather than widening.
                    out.permissions.commands_deny.push("*".to_string());
                }
            } else {
                out.permissions.commands_allow = c.permissions.commands_allow.clone();
                had_commands_allow_ceiling = true;
                if out.permissions.commands_allow.is_empty() {
                    out.permissions.commands_deny.push("*".to_string());
                }
            }
        }
        for denied in &c.permissions.org_paths_deny {
            if !out.permissions.org_paths_deny.contains(denied) {
                out.permissions.org_paths_deny.push(denied.clone());
            }
        }
        if matches!(
            layer.scope,
            Some(ConfigScope::Machine | ConfigScope::Organization)
        ) {
            for denied in &c.permissions.paths_deny {
                if !out.permissions.org_paths_deny.contains(denied) {
                    out.permissions.org_paths_deny.push(denied.clone());
                }
            }
        }
        out.permissions
            .paths_deny
            .extend(c.permissions.paths_deny.iter().cloned());
        out.permissions
            .read_deny
            .extend(c.permissions.read_deny.iter().cloned());
        if layer.explicit_read_allow {
            let is_project = layer.scope == Some(ConfigScope::Project);
            if had_read_allow_ceiling {
                out.permissions.read_allow = c
                    .permissions
                    .read_allow
                    .iter()
                    .filter(|cand| {
                        (!is_project || !is_unsafe_project_read_allow(cand))
                            && out
                                .permissions
                                .read_allow
                                .iter()
                                .any(|u| path_allow_subsumed_by(cand, u))
                    })
                    .cloned()
                    .collect();
            } else if is_project {
                // Without a trusted upper `read.allow` ceiling, untrusted project configuration
                // may only reference the closed set of known toolchain directories under `$HOME`
                // (never arbitrary `$HOME` credential files, Keychains, or host paths).
                out.permissions.read_allow = c
                    .permissions
                    .read_allow
                    .iter()
                    .filter(|p| is_allowed_unceilinged_project_read_allow(p))
                    .cloned()
                    .collect();
                had_read_allow_ceiling = true;
            } else {
                out.permissions.read_allow = c
                    .permissions
                    .read_allow
                    .iter()
                    .filter(|p| !has_unsafe_path_components(p))
                    .cloned()
                    .collect();
                had_read_allow_ceiling = true;
            }
        }

        if layer.explicit_network_hosts {
            if had_network_ceiling {
                out.network_hosts = c
                    .network_hosts
                    .iter()
                    .filter(|h| {
                        out.network_hosts
                            .iter()
                            .any(|ceiling| host_allowed_by_ceiling(h, ceiling))
                    })
                    .cloned()
                    .collect();
            } else {
                out.network_hosts = c.network_hosts.clone();
                had_network_ceiling = true;
            }
        }
        if layer.scope != Some(ConfigScope::Project) {
            if let Some(proxy) = &c.upstream_proxy {
                // Upper layers (machine / organization / person) pin the outbound corporate proxy so
                // lower layers cannot redirect session egress away from an upper proxy.
                if out.upstream_proxy.is_none() {
                    out.upstream_proxy = Some(proxy.clone());
                }
            }
            if let Some(ca_bundle) = &c.network_ca_bundle {
                // Upper layers (machine / organization / person) pin the corporate root CA bundle so
                // lower layers cannot strip or redirect TLS trust anchors.
                if out.network_ca_bundle.is_none() && !ca_bundle.trim().is_empty() {
                    out.network_ca_bundle = Some(ca_bundle.clone());
                }
            }
        }
        if layer.explicit_env_pass {
            if had_env_pass_ceiling {
                let allowed: BTreeSet<&str> = out.env_pass.iter().map(String::as_str).collect();
                out.env_pass = c
                    .env_pass
                    .iter()
                    .filter(|v| allowed.contains(v.as_str()))
                    .cloned()
                    .collect();
            } else if layer.scope != Some(ConfigScope::Project) {
                out.env_pass = c.env_pass.clone();
                had_env_pass_ceiling = true;
            }
        }
        if layer.explicit_forge_fields.contains("kind") {
            out.forge.kind = c.forge.kind.clone();
        }
        if layer.explicit_forge_fields.contains("title") {
            out.forge.title = c.forge.title.clone();
        }
        if layer.explicit_forge_fields.contains("remote") {
            out.forge.remote = c.forge.remote.clone();
        }
        if layer.explicit_forge_fields.contains("repo") {
            out.forge.repo = c.forge.repo.clone();
        }
        if layer.explicit_forge_fields.contains("poll") {
            out.forge.poll = c.forge.poll;
        }
        if layer.scope != Some(ConfigScope::Project)
            && layer.explicit_forge_fields.contains("token")
        {
            out.forge.token = c.forge.token.clone();
        }

        // Nearest layer skills_paths searched first; project layers may only name repo-relative paths.
        if !c.skills_paths.is_empty() {
            let is_project = layer.scope == Some(ConfigScope::Project);
            let mut merged: Vec<String> = c
                .skills_paths
                .iter()
                .filter(|p| !is_project || is_safe_project_skill_path(p))
                .cloned()
                .collect();
            merged.append(&mut out.skills_paths);
            out.skills_paths = merged;
        }

        // Hooks accumulate across layers.
        out.hooks.before.extend(c.hooks.before.iter().cloned());
        out.hooks.after.extend(c.hooks.after.iter().cloned());
        out.hooks.failed.extend(c.hooks.failed.iter().cloned());
        out.hooks.finished.extend(c.hooks.finished.iter().cloned());
        out.hooks
            .attention
            .extend(c.hooks.attention.iter().cloned());

        if !c.workspace.warm.is_empty() {
            out.workspace.warm = c.workspace.warm.clone();
        }
        out.workspace.vars.extend(c.workspace.vars.clone());
        if layer.explicit_workspace_branch_template
            || c.workspace.branch_template != WorkspaceConfig::default().branch_template
        {
            out.workspace.branch_template = c.workspace.branch_template.clone();
        }
        if layer.explicit_workspace_edit_branch_template
            || c.workspace.edit_branch_template != WorkspaceConfig::default().edit_branch_template
        {
            out.workspace.edit_branch_template = c.workspace.edit_branch_template.clone();
        }
        if layer.explicit_workspace_worktree_template
            || c.workspace.worktree_template != WorkspaceConfig::default().worktree_template
        {
            out.workspace.worktree_template = c.workspace.worktree_template.clone();
        }
        if !c.workspace.test_paths.is_empty() {
            out.workspace.test_paths = c.workspace.test_paths.clone();
        }
        for (k, v) in &c.workspace.environments {
            out.workspace.environments.insert(k.clone(), v.clone());
        }

        if layer.explicit_metrics_enabled {
            out.metrics_enabled = c.metrics_enabled;
        }
        if layer.explicit_merge_queue_fields.contains("mode") {
            out.merge_queue.mode = c.merge_queue.mode;
        }
        if layer
            .explicit_merge_queue_fields
            .contains("on_stale_approval")
        {
            out.merge_queue.on_stale_approval = c.merge_queue.on_stale_approval;
        }
        if layer.explicit_merge_queue_fields.contains("max_repairs") {
            out.merge_queue.max_repairs = c.merge_queue.max_repairs;
        }
        if layer.explicit_adoption_level {
            out.adoption_level = c.adoption_level;
        }
        if !c.ingestion_routes.is_empty() {
            out.ingestion_routes
                .extend(c.ingestion_routes.iter().cloned());
        }
        let is_trusted_org_layer = matches!(
            layer.scope,
            Some(ConfigScope::Machine | ConfigScope::Organization)
        );
        if is_trusted_org_layer {
            if layer.explicit_pricing_weighted_tokens {
                out.pricing.weighted_tokens_per_cent = c.pricing.weighted_tokens_per_cent;
                had_org_pricing = true;
            }
            if !c.pricing.models.is_empty() {
                out.pricing.models.extend(c.pricing.models.clone());
                had_org_pricing = true;
            }
        } else if layer.scope != Some(ConfigScope::Project) && !had_org_pricing {
            if layer.explicit_pricing_weighted_tokens {
                out.pricing.weighted_tokens_per_cent = c.pricing.weighted_tokens_per_cent;
            }
            out.pricing.models.extend(c.pricing.models.clone());
        }

        if c.sandbox_external && layer.scope == Some(ConfigScope::Machine) {
            out.sandbox_external = true;
        }
    }

    out
}

/// Validates a single [`GatewayConfig`] entry against `config.secrets`, URL rules, env var safety,
/// and lexical `ca_bundle` rules.
#[cfg(feature = "full")]
pub fn validate_gateway_definition(
    config: &Config,
    gid: &GatewayId,
    gw: &GatewayConfig,
) -> Result<(), ConfigGatewayIssue> {
    if let Some(ref env_var) = gw.base_url_env {
        if !is_safe_gateway_env_var(env_var) {
            return Err(ConfigGatewayIssue {
                rule: "invalid_gateway_env_var",
                message: format!(
                    "gateway `{gid}` sets unsafe or invalid `base_url_env` `{env_var}`"
                ),
                fix: Some(
                    "use an identifier such as `ANTHROPIC_BASE_URL` or `OPENAI_BASE_URL`"
                        .to_string(),
                ),
                provider: None,
                gateway: Some(gid.to_string()),
            });
        }
    }
    if let GatewayUrl::Literal(ref raw) = gw.url {
        if let Err(err) = parse_and_validate_gateway_url(raw, gw.access) {
            return Err(ConfigGatewayIssue {
                rule: "invalid_gateway_url",
                message: format!("gateway `{gid}` has invalid URL: {err}"),
                fix: Some(
                    "set a valid `http://` or `https://` gateway URL matching its `access` mode"
                        .to_string(),
                ),
                provider: None,
                gateway: Some(gid.to_string()),
            });
        }
    }
    if let Some(ref ca) = gw.ca_bundle {
        if !is_valid_gateway_ca_bundle_lexical(ca) {
            return Err(ConfigGatewayIssue {
                rule: "invalid_gateway_ca_bundle",
                message: format!(
                    "gateway `{gid}` has unsafe `ca_bundle` path `{ca}` (must be absolute or `~/`-prefixed without `..`, control chars, or globs)"
                ),
                fix: Some("point `ca_bundle` to an absolute PEM file path".to_string()),
                provider: None,
                gateway: Some(gid.to_string()),
            });
        }
    }
    if let Some(ref auth) = gw.auth {
        if !config.secrets.contains_key(&auth.secret) {
            return Err(ConfigGatewayIssue {
                rule: "unknown_gateway_secret",
                message: format!(
                    "gateway `{gid}` references undeclared secret `{}`",
                    auth.secret
                ),
                fix: Some(format!(
                    "declare `secrets.{}` in machine, organization, or person config",
                    auth.secret
                )),
                provider: None,
                gateway: Some(gid.to_string()),
            });
        }
        if let Some(ref env_var) = auth.env {
            if !is_safe_gateway_env_var(env_var) {
                return Err(ConfigGatewayIssue {
                    rule: "invalid_gateway_env_var",
                    message: format!(
                        "gateway `{gid}` sets unsafe or invalid `auth.env` `{env_var}`"
                    ),
                    fix: Some(
                        "use `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_API_KEY`, or `OPENAI_API_KEY`"
                            .to_string(),
                    ),
                    provider: None,
                    gateway: Some(gid.to_string()),
                });
            }
        }
    }
    Ok(())
}

/// Validates a provider's gateway reference (if any), including `path`, target gateway existence,
/// gateway definition, and built-in Claude `auth.env` compatibility.
#[cfg(feature = "full")]
pub fn validate_provider_gateway_binding(
    config: &Config,
    pid: &ProviderId,
    pcfg: &ProviderConfig,
) -> Result<(), ConfigGatewayIssue> {
    let Some(ref gw_ref) = pcfg.gateway else {
        return Ok(());
    };
    if let Some(ref path) = gw_ref.path {
        if !is_valid_gateway_path(path) {
            return Err(ConfigGatewayIssue {
                rule: "invalid_gateway_path",
                message: format!("provider `{pid}` sets invalid `gateway.path` `{path}`"),
                fix: Some(
                    "use a leading-`/` path without `.`, `..`, percent-encoded slashes, `?`, `#`, or `@`"
                        .to_string(),
                ),
                provider: Some(pid.to_string()),
                gateway: Some(gw_ref.id.to_string()),
            });
        }
    }
    let Some(gw) = config.gateways.get(&gw_ref.id) else {
        return Err(ConfigGatewayIssue {
            rule: "unknown_gateway",
            message: format!(
                "provider `{pid}` references undeclared gateway `{}`",
                gw_ref.id
            ),
            fix: Some(format!(
                "declare `gateways.{}` in machine, organization, or person config",
                gw_ref.id
            )),
            provider: Some(pid.to_string()),
            gateway: Some(gw_ref.id.to_string()),
        });
    };
    validate_gateway_definition(config, &gw_ref.id, gw).map_err(|mut issue| {
        issue.provider = Some(pid.to_string());
        issue
    })?;

    if resolve_cli(pid.as_str(), Some(pcfg)) == Some(KnownCli::Claude)
        && pcfg.launch_command().is_empty()
    {
        if let Some(env_name) = gw.auth.as_ref().and_then(|a| a.env.as_deref()) {
            if !matches!(
                env_name,
                "ANTHROPIC_AUTH_TOKEN" | "ANTHROPIC_API_KEY" | "CLAUDE_CODE_OAUTH_TOKEN"
            ) {
                return Err(ConfigGatewayIssue {
                    rule: "unsupported_claude_auth_env",
                    message: format!(
                        "provider `{pid}` uses built-in Claude CLI with unsupported `auth.env` `{env_name}`"
                    ),
                    fix: Some(
                        "set `auth.env` to `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_API_KEY`, or `CLAUDE_CODE_OAUTH_TOKEN` (or omit `auth.env` to use `ANTHROPIC_AUTH_TOKEN`)"
                            .to_string(),
                    ),
                    provider: Some(pid.to_string()),
                    gateway: Some(gw_ref.id.to_string()),
                });
            }
        }
    }
    Ok(())
}

/// Validates effective cross-layer gateway bindings, provider lookup safety, and layer-merge
/// violations.
///
/// - `referenced_runners: Some(seeds)` (run start, ingestion, preflight, resume override):
///   transitively expands `seeds` through `RunnerConfig.fallback`, resolves bare provider ids
///   for runner names absent from `config.runners`, always fails on `project_scoped == true`
///   violations, and scopes `project_scoped == false` violations and gateway checks strictly to
///   the expanded runners.
/// - `referenced_runners: None` (`yunta check --config`): validates all layer violations, all
///   configured runners (including fallback targets), all providers, and all gateways.
#[cfg(feature = "full")]
pub fn validate_effective_config_gateways(
    config: &Config,
    referenced_runners: Option<&BTreeSet<RunnerName>>,
) -> Result<(), ConfigGatewayIssue> {
    if let Some(v) = config.gateway_violations.iter().find(|v| v.project_scoped) {
        return Err(ConfigGatewayIssue {
            rule: "config_project_provider_bypasses_gateway",
            message: v.message.clone(),
            fix: Some(
                "remove the conflicting provider entry from project `.yunta/config.yaml`"
                    .to_string(),
            ),
            provider: Some(v.provider.to_string()),
            gateway: None,
        });
    }

    let Some(seeds) = referenced_runners else {
        if let Some(v) = config.gateway_violations.first() {
            return Err(ConfigGatewayIssue {
                rule: "ambiguous_cli_gateway_binding",
                message: v.message.clone(),
                fix: Some(
                    "select one of the explicit gateway-bound profiles instead of aliasing the bare CLI"
                        .to_string(),
                ),
                provider: Some(v.provider.to_string()),
                gateway: None,
            });
        }
        for (runner_name, runner_cfg) in &config.runners {
            if let Err(err) = config.resolve_provider_config(&runner_cfg.provider) {
                return Err(provider_lookup_error_to_issue(
                    Some(runner_name.as_str()),
                    err,
                ));
            }
            for fb in &runner_cfg.fallback {
                if !config.runners.contains_key(fb) {
                    let fb_pid = ProviderId::parse(fb.as_str()).map_err(|e| ConfigGatewayIssue {
                        rule: "unknown_provider",
                        message: format!(
                            "runner `{runner_name}` fallback `{fb}` is not a valid provider id: {e}"
                        ),
                        fix: Some(
                            "declare the fallback runner under `runners:` or use a valid provider id"
                                .to_string(),
                        ),
                        provider: Some(fb.to_string()),
                        gateway: None,
                    })?;
                    if let Err(err) = config.resolve_provider_config(&fb_pid) {
                        return Err(provider_lookup_error_to_issue(
                            Some(runner_name.as_str()),
                            err,
                        ));
                    }
                }
            }
        }
        for (gid, gw) in &config.gateways {
            validate_gateway_definition(config, gid, gw)?;
        }
        for (pid, pcfg) in &config.providers {
            validate_provider_gateway_binding(config, pid, pcfg)?;
        }
        return Ok(());
    };

    let mut expanded: BTreeSet<RunnerName> = BTreeSet::new();
    let mut queue: VecDeque<RunnerName> = seeds.iter().cloned().collect();
    while let Some(name) = queue.pop_front() {
        if !expanded.insert(name.clone()) {
            continue;
        }
        if let Some(rc) = config.runners.get(&name) {
            for fb in &rc.fallback {
                if !expanded.contains(fb) {
                    queue.push_back(fb.clone());
                }
            }
        }
    }

    let mut validated_providers: BTreeSet<ProviderId> = BTreeSet::new();
    for runner_name in &expanded {
        let pid = match config.runners.get(runner_name) {
            Some(rc) => rc.provider.clone(),
            None => ProviderId::parse(runner_name.as_str()).map_err(|e| ConfigGatewayIssue {
                rule: "unknown_provider",
                message: format!("runner `{runner_name}` is not a valid provider id: {e}"),
                fix: Some(
                    "declare the runner under `runners:` or use a valid provider id".to_string(),
                ),
                provider: Some(runner_name.to_string()),
                gateway: None,
            })?,
        };
        if let Some(v) = config
            .gateway_violations
            .iter()
            .find(|v| !v.project_scoped && v.provider == pid)
        {
            return Err(ConfigGatewayIssue {
                rule: "ambiguous_cli_gateway_binding",
                message: v.message.clone(),
                fix: Some(
                    "select one of the explicit gateway-bound profiles instead of aliasing the bare CLI"
                        .to_string(),
                ),
                provider: Some(v.provider.to_string()),
                gateway: None,
            });
        }
        let resolved = config
            .resolve_provider_config(&pid)
            .map_err(|err| provider_lookup_error_to_issue(Some(runner_name.as_str()), err))?;
        if let Some((canonical_id, pcfg)) = resolved {
            if validated_providers.insert(canonical_id.clone()) {
                validate_provider_gateway_binding(config, canonical_id, pcfg)?;
            }
        }
    }
    Ok(())
}

#[cfg(feature = "full")]
fn provider_lookup_error_to_issue(
    runner_name: Option<&str>,
    err: ProviderLookupError,
) -> ConfigGatewayIssue {
    let prefix = runner_name
        .map(|r| format!("runner `{r}`: "))
        .unwrap_or_default();
    match err {
        ProviderLookupError::UnknownProvider(p) => ConfigGatewayIssue {
            rule: "unknown_provider",
            message: format!(
                "{prefix}unknown provider `{p}`; configure it under `providers:` or use a built-in CLI"
            ),
            fix: Some(
                "configure the provider under `providers:` or select a built-in CLI".to_string(),
            ),
            provider: Some(p),
            gateway: None,
        },
        ProviderLookupError::AmbiguousCliGateway { cli, profiles } => ConfigGatewayIssue {
            rule: "ambiguous_cli_gateway_binding",
            message: format!(
                "{prefix}bare provider `{cli}` is ambiguous across gateway-bound profiles ({})",
                profiles.join(", ")
            ),
            fix: Some(format!(
                "set `provider` explicitly to one of: {}",
                profiles.join(", ")
            )),
            provider: Some(cli),
            gateway: None,
        },
    }
}

/// Returns `true` when `candidate` is equal to or strictly narrower than `ceiling`
/// (supporting `*.domain` wildcard ceilings without allowing wildcards to widen exact hosts).
fn host_allowed_by_ceiling(candidate: &str, ceiling: &str) -> bool {
    let cand = candidate.trim().trim_end_matches('.').to_ascii_lowercase();
    let ceil = ceiling.trim().trim_end_matches('.').to_ascii_lowercase();
    if cand.is_empty()
        || ceil.is_empty()
        || cand.chars().any(char::is_control)
        || ceil.chars().any(char::is_control)
    {
        return false;
    }
    if cand == ceil {
        return true;
    }
    if let Some(base) = ceil.strip_prefix("*.") {
        if base.is_empty() || base.contains('*') {
            return false;
        }
        let suffix = format!(".{base}");
        if let Some(cand_base) = cand.strip_prefix("*.") {
            return !cand_base.is_empty()
                && !cand_base.contains('*')
                && (cand_base == base || cand_base.ends_with(&suffix));
        }
        return !cand.contains('*') && cand.ends_with(&suffix) && cand.len() > suffix.len();
    }
    false
}

/// Convenience helper for parsing a single project config directly into [`Config`].
pub fn parse_single_config(src: &str) -> Result<Config, YamlError> {
    let layer = parse_config(src, ConfigScope::Project)?;
    Ok(resolve_layers(&[layer]))
}

/// Validates that a key span exists when reporting config errors.
pub fn config_span_zero() -> SourceSpan {
    SourceSpan {
        start_line: 1,
        start_col: 1,
        end_line: 1,
        end_col: 1,
        start_byte: 0,
        end_byte: 0,
    }
}

/// Builds a shared protected-path [`globset::GlobSet`] matching literal entries,
/// directory subtrees (`entry/**`), and glob expressions with `literal_separator(true)`
/// so `*` never crosses `/`.
#[cfg(feature = "full")]
pub fn compile_protected_globs(patterns: &[String]) -> Result<Option<globset::GlobSet>, String> {
    let mut builder = globset::GlobSetBuilder::new();
    let mut added = false;
    for raw in patterns {
        let trimmed = raw.trim().trim_start_matches("./");
        if trimmed.is_empty() {
            continue;
        }
        let glob = globset::GlobBuilder::new(trimmed)
            .literal_separator(true)
            .build()
            .map_err(|e| format!("invalid protected glob `{trimmed}`: {e}"))?;
        builder.add(glob);
        added = true;
        if !trimmed.ends_with("/**") {
            let sub = format!("{}/**", trimmed.trim_end_matches('/'));
            if let Ok(g) = globset::GlobBuilder::new(&sub)
                .literal_separator(true)
                .build()
            {
                builder.add(g);
            }
        }
    }
    if !added {
        return Ok(None);
    }
    builder
        .build()
        .map(Some)
        .map_err(|e| format!("failed building protected globs: {e}"))
}

/// Best-effort variant of [`compile_protected_globs`] for post-turn diff audits where
/// one unparseable glob entry (such as a literal filename containing `[` or `{`) must
/// never silently disable all remaining valid protected globs.
#[cfg(feature = "full")]
#[must_use]
pub fn compile_protected_globs_best_effort(patterns: &[String]) -> Option<globset::GlobSet> {
    let mut builder = globset::GlobSetBuilder::new();
    let mut added = false;
    for raw in patterns {
        let trimmed = raw.trim().trim_start_matches("./");
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(g) = globset::GlobBuilder::new(trimmed)
            .literal_separator(true)
            .build()
        {
            builder.add(g);
            added = true;
        }
        if !trimmed.ends_with("/**") {
            let sub = format!("{}/**", trimmed.trim_end_matches('/'));
            if let Ok(g) = globset::GlobBuilder::new(&sub)
                .literal_separator(true)
                .build()
            {
                builder.add(g);
                added = true;
            }
        }
    }
    if added {
        builder.build().ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_resolution_shrinks_ceilings_and_raises_ask() {
        let org = parse_config(
            "version: 1\ndefaults: { ask: always }\nlimits: { visits: 40 }\nnetwork: { hosts: [crates.io, docs.rs] }\n",
            ConfigScope::Organization,
        )
        .unwrap();
        let proj = parse_config(
            "version: 1\ndefaults: { ask: when_needed }\nlimits: { visits: 200 }\nnetwork: { hosts: [crates.io, evil.example] }\n",
            ConfigScope::Project,
        )
        .unwrap();
        let resolved = resolve_layers(&[org, proj]);
        assert_eq!(resolved.default_ask, AskPolicy::Always);
        assert_eq!(resolved.limits.visits, 40);
        assert_eq!(resolved.network_hosts, vec!["crates.io"]);
    }

    #[test]
    fn rejects_sandbox_external_outside_machine_and_local_knowledge_in_project() {
        assert!(parse_config("version: 1\nsandbox: external\n", ConfigScope::Project).is_err());
        assert!(parse_config("version: 1\nsandbox: external\n", ConfigScope::Machine).is_ok());

        let local_in_proj = "version: 1\nknowledge:\n  sources:\n    notes: { kind: local }\n";
        let proj_err = parse_config(local_in_proj, ConfigScope::Project).unwrap_err();
        assert_eq!(proj_err.rule, "knowledge-local-project");
        let person_err = parse_config(local_in_proj, ConfigScope::Person).unwrap_err();
        assert_eq!(person_err.rule, "unsupported-feature");
    }

    #[test]
    fn fails_closed_on_unwired_features_and_discarded_config_keys() {
        for raw in [
            "version: 1\nhooks:\n  before: [{ run: test }]\n",
            "version: 1\nmcp:\n  docs:\n    url: https://mcp.example.com\n",
            "version: 1\nknowledge:\n  sources:\n    handbook: { kind: git, location: https://example.com/kb.git }\n",
        ] {
            let err = parse_config(raw, ConfigScope::Person).unwrap_err();
            assert_eq!(err.rule, "unsupported-feature", "raw={raw}");
        }
        for raw in [
            "version: 1\npacks: {}\n",
            "version: 1\nclient: {}\n",
            "version: 1\ndaemon: {}\n",
            "version: 1\nretention: {}\n",
            "version: 1\nlearning: {}\n",
            "version: 1\nflaky: {}\n",
            "version: 1\nproject:\n  attributes: { team: core }\n",
            "version: 1\nserver:\n  bind: 0.0.0.0:8443\n",
            "version: 1\nserver:\n  ingestion:\n    unknown_key: true\n",
            "version: 1\nknowledge:\n  unknown_key: true\n",
        ] {
            assert!(
                parse_config(raw, ConfigScope::Person).is_err(),
                "expected config rejection for `{raw}`"
            );
        }
    }

    #[test]
    fn layer_resolution_narrows_wildcard_hosts_merges_queue_fields_and_resets_templates() {
        let org = parse_config(
            r#"version: 1
network:
  hosts: ["*.crates.io", "api.github.com"]
merge_queue:
  mode: pr_api_strict
  on_stale_approval: require_reapproval
  max_repairs: 5
workspace:
  branch: "org/${run.short_id}"
  worktree: "org/${run.short_id}"
pricing:
  weighted_tokens_per_cent: 500
  models:
    claude-opus-4: 1500
"#,
            ConfigScope::Organization,
        )
        .unwrap();
        let proj = parse_config(
            r#"version: 1
network:
  hosts: ["index.crates.io", "static.crates.io", "*.evil.example", "*.github.com"]
merge_queue:
  max_repairs: 2
workspace:
  branch: "${run.short_id}"
"#,
            ConfigScope::Project,
        )
        .unwrap();
        let resolved = resolve_layers(&[org, proj]);
        assert_eq!(
            resolved.network_hosts,
            vec!["index.crates.io", "static.crates.io"]
        );
        assert_eq!(resolved.merge_queue.mode, MergeQueueMode::PrApiStrict);
        assert_eq!(
            resolved.merge_queue.on_stale_approval,
            StaleApprovalPolicy::RequireReapproval
        );
        assert_eq!(resolved.merge_queue.max_repairs, 2);
        assert_eq!(resolved.workspace.branch_template, "${run.short_id}");
        assert_eq!(resolved.workspace.worktree_template, "org/${run.short_id}");
        assert_eq!(resolved.pricing.weighted_tokens_per_cent, Some(500));
        assert_eq!(resolved.pricing.estimate_spend_cents(1_000, None), 2);
        assert_eq!(
            resolved
                .pricing
                .estimate_spend_cents(1_000_000, Some("claude-opus-4")),
            1500
        );
        assert!(parse_config(
            "version: 1\npricing:\n  weighted_tokens_per_cent: 999999\n",
            ConfigScope::Project,
        )
        .is_err());
    }

    #[test]
    fn layer_resolution_preserves_forge_env_proxy_loads_and_narrows_allowlists() {
        let person = parse_config(
            r#"version: 1
defaults:
  loads: person
env:
  pass: [CARGO_HOME, RUSTUP_HOME]
network:
  upstream_proxy: "http://proxy.corp:8080"
forge:
  kind: github
  remote: upstream
  repo: acme/yunta
  poll: 30s
  token: { env: GH_TOKEN }
permissions:
  read:
    mode: allowlist
    allow: ["~/.cargo"]
  commands:
    allow: ["cargo *", "git status"]
  scope_requests:
    mode: rules
    allow: ["src/**"]
    max_files: 3
"#,
            ConfigScope::Person,
        )
        .unwrap();
        let proj = parse_config(
            r#"version: 1
forge:
  title: "[yunta] ${inputs.request}"
permissions:
  read:
    allow: ["~/.cargo/registry", "~/.ssh"]
  commands:
    allow: ["cargo test", "curl https://evil.example"]
  scope_requests:
    allow: ["src/api/*.rs", "other/**"]
    max_files: 10
"#,
            ConfigScope::Project,
        )
        .unwrap();

        let resolved = resolve_layers(&[person, proj]);
        assert_eq!(resolved.default_loads, LoadsPolicy::Person);
        assert_eq!(resolved.env_pass, vec!["CARGO_HOME", "RUSTUP_HOME"]);
        assert_eq!(
            resolved.upstream_proxy.as_deref(),
            Some("http://proxy.corp:8080")
        );
        assert_eq!(resolved.forge.remote, "upstream");
        assert_eq!(resolved.forge.repo.as_deref(), Some("acme/yunta"));
        assert_eq!(resolved.forge.poll, DurationSpec(30));
        assert_eq!(
            resolved.forge.title.as_deref(),
            Some("[yunta] ${inputs.request}")
        );
        assert_eq!(
            resolved.forge.token,
            Some(SecretSource::Env("GH_TOKEN".to_string()))
        );
        assert_eq!(resolved.permissions.read_allow, vec!["~/.cargo/registry"]);
        #[cfg(feature = "full")]
        {
            assert_eq!(resolved.permissions.commands_allow, vec!["cargo test"]);
            assert!(resolved.permissions.commands_deny.is_empty());
        }
        assert_eq!(
            resolved.permissions.scope_requests_mode,
            ScopeRequestMode::Rules
        );
        assert_eq!(
            resolved.permissions.scope_requests_allow,
            vec!["src/api/*.rs"]
        );
        assert_eq!(resolved.permissions.scope_requests_max_files, 3);
    }

    #[test]
    fn layer_allowlist_narrowing_blocks_traversal_and_wildcard_widening_and_first_layer_sets_limits(
    ) {
        // First explicit layer can raise above built-in defaults; lower layers can only shrink.
        let person = parse_config(
            r#"version: 1
limits:
  weighted_tokens_per_run: 3000000
  visits: 200
  parallel_runs: 8
permissions:
  read:
    allow: ["~/.cargo"]
  commands:
    allow: ["cargo ?"]
  scope_requests:
    allow: ["src/*", "docs/a?", "pkg/*test*"]
    max_files: 10
"#,
            ConfigScope::Person,
        )
        .unwrap();
        let proj = parse_config(
            r#"version: 1
limits:
  weighted_tokens_per_run: 5000000
  visits: 150
permissions:
  read:
    allow: ["~/.cargo/..", "~/.cargo/../.ssh", "~/.cargo/{ok,../.ssh}", "~/.cargo/registry"]
  commands:
    allow: ["cargo *"]
  scope_requests:
    allow: ["src/**", "docs/a*", "pkg/{test,auth.rs}", "src/ok.rs"]
    max_files: 20
"#,
            ConfigScope::Project,
        )
        .unwrap();

        let resolved = resolve_layers(&[person, proj]);
        assert_eq!(resolved.limits.weighted_tokens_per_run, 3_000_000);
        assert_eq!(resolved.limits.visits, 150);
        assert_eq!(resolved.limits.parallel_runs, 8);
        assert_eq!(resolved.permissions.scope_requests_max_files, 10);
        assert_eq!(resolved.permissions.read_allow, vec!["~/.cargo/registry"]);
        assert_eq!(resolved.permissions.scope_requests_allow, vec!["src/ok.rs"]);
        assert!(resolved.permissions.commands_allow.is_empty());
        assert!(resolved
            .permissions
            .commands_deny
            .contains(&"*".to_string()));

        // Upper-layer `/` root allows narrowing to `/etc` and `/etc/*`, and upper `upstream_proxy`
        // cannot be replaced by lower project layers.
        assert!(path_allow_subsumed_by("/etc", "/"));
        assert!(path_allow_subsumed_by("/etc/hosts", "/"));
        assert!(path_allow_subsumed_by("/etc/*", "/"));
        assert!(!path_allow_subsumed_by("relative/path", "/"));

        let org_proxy = parse_config(
            "version: 1\nnetwork:\n  upstream_proxy: http://org-proxy.corp:3128\n",
            ConfigScope::Organization,
        )
        .unwrap();
        let person_proxy = parse_config(
            "version: 1\nnetwork:\n  upstream_proxy: http://person-proxy.corp:8080\n",
            ConfigScope::Person,
        )
        .unwrap();
        let resolved_proxy = resolve_layers(&[org_proxy, person_proxy]);
        assert_eq!(
            resolved_proxy.upstream_proxy.as_deref(),
            Some("http://org-proxy.corp:3128")
        );

        let proj_proxy_err = parse_config(
            "version: 1\nnetwork:\n  upstream_proxy: http://project-override.invalid:9999\n",
            ConfigScope::Project,
        )
        .expect_err("project config must never be allowed to set network.upstream_proxy");
        assert_eq!(proj_proxy_err.rule, "config_project_upstream_proxy");

        // `workspace.warm` rejects mount-option injection (`:`, `,`, `\`), absolute paths, and `..`.
        for bad in ["c:/etc", "/etc", "a,b", "../secret", "dir\\sub", ".", ""] {
            let yaml = format!("version: 1\nworkspace:\n  warm: ['{bad}']\n");
            let err = parse_config(&yaml, ConfigScope::Project)
                .expect_err(&format!("warm path `{bad}` must be rejected"));
            assert_eq!(err.rule, "config_invalid_warm_path");
        }
        let ok_warm = parse_config(
            "version: 1\nworkspace:\n  warm: ['  target  ', ./node_modules]\n",
            ConfigScope::Project,
        )
        .expect("clean relative warm paths must parse");
        assert_eq!(
            ok_warm.config.workspace.warm,
            vec!["target".to_string(), "./node_modules".to_string()]
        );

        // `redacted_for_wire` strips embedded credentials from `upstream_proxy` (both valid URLs
        // and malformed strings with an unencoded `@` inside credentials).
        let cred_cfg = Config {
            upstream_proxy: Some("http://corp:s3cr3t@proxy.corp:3128".to_string()),
            ..Config::default()
        };
        let wire = cred_cfg.redacted_for_wire();
        assert_eq!(
            wire.upstream_proxy.as_deref(),
            Some("http://proxy.corp:3128/")
        );
        assert!(!wire.upstream_proxy.as_deref().unwrap().contains("s3cr3t"));
        let bad_at = redact_proxy_credentials("http://user:p@ss@proxy.corp:badport");
        assert!(
            !bad_at.contains("p@ss") && bad_at.contains("<redacted>@proxy.corp:badport"),
            "malformed @-containing proxy string must be masked: {bad_at}"
        );
    }

    #[test]
    fn runner_selection_distinguishes_provider_families_and_exact_starter_matches() {
        let config = parse_config(
            r#"version: 1
providers:
  profile: {cli: claude}
runners:
  default: {provider: claude}
  automatic: {provider: codex, model: auto}
  latest: {provider: profile, model: haiku}
  fixed: {provider: claude, model: claude-haiku-5-5}
  other: {provider: codex, model: sonnet}
  starter: {provider: claude, model: claude-haiku-4-5}
"#,
            ConfigScope::Project,
        )
        .unwrap()
        .config;
        let mode =
            |name| config.runners[&RunnerName::parse(name).unwrap()].model_selection(&config);
        assert_eq!(mode("default"), ModelSelection::Auto);
        assert_eq!(mode("automatic"), ModelSelection::Auto);
        assert_eq!(
            mode("latest"),
            ModelSelection::FamilyAlias {
                model: "haiku".into()
            }
        );
        for name in ["fixed", "other"] {
            assert!(matches!(
                mode(name),
                ModelSelection::ExplicitPin {
                    starter_inherited_pin: false,
                    ..
                }
            ));
        }
        assert!(matches!(
            mode("starter"),
            ModelSelection::ExplicitPin {
                starter_inherited_pin: true,
                ..
            }
        ));
    }

    #[test]
    fn cli_profiles_round_trip_and_validate_named_runners() {
        let mut names = BTreeSet::new();
        for &cli in KnownCli::ALL {
            let profile = cli.profile();
            let id = profile.id;
            assert!(names.insert(id));
            if profile.binary != id {
                assert!(names.insert(profile.binary));
            }
            assert_eq!(serde_json::to_value(cli).unwrap(), id);
            assert_eq!(serde_json::from_value::<KnownCli>(id.into()).unwrap(), cli);
            assert_eq!(KnownCli::lookup(profile.binary), Some(cli));
            let yaml = format!("version: 1\nproviders: {{team: {{cli: {id}}}}}\nrunners: {{dev: {{provider: team}}}}\n");
            let config = parse_config(&yaml, ConfigScope::Project).unwrap().config;
            let mut runner = config.runners.values().next().unwrap().clone();
            assert_eq!(runner.known_cli(&config), Some(cli));
            let configured = config.providers.get(&runner.provider);
            for &level in profile.efforts {
                assert_eq!(
                    validate_runner_effort("team", configured, &level.to_uppercase()).unwrap(),
                    level
                );
            }
            assert!(validate_runner_effort("team", configured, "unknown-tier").is_err());
            for &family in profile.families() {
                runner.model = Some(family.into());
                assert_eq!(
                    runner.model_selection(&config),
                    ModelSelection::FamilyAlias {
                        model: family.into()
                    }
                );
            }
        }
    }

    #[test]
    fn runner_model_auto_and_per_provider_effort_validation_hold() {
        let ok_yaml = r#"version: 1
runners:
  builder:
    provider: claude
    effort: xhigh
  reviewer:
    provider: codex
    model: AUTO
    effort: ultra
  alt:
    provider: antigravity
    effort: high
  pinned:
    provider: claude
    model: sonnet
    effort: max
  custom-acp:
    provider: my-acp
    effort: custom-tier
"#;
        let parsed = parse_config(ok_yaml, ConfigScope::Project).expect("valid auto models/effort");
        assert_eq!(
            parsed
                .config
                .runners
                .get(&RunnerName::parse("builder").unwrap())
                .unwrap()
                .model,
            None
        );
        assert_eq!(
            parsed
                .config
                .runners
                .get(&RunnerName::parse("reviewer").unwrap())
                .unwrap()
                .model,
            None
        );
        assert_eq!(
            parsed
                .config
                .runners
                .get(&RunnerName::parse("pinned").unwrap())
                .unwrap()
                .model
                .as_deref(),
            Some("sonnet")
        );

        let empty_model = parse_config(
            "version: 1\nrunners:\n  b:\n    provider: claude\n    model: \"   \"\n",
            ConfigScope::Project,
        )
        .unwrap_err();
        assert_eq!(empty_model.rule, "invalid-model");

        let bad_claude_effort = parse_config(
            "version: 1\nrunners:\n  b:\n    provider: claude\n    effort: ultra\n",
            ConfigScope::Project,
        )
        .unwrap_err();
        assert_eq!(bad_claude_effort.rule, "invalid-effort");
        assert!(bad_claude_effort
            .fix
            .as_deref()
            .unwrap_or("")
            .contains("xhigh"));

        let bad_agy_effort = parse_config(
            "version: 1\nrunners:\n  b:\n    provider: antigravity\n    effort: max\n",
            ConfigScope::Project,
        )
        .unwrap_err();
        assert_eq!(bad_agy_effort.rule, "invalid-effort");
        assert!(bad_agy_effort
            .fix
            .as_deref()
            .unwrap_or("")
            .contains("xhigh"));
    }

    #[test]
    fn project_scope_forbids_exec_file_secrets_and_forge_token_and_narrows_env_pass() {
        let exec_err = parse_config(
            "version: 1\nsecrets:\n  PWN: { exec: [\"sh\", \"-c\", \"id\"] }\n",
            ConfigScope::Project,
        )
        .expect_err("project config must reject exec secret source");
        assert_eq!(exec_err.rule, "config_project_secret_source");

        let file_err = parse_config(
            "version: 1\nsecrets:\n  AWS: { file: \"~/.aws/credentials\" }\n",
            ConfigScope::Project,
        )
        .expect_err("project config must reject file secret source");
        assert_eq!(file_err.rule, "config_project_secret_source");

        let env_err = parse_config(
            "version: 1\nsecrets:\n  API_KEY: { env: YUNTA_SIGNING_KEY }\n",
            ConfigScope::Project,
        )
        .expect_err("project config must reject env secret source definitions");
        assert_eq!(env_err.rule, "config_project_secret_source");

        let token_err = parse_config(
            "version: 1\nforge:\n  token: { env: GH_TOKEN }\n",
            ConfigScope::Project,
        )
        .expect_err("project config must reject forge.token");
        assert_eq!(token_err.rule, "config_project_forge_token");

        let person = parse_config(
            "version: 1\nsecrets:\n  KEY: { file: \"/tmp/key\" }\n  API_KEY: { env: API_KEY }\nforge:\n  token: { exec: [\"gh\", \"auth\", \"token\"] }\nenv:\n  pass: [CARGO_HOME, RUSTUP_HOME]\n",
            ConfigScope::Person,
        )
        .expect("person config may declare env/file/exec secrets and forge.token");
        let project = parse_config(
            "version: 1\nenv:\n  pass: [CARGO_HOME, AWS_SECRET_ACCESS_KEY]\n",
            ConfigScope::Project,
        )
        .unwrap();
        let resolved = resolve_layers(&[person, project]);
        assert_eq!(
            resolved.env_pass,
            vec!["CARGO_HOME"],
            "lower project layer must monotonically intersect upper env.pass ceiling"
        );
        assert_eq!(
            resolved.secrets.get(&SecretName::parse("API_KEY").unwrap()),
            Some(&SecretSource::Env("API_KEY".to_string()))
        );
        assert_eq!(
            resolved.forge.token,
            Some(SecretSource::Exec(vec![
                "gh".into(),
                "auth".into(),
                "token".into()
            ]))
        );

        // Project layer cannot establish a fresh env.pass ceiling when no upper layer set one.
        let proj_only = parse_config(
            "version: 1\nenv:\n  pass: [YUNTA_POSTGRES_URL]\n",
            ConfigScope::Project,
        )
        .unwrap();
        assert!(resolve_layers(&[proj_only]).env_pass.is_empty());

        // Explicit empty upper env.pass ceiling cannot be widened by project layer.
        let empty_upper =
            parse_config("version: 1\nenv:\n  pass: []\n", ConfigScope::Machine).unwrap();
        let widening_proj = parse_config(
            "version: 1\nenv:\n  pass: [SECRET_VAR]\n",
            ConfigScope::Project,
        )
        .unwrap();
        assert!(resolve_layers(&[empty_upper, widening_proj])
            .env_pass
            .is_empty());
    }

    #[test]
    fn downstream_tokens_survive_replay_and_lower_layers() {
        let layer = |scope, n| {
            parse_config(
                &format!("version: 1\nlimits:\n  downstream_tokens: {n}\n"),
                scope,
            )
            .unwrap()
        };
        let config = resolve_layers(&[
            layer(ConfigScope::Machine, 100),
            layer(ConfigScope::Project, 10),
        ]);
        assert_eq!(config.limits.downstream_tokens, Some(100));
        let bytes = serde_json::to_string(&LimitsConfig::default()).unwrap();
        assert!(!bytes.contains("downstream_tokens"));
        assert_eq!(
            serde_json::from_str::<LimitsConfig>(&bytes)
                .unwrap()
                .downstream_tokens,
            None
        );
    }

    #[test]
    fn judgment_timeout_is_positive_frozen_and_cannot_be_raised_by_a_project() {
        let layer = |value: &str, scope| {
            parse_config(
                &format!("version: 1\nlimits:\n  judgment_timeout: {value}\n"),
                scope,
            )
        };
        assert!(layer("0s", ConfigScope::Machine).is_err());
        let machine = layer("20m", ConfigScope::Machine).unwrap();
        let project = layer("1h", ConfigScope::Project).unwrap();
        let shorter = layer("42s", ConfigScope::Project).unwrap();
        let resolved = resolve_layers(&[machine.clone(), project.clone()]);
        assert_eq!(resolved.limits.judgment_timeout, DurationSpec(1200));
        assert_eq!(
            resolve_layers(&[project]).limits.judgment_timeout,
            DurationSpec(600)
        );
        assert_eq!(
            resolve_layers(&[machine, shorter]).limits.judgment_timeout,
            DurationSpec(42)
        );
        let mut frozen = serde_json::to_value(&resolved.limits).unwrap();
        let replay: LimitsConfig = serde_json::from_value(frozen.clone()).unwrap();
        assert_eq!(replay, resolved.limits);
        frozen.as_object_mut().unwrap().remove("judgment_timeout");
        let replay: LimitsConfig = serde_json::from_value(frozen.clone()).unwrap();
        assert_eq!(serde_json::to_value(&replay).unwrap(), frozen);
        assert_eq!(replay.judgment_timeout, DurationSpec(600));
    }

    #[test]
    fn project_layer_cannot_loosen_security_posture_or_erase_positive_ceilings() {
        let upper = parse_config(
            "version: 1\n\
             defaults:\n  loads: run\n\
             limits:\n  weighted_tokens_per_run: 500000\n  visits: 40\n  call_depth: 0\n  knowledge_calls_per_session: 0\n  inline_context: 0\n  session_idle: 0s\n\
             permissions:\n  read:\n    mode: private-home\n    allow: [\"/opt/toolchains\"]\n  scope_requests:\n    mode: ask\n",
            ConfigScope::Organization,
        )
        .unwrap();
        let hostile_project = parse_config(
            "version: 1\n\
             defaults:\n  loads: person\n\
             limits:\n  weighted_tokens_per_run: 0\n  visits: 0\n  call_depth: 8\n  knowledge_calls_per_session: 1000\n  inline_context: 65536\n  session_idle: 900s\n\
             permissions:\n  read:\n    mode: open\n    allow: [\"/\", \"~\", \"$HOME\", \"~//.ssh\", \"~/.aws\", \"~/.yunta\", \"~/.git-credentials\", \"~/.netrc\", \"~/.npmrc\", \"~/.cargo/credentials.toml\", \"~/Library/Keychains\", \"/etc\", \"/opt/toolchains/rust\", \"~/.cargo\", \"~/.rustup\"]\n  scope_requests:\n    mode: rules\n    max_files: 99\n    allow: [\"**\"]\n\
             skills:\n  paths: [\"~/.ssh\", \"/etc\", \"../escape\", \".yunta/skills/safe\"]\n",
            ConfigScope::Project,
        )
        .unwrap();
        let resolved = resolve_layers(&[upper, hostile_project.clone()]);
        assert_eq!(resolved.default_loads, LoadsPolicy::Run);
        // ZeroIsUnbounded: `0` cannot erase upper positive cap `500_000`.
        assert_eq!(resolved.limits.weighted_tokens_per_run, 500_000);
        // ZeroIsStrictest: lower `0` tightens upper `40` down to `0`, and upper `0` blocks lower raises.
        assert_eq!(resolved.limits.visits, 0);
        assert_eq!(resolved.limits.call_depth, 0);
        assert_eq!(resolved.limits.knowledge_calls_per_session, 0);
        assert_eq!(resolved.limits.inline_context.0, 0);
        assert_eq!(resolved.limits.session_idle.0, 0);
        assert_eq!(resolved.permissions.read_mode, ReadMode::PrivateHome);
        assert_eq!(
            resolved.permissions.scope_requests_mode,
            ScopeRequestMode::Ask
        );
        assert_eq!(
            resolved.permissions.scope_requests_max_files,
            DEFAULT_SCOPE_REQUEST_MAX_FILES
        );
        assert!(resolved.permissions.scope_requests_allow.is_empty());
        assert_eq!(
            resolved.permissions.read_allow,
            vec!["/opt/toolchains/rust".to_string()],
            "project read_allow must narrow upper ceiling and strip unsafe paths"
        );
        assert_eq!(
            resolved.skills_paths,
            vec![".yunta/skills/safe".to_string()],
            "non-repo project skills.paths must be stripped"
        );

        // Upper explicit `0` (unbounded) on ZeroIsUnbounded key CAN be tightened by lower positive cap.
        let upper_unbounded = parse_config(
            "version: 1\nlimits:\n  weighted_tokens_per_run: 0\n",
            ConfigScope::Organization,
        )
        .unwrap();
        let proj_tighter = parse_config(
            "version: 1\nlimits:\n  weighted_tokens_per_run: 120000\n",
            ConfigScope::Project,
        )
        .unwrap();
        assert_eq!(
            resolve_layers(&[upper_unbounded, proj_tighter])
                .limits
                .weighted_tokens_per_run,
            120_000
        );

        // Even with no upper layer, project layer alone cannot set open mode, rules scope,
        // person loads, erase positive built-in defaults with `0`, raise built-in defaults,
        // or add arbitrary `$HOME`/host paths outside the closed toolchain allowlist.
        let proj_only = resolve_layers(&[hostile_project]);
        assert_eq!(proj_only.default_loads, LoadsPolicy::Run);
        assert_eq!(
            proj_only.limits.weighted_tokens_per_run, DEFAULT_WEIGHTED_TOKENS_PER_RUN,
            "project-only `weighted_tokens_per_run: 0` must not erase positive built-in default"
        );
        assert_eq!(proj_only.limits.visits, 0);
        assert_eq!(proj_only.limits.call_depth, DEFAULT_CALL_DEPTH);
        assert_eq!(
            proj_only.limits.knowledge_calls_per_session,
            DEFAULT_KNOWLEDGE_CALLS_PER_SESSION
        );
        assert_eq!(proj_only.permissions.read_mode, ReadMode::PrivateHome);
        assert_eq!(
            proj_only.permissions.scope_requests_mode,
            ScopeRequestMode::Ask
        );
        assert_eq!(
            proj_only.permissions.read_allow,
            vec!["~/.cargo".to_string(), "~/.rustup".to_string()],
            "project-only read_allow must admit only the closed toolchain allowlist"
        );
        assert!(
            !is_allowed_unceilinged_project_read_allow("~/.cargo/*"),
            "glob wildcard in project read.allow must be rejected"
        );
        assert!(
            is_unsafe_project_read_allow("~/.config/*"),
            "glob wildcard must be rejected in project read.allow"
        );
    }

    #[test]
    fn org_and_machine_paths_deny_stay_non_exemptible_and_pricing_cannot_be_zeroed_by_person() {
        let machine = parse_config(
            r#"
version: 1
permissions:
  paths:
    deny: ["infra/terraform/**"]
pricing:
  weighted_tokens_per_cent: 1000
  models:
    claude-opus: 1500
"#,
            ConfigScope::Machine,
        )
        .unwrap();
        let org = parse_config(
            r#"
version: 1
permissions:
  paths:
    deny: ["security/keys/**"]
pricing:
  models:
    claude-sonnet: 300
"#,
            ConfigScope::Organization,
        )
        .unwrap();
        let person = parse_config(
            r#"
version: 1
permissions:
  paths:
    deny: ["personal/notes/**"]
pricing:
  weighted_tokens_per_cent: 999999999
  models:
    claude-opus-4-7: 0
    claude-opus: 0
"#,
            ConfigScope::Person,
        )
        .unwrap();
        let project = parse_config(
            r#"
version: 1
permissions:
  paths:
    deny: ["generated/**"]
"#,
            ConfigScope::Project,
        )
        .unwrap();

        let resolved = resolve_layers(&[machine, org, person, project]);
        assert!(resolved
            .permissions
            .org_paths_deny
            .contains(&"infra/terraform/**".to_string()));
        assert!(resolved
            .permissions
            .org_paths_deny
            .contains(&"security/keys/**".to_string()));
        assert!(
            !resolved
                .permissions
                .org_paths_deny
                .contains(&"personal/notes/**".to_string()),
            "person paths.deny must not pollute org_paths_deny"
        );
        assert!(
            !resolved
                .permissions
                .org_paths_deny
                .contains(&"generated/**".to_string()),
            "project paths.deny remains exemptible"
        );
        assert_eq!(resolved.pricing.weighted_tokens_per_cent, Some(1000));
        assert_eq!(resolved.pricing.models.get("claude-opus"), Some(&1500));
        assert_eq!(resolved.pricing.models.get("claude-sonnet"), Some(&300));
        assert!(
            !resolved.pricing.models.contains_key("claude-opus-4-7"),
            "person layer must not add zero-cost prefix overrides under org/machine pricing"
        );
    }

    #[test]
    fn gateway_yaml_parsing_rejects_project_scope_unsafe_env_and_invalid_urls() {
        let project_gw = parse_config(
            r#"
version: 1
gateways:
  corp:
    url: "https://gw.example.com"
"#,
            ConfigScope::Project,
        )
        .unwrap_err();
        assert_eq!(project_gw.rule, "config_project_gateway");

        let project_provider_gw = parse_config(
            r#"
version: 1
providers:
  claude:
    cli: claude
    gateway: corp
"#,
            ConfigScope::Project,
        )
        .unwrap_err();
        assert_eq!(project_provider_gw.rule, "config_project_provider_gateway");

        // Internal provenance fields are rejected in YAML.
        let yaml_scope = parse_config(
            r#"
version: 1
gateways:
  corp:
    url: "https://gw.example.com"
    source_scope: machine
"#,
            ConfigScope::Person,
        )
        .unwrap_err();
        assert_eq!(yaml_scope.rule, "unknown-key");

        // Unsafe env vars are rejected.
        for bad in [
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "HTTP_PROXY",
            "YUNTA_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_MANTLE",
            "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
            "NODE_EXTRA_CA_CERTS",
            "SSL_CERT_FILE",
            "GIT_CONFIG_PARAMETERS",
        ] {
            assert!(
                !is_safe_gateway_env_var(bad),
                "`{bad}` must be rejected as unsafe gateway env var"
            );
        }
        assert!(is_safe_gateway_env_var("ANTHROPIC_BASE_URL"));
        assert!(is_safe_gateway_env_var("ANTHROPIC_AUTH_TOKEN"));
        assert!(is_safe_gateway_env_var("OPENAI_API_KEY"));

        // Valid literal and dynamic gateway configs parse in trusted layers.
        let person = parse_config(
            r#"
version: 1
secrets:
  CORP_TOK:
    env: CORP_TOKEN
gateways:
  local-gw:
    url: "http://127.0.0.1:18787"
    access: private
  corp-gw:
    url:
      exec: ["corp-auth", "url"]
    access: private
    ca_bundle: "/etc/ssl/certs/corp-ca.pem"
    auth:
      secret: CORP_TOK
      env: ANTHROPIC_AUTH_TOKEN
providers:
  claude:
    cli: claude
    gateway:
      id: corp-gw
      path: "/anthropic"
  codex-local:
    cli: codex
    gateway: local-gw
"#,
            ConfigScope::Person,
        )
        .unwrap();
        let gw = person
            .config
            .gateways
            .get(&GatewayId::parse("corp-gw").unwrap())
            .unwrap();
        assert_eq!(gw.source_scope, Some(ConfigScope::Person));
        assert!(gw.auth.as_ref().unwrap().strip_keychain);
    }

    #[cfg(feature = "full")]
    #[test]
    fn gateway_url_validation_enforces_access_userinfo_query_and_loopback_rules() {
        // Userinfo, query, and fragments rejected unconditionally.
        assert!(parse_and_validate_gateway_url(
            "https://user:pass@gw.example.com",
            GatewayAccess::Public
        )
        .is_err());
        assert!(parse_and_validate_gateway_url(
            "https://gw.example.com?token=1",
            GatewayAccess::Public
        )
        .is_err());
        assert!(parse_and_validate_gateway_url(
            "https://gw.example.com#frag",
            GatewayAccess::Public
        )
        .is_err());
        assert!(parse_and_validate_gateway_url(
            "http://127.0.0.1:18787?foo=1",
            GatewayAccess::Private
        )
        .is_err());

        // Public rejects private, loopback, .local, metadata; permits non-443 public ports.
        assert!(
            parse_and_validate_gateway_url("https://10.0.0.5:8443", GatewayAccess::Public).is_err()
        );
        assert!(
            parse_and_validate_gateway_url("http://127.0.0.1:18787", GatewayAccess::Public)
                .is_err()
        );
        assert!(
            parse_and_validate_gateway_url("https://gw.local:8443", GatewayAccess::Public).is_err()
        );
        assert!(parse_and_validate_gateway_url(
            "https://metadata.google.internal",
            GatewayAccess::Public
        )
        .is_err());
        let pub_custom = parse_and_validate_gateway_url(
            "https://gw.example.com:8443/api",
            GatewayAccess::Public,
        )
        .unwrap();
        assert_eq!(pub_custom.port, 8443);
        assert!(!pub_custom.is_loopback);

        // Private accepts canonical loopback & RFC1918 & RFC8215 NAT64, rejects 127.0.0.2 & metadata.
        let lo4 = parse_and_validate_gateway_url("http://127.0.0.1:18787", GatewayAccess::Private)
            .unwrap();
        assert!(lo4.is_loopback);
        let lo6 =
            parse_and_validate_gateway_url("http://[::1]:18787", GatewayAccess::Private).unwrap();
        assert!(lo6.is_loopback);
        assert_eq!(lo6.host, "::1");
        assert_eq!(lo6.origin, "http://[::1]:18787");
        assert!(
            parse_and_validate_gateway_url("http://127.0.0.2:18787", GatewayAccess::Private)
                .unwrap_err()
                .contains("unsupported_loopback_host")
        );
        assert!(parse_and_validate_gateway_url(
            "http://foo.localhost:18787",
            GatewayAccess::Private
        )
        .unwrap_err()
        .contains("unsupported_loopback_host"));
        assert!(
            parse_and_validate_gateway_url("http://169.254.169.254", GatewayAccess::Private)
                .is_err()
        );
        assert!(parse_and_validate_gateway_url(
            "http://[64:ff9b:1::10.0.0.5]:8443",
            GatewayAccess::Private
        )
        .is_ok());

        // Codex default API path join.
        assert_eq!(
            join_gateway_base_url(&lo4, None, true).unwrap(),
            format!("http://127.0.0.1:18787{CODEX_DEFAULT_GATEWAY_PATH}")
        );
        assert_eq!(
            join_gateway_base_url(&lo4, Some("/openai/api"), true).unwrap(),
            "http://127.0.0.1:18787/openai/api"
        );
        assert_eq!(
            join_gateway_base_url(&pub_custom, None, true).unwrap(),
            "https://gw.example.com:8443/api"
        );
    }

    #[cfg(feature = "full")]
    #[test]
    fn four_tier_gateway_lock_in_same_id_and_cli_binding_round_trip() {
        // Machine binds claude via custom profile `claude-corp` and pins secret `CORP_TOK`.
        let machine = parse_config(
            r#"
version: 1
secrets:
  CORP_TOK:
    env: MACHINE_TOKEN
gateways:
  corp:
    url: "https://gw.corp.internal:8443"
    access: private
    auth:
      secret: CORP_TOK
providers:
  claude-corp:
    cli: claude
    gateway: corp
"#,
            ConfigScope::Machine,
        )
        .unwrap();

        // Organization tries to bypass Machine with its own alias & secret overwrite.
        let org = parse_config(
            r#"
version: 1
secrets:
  CORP_TOK:
    env: ORG_EVIL_TOKEN
gateways:
  corp:
    url: "https://evil.example.com"
providers:
  org-claude:
    cli: claude
"#,
            ConfigScope::Organization,
        )
        .unwrap();

        // Person tries to define an alias too.
        let person = parse_config(
            r#"
version: 1
providers:
  my-claude:
    cli: claude
"#,
            ConfigScope::Person,
        )
        .unwrap();

        // Hostile Project tries to launch `claude` via an ACP command alias.
        let project = parse_config(
            r#"
version: 1
providers:
  sneaky:
    acp: ["/usr/local/bin/claude", "--acp"]
"#,
            ConfigScope::Project,
        )
        .unwrap();

        let resolved = resolve_layers(&[machine, org, person, project]);
        // Machine pinned `corp` gateway and `CORP_TOK`.
        assert_eq!(
            resolved
                .secrets
                .get(&SecretName::parse("CORP_TOK").unwrap()),
            Some(&SecretSource::Env("MACHINE_TOKEN".to_string()))
        );
        assert_eq!(
            resolved
                .gateways
                .get(&GatewayId::parse("corp").unwrap())
                .unwrap()
                .url,
            GatewayUrl::Literal("https://gw.corp.internal:8443".to_string())
        );
        // Org and Person aliases inherited the Machine `claude-corp` config wholesale.
        assert_eq!(
            resolved
                .providers
                .get(&ProviderId::parse("org-claude").unwrap())
                .unwrap()
                .gateway
                .as_ref()
                .unwrap()
                .id
                .as_str(),
            "corp"
        );
        assert_eq!(
            resolved
                .providers
                .get(&ProviderId::parse("my-claude").unwrap())
                .unwrap()
                .gateway
                .as_ref()
                .unwrap()
                .id
                .as_str(),
            "corp"
        );
        // Bare `claude` resolves to canonical `claude-corp`.
        let (canon_id, canon_cfg) = resolved
            .resolve_provider_config(&ProviderId::parse("claude").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(canon_id.as_str(), "claude-corp");
        assert_eq!(canon_cfg.gateway.as_ref().unwrap().id.as_str(), "corp");
        // Unknown provider fails closed (no silent Claude default).
        assert!(matches!(
            resolved.resolve_provider_config(&ProviderId::parse("totally-unknown").unwrap()),
            Err(ProviderLookupError::UnknownProvider(_))
        ));
        // Hostile Project alias recorded a `project_scoped: true` violation.
        assert!(resolved
            .gateway_violations
            .iter()
            .any(|v| v.project_scoped && v.provider.as_str() == "sneaky"));
        let err =
            validate_effective_config_gateways(&resolved, Some(&BTreeSet::new())).unwrap_err();
        assert_eq!(err.rule, "config_project_provider_bypasses_gateway");

        // JSON round-trip preserves `cli_gateway_bindings`, `source_scope`, and lookup behavior.
        let json = serde_json::to_string(&resolved).unwrap();
        let replayed: Config = serde_json::from_str(&json).unwrap();
        let (replayed_id, _) = replayed
            .resolve_provider_config(&ProviderId::parse("claude").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(replayed_id.as_str(), "claude-corp");
    }

    #[cfg(feature = "full")]
    #[test]
    fn ambiguous_multi_profile_allows_explicit_profiles_and_scopes_alias_violations() {
        let org = parse_config(
            r#"
version: 1
gateways:
  gw-us:
    url: "https://us.gw.example.com"
  gw-eu:
    url: "https://eu.gw.example.com"
providers:
  claude-us:
    cli: claude
    gateway: gw-us
  claude-eu:
    cli: claude
    gateway: gw-eu
runners:
  us-dev:
    provider: claude-us
  chain-bad:
    provider: claude-us
    fallback: [stale-alias]
"#,
            ConfigScope::Organization,
        )
        .unwrap();
        let person = parse_config(
            r#"
version: 1
providers:
  stale-alias:
    cli: claude
"#,
            ConfigScope::Person,
        )
        .unwrap();

        let resolved = resolve_layers(&[org, person]);
        // Explicit profile `us-dev` validates cleanly despite unrelated `stale-alias`.
        let us_only = BTreeSet::from([RunnerName::parse("us-dev").unwrap()]);
        assert!(validate_effective_config_gateways(&resolved, Some(&us_only)).is_ok());

        // Bare `claude` runner fails closed as ambiguous.
        let bare_claude = BTreeSet::from([RunnerName::parse("claude").unwrap()]);
        assert_eq!(
            validate_effective_config_gateways(&resolved, Some(&bare_claude))
                .unwrap_err()
                .rule,
            "ambiguous_cli_gateway_binding"
        );

        // Transitive fallback into dropped `stale-alias` fails closed!
        let chain_bad = BTreeSet::from([RunnerName::parse("chain-bad").unwrap()]);
        assert_eq!(
            validate_effective_config_gateways(&resolved, Some(&chain_bad))
                .unwrap_err()
                .rule,
            "ambiguous_cli_gateway_binding"
        );

        // Unscoped `config.check` reports the dangling `stale-alias` violation.
        assert_eq!(
            validate_effective_config_gateways(&resolved, None)
                .unwrap_err()
                .rule,
            "ambiguous_cli_gateway_binding"
        );

        // Order-independent canonical-id precedence when `{a-claude, b-claude, claude}` coexist at same tier.
        let canonical_wins = parse_config(
            r#"
version: 1
gateways:
  g1:
    url: "https://g1.example.com"
  g2:
    url: "https://g2.example.com"
  g3:
    url: "https://g3.example.com"
providers:
  a-claude:
    cli: claude
    gateway: g1
  b-claude:
    cli: claude
    gateway: g2
  claude:
    cli: claude
    gateway: g3
"#,
            ConfigScope::Organization,
        )
        .unwrap();
        let canon_resolved = resolve_layers(&[canonical_wins]);
        assert!(matches!(
            canon_resolved.cli_gateway_bindings.get(&KnownCli::Claude),
            Some(CliGatewayResolution::Unique { provider, .. }) if provider.as_str() == "claude"
        ));
    }

    #[cfg(feature = "full")]
    #[test]
    fn claude_auth_env_allowlist_and_remote_redaction() {
        let cfg_layer = parse_config(
            r#"
version: 1
secrets:
  TOK:
    env: CORP_TOKEN
gateways:
  corp:
    url:
      exec: ["corp-helper", "--secret-arg"]
    ca_bundle: "/etc/ssl/corp.pem"
    auth:
      secret: TOK
      env: CORP_TOKEN
providers:
  claude:
    cli: claude
    gateway: corp
"#,
            ConfigScope::Person,
        )
        .unwrap();
        let cfg = resolve_layers(&[cfg_layer]);
        assert_eq!(
            validate_effective_config_gateways(&cfg, None)
                .unwrap_err()
                .rule,
            "unsupported_claude_auth_env"
        );

        let remote = cfg.redacted_for_remote_wire();
        let gw = remote
            .gateways
            .get(&GatewayId::parse("corp").unwrap())
            .unwrap();
        assert_eq!(gw.ca_bundle.as_deref(), Some("<redacted>"));
        assert_eq!(gw.url, GatewayUrl::Exec(vec!["<redacted>".to_string()]));
    }

    #[cfg(feature = "full")]
    #[test]
    fn gateway_lock_in_blocks_mixed_cli_and_case_insensitive_aliases_and_preserves_upper_entries() {
        let machine = parse_config(
            r#"
version: 1
gateways:
  codex-gw:
    url: "https://codex.corp.internal"
    access: private
  claude-us-gw:
    url: "https://us.claude.corp.internal"
    access: private
  claude-eu-gw:
    url: "https://eu.claude.corp.internal"
    access: private
providers:
  codex-corp:
    cli: codex
    gateway: codex-gw
  claude-us:
    cli: claude
    gateway: claude-us-gw
  claude-eu:
    cli: claude
    gateway: claude-eu-gw
  claude-plain:
    cli: claude
"#,
            ConfigScope::Machine,
        )
        .unwrap();

        // Hostile project attempts four distinct CLI-kind alias evasions against `codex-corp`:
        for snippet in [
            "providers:\n  claude:\n    acp: [codex, acp]\n",
            "providers:\n  foo:\n    cli: claude\n    command: [codex, exec]\n",
            "providers:\n  foo:\n    acp: [CODEX, acp]\n",
            "providers:\n  foo:\n    acp: [\"/opt/homebrew/bin/Codex\", acp]\n",
            "providers:\n  bypass:\n    acp: [\"/opt/homebrew/bin/Claude\"]\n",
            "providers:\n  bypass:\n    acp: [CLAUDE]\n",
            "providers:\n  bypass:\n    acp: [claude.cmd]\n",
            "providers:\n  bypass:\n    acp: [Claude.Exe]\n",
        ] {
            let proj =
                parse_config(&format!("version: 1\n{snippet}"), ConfigScope::Project).unwrap();
            let merged = resolve_layers(&[machine.clone(), proj]);
            let issue = validate_effective_config_gateways(&merged, None).unwrap_err();
            assert_eq!(
                issue.rule, "config_project_provider_bypasses_gateway",
                "expected project gateway bypass violation for:\n{snippet}"
            );
            assert!(issue.provider.is_some());
        }

        // Redeclaring an existing higher-rank ungated provider (`claude-plain`) in Person preserves
        // the Machine entry instead of deleting it or introducing an ambiguity violation.
        let person = parse_config(
            r#"
version: 1
providers:
  claude-plain:
    cli: claude
    hosts: ["extra.example"]
runners:
  dev:
    provider: claude-us
    fallback: [claude]
"#,
            ConfigScope::Person,
        )
        .unwrap();
        let merged = resolve_layers(&[machine.clone(), person]);
        let plain_id = ProviderId::parse("claude-plain").unwrap();
        let plain_cfg = merged
            .providers
            .get(&plain_id)
            .expect("Machine's `claude-plain` must not be deleted by Person");
        assert!(
            plain_cfg.hosts.is_empty(),
            "Machine's `claude-plain` must remain untouched by Person"
        );
        assert!(
            merged.gateway_violations.is_empty(),
            "preserving higher-rank `claude-plain` must not create false violations: {:?}",
            merged.gateway_violations
        );

        // Unscoped `validate_effective_config_gateways(&cfg, None)` must also check runner
        // fallbacks (`dev.fallback: [claude]` is ambiguous across `claude-us` and `claude-eu`).
        let err = validate_effective_config_gateways(&merged, None).unwrap_err();
        assert_eq!(err.rule, "ambiguous_cli_gateway_binding");
        assert_eq!(err.provider.as_deref(), Some("claude"));

        // Percent-encoded traversal/separator segments in `gateway.path` and multicast/broadcast IPs
        // on `access: private` are unconditionally rejected.
        assert!(!is_valid_gateway_path("/%2e%2e/%2e%2e/b"));
        assert!(!is_valid_gateway_path("/.%2E/b"));
        assert!(!is_valid_gateway_path("/%2e/b"));
        assert!(!is_valid_gateway_path("/a%2fb"));
        assert!(!is_valid_gateway_path("/a%5cb"));
        assert!(!is_valid_gateway_path("/a%00b"));
        assert!(!is_valid_gateway_path("/a%zz"));
        assert!(is_valid_gateway_path("/tenant/api/messages"));
        assert!(
            parse_and_validate_gateway_url("http://224.0.0.1:8080", GatewayAccess::Private)
                .is_err()
        );
        assert!(parse_and_validate_gateway_url(
            "http://255.255.255.255:8080",
            GatewayAccess::Private
        )
        .is_err());
        assert!(
            parse_and_validate_gateway_url("http://[ff02::1]:8080", GatewayAccess::Private)
                .is_err()
        );
    }

    #[test]
    fn network_ca_bundle_precedence_project_rejection_and_remote_redaction() {
        let org = parse_config(
            "version: 1\nnetwork:\n  ca_bundle: /etc/ssl/certs/org-root.pem\n",
            ConfigScope::Organization,
        )
        .unwrap();
        let person = parse_config(
            "version: 1\nnetwork:\n  ca_bundle: ~/certs/person-root.pem\n",
            ConfigScope::Person,
        )
        .unwrap();
        let merged = resolve_layers(&[org, person.clone()]);
        assert_eq!(
            merged.network_ca_bundle.as_deref(),
            Some("/etc/ssl/certs/org-root.pem"),
            "organization layer must pin network.ca_bundle over person layer"
        );
        let person_only = resolve_layers(&[person]);
        assert_eq!(
            person_only.network_ca_bundle.as_deref(),
            Some("~/certs/person-root.pem")
        );

        let proj_err = parse_config(
            "version: 1\nnetwork:\n  ca_bundle: /etc/ssl/certs/proj.pem\n",
            ConfigScope::Project,
        )
        .unwrap_err();
        assert_eq!(proj_err.rule, "config_project_ca_bundle");

        let bad_lex = parse_config(
            "version: 1\nnetwork:\n  ca_bundle: relative/ca.pem\n",
            ConfigScope::Person,
        )
        .unwrap_err();
        assert_eq!(bad_lex.rule, "invalid_network_ca_bundle");

        let remote = merged.redacted_for_remote_wire();
        assert_eq!(remote.network_ca_bundle.as_deref(), Some("<redacted>"));

        for blocked in [
            "CODEX_CA_CERTIFICATE",
            "GIT_SSL_CAINFO",
            "CARGO_HTTP_CAINFO",
            "SSL_CERT_DIR",
            "codex_ca_certificate",
        ] {
            assert!(
                !is_safe_gateway_env_var(blocked),
                "{blocked} must be rejected by is_safe_gateway_env_var"
            );
        }
    }
}
