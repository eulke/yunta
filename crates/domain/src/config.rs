//! Layered Yunta configuration model, parsing, and ceiling-preserving resolution.
//!
//! Layers merge from most general to nearest: machine -> operator -> shared -> person ->
//! project -> run flags. Ceilings (`limits`, `network`, `permissions`, allowed
//! providers/models) only shrink on the way down, and `ask` only rises.
//! A project's starter profiles fill gaps in the resolved catalog. They stay
//! separate from explicit definitions because a nearer definition of an
//! assigned profile changes what the assigning owner authorized.
//!
//! Provider profiles resolve before built-in aliases. The provider catalog
//! supplies the same CLI facts to offline checks and execution.
//!
//! A resolved [`Config`] holds two parts, grouped as the YAML is. [`RunConfig`] is what the
//! work is: a run freezes it in `run_created`, and replay and judgment read only it.
//! [`HostConfig`] is how this machine reaches a provider and what its processes may read: each
//! launch resolves it again from the live trusted layers and the project file the run started
//! with. A new key that names a credential, a host path, a proxy, or a provider profile belongs
//! in `HostConfig`; one whose value replay must see unchanged belongs in `RunConfig`. Freezing
//! host keys and re-recording them at each resume is rejected: it writes credentials and paths
//! into the log and still leaves every launch between two resumes with stale values.

mod agent_profile;

pub use agent_profile::{AgentProfileIcon, AgentProfilePersonality};
pub use yunta_provider_catalog::KnownCli;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::IpAddr;
use std::sync::OnceLock;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::environment::{
    EnvResetStrategy, EnvServiceReadiness, EnvServiceResources, EnvServiceSpec, EnvironmentSpec,
    DEFAULT_ENV_MAX_TTL_SECS, DEFAULT_SERVICE_READINESS_TIMEOUT_SECS,
};
use crate::expr::LiteralSepGlob;
use crate::id::{
    AgentName, BridgeName, ByteSize, CommandName, DurationSpec, EnvName, FactName, McpServerName,
    ProjectId, ProviderId, SecretName, SkillName, SourceId,
};
use crate::ingestion::{
    IngestionRouteMatch, IngestionRouteRule, WorkItemPriority, MAX_ADOPTION_LEVEL,
};
use crate::limit_keys::{read_price, refuse_renamed, LimitKeys, Place};
use crate::merge_queue::{
    MergeQueueConfig, MergeQueueMode, StaleApprovalPolicy, DEFAULT_MERGE_QUEUE_MAX_REPAIRS,
};
use crate::model::{Candidate, Fallback, FallbackModel, NotAFallback};
use crate::network::{parse_network_words, NetworkSpec};
use crate::outside_plan::{OutsidePlan, OutsidePlanLayers};
use crate::roles::{self, FrozenRoles, RoleAssignment};
use crate::spend::{Rate, SpendLimit};
use crate::yaml::{parse_yaml, reject_unknown_keys, SourceSpan, YamlError, YamlNode, YamlValue};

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
/// Default forge polling interval in seconds for `external` gates.
pub const DEFAULT_FORGE_POLL_SECS: u64 = 60;
/// Default hook step timeout in seconds.
pub const DEFAULT_HOOK_TIMEOUT_SECS: u64 = 60;

/// What a model costs, for the person who configures this machine.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct PricesConfig {
    #[serde(default)]
    pub source: PriceSource,
    /// Rates that hold instead of the published ones, by the ID of a model, the start of several
    /// IDs, or a family.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, Rate>,
}

/// Where the published prices come from.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PriceSource {
    /// The public list.
    #[default]
    Public,
    /// The list built in, with nothing downloaded.
    Off,
    /// A list at this `https` address, in the format of the public one.
    Url(String),
}

impl PricesConfig {
    /// The rate the person set for `model`: the one of its ID, or else of the longest start of
    /// it, or else of its family. So a rate for `opus` is the one of `claude-opus-5-6` until that
    /// version has its own.
    #[must_use]
    pub fn rate_of(&self, model: &str) -> Option<Rate> {
        crate::prices::own_rate(&self.models, model)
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
    /// Defaults a person or organization shares with all callers, including bridges.
    Shared,
    Person,
    Project,
    RunFlags,
}

impl ConfigScope {
    /// Whose choice an inherited setting is, in words for the person reading it.
    #[must_use]
    pub const fn adjective(self) -> &'static str {
        match self {
            Self::Machine => "machine",
            Self::Organization => "organization",
            Self::Shared => "shared",
            Self::Person => "personal",
            Self::Project => "project",
            Self::RunFlags => "run",
        }
    }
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
pub enum LoadsPolicy {
    #[default]
    Run,
    Person,
}

impl LoadsPolicy {
    /// The policy as the configuration spells it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Person => "person",
        }
    }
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

/// Configured project command specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommandSpec {
    pub cmd: String,
    /// What it reaches. One that says nothing takes the `localhost` of the configuration, and an
    /// empty list takes nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<Vec<String>>")]
    pub network: Option<NetworkSpec>,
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

/// `providers.<id>.gateway`: where this provider's model traffic goes instead of the CLI's public
/// hosts. Its trust is the rank of the layer that declares the provider.
/// Not a credential: the provider's `secrets` carry the token the gateway expects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderGateway {
    /// Gateway URL: a literal, or the host source that prints it.
    pub url: GatewayUrl,
    /// Network reach class (`public` default, or `private` for RFC1918 and loopback gateways).
    #[serde(default)]
    pub access: GatewayAccess,
    /// The variable an agent reads its base URL from, for an agent the catalog names none for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url_env: Option<String>,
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
    /// agent profiles must select an explicit profile id.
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

/// Why a provider id resolves to no single provider config.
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigGatewayIssue {
    pub rule: &'static str,
    pub message: String,
    pub fix: String,
    /// The provider the issue is about.
    pub provider: String,
    /// The agent profile whose check gave the issue. `None` for an issue no agent profile's check gives: a
    /// project entry that rebinds a gateway-bound provider, and a provider checked on its own.
    pub agent_profile: Option<AgentName>,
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
    /// Variable the provider process receives -> declared secret that fills it. A secret in one
    /// of the CLI's credential variables makes these secrets the provider's credential.
    #[serde(default)]
    pub secrets: BTreeMap<String, SecretName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<ProviderGateway>,
    /// What every session of this provider loads, in place of the session's own policy. Only a
    /// trusted layer sets it: a project cannot hand itself the person's configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loads: Option<LoadsPolicy>,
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

    /// Declared secrets that land in a variable `cli` reads its credential from; see
    /// [`credential_secrets`].
    pub fn credential_secrets(
        &self,
        cli: Option<KnownCli>,
    ) -> impl Iterator<Item = (&'static str, &SecretName)> + '_ {
        credential_secrets(cli, &self.secrets)
    }
}

/// The entries of a provider's `secrets` (variable -> secret) that land in a variable `cli` reads
/// its credential from, in the catalog's order. Any entry makes these secrets the provider's
/// credential, so the person's login is never offered to the session. A secret in any other
/// variable is only passed to the process.
pub fn credential_secrets(
    cli: Option<KnownCli>,
    secrets: &BTreeMap<String, SecretName>,
) -> impl Iterator<Item = (&'static str, &SecretName)> + '_ {
    cli.map_or(&[][..], |c| c.profile().credential_env)
        .iter()
        .filter_map(|var| secrets.get(*var).map(|name| (*var, name)))
}

/// Whether `cli` takes `level`, whatever the model.
#[must_use]
pub fn knows_effort(cli: KnownCli, level: &str) -> bool {
    effort_choices(cli).any(|known| known == level)
}

pub fn effort_choices(cli: KnownCli) -> impl Iterator<Item = &'static str> {
    let levels = cli.profile().efforts;
    let adaptive = levels.contains(&"medium") && !levels.contains(&"adaptive");
    levels.iter().copied().chain(adaptive.then_some("adaptive"))
}

/// What people call `provider`, which runs `cli`: `Claude Code` for `claude`,
/// `Claude Code (team)` for a profile of it, and its ID for an agent Yunta knows nothing about.
#[must_use]
pub fn provider_name(provider: &ProviderId, cli: Option<KnownCli>) -> String {
    let id = provider.as_str();
    match cli.map(KnownCli::profile) {
        None => id.to_owned(),
        Some(profile) if id == profile.id || id == profile.binary => profile.name.to_owned(),
        Some(profile) => format!("{} ({id})", profile.name),
    }
}

/// Validate the effort against the effective binding, preserving custom ACP values.
pub fn validate_agent_profile_effort(
    provider: &str,
    configured: Option<&ProviderConfig>,
    raw_effort: &str,
) -> Result<String, (String, String)> {
    let trimmed = raw_effort.trim();
    if trimmed.is_empty() {
        return Err((
            "agent profile `effort` cannot be empty".to_string(),
            "omit `effort` or set a valid reasoning effort level".to_string(),
        ));
    }
    if let Some(cli) = resolve_cli(provider, configured) {
        let normalized = trimmed.to_ascii_lowercase();
        if knows_effort(cli, &normalized) {
            Ok(normalized)
        } else {
            let options = effort_choices(cli).collect::<Vec<_>>().join(", ");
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

/// [`validate_agent_profile_effort`] for the level `model` asks for in the list of an agent profile. The level
/// it takes from the agent profile is no mistake of the list, and is left out where the model lacks it.
pub fn validate_fallback_effort(
    model: &FallbackModel,
    configured: Option<&ProviderConfig>,
) -> Result<(), (String, String)> {
    let provider = model.provider.as_str();
    let valid =
        (model.level()).map(|level| validate_agent_profile_effort(provider, configured, level));
    valid.transpose().map(drop)
}

impl AgentProfile {
    /// The fields a layer may set or an editor may copy from a parent layer.
    pub const KEYS: &'static [&'static str] = &[
        "provider",
        "model",
        "effort",
        "fallback",
        "icon",
        "personality",
    ];

    /// A bare provider uses its own model and carries no agent profile instructions.
    #[must_use]
    pub fn new(provider: ProviderId) -> Self {
        Self {
            provider,
            model: None,
            effort: None,
            fallback: Vec::new(),
            icon: None,
            personality: None,
        }
    }

    /// Resolve named provider profiles before interpreting provider-specific aliases.
    pub fn known_cli(&self, config: &Config) -> Option<KnownCli> {
        config.host.cli_of(&self.provider)
    }

    /// What is wrong with the levels that it and the models of its list ask for, each with its
    /// fix. The profile that says which CLI a provider is can be of another layer, so a layer
    /// alone does not tell: `providers` are the merged ones.
    pub fn level_mistakes<'a>(
        &'a self,
        providers: &'a BTreeMap<ProviderId, ProviderConfig>,
    ) -> impl Iterator<Item = (String, String)> + 'a {
        let own = self.effort.as_deref().and_then(|level| {
            let configured = providers.get(&self.provider);
            validate_agent_profile_effort(self.provider.as_str(), configured, level).err()
        });
        let listed = self.fallback_models().filter_map(|model| {
            validate_fallback_effort(model, providers.get(&model.provider)).err()
        });
        own.into_iter().chain(listed)
    }
}

/// Who a step can run with: a provider, the rule for its model, how much effort it asks for, and
/// who takes over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentProfile {
    pub provider: ProviderId,
    /// Absent or `auto` for the CLI's own default, a family such as `opus` for its newest
    /// version, or an ID such as `claude-opus-5-6` to stay on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// A level of the model it stands for, or `adaptive` for a model that adapts its own.
    #[serde(default)]
    pub effort: Option<String>,
    /// What takes over, in order, when the account of this one is refused.
    #[serde(default)]
    pub fallback: Vec<Fallback>,
    /// The face of this agent profile, independent of the provider and model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<AgentProfileIcon>,
    /// The working style applied to visits this agent profile starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personality: Option<AgentProfilePersonality>,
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
    /// What one run may use: `cost_per_run`, `tokens_per_run`.
    #[serde(default, skip_serializing_if = "SpendLimit::is_none")]
    pub run: SpendLimit,
    /// What one session may use: `cost_per_session`, `tokens_per_session`.
    #[serde(default, skip_serializing_if = "SpendLimit::is_none")]
    pub session: SpendLimit,
    /// What a plan leaves of the run's limit for what comes after it: `downstream_cost`,
    /// `downstream_tokens`.
    #[serde(default, skip_serializing_if = "SpendLimit::is_none")]
    pub downstream: SpendLimit,
    /// Refuse to start a run that has a limit no provider holds exactly.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strict_budget: bool,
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

    /// Takes the limits in dollars out, for who may not see prices.
    pub(crate) fn redact_prices(&mut self) {
        for limit in [&mut self.run, &mut self.session, &mut self.downstream] {
            *limit = limit.without_prices();
        }
    }
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            run: SpendLimit::NONE,
            session: SpendLimit::NONE,
            downstream: SpendLimit::NONE,
            strict_budget: false,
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

/// What a confined process may read on this machine: `permissions.read.mode`, `.allow` and
/// `.deny`.
/// Not `PermissionsConfig`: these paths describe the machine, not the work, so a run resolves
/// them at each launch instead of freezing them.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct ReadPermissions {
    pub mode: ReadMode,
    #[serde(default)]
    pub allow: Vec<String>,
    /// Paths no launched process reads: each `~`, `~/...` or absolute, and `*` in the last
    /// component matches any run of characters in a name. No other character is a pattern;
    /// parsing refuses an entry that would hide less than it says.
    #[serde(default)]
    pub deny: Vec<String>,
}

/// What of this machine, outside the box, its programs may use: `permissions.system.allow`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct SystemPermissions {
    /// Each is the path of a Unix socket or of a device, `~/...` or absolute, or the name of a
    /// service or of a driver of macOS, where `*` at the end stands for any ending.
    #[serde(default)]
    pub allow: Vec<String>,
}

/// Which files the work edits and which commands it runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PermissionsConfig {
    #[serde(default)]
    pub paths_deny: Vec<String>,
    /// Organization-mandated protected path patterns that cannot be exempted by `allows_protected_proposal`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub org_paths_deny: Vec<String>,
    #[serde(default)]
    pub commands_allow: Vec<String>,
    #[serde(default)]
    pub commands_deny: Vec<String>,
    /// What each layer said a step does with a file its plan does not name.
    #[serde(default)]
    pub outside_plan: OutsidePlanLayers,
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

/// Pull request settings. Only Git supplies the project's repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ForgeConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connector: Option<BridgeName>,
    /// The host records the project owner with the selected connector. YAML cannot set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    /// A Git remote alias in this checkout. URLs and paths belong to Git.
    pub remote: String,
    /// Receipt verification reserializes stored events byte for byte. Preserve a
    /// recorded name or null in its original position, without adding the field
    /// to a new run. No configuration layer or delivery path uses this value.
    #[serde(
        default,
        rename = "repo",
        with = "serde_with::rust::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(skip)]
    recorded_repository: Option<Option<String>>,
    pub poll: DurationSpec,
}

impl Default for ForgeConfig {
    fn default() -> Self {
        Self {
            connector: None,
            organization: None,
            title: None,
            remote: "origin".to_string(),
            recorded_repository: None,
            poll: DurationSpec(DEFAULT_FORGE_POLL_SECS),
        }
    }
}

impl ForgeConfig {
    /// Git accepts a URL or path in many positions that also accept a remote alias.
    /// Limit the setting to a single name, including when read from older events.
    pub fn valid_remote_alias(remote: &str) -> bool {
        !remote.is_empty()
            && !remote.starts_with(['-', '.'])
            && !remote.ends_with('.')
            && !remote.ends_with(".lock")
            && !remote.contains("..")
            && remote
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    }

    /// Identifies a connector source from its canonical authority and repository path.
    /// A host must exclude URLs, user information and path components.
    pub fn repository_id(host: &str, name: &str) -> Option<ProjectId> {
        if !name.contains('/') || !safe_repository_path(name) {
            return None;
        }
        let authority = url::Url::parse(&format!("git://{host}")).ok()?;
        let mut canonical = authority.host_str()?.to_ascii_lowercase();
        if let Some(port) = authority.port() {
            if port == 0 {
                return None;
            }
            canonical.push_str(&format!(":{port}"));
        }
        if !canonical.eq_ignore_ascii_case(host) {
            return None;
        }
        Some(ProjectId::from_origin(&format!("{canonical}/{name}")))
    }

    /// Identifies an authority-bearing URL returned by Git. Only the origin digest and
    /// repository path survive. A bare path can name a local directory.
    pub fn repository_origin(remote_url: &str) -> Option<(ProjectId, String)> {
        let raw = remote_url.trim();
        let parsed = if raw.contains("://") {
            url::Url::parse(raw).ok()?
        } else if let Some((authority, path)) = raw.split_once(':') {
            // SCP syntax accepts a host without a user. Require a DNS name in
            // that case to keep drive letters and local URI schemes out.
            if !authority.contains(['@', '.'])
                || authority.contains(['/', '\\'])
                || path.starts_with(':')
            {
                return None;
            }
            url::Url::parse(&format!("ssh://{authority}/{path}")).ok()?
        } else {
            return None;
        };
        if !matches!(parsed.scheme(), "https" | "http" | "ssh" | "git") {
            return None;
        }
        let path = parsed.path().trim_matches('/');
        let name = path.strip_suffix(".git").unwrap_or(path);
        let mut host = parsed.host_str()?.to_ascii_lowercase();
        match (parsed.scheme(), parsed.port()) {
            ("ssh", Some(22)) | ("git", Some(9418)) | (_, None) => {}
            (_, Some(port)) => host.push_str(&format!(":{port}")),
        }
        Some((Self::repository_id(&host, name)?, name.to_owned()))
    }
}

fn safe_repository_path(path: &str) -> bool {
    path.split('/').all(|part| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
    })
}

/// What the layers resolve to: the work and how this machine runs it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct Config {
    #[serde(flatten)]
    pub run: RunConfig,
    #[serde(flatten)]
    pub host: HostConfig,
}

impl Config {
    /// Returns a clone safe to expose over RPC, redacting embedded credentials in
    /// repository, proxy, and gateway URLs.
    #[must_use]
    pub fn redacted_for_wire(&self) -> Self {
        Self {
            run: self.run.redacted_for_wire(),
            host: self.host.redacted_for_wire(),
        }
    }

    /// Returns a clone safe to expose to remote RPC callers (`config.get`), additionally
    /// redacting the host-only `network.ca_bundle` path and dynamic gateway URL sources.
    #[must_use]
    pub fn redacted_for_remote_wire(&self) -> Self {
        Self {
            run: self.run.redacted_for_remote_wire(),
            host: self.host.redacted_for_remote_wire(),
        }
    }

    /// The same for who may not see prices: no limit in dollars, and no price somebody wrote.
    #[must_use]
    pub fn without_prices(mut self) -> Self {
        self.run.limits.redact_prices();
        let side_chat = &mut self.host.side_chat.per_day;
        *side_chat = side_chat.without_prices();
        self.host.prices.models.clear();
        self
    }
}

/// What the work is. Frozen in `run_created`: replay and judgment depend on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunConfig {
    /// The registered project's owner when the run begins. Replay never consults today's directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_owner: Option<crate::settings::SettingsOwner>,
    /// Distinguishes two organizations that use the same ID at different times.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_generation: Option<u64>,
    /// Explicitly choosing main keeps the forge from substituting its detected default branch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit_project_base: bool,
    pub project_base: String,
    #[serde(default)]
    pub commands: BTreeMap<CommandName, CommandSpec>,
    #[serde(default)]
    pub guards: Vec<CommandName>,
    #[serde(default)]
    pub judges: Vec<String>,
    #[serde(default)]
    pub silencers: Vec<String>,
    #[serde(default)]
    pub agent_profiles: BTreeMap<AgentName, AgentProfile>,
    /// The assignments in force. Targets name actual agent profiles and never resolve through this map.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub assignments: BTreeMap<AgentName, RoleAssignment>,
    /// What the run fixes in addition to configured agent profiles when it uses a role binding.
    #[serde(default, skip_serializing_if = "FrozenRoles::is_empty")]
    pub role_plan: FrozenRoles,
    pub default_ask: AskPolicy,
    pub default_loads: LoadsPolicy,
    pub limits: LimitsConfig,
    /// Hosts every agent session reaches beyond those of its provider. `localhost` among them
    /// opens the ports of this machine to every step and every check.
    #[serde(default)]
    pub network_hosts: Vec<String>,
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
    #[serde(default = "default_true")]
    pub metrics_enabled: bool,
    #[serde(default)]
    pub merge_queue: MergeQueueConfig,
    #[serde(default)]
    pub adoption_level: Option<u8>,
    #[serde(default)]
    pub ingestion_routes: Vec<IngestionRouteRule>,
}

impl RunConfig {
    /// The agent profiles that a session which starts from any of `roots` can go through, each once:
    /// those, then the ones in their lists, then the ones in the lists of these. A name of no
    /// agent profile is left out.
    #[must_use]
    pub fn agent_profiles_from<'a>(
        &'a self,
        roots: impl IntoIterator<Item = &'a AgentName>,
    ) -> Vec<(&'a AgentName, &'a AgentProfile)> {
        let mut found: Vec<(&AgentName, &AgentProfile)> = Vec::new();
        let mut names: VecDeque<&AgentName> = roots.into_iter().collect();
        while let Some(name) = names.pop_front() {
            if found.iter().any(|(known, _)| *known == name) {
                continue;
            }
            if let Some(agent_profile) = self.agent_profiles.get_key_value(name) {
                names.extend(agent_profile.1.fallback_agent_profiles());
                found.push(agent_profile);
            }
        }
        found
    }

    /// What `name` is of when a step, a resume or a list asks for it: the agent profile called so, or
    /// the provider called so with its own model and level. `None` for a name no provider can
    /// have.
    #[must_use]
    pub fn definition_of(&self, name: &AgentName) -> Option<AgentProfile> {
        self.agent_profiles
            .get(name)
            .cloned()
            .or_else(|| ProviderId::parse(name.as_str()).ok().map(AgentProfile::new))
    }

    /// Remote readers can identify the agent profile without receiving its prompt instructions.
    pub(crate) fn redacted_for_remote_wire(&self) -> Self {
        let mut out = self.redacted_for_wire();
        for agent_profile in out.agent_profiles.values_mut() {
            agent_profile.personality = None;
        }
        out
    }

    /// Keeps paths and credentials in a stored remote field out of RPC responses.
    #[must_use]
    pub fn redacted_for_wire(&self) -> Self {
        let mut out = self.clone();
        out.forge.recorded_repository = None;
        if !ForgeConfig::valid_remote_alias(&out.forge.remote) {
            out.forge.remote = "<redacted>".to_owned();
        }
        out
    }
}

/// The side chat, where a person asks about a run: whether it answers, what answers and what a
/// person may use on it. Not one of a run's `limits`, which a run freezes and a question never
/// counts in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SideChatConfig {
    pub enabled: bool,
    /// The agent profile that answers. Without it, the provider the run already uses, on its light
    /// choice, so what the run holds reaches no other provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_profile: Option<AgentName>,
    /// What one person may use over the last 24 hours, in all runs: `cost_per_day`,
    /// `tokens_per_day`.
    #[serde(default, skip_serializing_if = "SpendLimit::is_none")]
    pub per_day: SpendLimit,
}

impl Default for SideChatConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            agent_profile: None,
            per_day: SpendLimit::NONE,
        }
    }
}

/// How this machine reaches a provider and what its processes may read. Never frozen: resolved
/// each time something launches, from the live trusted layers and the project file the run
/// started with.
/// Not a `RunConfig`: nothing here decides what the work is, so replay never reads it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct HostConfig {
    #[serde(default)]
    pub providers: BTreeMap<ProviderId, ProviderConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cli_gateway_bindings: BTreeMap<KnownCli, CliGatewayResolution>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gateway_violations: Vec<ConfigGatewayViolation>,
    #[serde(default)]
    pub secrets: BTreeMap<SecretName, SecretSource>,
    #[serde(default)]
    pub upstream_proxy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_ca_bundle: Option<String>,
    #[serde(default)]
    pub env_pass: Vec<String>,
    #[serde(default)]
    pub read: ReadPermissions,
    #[serde(default)]
    pub system: SystemPermissions,
    #[serde(default)]
    pub sandbox_external: bool,
    #[serde(default)]
    pub side_chat: SideChatConfig,
    /// Read when a turn is priced, and the event of the turn keeps the rate.
    #[serde(default)]
    pub prices: PricesConfig,
}

impl HostConfig {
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

    /// The ID of the built-in `cli` beside the profiles: its own, or the name of its program when
    /// a profile takes that one. `None` when profiles take both.
    #[must_use]
    pub fn builtin_id(&self, cli: KnownCli) -> Option<ProviderId> {
        let profile = cli.profile();
        let names = [profile.id, profile.binary].into_iter();
        let mut ids = names.filter_map(|name| ProviderId::parse(name).ok());
        ids.find(|id| !self.providers.contains_key(id))
    }

    /// The provider whose session an agent profile that writes `provider` opens, by the ID that lists,
    /// sessions and the organization's policy have it by: the profile of that name, the one that
    /// binds the CLI of that name, or the CLI by its [`Self::builtin_id`]. A name nothing
    /// answers to stands for itself.
    #[must_use]
    pub fn launches_as(&self, provider: &ProviderId) -> ProviderId {
        let cli = KnownCli::lookup(provider.as_str());
        let Some(cli) = cli.filter(|_| !self.providers.contains_key(provider)) else {
            return provider.clone();
        };
        match self.cli_gateway_bindings.get(&cli) {
            Some(CliGatewayResolution::Unique { provider, .. }) => provider.clone(),
            _ => self.builtin_id(cli).unwrap_or_else(|| provider.clone()),
        }
    }

    /// The CLI a session of `provider` runs: that of the profile that binds the name, or the
    /// built-in of that name. `None` for an agent Yunta knows nothing about.
    #[must_use]
    pub fn cli_of(&self, provider: &ProviderId) -> Option<KnownCli> {
        let bound = self.resolve_provider_config(provider).ok().flatten();
        resolve_cli(provider.as_str(), bound.map(|(_, profile)| profile))
    }

    /// Whether a session of `provider` can be asked for `level`, whatever its model. An agent
    /// Yunta knows nothing about takes any.
    #[must_use]
    pub fn knows_effort(&self, provider: &ProviderId, level: &str) -> bool {
        self.cli_of(provider)
            .is_none_or(|cli| knows_effort(cli, level))
    }

    /// The provider that has `name`, also when several profiles bind it and its launch has to
    /// say so. `None` when no provider has it.
    fn provider_called(&self, name: &AgentName) -> Option<ProviderId> {
        let id = ProviderId::parse(name.as_str()).ok()?;
        let resolved = self.resolve_provider_config(&id);
        let is_one = !matches!(resolved, Err(ProviderLookupError::UnknownProvider(_)));
        is_one.then_some(id)
    }

    /// Returns a clone safe to expose over RPC, redacting any credential inside `upstream_proxy`,
    /// the literal URL of a gateway or the address of a price list.
    #[must_use]
    pub fn redacted_for_wire(&self) -> Self {
        let mut out = self.clone();
        if let Some(ref raw) = out.upstream_proxy {
            out.upstream_proxy = Some(redact_proxy_credentials(raw));
        }
        for gw in out
            .providers
            .values_mut()
            .filter_map(|p| p.gateway.as_mut())
        {
            if let GatewayUrl::Literal(ref raw) = gw.url {
                gw.url = GatewayUrl::Literal(redact_url(raw));
            }
        }
        if let PriceSource::Url(address) = &mut out.prices.source {
            *address = redact_url(address);
        }
        out
    }

    /// Returns a clone safe to expose to remote RPC callers (`config.get`), additionally
    /// redacting the host-only `network.ca_bundle` path and dynamic gateway URL sources.
    #[must_use]
    pub fn redacted_for_remote_wire(&self) -> Self {
        let mut out = self.redacted_for_wire();
        if out.network_ca_bundle.is_some() {
            out.network_ca_bundle = Some("<redacted>".to_string());
        }
        for gw in out
            .providers
            .values_mut()
            .filter_map(|p| p.gateway.as_mut())
        {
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

/// Strips the userinfo, the query and the fragment of an address, where a credential can be.
#[must_use]
fn redact_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(mut parsed) = url::Url::parse(trimmed) {
        if !parsed.username().is_empty() || parsed.password().is_some() {
            // best-effort: clear the embedded username before serialization.
            let _ = parsed.set_username("");
            // best-effort: clear the embedded password before serialization.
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

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            settings_owner: None,
            settings_generation: None,
            explicit_project_base: false,
            project_base: "main".to_string(),
            commands: BTreeMap::new(),
            guards: Vec::new(),
            judges: Vec::new(),
            silencers: Vec::new(),
            agent_profiles: BTreeMap::new(),
            assignments: BTreeMap::new(),
            role_plan: FrozenRoles::default(),
            default_ask: AskPolicy::WhenNeeded,
            default_loads: LoadsPolicy::Run,
            limits: LimitsConfig::default(),
            network_hosts: Vec::new(),
            mcp: BTreeMap::new(),
            skills_paths: Vec::new(),
            available_skills: BTreeSet::new(),
            permissions: PermissionsConfig::default(),
            workspace: WorkspaceConfig::default(),
            hooks: HooksConfig::default(),
            forge: ForgeConfig::default(),
            knowledge_sources: BTreeSet::new(),
            knowledge_rag_sources: BTreeSet::new(),
            metrics_enabled: true,
            merge_queue: MergeQueueConfig::default(),
            adoption_level: None,
            ingestion_routes: Vec::new(),
        }
    }
}

/// Partial configuration parsed from one config file layer.
#[derive(Debug, Clone, Default)]
pub struct ConfigLayer {
    pub scope: Option<ConfigScope>,
    pub config: Config,
    /// Project setup supplies these only when no layer defines the name.
    pub starter_agent_profiles: BTreeMap<AgentName, AgentProfile>,
    pub explicit_limits: BTreeSet<String>,
    pub explicit_network_hosts: bool,
    pub explicit_read_mode: bool,
    pub explicit_read_allow: bool,
    pub explicit_system_allow: bool,
    pub explicit_commands_allow: bool,
    pub explicit_default_ask: bool,
    pub explicit_default_loads: bool,
    pub explicit_env_pass: bool,
    pub explicit_forge_fields: BTreeSet<String>,
    pub explicit_metrics_enabled: bool,
    pub explicit_side_chat_enabled: bool,
    pub explicit_merge_queue_fields: BTreeSet<String>,
    pub explicit_adoption_level: bool,
    pub explicit_project_base: bool,
    pub explicit_workspace_branch_template: bool,
    pub explicit_workspace_edit_branch_template: bool,
    pub explicit_workspace_worktree_template: bool,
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
        "providers",
        "agent_profiles",
        "starter_agent_profiles",
        "assignments",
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
        "prices",
        "server",
        "knowledge",
        "merge_queue",
        "adoption",
        "metrics",
        "side_chat",
    ];
    refuse_renamed(Place::Config, map)?;
    if scope == ConfigScope::Shared {
        reject_unknown_keys(
            map,
            &[
                "version",
                "agent_profiles",
                "assignments",
                "side_chat",
                "forge",
                "merge_queue",
            ],
            "shared settings",
        )?;
    } else {
        reject_unknown_keys(map, ROOT_KEYS, "config")?;
    }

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
            layer.config.host.sandbox_external = true;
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
            layer.config.run.project_base = base_str.to_string();
            layer.explicit_project_base = true;
        }
    }

    if let Some((_, cmds)) = map.get("commands") {
        let cmap = cmds.as_mapping("commands")?;
        for (name, (kspan, node)) in cmap {
            let cmd_name = CommandName::parse(name)
                .map_err(|e| YamlError::at("invalid-id", *kspan, e.to_string(), None))?;
            let spec = parse_command_spec(node)?;
            if spec.cmd.trim().is_empty() {
                return Err(YamlError::at(
                    "empty-command",
                    node.span,
                    format!("Command `{name}` needs a program to run."),
                    Some("Enter a command or remove the entry.".to_string()),
                ));
            }
            layer.config.run.commands.insert(cmd_name, spec);
        }
    }

    if let Some((_, guards)) = map.get("guards") {
        for item in guards.as_seq("guards")? {
            let name = CommandName::parse(item.as_str("guards item")?)
                .map_err(|e| YamlError::at("invalid-id", item.span, e.to_string(), None))?;
            layer.config.run.guards.push(name);
        }
    }

    if let Some((_, judges)) = map.get("judges") {
        for item in judges.as_seq("judges")? {
            layer
                .config
                .run
                .judges
                .push(item.as_str("judges item")?.to_string());
        }
    }

    if let Some((_, silencers)) = map.get("silencers") {
        for item in silencers.as_seq("silencers")? {
            layer
                .config
                .run
                .silencers
                .push(item.as_str("silencers item")?.to_string());
        }
    }

    if let Some((_, providers)) = map.get("providers") {
        let pmap = providers.as_mapping("providers")?;
        for (name, (kspan, node)) in pmap {
            let id = ProviderId::parse(name)
                .map_err(|e| YamlError::at("invalid-id", *kspan, e.to_string(), None))?;
            layer
                .config
                .host
                .providers
                .insert(id, parse_provider_config(node, scope)?);
        }
    }

    for (key, profiles) in [
        ("agent_profiles", &mut layer.config.run.agent_profiles),
        ("starter_agent_profiles", &mut layer.starter_agent_profiles),
    ] {
        let Some((span, node)) = map.get(key) else {
            continue;
        };
        if key == "starter_agent_profiles" && scope != ConfigScope::Project {
            return Err(YamlError::at(
                "starter-profiles-scope",
                *span,
                "Starter agent profiles belong to the project layer.",
                Some("Use `agent_profiles` to set defaults for an owner.".to_owned()),
            ));
        }
        for (name, (kspan, node)) in node.as_mapping(key)? {
            let id = AgentName::parse(name)
                .map_err(|e| YamlError::at("invalid-id", *kspan, e.to_string(), None))?;
            let agent_profile = parse_agent_profile_config(node, &layer.config.host.providers)?;
            profiles.insert(id, agent_profile);
        }
    }

    if let Some((_, assignments)) = map.get("assignments") {
        for (key, (span, value)) in assignments.as_mapping("assignments")? {
            let role = AgentName::parse(key)
                .map_err(|e| YamlError::at("invalid-id", *span, e.to_string(), None))?;
            let agent_profile = AgentName::parse(value.as_str("assigned agent profile")?)
                .map_err(|e| YamlError::at("invalid-id", value.span, e.to_string(), None))?;
            layer.config.run.assignments.insert(
                role,
                RoleAssignment {
                    agent_profile,
                    source: scope,
                    problem: None,
                },
            );
        }
    }

    if let Some((_, defaults)) = map.get("defaults") {
        let dmap = defaults.as_mapping("defaults")?;
        reject_unknown_keys(dmap, &["ask", "loads"], "defaults")?;
        if let Some((_, ask)) = dmap.get("ask") {
            layer.config.run.default_ask = parse_ask_policy(ask)?;
            layer.explicit_default_ask = true;
        }
        if let Some((_, loads)) = dmap.get("loads") {
            layer.config.run.default_loads = parse_loads_policy(loads)?;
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
            layer.config.run.network_hosts = parse_network_words(hosts)?;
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
            layer.config.host.upstream_proxy =
                Some(proxy.as_str("network.upstream_proxy")?.to_string());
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
            if !is_valid_ca_bundle_path_lexical(raw) {
                return Err(YamlError::at(
                    "invalid_network_ca_bundle",
                    ca_node.span,
                    format!(
                        "network `ca_bundle` path `{raw}` must be absolute or `~/`-prefixed without `..`, control chars, or globs"
                    ),
                    Some("point `network.ca_bundle` to an absolute or `~/` PEM file path".to_string()),
                ));
            }
            layer.config.host.network_ca_bundle = Some(raw.trim().to_string());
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
                    .host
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
            layer.config.host.secrets.insert(id, source);
        }
    }

    if let Some((mcp_span, mcp)) = map.get("mcp") {
        let mmap = mcp.as_mapping("mcp")?;
        for (name, (kspan, node)) in mmap {
            let id = McpServerName::parse(name)
                .map_err(|e| YamlError::at("invalid-id", *kspan, e.to_string(), None))?;
            layer.config.run.mcp.insert(id, parse_mcp_config(node)?);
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
                    .run
                    .skills_paths
                    .push(item.as_str("skills.paths item")?.to_string());
            }
        }
    }

    if let Some((_, perms)) = map.get("permissions") {
        parse_permissions(perms, scope, &mut layer)?;
    }

    if let Some((_, ws)) = map.get("workspace") {
        parse_workspace(ws, &mut layer)?;
    }

    if let Some((hooks_span, hooks)) = map.get("hooks") {
        parse_hooks(hooks, &mut layer.config.run.hooks)?;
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

    if let Some((_, prices)) = map.get("prices") {
        layer.config.host.prices = parse_prices_config(prices, scope)?;
    }

    if let Some((_, knowledge)) = map.get("knowledge") {
        parse_knowledge_sources(knowledge, scope, &mut layer.config)?;
    }

    if let Some((_, metrics)) = map.get("metrics") {
        parse_metrics_config(metrics, &mut layer)?;
    }

    if let Some((_, side_chat)) = map.get("side_chat") {
        parse_side_chat_config(side_chat, scope, &mut layer)?;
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
            network: None,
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
            let network = match map.get("network") {
                Some((_, words)) => Some(parse_network_words(words)?.into()),
                None => None,
            };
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

/// Returns `true` when `name` is a safe variable for configuration to fill in a provider process
/// (a `secrets` variable or `gateway.base_url_env`), rejecting dynamic-linker, proxy, git-config,
/// trust-store, sandbox-internal, and Claude cloud-redirect control variables.
#[must_use]
pub fn is_safe_provider_env_var(name: &str) -> bool {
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
            | "TMPPREFIX"
            | "CFFIXED_USER_HOME"
            | "CLAUDE_CODE_TMPDIR"
            | "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST"
            | "CLAUDE_ENV_FILE"
            | "CODEX_HOME"
            | "ZDOTDIR"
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

/// Lexical safety check for `network.ca_bundle`: absolute or `~/`-prefixed, no `..`, no control
/// characters, and no glob metacharacters.
#[must_use]
pub fn is_valid_ca_bundle_path_lexical(raw: &str) -> bool {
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
            "gateway URL cannot embed username/password credentials; declare the token in the provider's `secrets` instead"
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
        if crate::network_address::is_unconditionally_forbidden_ip(addr) {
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
                if crate::network_address::is_non_global_ip(addr) {
                    return Err(format!(
                        "gateway IP `{addr}` is non-global and requires `access: private`"
                    ));
                }
            }
            false
        }
        GatewayAccess::Private => {
            let looks_loopback =
                is_localhost_domain || ip.is_some_and(crate::network_address::is_any_loopback_ip);
            if looks_loopback {
                if !crate::network_address::is_canonical_loopback_host(&host) {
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
pub const CODEX_DEFAULT_GATEWAY_PATH: &str = "/v1";

/// The base URL a CLI is given for a validated gateway URL: the URL itself, or Codex's default API
/// path when `codex_default_path` holds and the URL names no path.
pub fn gateway_base_url(
    parsed: &ParsedGatewayUrl,
    codex_default_path: bool,
) -> Result<String, String> {
    let mut url = url::Url::parse(&parsed.base_url)
        .map_err(|e| format!("failed to parse normalized gateway URL: {e}"))?;
    if codex_default_path && (parsed.path.is_empty() || parsed.path == "/") {
        url.set_path(CODEX_DEFAULT_GATEWAY_PATH);
    }
    let out = url.to_string();
    if out.ends_with('/') && url.path() == "/" {
        Ok(out.trim_end_matches('/').to_string())
    } else {
        Ok(out)
    }
}

/// Parses a gateway URL: a literal string, or the gateway mapping holding exactly one of `url`,
/// `env`, `file`, or `exec`. A literal is checked against `access` here, so native and browser
/// checks refuse the same URLs.
fn parse_gateway_url_node(node: &YamlNode, access: GatewayAccess) -> Result<GatewayUrl, YamlError> {
    let literal = |raw: &str, span: SourceSpan| -> Result<GatewayUrl, YamlError> {
        if let Err(msg) = parse_and_validate_gateway_url(raw, access) {
            return Err(YamlError::at("invalid-gateway-url", span, msg, None));
        }
        Ok(GatewayUrl::Literal(raw.to_string()))
    };
    match &node.value {
        YamlValue::String(raw) => literal(raw, node.span),
        YamlValue::Mapping(map) => {
            let source = |key: &str| map.get(key).map(|(_, value)| value);
            match (source("url"), source("env"), source("file"), source("exec")) {
                (Some(u), None, None, None) => literal(u.as_str("gateway.url")?, u.span),
                (None, Some(e), None, None) => {
                    let name = e.as_str("gateway.env")?.trim();
                    if name.is_empty() {
                        return Err(YamlError::at(
                            "invalid-gateway-url",
                            e.span,
                            "gateway `env` variable name cannot be empty",
                            None,
                        ));
                    }
                    Ok(GatewayUrl::Env(name.to_string()))
                }
                (None, None, Some(f), None) => {
                    let path = f.as_str("gateway.file")?.trim();
                    if path.is_empty() {
                        return Err(YamlError::at(
                            "invalid-gateway-url",
                            f.span,
                            "gateway `file` path cannot be empty",
                            None,
                        ));
                    }
                    Ok(GatewayUrl::File(path.to_string()))
                }
                (None, None, None, Some(x)) => {
                    let mut cmd = Vec::new();
                    for item in x.as_seq("gateway.exec")? {
                        cmd.push(item.as_str("gateway.exec item")?.to_string());
                    }
                    if cmd.is_empty() {
                        return Err(YamlError::at(
                            "invalid-gateway-url",
                            x.span,
                            "gateway `exec` argv cannot be empty",
                            None,
                        ));
                    }
                    Ok(GatewayUrl::Exec(cmd))
                }
                _ => Err(YamlError::at(
                    "gateway-url-source",
                    node.span,
                    "provider `gateway` must declare exactly one of `url`, `env`, `file`, or `exec`",
                    None,
                )),
            }
        }
        _ => Err(YamlError::at(
            "yaml-type",
            node.span,
            "provider `gateway` must be a URL string or a mapping with one of `url`, `env`, `file`, or `exec`",
            None,
        )),
    }
}

fn parse_provider_gateway(
    node: &YamlNode,
    cli: Option<KnownCli>,
) -> Result<ProviderGateway, YamlError> {
    let (access, base_url_env) = match &node.value {
        YamlValue::String(_) => (GatewayAccess::Public, None),
        YamlValue::Mapping(map) => {
            reject_unknown_keys(
                map,
                &["url", "env", "file", "exec", "access", "base_url_env"],
                "provider.gateway",
            )?;
            let access = match map.get("access") {
                Some((_, a)) => match a.as_str("provider.gateway.access")? {
                    "public" => GatewayAccess::Public,
                    "private" => GatewayAccess::Private,
                    other => {
                        return Err(YamlError::at(
                            "invalid-value",
                            a.span,
                            format!(
                                "unknown gateway `access` `{other}`; expected `public` or `private`"
                            ),
                            None,
                        ));
                    }
                },
                None => GatewayAccess::Public,
            };
            let base_url_env = match map.get("base_url_env") {
                Some((_, e)) => {
                    let name = e.as_str("provider.gateway.base_url_env")?;
                    if !is_safe_provider_env_var(name) {
                        return Err(YamlError::at(
                            "invalid-gateway-env-var",
                            e.span,
                            format!(
                                "unsafe or invalid gateway `base_url_env` variable name `{name}`"
                            ),
                            Some("use an identifier such as `OPENAI_BASE_URL`".to_string()),
                        ));
                    }
                    Some((e.span, name.to_string()))
                }
                None => None,
            };
            (access, base_url_env)
        }
        _ => {
            return Err(YamlError::at(
                "yaml-type",
                node.span,
                "provider `gateway` must be a URL string or a mapping with one of `url`, `env`, `file`, or `exec`",
                None,
            ));
        }
    };
    let url = parse_gateway_url_node(node, access)?;
    if let Err(GatewayBaseUrlIssue { rule, message, fix }) =
        check_gateway_base_url(cli, base_url_env.as_ref().map(|(_, n)| n.as_str()))
    {
        let span = base_url_env.as_ref().map_or(node.span, |(span, _)| *span);
        return Err(YamlError::at(rule, span, message, Some(fix)));
    }
    Ok(ProviderGateway {
        url,
        access,
        base_url_env: base_url_env.map(|(_, n)| n),
    })
}

/// Why a provider's gateway cannot reach its agent: the catalog names a base-URL setting the
/// launch uses, so `base_url_env` would be ignored, or it names none and the configuration gives
/// none either.
struct GatewayBaseUrlIssue {
    rule: &'static str,
    message: String,
    fix: String,
}

/// Decides how a gateway reaches `cli`: through the catalog's base-URL setting, or through
/// `base_url_env` for an agent the catalog names no setting for.
fn check_gateway_base_url(
    cli: Option<KnownCli>,
    base_url_env: Option<&str>,
) -> Result<(), GatewayBaseUrlIssue> {
    let setting = cli.and_then(|c| c.profile().base_url);
    match (setting, base_url_env) {
        (Some(setting), Some(name)) => {
            let id = cli.map_or("", |c| c.profile().id);
            let how = match setting {
                yunta_provider_catalog::BaseUrlSetting::Env(var) => {
                    format!("its `{var}` environment variable")
                }
                yunta_provider_catalog::BaseUrlSetting::ModelProviderOverride => {
                    "its model-provider override".to_string()
                }
            };
            Err(GatewayBaseUrlIssue {
                rule: "gateway_base_url_env_ignored",
                message: format!(
                    "`base_url_env: {name}` cannot apply to `{id}`: Yunta tells `{id}` its gateway through {how}"
                ),
                fix: "remove `base_url_env` from this provider's `gateway`".to_string(),
            })
        }
        (None, None) => Err(GatewayBaseUrlIssue {
            rule: "gateway_base_url_unknown",
            message:
                "no known setting tells this agent its base URL, so the gateway would never be used"
                    .to_string(),
            fix: "set `gateway.base_url_env` to the variable this agent reads its base URL from"
                .to_string(),
        }),
        _ => Ok(()),
    }
}

/// Parses `providers.<id>.secrets`: a sequence whose entries are a secret name, filling the
/// variable of the same name, or a `VARIABLE: SECRET` pair; or one mapping of such pairs.
fn parse_provider_secrets(node: &YamlNode) -> Result<BTreeMap<String, SecretName>, YamlError> {
    let mut out = BTreeMap::new();
    let mut insert = |var: &str,
                      var_span: SourceSpan,
                      secret: &YamlNode|
     -> Result<(), YamlError> {
        if !is_safe_provider_env_var(var) {
            return Err(YamlError::at(
                "invalid-provider-secret-var",
                var_span,
                format!("provider secret variable `{var}` is unsafe or invalid"),
                Some(
                    "name a variable the provider reads, such as `ANTHROPIC_AUTH_TOKEN`; Yunta owns linker, proxy, trust-store, and sandbox variables"
                        .to_string(),
                ),
            ));
        }
        let name = SecretName::parse(secret.as_str("secret name")?)
            .map_err(|err| YamlError::at("invalid-id", secret.span, err.to_string(), None))?;
        if out.insert(var.to_string(), name).is_some() {
            return Err(YamlError::at(
                "duplicate-provider-secret-var",
                var_span,
                format!("provider secret variable `{var}` is filled twice"),
                Some("keep one secret per variable".to_string()),
            ));
        }
        Ok(())
    };
    match &node.value {
        YamlValue::Mapping(map) => {
            for (var, (span, secret)) in map {
                insert(var, *span, secret)?;
            }
        }
        _ => {
            for item in node.as_seq("provider.secrets")? {
                match &item.value {
                    YamlValue::Mapping(map) if map.len() == 1 => {
                        for (var, (span, secret)) in map {
                            insert(var, *span, secret)?;
                        }
                    }
                    YamlValue::Mapping(_) => {
                        return Err(YamlError::at(
                            "yaml-type",
                            item.span,
                            "a provider `secrets` entry is a secret name or one `VARIABLE: SECRET` pair",
                            None,
                        ));
                    }
                    _ => {
                        let name = item.as_str("secret name")?;
                        insert(name, item.span, item)?;
                    }
                }
            }
        }
    }
    Ok(out)
}

fn parse_provider_config(node: &YamlNode, scope: ConfigScope) -> Result<ProviderConfig, YamlError> {
    let map = node.as_mapping("provider")?;
    reject_unknown_keys(
        map,
        &[
            "cli", "acp", "command", "hosts", "env", "secrets", "gateway", "loads",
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
    let secrets = match map.get("secrets") {
        Some((_, s)) => parse_provider_secrets(s)?,
        None => BTreeMap::new(),
    };
    let gateway = match map.get("gateway") {
        Some((kspan, g)) => {
            if scope == ConfigScope::Project {
                return Err(YamlError::at(
                    "config_project_provider_gateway",
                    *kspan,
                    "project configuration cannot set `providers.<id>.gateway`",
                    Some(
                        "declare gateway-bound providers in machine, organization, or person config instead"
                            .to_string(),
                    ),
                ));
            }
            Some(parse_provider_gateway(g, cli)?)
        }
        None => None,
    };
    let loads = match map.get("loads") {
        Some((kspan, l)) => {
            if scope == ConfigScope::Project {
                return Err(YamlError::at(
                    "config_project_provider_loads",
                    *kspan,
                    "project configuration cannot set `providers.<id>.loads`",
                    Some(
                        "set it in machine, organization, or person config, or use the workflow's `loads`"
                            .to_string(),
                    ),
                ));
            }
            Some(parse_loads_policy(l)?)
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
        loads,
        source_scope: Some(scope),
    })
}

fn parse_agent_profile_config(
    node: &YamlNode,
    providers: &BTreeMap<ProviderId, ProviderConfig>,
) -> Result<AgentProfile, YamlError> {
    let map = node.as_mapping("agent_profile")?;
    reject_unknown_keys(map, AgentProfile::KEYS, "agent_profile")?;
    let provider_node = map.get("provider").ok_or_else(|| {
        YamlError::at(
            "missing-key",
            node.span,
            "agent profile requires `provider`",
            None,
        )
    })?;
    let provider = ProviderId::parse(provider_node.1.as_str("agent_profile.provider")?)
        .map_err(|e| YamlError::at("invalid-id", provider_node.1.span, e.to_string(), None))?;
    let model = match map.get("model") {
        None => None,
        Some((_, m)) => {
            let raw = m.as_str("agent_profile.model")?;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(YamlError::at(
                    "invalid-model",
                    m.span,
                    "agent profile `model` cannot be empty; omit `model` or set `model: auto` to use the provider default",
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
            let raw = e.as_str("agent_profile.effort")?;
            match validate_agent_profile_effort(provider.as_str(), providers.get(&provider), raw) {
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
        for item in fb.as_seq("agent_profile.fallback")? {
            let each: Fallback =
                (item.as_str("agent_profile.fallback")?.parse()).map_err(|e: NotAFallback| {
                    YamlError::at("invalid-fallback", item.span, e.to_string(), None)
                })?;
            if let Fallback::Model(model) = &each {
                validate_fallback_effort(model, providers.get(&model.provider)).map_err(
                    |(msg, fix)| YamlError::at("invalid-effort", item.span, msg, Some(fix)),
                )?;
            }
            fallback.push(each);
        }
    }
    let icon = map
        .get("icon")
        .map(|(_, value)| {
            value
                .as_str("agent_profile.icon")?
                .parse()
                .map_err(|error: String| {
                    YamlError::at("invalid-agent-profile-icon", value.span, error, None)
                })
        })
        .transpose()?;
    let personality = match map.get("personality") {
        Some((_, value)) => {
            let text = value.as_str("agent_profile.personality")?;
            if text.trim().is_empty() {
                None
            } else {
                Some(text.parse().map_err(|error: String| {
                    YamlError::at("invalid-agent-profile-personality", value.span, error, None)
                })?)
            }
        }
        None => None,
    };
    Ok(AgentProfile {
        provider,
        model,
        effort,
        fallback,
        icon,
        personality,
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
    refuse_renamed(Place::Limits, map)?;
    reject_unknown_keys(
        map,
        &[
            "cost_per_run",
            "tokens_per_run",
            "cost_per_session",
            "tokens_per_session",
            "downstream_cost",
            "downstream_tokens",
            "strict_budget",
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
    let lim = &mut layer.config.run.limits;
    lim.run = LimitKeys::RUN.read(map, "limits.")?;
    lim.session = LimitKeys::SESSION.read(map, "limits.")?;
    lim.downstream = LimitKeys::DOWNSTREAM.read(map, "limits.")?;
    if let Some((_, v)) = map.get("strict_budget") {
        lim.strict_budget = v.as_bool("limits.strict_budget")?;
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

/// A `permissions.read.deny` entry the sandbox enforces as written: a path on this machine (`~`,
/// `~/...` or absolute) whose only pattern is `*` in its last component, the one pattern both
/// sandboxes match. Refused otherwise, with what to write instead, so no entry hides less than
/// the person wrote.
fn check_read_deny_entry(entry: &str) -> Result<(), (String, String)> {
    let trimmed = entry.trim();
    if trimmed.is_empty() {
        return Err((
            "`permissions.read.deny` has an empty entry".to_string(),
            "remove it, or name a path that starts with `~/` or `/`".to_string(),
        ));
    }
    if trimmed != "~" && !trimmed.starts_with("~/") && !std::path::Path::new(trimmed).is_absolute()
    {
        return Err((
            format!("`permissions.read.deny` entry `{entry}` is not a path on this machine"),
            format!("start `{entry}` with `~/` or `/`"),
        ));
    }
    if let Some(special) = trimmed
        .chars()
        .find(|c| matches!(c, '?' | '[' | ']' | '{' | '}'))
    {
        return Err((
            format!(
                "`permissions.read.deny` entry `{entry}` uses `{special}`, which the sandbox does not match"
            ),
            "write one entry per path; `*` in the last component is the one pattern".to_string(),
        ));
    }
    let (parent, _) = trimmed
        .trim_end_matches(['/', '\\'])
        .rsplit_once(['/', '\\'])
        .unwrap_or(("", trimmed));
    if parent.contains('*') {
        return Err((
            format!(
                "`permissions.read.deny` entry `{entry}` has `*` above its last component, which the sandbox does not match"
            ),
            "name the directory itself, or keep `*` in the last component".to_string(),
        ));
    }
    Ok(())
}

/// An entry of `permissions.system.allow` that a box opens as written, and otherwise what to write
/// instead.
fn check_system_allow_entry(entry: &str) -> Result<(), (String, String)> {
    let told = |what: &str| format!("`permissions.system.allow` entry `{entry}` {what}");
    if entry.starts_with("~/") || entry.starts_with('/') {
        let is_one = !entry.contains(['*', '?', '[', '{']) && !has_unsafe_path_components(entry);
        return is_one.then_some(()).ok_or_else(|| {
            let fix = "write one entry for each socket or device, with its own path";
            (told("is not one path"), fix.to_string())
        });
    }
    let name = entry.strip_suffix('*').unwrap_or(entry);
    let is_name = name.starts_with(|first: char| first.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|letter| letter.is_ascii_alphanumeric() || "._-@:".contains(letter));
    is_name.then_some(()).ok_or_else(|| {
        let fix = "write the path of a socket or a device, or the name of a service of macOS";
        (told("is neither a path nor a name"), fix.to_string())
    })
}

/// Whether the entry `upper` of `permissions.system.allow` opens what `entry` does.
fn opens_as_much(upper: &str, entry: &str) -> bool {
    let of_its_start = |start: &str| !start.starts_with(['/', '~']) && entry.starts_with(start);
    upper == entry || upper.strip_suffix('*').is_some_and(of_its_start)
}

fn parse_permissions(
    node: &YamlNode,
    scope: ConfigScope,
    layer: &mut ConfigLayer,
) -> Result<(), YamlError> {
    let map = node.as_mapping("permissions")?;
    reject_unknown_keys(
        map,
        &["read", "system", "paths", "commands", "outside_plan"],
        "permissions",
    )?;
    if let Some((key, system)) = map.get("system") {
        if scope == ConfigScope::Project {
            return Err(YamlError::at(
                "system-allow-scope",
                *key,
                "`permissions.system` opens this machine to every box, so a project does not set it",
                Some("write it in your own configuration, or in that of the machine".to_string()),
            ));
        }
        let system = system.as_mapping("permissions.system")?;
        reject_unknown_keys(system, &["allow"], "permissions.system")?;
        if let Some((_, entries)) = system.get("allow") {
            layer.explicit_system_allow = true;
            for item in entries.as_seq("permissions.system.allow")? {
                let entry = item.as_str("socket, device or service")?.trim();
                check_system_allow_entry(entry).map_err(|(message, fix)| {
                    YamlError::at("system-allow-entry", item.span, message, Some(fix))
                })?;
                layer.config.host.system.allow.push(entry.to_string());
            }
        }
    }
    if let Some((_, read)) = map.get("read") {
        let rmap = read.as_mapping("permissions.read")?;
        reject_unknown_keys(rmap, &["mode", "allow", "deny"], "permissions.read")?;
        if let Some((_, m)) = rmap.get("mode") {
            layer.explicit_read_mode = true;
            layer.config.host.read.mode = match m.as_str("permissions.read.mode")? {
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
                    .host
                    .read
                    .allow
                    .push(item.as_str("path")?.to_string());
            }
        }
        if let Some((_, d)) = rmap.get("deny") {
            for item in d.as_seq("permissions.read.deny")? {
                let entry = item.as_str("path")?;
                if let Err((message, fix)) = check_read_deny_entry(entry) {
                    return Err(YamlError::at(
                        "read-deny-entry",
                        item.span,
                        message,
                        Some(fix),
                    ));
                }
                layer.config.host.read.deny.push(entry.to_string());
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
                    .run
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
                    .run
                    .permissions
                    .commands_allow
                    .push(item.as_str("command pattern")?.to_string());
            }
        }
        if let Some((_, d)) = cmap.get("deny") {
            for item in d.as_seq("permissions.commands.deny")? {
                layer
                    .config
                    .run
                    .permissions
                    .commands_deny
                    .push(item.as_str("command pattern")?.to_string());
            }
        }
    }
    if let Some((_, said)) = map.get("outside_plan") {
        layer.config.run.permissions.outside_plan =
            OutsidePlanLayers::of(scope, OutsidePlan::read(said)?);
    }
    Ok(())
}

fn parse_workspace(node: &YamlNode, layer: &mut ConfigLayer) -> Result<(), YamlError> {
    let ws = &mut layer.config.run.workspace;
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
        layer.config.run.metrics_enabled = enabled.as_bool("metrics.enabled")?;
        layer.explicit_metrics_enabled = true;
    }
    Ok(())
}

fn parse_side_chat_config(
    node: &YamlNode,
    scope: ConfigScope,
    layer: &mut ConfigLayer,
) -> Result<(), YamlError> {
    let map = node.as_mapping("side_chat")?;
    refuse_renamed(Place::SideChat, map)?;
    let allowed: &[&str] = if scope == ConfigScope::Shared {
        &["agent_profile", "enabled"]
    } else {
        &["enabled", "agent_profile", "cost_per_day", "tokens_per_day"]
    };
    reject_unknown_keys(map, allowed, "side_chat")?;
    let side_chat = &mut layer.config.host.side_chat;
    if let Some((_, enabled)) = map.get("enabled") {
        side_chat.enabled = enabled.as_bool("side_chat.enabled")?;
        layer.explicit_side_chat_enabled = true;
    }
    if let Some((key_span, agent_profile)) = map.get("agent_profile") {
        if scope == ConfigScope::Project {
            return Err(YamlError::at(
                "config_project_side_chat_agent_profile",
                *key_span,
                "project configuration cannot set `side_chat.agent_profile`",
                Some(
                    "choose the agent profile in shared settings or in machine, organization, or person config"
                        .to_string(),
                ),
            ));
        }
        side_chat.agent_profile = Some(
            AgentName::parse(agent_profile.as_str("side_chat.agent_profile")?).map_err(|e| {
                YamlError::at("invalid-id", agent_profile.span, e.to_string(), None)
            })?,
        );
    }
    side_chat.per_day = LimitKeys::SIDE_CHAT_DAY.read(map, "side_chat.")?;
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
    layer.config.run.merge_queue = cfg;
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
        layer.config.run.adoption_level = Some(u8::try_from(v).unwrap_or(MAX_ADOPTION_LEVEL));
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
            &[
                "match",
                "project_id",
                "workflow",
                "priority",
                "input_map",
                "continue",
            ],
            "server.ingestion.routing[]",
        )?;
        let mut rmatch = IngestionRouteMatch::default();
        if let Some((_, mnode)) = rmap.get("match") {
            let mmap = mnode.as_mapping("server.ingestion.routing[].match")?;
            reject_unknown_keys(
                mmap,
                &["source", "project", "labels", "facts"],
                "server.ingestion.routing[].match",
            )?;
            if let Some((_, src)) = mmap.get("source") {
                let name = BridgeName::parse(src.as_str("match.source")?)
                    .map_err(|e| YamlError::at("invalid-value", src.span, e.to_string(), None))?;
                rmatch.source = Some(name);
            }
            if let Some((_, project)) = mmap.get("project") {
                rmatch.project = Some(project.as_str("match.project")?.to_string());
            }
            if let Some((_, labels)) = mmap.get("labels") {
                for l in labels.as_seq("match.labels")? {
                    rmatch.labels.push(l.as_str("match.labels[]")?.to_string());
                }
            }
            if let Some((_, facts)) = mmap.get("facts") {
                for (name, (at, fact)) in facts.as_mapping("match.facts")? {
                    let name = FactName::parse(name)
                        .map_err(|e| YamlError::at("invalid-value", *at, e.to_string(), None))?;
                    let fact = fact.as_str("match.facts value")?.to_string();
                    rmatch.facts.insert(name, fact);
                }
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
        let r#continue = match rmap.get("continue") {
            Some((_, node)) => node.as_bool("route.continue")?,
            None => false,
        };
        layer.config.run.ingestion_routes.push(IngestionRouteRule {
            r#match: rmatch,
            project_id,
            workflow,
            priority,
            input_map,
            r#continue,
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
    if scope == ConfigScope::Shared {
        reject_unknown_keys(map, &["title", "poll"], "shared forge settings")?;
    } else {
        reject_unknown_keys(map, &["connector", "title", "remote", "poll"], "forge")?;
    }
    if let Some((span, connector)) = map.get("connector") {
        layer.config.run.forge.connector = match &connector.value {
            YamlValue::Null => None,
            _ if scope_rank(Some(scope)) == 0 => {
                return Err(YamlError::at(
                    "config_untrusted_forge_connector",
                    *span,
                    "only trusted configuration can select a pull request connector",
                    Some("Choose the provider in Settings → Delivery. A project can set `forge.connector` to null to turn off pull requests.".into()),
                ));
            }
            _ => Some(
                BridgeName::parse(connector.as_str("forge.connector")?).map_err(|e| {
                    YamlError::at("invalid-value", connector.span, e.to_string(), None)
                })?,
            ),
        };
        layer.explicit_forge_fields.insert("connector".into());
    }
    if let Some((_, t)) = map.get("title") {
        layer.config.run.forge.title = Some(t.as_str("forge.title")?.to_string());
        layer.explicit_forge_fields.insert("title".to_string());
    }
    if let Some((_, r)) = map.get("remote") {
        let alias = r.as_str("forge.remote")?;
        if !ForgeConfig::valid_remote_alias(alias) {
            return Err(YamlError::at(
                "invalid-value",
                r.span,
                "forge.remote must name a Git remote alias",
                Some(
                    "Use an alias such as origin or upstream. Configure the remote URL in Git."
                        .into(),
                ),
            ));
        }
        layer.config.run.forge.remote = alias.to_owned();
        layer.explicit_forge_fields.insert("remote".to_string());
    }
    if let Some((_, p)) = map.get("poll") {
        layer.config.run.forge.poll = parse_duration_node(p, "forge.poll")?;
        layer.explicit_forge_fields.insert("poll".to_string());
    }
    Ok(())
}

fn parse_prices_config(node: &YamlNode, scope: ConfigScope) -> Result<PricesConfig, YamlError> {
    if scope == ConfigScope::Project {
        return Err(YamlError::at(
            "config_project_prices",
            node.span,
            "project configuration cannot set `prices`",
            Some("set `prices` in machine, organization, or person config instead".to_string()),
        ));
    }
    let map = node.as_mapping("prices")?;
    reject_unknown_keys(map, &["source", "models"], "prices")?;
    let mut prices = PricesConfig::default();
    if let Some((_, source)) = map.get("source") {
        prices.source = parse_price_source(source)?;
    }
    if let Some((_, models)) = map.get("models") {
        for (model, (kspan, rate)) in models.as_mapping("prices.models")? {
            let model = model.trim();
            if model.is_empty() {
                return Err(YamlError::at(
                    "invalid-value",
                    *kspan,
                    "a price in `prices.models` needs the model it is of",
                    Some("write the ID of the model, such as `claude-opus-5-6`".to_string()),
                ));
            }
            (prices.models).insert(model.to_string(), parse_rate(rate, model)?);
        }
    }
    Ok(prices)
}

fn parse_price_source(node: &YamlNode) -> Result<PriceSource, YamlError> {
    let refused = || {
        YamlError::at(
            "invalid-value",
            node.span,
            "`prices.source` is `off` or an `https` address",
            Some(
                "write `source: https://prices.example/list.json`, or remove `source` for the \
                 public list"
                    .to_string(),
            ),
        )
    };
    let YamlValue::String(written) = &node.value else {
        return Err(refused());
    };
    let written = written.trim();
    if written == "off" {
        return Ok(PriceSource::Off);
    }
    let address = url::Url::parse(written).map_err(|_| refused())?;
    if address.scheme() != "https" || address.host().is_none() {
        return Err(refused());
    }
    Ok(PriceSource::Url(written.to_string()))
}

/// Reads the dollars that a million tokens of `model` cost. What is left out of the cache costs
/// what a provider that has no price for it charges: an input token.
fn parse_rate(node: &YamlNode, model: &str) -> Result<Rate, YamlError> {
    let within = format!("prices.models.{model}");
    let map = node.as_mapping(&within)?;
    reject_unknown_keys(
        map,
        &[
            "input",
            "cache_read",
            "cache_write",
            "cache_write_1h",
            "output",
        ],
        &within,
    )?;
    let price = |key: &str| {
        let written = map.get(key).map(|(_, node)| node);
        written
            .map(|node| read_price(node, &format!("{within}.{key}")))
            .transpose()
    };
    let (Some(input), Some(output)) = (price("input")?, price("output")?) else {
        return Err(YamlError::at(
            "missing-key",
            node.span,
            format!("`{within}` needs the price of `input` and of `output`"),
            Some(format!("write `{model}: {{ input: $1, output: $4 }}`")),
        ));
    };
    let cache_write = price("cache_write")?.unwrap_or(input);
    Ok(Rate {
        input,
        cache_read: price("cache_read")?.unwrap_or(input),
        cache_write,
        cache_write_1h: price("cache_write_1h")?.unwrap_or(cache_write),
        output,
    })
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
                    cfg.run.knowledge_rag_sources.insert(sid.clone());
                }
            }
            cfg.run.knowledge_sources.insert(sid);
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
pub(crate) fn has_unsafe_path_components(raw: &str) -> bool {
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
pub(crate) fn path_allow_subsumed_by(candidate: &str, upper: &str) -> bool {
    let candidate = AllowedPath::read(candidate);
    candidate.is_some_and(|path| AllowedPlace::read(upper).takes_in(&path))
}

/// A path or a pattern as the entries of an allowlist are compared with it.
#[derive(Debug, Clone)]
pub(crate) struct AllowedPath {
    path: String,
    /// It is what a file or a directory is called, where `[` and `{` are letters.
    is_a_name: bool,
}

impl AllowedPath {
    /// `None` for one that leaves the place it starts from, which is inside of nothing.
    pub(crate) fn read(written: &str) -> Option<Self> {
        let is_a_name = false;
        normalize_allow_path(written).map(|path| Self { path, is_a_name })
    }

    /// What a file or a directory is called. `None` as [`Self::read`] says.
    pub(crate) fn named(name: &str) -> Option<Self> {
        let is_a_name = true;
        normalize_allow_path(name).map(|path| Self { path, is_a_name })
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.path
    }
}

/// An entry of a read or scope allowlist, read once to be asked about many paths.
#[derive(Debug, Clone)]
pub(crate) struct AllowedPlace {
    /// `None` for an entry that nothing can be inside of.
    normalized: Option<String>,
    /// Read when a path first needs it. `None` inside for one that is no glob after all.
    glob: OnceLock<Option<LiteralSepGlob>>,
}

impl AllowedPlace {
    pub(crate) fn read(written: &str) -> Self {
        Self {
            normalized: normalize_allow_path(written),
            glob: OnceLock::new(),
        }
    }

    /// [`path_allow_subsumed_by`] of `candidate` and this entry.
    pub(crate) fn takes_in(&self, candidate: &AllowedPath) -> bool {
        self.normalized.as_ref().is_some_and(|place| {
            is_subsumed(candidate, place, || {
                let read = || LiteralSepGlob::parse(place).ok();
                let glob = self.glob.get_or_init(read).as_ref();
                glob.is_some_and(|glob| glob.matches(&candidate.path))
            })
        })
    }
}

/// Whether `candidate` is `u` or inside of it, both normalized. `matches` is whether the glob `u`
/// matches a `candidate` with no wildcard.
fn is_subsumed(candidate: &AllowedPath, u: &str, matches: impl FnOnce() -> bool) -> bool {
    let c = candidate.as_str();
    if c == u {
        return true;
    }
    let is_literal = candidate.is_a_name || !has_glob_meta(c);
    if !is_literal && c.contains("**") && !u.contains("**") {
        return false;
    }
    if is_literal {
        if has_glob_meta(u) {
            // A whole directory is the common case, and its name alone tells.
            let directory = u.strip_suffix("/**").filter(|directory| {
                !directory.is_empty() && !has_glob_meta(directory) && !directory.contains('\\')
            });
            return match directory {
                Some(directory) => c
                    .strip_prefix(directory)
                    .is_some_and(|rest| rest.starts_with('/')),
                None => matches(),
            };
        }
        if u == "/" {
            return c.starts_with('/');
        }
        return c.strip_prefix(u).is_some_and(|rest| rest.starts_with('/'));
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
    if !has_glob_meta(u) {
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
    ".local/share/pnpm",
    "Library/pnpm",
    ".cache/uv",
    ".cache/pip",
    "Library/Caches/pip",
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

/// Trust rank for host capabilities. Shared defaults can only refer to existing providers.
#[must_use]
pub const fn scope_rank(scope: Option<ConfigScope>) -> u8 {
    match scope {
        Some(ConfigScope::Machine) => 3,
        Some(ConfigScope::Organization) => 2,
        Some(ConfigScope::Person) => 1,
        Some(ConfigScope::Shared | ConfigScope::Project | ConfigScope::RunFlags) | None => 0,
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
        && a.loads == b.loads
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
/// A gateway's rank is the rank of the layer that declares its provider.
pub fn resolve_layers(layers: &[ConfigLayer]) -> Config {
    let mut config = resolve_settings(layers);
    config.run.assignments = roles::assignments(layers, &config);
    config
}

/// Resolve the catalog first. Assignments refer to the catalog of their own layer and above.
pub(super) fn resolve_settings(layers: &[ConfigLayer]) -> Config {
    let mut out = Config::default();
    let mut had_limit_ceiling: BTreeSet<String> = BTreeSet::new();
    let mut had_network_ceiling = false;
    let mut had_env_pass_ceiling = false;
    let mut had_read_mode_ceiling = false;
    let mut had_read_allow_ceiling = false;
    let mut had_system_allow_ceiling = false;
    let mut had_commands_allow_ceiling = false;
    let mut had_org_prices = false;
    let mut secret_ranks: BTreeMap<SecretName, u8> = BTreeMap::new();
    let mut provider_ranks: BTreeMap<ProviderId, u8> = BTreeMap::new();
    let mut cli_binding_ranks: BTreeMap<KnownCli, u8> = BTreeMap::new();

    for layer in layers {
        let c = &layer.config;
        let layer_scope = layer.scope;
        let layer_rank = scope_rank(layer_scope);
        let is_project_layer = layer_scope == Some(ConfigScope::Project);
        if layer.explicit_project_base || c.run.project_base != "main" {
            out.run.project_base = c.run.project_base.clone();
            out.run.explicit_project_base = true;
        }
        out.run.commands.extend(c.run.commands.clone());
        if !c.run.guards.is_empty() {
            out.run.guards = c.run.guards.clone();
        }
        if !c.run.judges.is_empty() {
            out.run.judges = c.run.judges.clone();
        }
        if !c.run.silencers.is_empty() {
            out.run.silencers = c.run.silencers.clone();
        }

        // Secrets: project layers cannot define secret sources; strictly lower trusted layers
        // cannot overwrite a secret already defined at a strictly higher rank and named in the
        // `secrets` of a gateway-bound provider of a strictly higher rank, so a lower layer cannot
        // re-point the token a trusted gateway receives (it may still supply one absent above).
        if !is_project_layer {
            for (sname, src) in &c.host.secrets {
                let pinned_above = secret_ranks
                    .get(sname)
                    .copied()
                    .is_some_and(|sr| sr > layer_rank)
                    && out.host.providers.iter().any(|(pid, pcfg)| {
                        pcfg.gateway.is_some()
                            && provider_ranks.get(pid).copied().unwrap_or(0) > layer_rank
                            && pcfg.secrets.values().any(|s| s == sname)
                    });
                if pinned_above {
                    continue;
                }
                out.host.secrets.insert(sname.clone(), src.clone());
                secret_ranks.insert(sname.clone(), layer_rank);
            }
        }

        // Providers: enforce same-id gateway lock-in and CLI-kind lower-rank alias/shadowing
        // defense across all four configuration tiers.
        for (id, raw_pcfg) in &c.host.providers {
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
                .host
                .providers
                .get(id)
                .is_some_and(|existing| existing.gateway.is_some())
                && existing_rank > eff_rank;
            if same_id_locked {
                if is_project_layer {
                    out.host.gateway_violations.push(ConfigGatewayViolation {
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
                    out.host.gateway_violations.push(ConfigGatewayViolation {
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
                            match out.host.cli_gateway_bindings.get(&first_cli).cloned() {
                                Some(CliGatewayResolution::Unique {
                                    provider: upper_id, ..
                                }) => {
                                    if let Some(upper_cfg) =
                                        out.host.providers.get(&upper_id).cloned()
                                    {
                                        out.host.providers.insert(id.clone(), upper_cfg);
                                        provider_ranks.insert(id.clone(), first_upper_rank);
                                    }
                                }
                                Some(CliGatewayResolution::Ambiguous { .. }) | None => {
                                    out.host.providers.remove(id);
                                    provider_ranks.remove(id);
                                }
                            }
                        } else {
                            out.host.providers.remove(id);
                            provider_ranks.remove(id);
                        }
                    }
                } else if existing_rank > eff_rank {
                    // Preserve an existing higher-rank provider entry when a lower trusted layer
                    // redeclares the same id.
                } else if bound_upper.len() == 1 {
                    match out.host.cli_gateway_bindings.get(&first_cli).cloned() {
                        Some(CliGatewayResolution::Unique {
                            provider: upper_id, ..
                        }) => {
                            if let Some(upper_cfg) = out.host.providers.get(&upper_id).cloned() {
                                out.host.providers.insert(id.clone(), upper_cfg);
                                provider_ranks.insert(id.clone(), first_upper_rank);
                            }
                        }
                        Some(CliGatewayResolution::Ambiguous { profiles, .. }) => {
                            out.host.providers.remove(id);
                            provider_ranks.remove(id);
                            let profile_list = profiles
                                .iter()
                                .map(|p| p.as_str())
                                .collect::<Vec<_>>()
                                .join(", ");
                            out.host.gateway_violations.push(ConfigGatewayViolation {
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
                    out.host.providers.remove(id);
                    provider_ranks.remove(id);
                    let clis_list = bound_upper
                        .iter()
                        .map(|(c, _)| c.profile().id)
                        .collect::<Vec<_>>()
                        .join(", ");
                    out.host.gateway_violations.push(ConfigGatewayViolation {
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
            out.host.providers.insert(id.clone(), pcfg.clone());
            provider_ranks.insert(id.clone(), eff_rank);

            if eff_rank >= 1 && pcfg.gateway.is_some() {
                for cli in aliased_clis {
                    let canonical_id = cli.profile().id;
                    let existing_rank = cli_binding_ranks.get(&cli).copied();
                    match existing_rank {
                        Some(r_existing) if r_existing > eff_rank => {}
                        None => {
                            out.host.cli_gateway_bindings.insert(
                                cli,
                                CliGatewayResolution::Unique {
                                    provider: id.clone(),
                                    source_scope: eff_scope,
                                },
                            );
                            cli_binding_ranks.insert(cli, eff_rank);
                        }
                        Some(r_existing) if r_existing < eff_rank => {
                            out.host.cli_gateway_bindings.insert(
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
                            let current = out.host.cli_gateway_bindings.get(&cli).cloned();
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
                                        out.host.cli_gateway_bindings.insert(
                                            cli,
                                            CliGatewayResolution::Unique {
                                                provider: id.clone(),
                                                source_scope: eff_scope,
                                            },
                                        );
                                    } else if out
                                        .host
                                        .providers
                                        .get(&existing_id)
                                        .is_some_and(|e| provider_config_equivalent(e, &pcfg))
                                    {
                                        // Equivalent profiles at the same tier keep `Unique`.
                                    } else {
                                        let mut profiles = vec![existing_id, id.clone()];
                                        profiles.sort();
                                        profiles.dedup();
                                        out.host.cli_gateway_bindings.insert(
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
                                        out.host.cli_gateway_bindings.insert(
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
                                        out.host.cli_gateway_bindings.insert(
                                            cli,
                                            CliGatewayResolution::Ambiguous {
                                                profiles,
                                                source_scope: existing_scope.or(eff_scope),
                                            },
                                        );
                                    }
                                }
                                None => {
                                    out.host.cli_gateway_bindings.insert(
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

        for (name, starter) in &layer.starter_agent_profiles {
            out.run
                .agent_profiles
                .entry(name.clone())
                .or_insert_with(|| starter.clone());
        }
        out.run.agent_profiles.extend(c.run.agent_profiles.clone());
        out.run.mcp.extend(c.run.mcp.clone());
        out.run
            .knowledge_sources
            .extend(c.run.knowledge_sources.iter().cloned());
        out.run
            .knowledge_rag_sources
            .extend(c.run.knowledge_rag_sources.iter().cloned());

        // `ask` only rises across layers; untrusted project config cannot widen `loads` to `person`.
        if layer.explicit_default_ask {
            out.run.default_ask = out.run.default_ask.max(c.run.default_ask);
        }
        if layer.explicit_default_loads
            && (layer.scope != Some(ConfigScope::Project)
                || c.run.default_loads != LoadsPolicy::Person)
        {
            out.run.default_loads = c.run.default_loads;
        }

        // Every layer that sets a limit on use holds. What is kept for after the plan is a reserve,
        // so there the largest one does.
        let limits = &mut out.run.limits;
        limits.run = limits.run.tighter(c.run.limits.run);
        limits.session = limits.session.tighter(c.run.limits.session);
        limits.downstream = SpendLimit::each(|measure| {
            let kept = limits.downstream.of(measure);
            kept.max(c.run.limits.downstream.of(measure))
        });
        limits.strict_budget |= c.run.limits.strict_budget;
        // Ceilings: first explicit trusted layer establishes the ceiling; subsequent lower layers
        // and untrusted project layers only shrink (treating built-in defaults as the initial
        // ceiling for project scope when no upper layer set the key).
        merge_u32_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "visits",
            &mut out.run.limits.visits,
            c.run.limits.visits,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        merge_u32_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "call_depth",
            &mut out.run.limits.call_depth,
            c.run.limits.call_depth,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        merge_u32_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "parallel_sessions",
            &mut out.run.limits.parallel_sessions,
            c.run.limits.parallel_sessions,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        merge_u32_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "parallel_runs",
            &mut out.run.limits.parallel_runs,
            c.run.limits.parallel_runs,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        merge_u32_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "contest_rounds",
            &mut out.run.limits.contest_rounds,
            c.run.limits.contest_rounds,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        merge_u64_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "tool_output_inline",
            &mut out.run.limits.tool_output_inline.0,
            c.run.limits.tool_output_inline.0,
            ZeroLimitSemantics::ZeroIsUnbounded,
            is_project_layer,
        );
        merge_u64_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "judgment_timeout",
            &mut out.run.limits.judgment_timeout.0,
            c.run.limits.judgment_timeout.0,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        merge_u64_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "session_idle",
            &mut out.run.limits.session_idle.0,
            c.run.limits.session_idle.0,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        if layer.explicit_limits.contains("session_wall") {
            out.run.limits.session_wall =
                match (out.run.limits.session_wall, c.run.limits.session_wall) {
                    (Some(a), Some(b)) => Some(DurationSpec(a.0.min(b.0))),
                    (None, Some(b)) => Some(b),
                    (a, None) => a,
                };
        }
        if layer.explicit_limits.contains("session_memory") {
            out.run.limits.session_memory =
                match (out.run.limits.session_memory, c.run.limits.session_memory) {
                    (Some(a), Some(b)) => Some(ByteSize(a.0.min(b.0))),
                    (None, Some(b)) => Some(b),
                    (a, None) => a,
                };
        }
        if layer.explicit_limits.contains("session_processes") {
            out.run.limits.session_processes = match (
                out.run.limits.session_processes,
                c.run.limits.session_processes,
            ) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (None, Some(b)) => Some(b),
                (a, None) => a,
            };
        }
        merge_u32_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "parallel_environments",
            &mut out.run.limits.parallel_environments,
            c.run.limits.parallel_environments,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        merge_u32_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "max_concurrent_runs_per_repo",
            &mut out.run.limits.max_concurrent_runs_per_repo,
            c.run.limits.max_concurrent_runs_per_repo,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        merge_u64_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "inline_context",
            &mut out.run.limits.inline_context.0,
            c.run.limits.inline_context.0,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        merge_u64_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "object_size",
            &mut out.run.limits.object_size.0,
            c.run.limits.object_size.0,
            ZeroLimitSemantics::ZeroIsUnbounded,
            is_project_layer,
        );
        merge_u64_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "artifact_size",
            &mut out.run.limits.artifact_size.0,
            c.run.limits.artifact_size.0,
            ZeroLimitSemantics::ZeroIsUnbounded,
            is_project_layer,
        );
        merge_u64_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "checkpoint_size",
            &mut out.run.limits.checkpoint_size.0,
            c.run.limits.checkpoint_size.0,
            ZeroLimitSemantics::ZeroIsUnbounded,
            is_project_layer,
        );
        merge_u32_ceiling(
            &layer.explicit_limits,
            &mut had_limit_ceiling,
            "knowledge_calls_per_session",
            &mut out.run.limits.knowledge_calls_per_session,
            c.run.limits.knowledge_calls_per_session,
            ZeroLimitSemantics::ZeroIsStrictest,
            is_project_layer,
        );
        if layer.explicit_limits.contains("disk") {
            out.run.limits.disk = match (out.run.limits.disk, c.run.limits.disk) {
                (Some(a), Some(b)) => Some(ByteSize(a.0.min(b.0))),
                (None, Some(b)) => Some(b),
                (a, None) => a,
            };
        }

        if layer.explicit_read_mode {
            if had_read_mode_ceiling || is_project_layer {
                // Untrusted project config can tighten `read_mode` (e.g. `private-home` -> `allowlist`)
                // but can never loosen the default `private-home` confinement to `open`.
                out.host.read.mode = out.host.read.mode.max(c.host.read.mode);
            } else {
                out.host.read.mode = c.host.read.mode;
            }
            had_read_mode_ceiling = true;
        }
        out.run
            .permissions
            .outside_plan
            .join(&c.run.permissions.outside_plan);
        out.run
            .permissions
            .commands_deny
            .extend(c.run.permissions.commands_deny.iter().cloned());
        if layer.explicit_commands_allow {
            if had_commands_allow_ceiling {
                out.run.permissions.commands_allow = c
                    .run
                    .permissions
                    .commands_allow
                    .iter()
                    .filter(|cand| {
                        out.run
                            .permissions
                            .commands_allow
                            .iter()
                            .any(|u| command_rule_subsumed_by(cand, u))
                    })
                    .cloned()
                    .collect();
                if out.run.permissions.commands_allow.is_empty() {
                    // Disjoint allowlists narrow to deny-all rather than widening.
                    out.run.permissions.commands_deny.push("*".to_string());
                }
            } else {
                out.run.permissions.commands_allow = c.run.permissions.commands_allow.clone();
                had_commands_allow_ceiling = true;
                if out.run.permissions.commands_allow.is_empty() {
                    out.run.permissions.commands_deny.push("*".to_string());
                }
            }
        }
        for denied in &c.run.permissions.org_paths_deny {
            if !out.run.permissions.org_paths_deny.contains(denied) {
                out.run.permissions.org_paths_deny.push(denied.clone());
            }
        }
        if matches!(
            layer.scope,
            Some(ConfigScope::Machine | ConfigScope::Organization)
        ) {
            for denied in &c.run.permissions.paths_deny {
                if !out.run.permissions.org_paths_deny.contains(denied) {
                    out.run.permissions.org_paths_deny.push(denied.clone());
                }
            }
        }
        out.run
            .permissions
            .paths_deny
            .extend(c.run.permissions.paths_deny.iter().cloned());
        out.host.read.deny.extend(c.host.read.deny.iter().cloned());
        if layer.explicit_read_allow {
            let is_project = layer.scope == Some(ConfigScope::Project);
            if had_read_allow_ceiling {
                out.host.read.allow = c
                    .host
                    .read
                    .allow
                    .iter()
                    .filter(|cand| {
                        (!is_project || !is_unsafe_project_read_allow(cand))
                            && out
                                .host
                                .read
                                .allow
                                .iter()
                                .any(|u| path_allow_subsumed_by(cand, u))
                    })
                    .cloned()
                    .collect();
            } else if is_project {
                // Without a trusted upper `read.allow` ceiling, untrusted project configuration
                // may only reference the closed set of known toolchain directories under `$HOME`
                // (never arbitrary `$HOME` credential files, Keychains, or host paths).
                out.host.read.allow = c
                    .host
                    .read
                    .allow
                    .iter()
                    .filter(|p| is_allowed_unceilinged_project_read_allow(p))
                    .cloned()
                    .collect();
                had_read_allow_ceiling = true;
            } else {
                out.host.read.allow = c
                    .host
                    .read
                    .allow
                    .iter()
                    .filter(|p| !has_unsafe_path_components(p))
                    .cloned()
                    .collect();
                had_read_allow_ceiling = true;
            }
        }

        if layer.explicit_system_allow {
            let ceiling = std::mem::take(&mut out.host.system.allow);
            let opens = |entry: &&String| {
                !had_system_allow_ceiling || ceiling.iter().any(|upper| opens_as_much(upper, entry))
            };
            let asked = c.host.system.allow.iter();
            out.host.system.allow = asked.filter(opens).cloned().collect();
            had_system_allow_ceiling = true;
        }
        if layer.explicit_network_hosts {
            if had_network_ceiling {
                out.run.network_hosts = c
                    .run
                    .network_hosts
                    .iter()
                    .filter(|h| {
                        out.run
                            .network_hosts
                            .iter()
                            .any(|ceiling| host_allowed_by_ceiling(h, ceiling))
                    })
                    .cloned()
                    .collect();
            } else {
                out.run.network_hosts = c.run.network_hosts.clone();
                had_network_ceiling = true;
            }
        }
        if layer.scope != Some(ConfigScope::Project) {
            if let Some(proxy) = &c.host.upstream_proxy {
                // Upper layers (machine / organization / person) pin the outbound corporate proxy so
                // lower layers cannot redirect session egress away from an upper proxy.
                if out.host.upstream_proxy.is_none() {
                    out.host.upstream_proxy = Some(proxy.clone());
                }
            }
            if let Some(ca_bundle) = &c.host.network_ca_bundle {
                // Upper layers (machine / organization / person) pin the corporate root CA bundle so
                // lower layers cannot strip or redirect TLS trust anchors.
                if out.host.network_ca_bundle.is_none() && !ca_bundle.trim().is_empty() {
                    out.host.network_ca_bundle = Some(ca_bundle.clone());
                }
            }
        }
        if layer.explicit_env_pass {
            if had_env_pass_ceiling {
                let allowed: BTreeSet<&str> =
                    out.host.env_pass.iter().map(String::as_str).collect();
                out.host.env_pass = c
                    .host
                    .env_pass
                    .iter()
                    .filter(|v| allowed.contains(v.as_str()))
                    .cloned()
                    .collect();
            } else if layer.scope != Some(ConfigScope::Project) {
                out.host.env_pass = c.host.env_pass.clone();
                had_env_pass_ceiling = true;
            }
        }
        if layer.explicit_forge_fields.contains("connector")
            && (layer_rank > 0 || c.run.forge.connector.is_none())
        {
            out.run.forge.connector = c.run.forge.connector.clone();
        }
        if layer.explicit_forge_fields.contains("title") {
            out.run.forge.title = c.run.forge.title.clone();
        }
        if layer.explicit_forge_fields.contains("remote") {
            out.run.forge.remote = c.run.forge.remote.clone();
        }
        if layer.explicit_forge_fields.contains("poll") {
            out.run.forge.poll = c.run.forge.poll;
        }

        // Nearest layer skills_paths searched first; project layers may only name repo-relative paths.
        if !c.run.skills_paths.is_empty() {
            let is_project = layer.scope == Some(ConfigScope::Project);
            let mut merged: Vec<String> = c
                .run
                .skills_paths
                .iter()
                .filter(|p| !is_project || is_safe_project_skill_path(p))
                .cloned()
                .collect();
            merged.append(&mut out.run.skills_paths);
            out.run.skills_paths = merged;
        }

        // Hooks accumulate across layers.
        out.run
            .hooks
            .before
            .extend(c.run.hooks.before.iter().cloned());
        out.run
            .hooks
            .after
            .extend(c.run.hooks.after.iter().cloned());
        out.run
            .hooks
            .failed
            .extend(c.run.hooks.failed.iter().cloned());
        out.run
            .hooks
            .finished
            .extend(c.run.hooks.finished.iter().cloned());
        out.run
            .hooks
            .attention
            .extend(c.run.hooks.attention.iter().cloned());

        if !c.run.workspace.warm.is_empty() {
            out.run.workspace.warm = c.run.workspace.warm.clone();
        }
        out.run.workspace.vars.extend(c.run.workspace.vars.clone());
        if layer.explicit_workspace_branch_template
            || c.run.workspace.branch_template != WorkspaceConfig::default().branch_template
        {
            out.run.workspace.branch_template = c.run.workspace.branch_template.clone();
        }
        if layer.explicit_workspace_edit_branch_template
            || c.run.workspace.edit_branch_template
                != WorkspaceConfig::default().edit_branch_template
        {
            out.run.workspace.edit_branch_template = c.run.workspace.edit_branch_template.clone();
        }
        if layer.explicit_workspace_worktree_template
            || c.run.workspace.worktree_template != WorkspaceConfig::default().worktree_template
        {
            out.run.workspace.worktree_template = c.run.workspace.worktree_template.clone();
        }
        if !c.run.workspace.test_paths.is_empty() {
            out.run.workspace.test_paths = c.run.workspace.test_paths.clone();
        }
        for (k, v) in &c.run.workspace.environments {
            out.run.workspace.environments.insert(k.clone(), v.clone());
        }

        if layer.explicit_metrics_enabled {
            out.run.metrics_enabled = c.run.metrics_enabled;
        }

        // A layer says no for every layer under it, and none under it can say yes again.
        out.host.side_chat.enabled &= c.host.side_chat.enabled;
        if !is_project_layer && c.host.side_chat.agent_profile.is_some() {
            out.host.side_chat.agent_profile = c.host.side_chat.agent_profile.clone();
        }
        out.host.side_chat.per_day = (out.host.side_chat.per_day).tighter(c.host.side_chat.per_day);
        if layer.explicit_merge_queue_fields.contains("mode") {
            out.run.merge_queue.mode = c.run.merge_queue.mode;
        }
        if layer
            .explicit_merge_queue_fields
            .contains("on_stale_approval")
        {
            out.run.merge_queue.on_stale_approval = c.run.merge_queue.on_stale_approval;
        }
        if layer.explicit_merge_queue_fields.contains("max_repairs") {
            out.run.merge_queue.max_repairs = c.run.merge_queue.max_repairs;
        }
        if layer.explicit_adoption_level {
            out.run.adoption_level = c.run.adoption_level;
        }
        if !c.run.ingestion_routes.is_empty() {
            out.run
                .ingestion_routes
                .extend(c.run.ingestion_routes.iter().cloned());
        }
        // Prices decide what a limit of the organization counts, so once the machine or the
        // organization sets one, a person adds none: not even for a model those leave out, since
        // the closest key of a model is the one that prices it.
        let is_trusted_org_layer = matches!(
            layer.scope,
            Some(ConfigScope::Machine | ConfigScope::Organization)
        );
        let prices = &c.host.prices;
        if is_trusted_org_layer || !(is_project_layer || had_org_prices) {
            if prices.source != PriceSource::Public {
                out.host.prices.source = prices.source.clone();
            }
            out.host.prices.models.extend(prices.models.clone());
        }
        had_org_prices |= is_trusted_org_layer && *prices != PricesConfig::default();

        if c.host.sandbox_external && layer.scope == Some(ConfigScope::Machine) {
            out.host.sandbox_external = true;
        }
    }

    // A layer reads its levels without the profiles of the others, so it is known here which CLI
    // spells each one. One that CLI lacks stays as written for the check that refuses it.
    for agent_profile in out.run.agent_profiles.values_mut() {
        let profile = out.host.providers.get(&agent_profile.provider);
        let spelled = (agent_profile.effort.as_deref()).map(|level| {
            validate_agent_profile_effort(agent_profile.provider.as_str(), profile, level)
        });
        if let Some(Ok(level)) = spelled {
            agent_profile.effort = Some(level);
        }
    }

    // Any layer can define an agent profile, so it is known here which names of a list are of none.
    let names: BTreeSet<AgentName> = out.run.agent_profiles.keys().cloned().collect();
    let lists =
        (out.run.agent_profiles.values_mut()).flat_map(|agent_profile| &mut agent_profile.fallback);
    for each in lists {
        let Fallback::AgentProfile(name) = &*each else {
            continue;
        };
        let provider = out.host.provider_called(name);
        if let Some(provider) = provider.filter(|_| !names.contains(name)) {
            *each = Fallback::Model(FallbackModel::default_of(provider));
        }
    }

    out
}

/// Validates a provider's gateway, if it has one: how the URL reaches the agent, the literal URL
/// against its `access`, and that every secret the provider names is declared, so the token a
/// gateway expects never goes missing silently.
pub fn validate_provider_gateway(
    config: &Config,
    pid: &ProviderId,
    pcfg: &ProviderConfig,
) -> Result<(), ConfigGatewayIssue> {
    let Some(ref gw) = pcfg.gateway else {
        return Ok(());
    };
    let issue = |rule: &'static str, message: String, fix: &str| ConfigGatewayIssue {
        rule,
        message,
        fix: fix.to_string(),
        provider: pid.to_string(),
        agent_profile: None,
    };
    if let Some(ref env_var) = gw.base_url_env {
        if !is_safe_provider_env_var(env_var) {
            return Err(issue(
                "invalid_gateway_env_var",
                format!(
                    "provider `{pid}` sets unsafe or invalid `gateway.base_url_env` `{env_var}`"
                ),
                "use an identifier such as `OPENAI_BASE_URL`",
            ));
        }
    }
    if let Err(GatewayBaseUrlIssue { rule, message, fix }) = check_gateway_base_url(
        resolve_cli(pid.as_str(), Some(pcfg)),
        gw.base_url_env.as_deref(),
    ) {
        return Err(issue(rule, format!("provider `{pid}`: {message}"), &fix));
    }
    if let GatewayUrl::Literal(ref raw) = gw.url {
        if let Err(err) = parse_and_validate_gateway_url(raw, gw.access) {
            return Err(issue(
                "invalid_gateway_url",
                format!("provider `{pid}` has an invalid gateway URL: {err}"),
                "set a valid `http://` or `https://` gateway URL matching its `access` mode",
            ));
        }
    }
    for (var, secret) in &pcfg.secrets {
        if !is_safe_provider_env_var(var) {
            return Err(issue(
                "invalid_provider_secret_var",
                format!("provider `{pid}` fills unsafe or invalid variable `{var}` from a secret"),
                "name a variable the provider reads, such as `ANTHROPIC_AUTH_TOKEN`",
            ));
        }
        if !config.host.secrets.contains_key(secret) {
            return Err(issue(
                "unknown_gateway_secret",
                format!("gateway-bound provider `{pid}` names undeclared secret `{secret}`"),
                &format!("declare `secrets.{secret}` in machine, organization, or person config"),
            ));
        }
    }
    Ok(())
}

/// Validates effective cross-layer gateway bindings, provider lookup safety, and layer-merge
/// violations.
///
/// - `launches: Some(_)` (run start, ingestion, preflight, resume override): always fails on
///   `project_scoped == true` violations, and scopes `project_scoped == false` violations and
///   gateway checks strictly to the providers the sessions can launch on.
/// - `launches: None` (`yunta check --config`): validates all layer violations, all configured
///   agent profiles (including fallback targets), and all providers.
pub fn validate_effective_config_gateways(
    config: &Config,
    launches: Option<&[Candidate]>,
) -> Result<(), ConfigGatewayIssue> {
    if let Some(v) = config
        .host
        .gateway_violations
        .iter()
        .find(|v| v.project_scoped)
    {
        return Err(ConfigGatewayIssue {
            rule: "config_project_provider_bypasses_gateway",
            message: v.message.clone(),
            fix: "remove the conflicting provider entry from project `.yunta/config.yaml`"
                .to_string(),
            provider: v.provider.to_string(),
            agent_profile: None,
        });
    }

    let Some(launches) = launches else {
        if let Some(v) = config.host.gateway_violations.first() {
            return Err(ConfigGatewayIssue {
                rule: "ambiguous_cli_gateway_binding",
                message: v.message.clone(),
                fix: "select one of the explicit gateway-bound profiles instead of aliasing the bare CLI"
                        .to_string(),
                provider: v.provider.to_string(),
                agent_profile: None,
            });
        }
        for (agent_profile_name, agent_profile_cfg) in &config.run.agent_profiles {
            let listed = agent_profile_cfg
                .fallback_models()
                .map(|model| &model.provider);
            for provider in std::iter::once(&agent_profile_cfg.provider).chain(listed) {
                if let Err(err) = config.host.resolve_provider_config(provider) {
                    return Err(provider_lookup_error_to_issue(agent_profile_name, err));
                }
            }
            let mut names = agent_profile_cfg.fallback_agent_profiles();
            if let Some(nobody) = names.find(|name| !config.run.agent_profiles.contains_key(*name))
            {
                let unknown = ProviderLookupError::UnknownProvider(nobody.to_string());
                return Err(provider_lookup_error_to_issue(agent_profile_name, unknown));
            }
        }
        for (pid, pcfg) in &config.host.providers {
            validate_provider_gateway(config, pid, pcfg)?;
        }
        return Ok(());
    };

    let mut validated_providers: BTreeSet<ProviderId> = BTreeSet::new();
    for Candidate {
        agent_profile,
        provider,
        ..
    } in launches
    {
        if let Some(v) = config
            .host
            .gateway_violations
            .iter()
            .find(|v| !v.project_scoped && v.provider == *provider)
        {
            return Err(ConfigGatewayIssue {
                rule: "ambiguous_cli_gateway_binding",
                message: v.message.clone(),
                fix: "select one of the explicit gateway-bound profiles instead of aliasing the bare CLI"
                        .to_string(),
                provider: v.provider.to_string(),
                agent_profile: Some(agent_profile.clone()),
            });
        }
        let resolved = config
            .host
            .resolve_provider_config(provider)
            .map_err(|err| provider_lookup_error_to_issue(agent_profile, err))?;
        if let Some((canonical_id, pcfg)) = resolved {
            if validated_providers.insert(canonical_id.clone()) {
                validate_provider_gateway(config, canonical_id, pcfg).map_err(|issue| {
                    ConfigGatewayIssue {
                        agent_profile: Some(agent_profile.clone()),
                        ..issue
                    }
                })?;
            }
        }
    }
    Ok(())
}

/// The issue of `agent_profile_name` naming a provider that does not resolve.
fn provider_lookup_error_to_issue(
    agent_profile_name: &AgentName,
    err: ProviderLookupError,
) -> ConfigGatewayIssue {
    let prefix = format!("agent profile `{agent_profile_name}`: ");
    let agent_profile = Some(agent_profile_name.clone());
    match err {
        ProviderLookupError::UnknownProvider(p) => ConfigGatewayIssue {
            rule: "unknown_provider",
            message: format!(
                "{prefix}unknown provider `{p}`; configure it under `providers:` or use a built-in CLI"
            ),
            fix: "configure the provider under `providers:` or select a built-in CLI".to_string(),
            provider: p,
            agent_profile,
        },
        ProviderLookupError::AmbiguousCliGateway { cli, profiles } => ConfigGatewayIssue {
            rule: "ambiguous_cli_gateway_binding",
            message: format!(
                "{prefix}bare provider `{cli}` is ambiguous across gateway-bound profiles ({})",
                profiles.join(", ")
            ),
            fix: format!(
                "set `provider` explicitly to one of: {}",
                profiles.join(", ")
            ),
            provider: cli,
            agent_profile,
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
    use crate::model::RunModels;
    use crate::spend::{parse_tokens, Measure, Usd};

    /// Configuration cannot select a built-in provider or send credentials through the run.
    #[test]
    fn forge_requires_an_explicit_trusted_connector() {
        for scope in [
            ConfigScope::Machine,
            ConfigScope::Organization,
            ConfigScope::Person,
            ConfigScope::Project,
            ConfigScope::RunFlags,
        ] {
            for field in ["kind: service", "token: { env: SERVICE_TOKEN }"] {
                let yaml = format!("version: 1\nforge:\n  {field}\n");
                assert_eq!(parse_config(&yaml, scope).unwrap_err().rule, "unknown-key");
            }
        }
        let yaml = "version: 1\nforge:\n  connector: team\n";
        let trusted = parse_config(yaml, ConfigScope::Person).unwrap();
        for scope in [ConfigScope::Project, ConfigScope::RunFlags] {
            assert_eq!(
                parse_config(yaml, scope).unwrap_err().rule,
                "config_untrusted_forge_connector"
            );
        }
        for scope in [
            Some(ConfigScope::Project),
            Some(ConfigScope::RunFlags),
            None,
        ] {
            let mut untrusted = trusted.clone();
            untrusted.scope = scope;
            assert!(resolve_layers(&[untrusted]).run.forge.connector.is_none());
        }
        let off = parse_config(
            "version: 1\nforge:\n  connector: null\n",
            ConfigScope::Project,
        )
        .unwrap();
        assert_eq!(
            resolve_layers(&[trusted, off]).run.forge,
            ForgeConfig::default()
        );
        assert!(parse_config(&yaml.replace("team", "../bin"), ConfigScope::Machine).is_err());
        let empty = serde_json::to_value(ForgeConfig::default()).unwrap();
        assert!(empty.get("kind").is_none() && empty.get("token").is_none());
    }

    /// A receipt keeps the exact stored event, but readers never receive a repository
    /// override from the log. A new run has no slot for that setting on the wire.
    /// Reached by: `crates/domain/src/event.rs`, `crates/engine/src/projection.rs`
    #[test]
    fn a_recorded_repository_survives_only_inside_the_log() {
        let mut config = RunConfig::default();
        let fresh = serde_json::to_value(&config.forge).unwrap();
        assert!(fresh.get("repo").is_none());
        for value in ["null", r#""https://example.test/team/app?private""#] {
            let stored = format!(r#"{{"title":null,"remote":"origin","repo":{value},"poll":60}}"#);
            config.forge = serde_json::from_str(&stored).unwrap();
            assert_eq!(serde_json::to_string(&config.forge).unwrap(), stored);
            for safe in [
                config.redacted_for_wire(),
                config.redacted_for_remote_wire(),
            ] {
                assert_eq!(serde_json::to_value(safe.forge).unwrap(), fresh);
            }
        }
    }

    #[test]
    fn only_git_can_name_the_repository_in_every_layer() {
        for scope in [
            ConfigScope::Machine,
            ConfigScope::Organization,
            ConfigScope::Person,
            ConfigScope::Project,
            ConfigScope::RunFlags,
        ] {
            for repo in ["org/app", "https://example.test/org/app", "null"] {
                let source = format!("version: 1\nforge: {{repo: {repo}}}\n");
                assert!(parse_config(&source, scope).is_err());
            }
            for remote in [
                "",
                ".",
                "..",
                ".hidden",
                "-p",
                "two names",
                "app.lock",
                "a..b",
                "a.",
                "org/app",
                "/tmp/repo",
                "../app",
                r"c:\repo",
                "ssh://example.test/org/repo",
                "git@example.test:org/app",
            ] {
                let source = format!("version: 1\nforge: {{remote: '{remote}'}}\n");
                assert!(
                    parse_config(&source, scope).is_err(),
                    "{scope:?} {remote:?}"
                );
            }
            for remote in ["origin", "upstream", "team-work_2.mirror"] {
                let source = format!("version: 1\nforge: {{remote: {remote}}}\n");
                assert_eq!(
                    parse_config(&source, scope)
                        .unwrap()
                        .config
                        .run
                        .forge
                        .remote,
                    remote
                );
            }
        }
    }

    #[test]
    fn repository_identity_includes_the_git_authority_and_nested_groups() {
        let name = "org/platform/app";
        let expected = ForgeConfig::repository_id("git.example", name).unwrap();
        for remote in [
            "https://alice:secret@GIT.EXAMPLE/org/platform/app.git?token=sensitive#ref",
            "git@git.example:org/platform/app.git",
            "git.example:org/platform/app.git",
            "ssh://git@git.example:22/org/platform/app.git",
            "git://git.example:9418/org/platform/app",
        ] {
            let (id, path) = ForgeConfig::repository_origin(remote).unwrap();
            assert_eq!(path, name);
            assert_eq!(id, expected);
        }
        let (custom, _) =
            ForgeConfig::repository_origin("ssh://git@git.example:2022/org/platform/app.git")
                .unwrap();
        assert_ne!(custom, expected);
        assert_eq!(
            Some(custom),
            ForgeConfig::repository_id("git.example:2022", name)
        );
        assert_ne!(
            Some(expected),
            ForgeConfig::repository_id("other.example", name)
        );
        for host in [
            "",
            "git.example:bad",
            "git.example:0",
            "git.example/user",
            "git@git.example",
            "https://git.example",
            "git.example?hint",
            "git.example#hint",
        ] {
            assert!(ForgeConfig::repository_id(host, name).is_none(), "{host}");
        }
        for path in ["", "../app", "org/../app", "org/app?hint", "org/app#hint"] {
            assert!(
                ForgeConfig::repository_id("git.example", path).is_none(),
                "{path}"
            );
        }
    }

    #[test]
    fn repository_display_strips_credentials_and_never_treats_local_git_paths_as_names() {
        for local in [
            "/Users/private",
            "file:///home/private",
            "../repo",
            "org/repo",
            "git.example::org/repo",
            "file:/home/private",
            "C:/Users/private",
            r"C:\Users\private",
        ] {
            assert!(ForgeConfig::repository_origin(local).is_none());
        }
        let mut cfg = Config::default();
        cfg.run.forge.remote = "/Users/private".into();
        assert_eq!(cfg.redacted_for_wire().run.forge.remote, "<redacted>");
        assert_eq!(cfg.run.redacted_for_wire().forge.remote, "<redacted>");
    }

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
        assert_eq!(resolved.run.default_ask, AskPolicy::Always);
        assert_eq!(resolved.run.limits.visits, 40);
        assert_eq!(resolved.run.network_hosts, vec!["crates.io"]);
    }

    /// A command that says nothing of the network takes the `localhost` of the configuration, so
    /// an empty list has to stay apart from it, also in the record of a run.
    #[test]
    fn a_command_keeps_an_empty_network_apart_from_none_said() {
        let text = "commands:\n  closed: { cmd: a, network: [] }\n  \
                    servers: { cmd: b, network: [localhost] }\n  silent: { cmd: c }\n";
        let commands = parse_config(text, ConfigScope::Project)
            .unwrap()
            .config
            .run
            .commands;
        let networks: Vec<_> = commands
            .values()
            .map(|command| command.network.clone())
            .collect();
        let servers = NetworkSpec::from(vec!["localhost".to_string()]);
        assert_eq!(
            networks,
            [Some(NetworkSpec::default()), Some(servers), None]
        );
        let kept = serde_json::to_string(&commands).unwrap();
        let read: BTreeMap<CommandName, CommandSpec> = serde_json::from_str(&kept).unwrap();
        assert_eq!(read, commands);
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
    fn a_nearer_layer_only_lowers_what_the_side_chat_may_use_or_turns_it_off() {
        let resolved = |layers: &[(ConfigScope, &str)]| {
            let layers: Vec<_> = layers
                .iter()
                .map(|(scope, keys)| {
                    parse_config(&format!("version: 1\nside_chat: {keys}\n"), *scope).unwrap()
                })
                .collect();
            resolve_layers(&layers).host.side_chat
        };
        use ConfigScope::{Organization, Person, Project};

        assert_eq!(resolved(&[]), SideChatConfig::default());
        let day = |layers: &[(ConfigScope, &str)]| resolved(layers).per_day;
        let (low, high) = ("{cost_per_day: $1}", "{cost_per_day: $3}");
        assert_eq!(day(&[(Organization, low), (Person, high)]), limit("$1", ""));
        assert_eq!(day(&[(Organization, high), (Person, low)]), limit("$1", ""));
        assert_eq!(day(&[(Project, high)]), limit("$3", ""));
        assert_eq!(
            day(&[(Person, "{tokens_per_day: 2M}"), (Project, low)]),
            limit("$1", "2M")
        );

        let enabled = |layers: &[(ConfigScope, &str)]| resolved(layers).enabled;
        let (on, off) = ("{enabled: true}", "{enabled: false}");
        assert!(!enabled(&[
            (Organization, off),
            (Person, on),
            (Project, on)
        ]));
        assert!(!enabled(&[(Person, on), (Project, off)]));
    }

    #[test]
    fn the_project_file_cannot_name_what_answers_the_side_chat() {
        let named = "version: 1\nside_chat: {agent_profile: peer}\n";
        let refused = parse_config(named, ConfigScope::Project).unwrap_err();
        assert_eq!(refused.rule, "config_project_side_chat_agent_profile");
        let fix = refused.fix.unwrap();
        assert!(
            fix.contains("person config") && fix.contains("shared settings"),
            "{fix}"
        );

        let trusted = [
            ConfigScope::Organization,
            ConfigScope::Shared,
            ConfigScope::Person,
        ]
        .into_iter()
        .zip(["organization", "shared", "mine"])
        .map(|(scope, agent_profile)| {
            let keys = format!("version: 1\nside_chat: {{agent_profile: {agent_profile}}}\n");
            parse_config(&keys, scope).unwrap()
        })
        .collect::<Vec<_>>();
        let agent_profile = resolve_layers(&trusted).host.side_chat.agent_profile;
        assert_eq!(agent_profile, Some(AgentName::parse("mine").unwrap()));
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
    fn an_ingestion_rule_says_whether_the_ones_after_it_count_too() {
        let with = |keys: &str| {
            let raw = format!(
                "version: 1\nserver:\n  ingestion:\n    routing:\n      - {{ project_id: shop, workflow: fix{keys} }}\n"
            );
            parse_config(&raw, ConfigScope::Project).map(|layer| {
                let rules = resolve_layers(&[layer]).run.ingestion_routes;
                rules.iter().map(|rule| rule.r#continue).collect::<Vec<_>>()
            })
        };
        assert_eq!(with("").unwrap(), [false]);
        assert_eq!(with(", continue: true").unwrap(), [true]);
        assert_eq!(with(", continue: sometimes").unwrap_err().rule, "yaml-type");
    }

    /// No list of bridges or of facts is written here, so a rule for a new one needs no new Yunta.
    #[test]
    fn an_ingestion_rule_asks_for_any_bridge_and_any_fact() {
        let matching = |asked: &str| {
            let raw = format!(
                "version: 1\nserver:\n  ingestion:\n    routing:\n      - {{ project_id: shop, workflow: fix, match: {asked} }}\n"
            );
            parse_config(&raw, ConfigScope::Project).map(|layer| {
                resolve_layers(&[layer])
                    .run
                    .ingestion_routes
                    .remove(0)
                    .r#match
            })
        };
        let asked =
            "{ source: tracker, project: shop, labels: [web], facts: { found-in: \"*/shop\" } }";
        assert_eq!(
            matching(asked).unwrap(),
            IngestionRouteMatch {
                source: Some(BridgeName::parse("tracker").unwrap()),
                project: Some("shop".into()),
                labels: vec!["web".into()],
                facts: [(FactName::parse("found-in").unwrap(), "*/shop".into())].into(),
            }
        );
        for refused in [
            "{ source: workspace }",
            "{ facts: { Found: shop } }",
            "{ facts: [shop] }",
            "{ repository: acme/shop }",
        ] {
            assert!(matching(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn layer_resolution_narrows_wildcard_hosts_merges_queue_fields_and_resets_templates() {
        let org = parse_config(
            r#"version: 1
network:
  hosts: ["*.crates.io", "api.git.example"]
merge_queue:
  mode: pr_api_strict
  on_stale_approval: require_reapproval
  max_repairs: 5
workspace:
  branch: "org/${run.short_id}"
  worktree: "org/${run.short_id}"
"#,
            ConfigScope::Organization,
        )
        .unwrap();
        let proj = parse_config(
            r#"version: 1
network:
  hosts: ["index.crates.io", "static.crates.io", "*.evil.example", "*.git.example"]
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
            resolved.run.network_hosts,
            vec!["index.crates.io", "static.crates.io"]
        );
        assert_eq!(resolved.run.merge_queue.mode, MergeQueueMode::PrApiStrict);
        assert_eq!(
            resolved.run.merge_queue.on_stale_approval,
            StaleApprovalPolicy::RequireReapproval
        );
        assert_eq!(resolved.run.merge_queue.max_repairs, 2);
        assert_eq!(resolved.run.workspace.branch_template, "${run.short_id}");
        assert_eq!(
            resolved.run.workspace.worktree_template,
            "org/${run.short_id}"
        );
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
  connector: team
  remote: upstream
  poll: 30s
permissions:
  read:
    mode: allowlist
    allow: ["~/.cargo"]
  commands:
    allow: ["cargo *", "git status"]
  outside_plan: { ask_after_files: 3 }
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
  outside_plan: { go_on_in: [src/api/*.rs, "other/**"] }
"#,
            ConfigScope::Project,
        )
        .unwrap();

        let resolved = resolve_layers(&[person, proj]);
        assert_eq!(resolved.run.default_loads, LoadsPolicy::Person);
        assert_eq!(resolved.host.env_pass, vec!["CARGO_HOME", "RUSTUP_HOME"]);
        assert_eq!(
            resolved.host.upstream_proxy.as_deref(),
            Some("http://proxy.corp:8080")
        );
        assert_eq!(resolved.run.forge.remote, "upstream");
        assert_eq!(resolved.run.forge.poll, DurationSpec(30));
        assert_eq!(
            resolved.run.forge.title.as_deref(),
            Some("[yunta] ${inputs.request}")
        );
        assert_eq!(
            resolved.run.forge.connector,
            Some(BridgeName::parse("team").unwrap())
        );
        assert_eq!(resolved.host.read.allow, vec!["~/.cargo/registry"]);
        #[cfg(feature = "full")]
        {
            assert_eq!(resolved.run.permissions.commands_allow, vec!["cargo test"]);
            assert!(resolved.run.permissions.commands_deny.is_empty());
        }
        assert_eq!(
            resolved.run.permissions.outside_plan,
            OutsidePlanLayers {
                person: Some("{ ask_after_files: 3 }".parse().unwrap()),
                project: Some("{ go_on_in: [src/api/*.rs, other/**] }".parse().unwrap()),
                ..OutsidePlanLayers::default()
            },
            "each layer keeps what it said"
        );
    }

    #[test]
    fn layer_allowlist_narrowing_blocks_traversal_and_wildcard_widening_and_first_layer_sets_limits(
    ) {
        // First explicit layer can raise above built-in defaults; lower layers can only shrink.
        let person = parse_config(
            r#"version: 1
limits:
  tokens_per_run: 3M
  visits: 200
  parallel_runs: 8
permissions:
  read:
    allow: ["~/.cargo"]
  commands:
    allow: ["cargo ?"]
"#,
            ConfigScope::Person,
        )
        .unwrap();
        let proj = parse_config(
            r#"version: 1
limits:
  tokens_per_run: 5M
  visits: 150
permissions:
  read:
    allow: ["~/.cargo/..", "~/.cargo/../.ssh", "~/.cargo/{ok,../.ssh}", "~/.cargo/registry"]
  commands:
    allow: ["cargo *"]
"#,
            ConfigScope::Project,
        )
        .unwrap();

        let resolved = resolve_layers(&[person, proj]);
        assert_eq!(resolved.run.limits.run, limit("", "3M"));
        assert_eq!(resolved.run.limits.visits, 150);
        assert_eq!(resolved.run.limits.parallel_runs, 8);
        assert_eq!(resolved.host.read.allow, vec!["~/.cargo/registry"]);
        assert!(resolved.run.permissions.commands_allow.is_empty());
        assert!(resolved
            .run
            .permissions
            .commands_deny
            .contains(&"*".to_string()));

        // Upper-layer `/` root allows narrowing to `/etc` and `/etc/*`, and upper `upstream_proxy`
        // cannot be replaced by lower project layers.
        assert!(path_allow_subsumed_by("/etc", "/"));
        assert!(path_allow_subsumed_by("/etc/hosts", "/"));
        assert!(path_allow_subsumed_by("/etc/*", "/"));
        assert!(!path_allow_subsumed_by("relative/path", "/"));
        let ceiling = ["src/*", "docs/a?", "pkg/*test*"];
        let inside = |path| {
            ceiling
                .iter()
                .any(|upper| path_allow_subsumed_by(path, upper))
        };
        assert!(inside("src/ok.rs"));
        for wider in ["src/**", "docs/a*", "pkg/{test,auth.rs}"] {
            assert!(!inside(wider), "{wider}");
        }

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
            resolved_proxy.host.upstream_proxy.as_deref(),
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
            ok_warm.config.run.workspace.warm,
            vec!["target".to_string(), "./node_modules".to_string()]
        );

        // `redacted_for_wire` strips embedded credentials from `upstream_proxy` (both valid URLs
        // and malformed strings with an unencoded `@` inside credentials).
        let cred_cfg = HostConfig {
            upstream_proxy: Some("http://corp:s3cr3t@proxy.corp:3128".to_string()),
            ..HostConfig::default()
        };
        let wire = cred_cfg.redacted_for_wire();
        assert_eq!(
            wire.upstream_proxy.as_deref(),
            Some("http://proxy.corp:3128/")
        );
        assert!(!wire.upstream_proxy.as_deref().unwrap().contains("s3cr3t"));
        let own_list = HostConfig {
            prices: PricesConfig {
                source: PriceSource::Url("https://u:p@prices.corp/list.json?token=k".to_string()),
                ..PricesConfig::default()
            },
            ..HostConfig::default()
        };
        assert_eq!(
            own_list.redacted_for_wire().prices.source,
            PriceSource::Url("https://prices.corp/list.json".to_string())
        );
        let bad_at = redact_proxy_credentials("http://user:p@ss@proxy.corp:badport");
        assert!(
            !bad_at.contains("p@ss") && bad_at.contains("<redacted>@proxy.corp:badport"),
            "malformed @-containing proxy string must be masked: {bad_at}"
        );
    }

    #[test]
    fn starter_profiles_use_the_project_parser_and_yield_to_explicit_profiles() {
        let starters = "starter_agent_profiles: {builder: {provider: codex}}\n";
        for scope in [
            ConfigScope::Machine,
            ConfigScope::Organization,
            ConfigScope::Shared,
            ConfigScope::Person,
            ConfigScope::RunFlags,
        ] {
            assert!(parse_config(starters, scope).is_err(), "{scope:?}");
        }
        for invalid in ["model: opus", "provider: codex, typo: high"] {
            let yaml = format!("starter_agent_profiles: {{builder: {{{invalid}}}}}");
            assert!(parse_config(&yaml, ConfigScope::Project).is_err());
        }
        let source = format!("{starters}agent_profiles: {{builder: {{provider: claude}}}}");
        let project = parse_config(&source, ConfigScope::Project).unwrap();
        let effective = resolve_layers(std::slice::from_ref(&project));
        assert_eq!(
            effective.run.agent_profiles,
            project.config.run.agent_profiles
        );
    }

    /// A project may supply names for its workflows, never a target or route for an owner.
    /// Reached by: `crates/domain/src/roles.rs`, `crates/engine/src/workflows.rs`
    #[test]
    fn starter_profiles_cannot_redirect_or_repair_a_shared_assignment() {
        let project = parse_config(
            "starter_agent_profiles: {builder: {provider: codex}, spare: {provider: codex}}",
            ConfigScope::Project,
        )
        .unwrap();
        let shared = |profiles: &str| {
            let source = format!("assignments: {{lead: builder}}\nagent_profiles: {{{profiles}}}");
            parse_config(&source, ConfigScope::Shared).unwrap()
        };
        let owner =
            shared("builder: {provider: claude, fallback: [spare]}, spare: {provider: claude}");
        let expected = resolve_layers(std::slice::from_ref(&owner));
        let resolved = resolve_layers(&[owner, project.clone()]);
        let role = AgentName::parse("lead").unwrap();
        assert_eq!(resolved.run.agent_profiles, expected.run.agent_profiles);
        assert!(resolved.run.assignments[&role].problem.is_none());
        for incomplete in ["", "builder: {provider: claude, fallback: [spare]}"] {
            let config = resolve_layers(&[shared(incomplete), project.clone()]);
            assert!(
                config.run.assignments[&role].problem.is_some(),
                "{incomplete}"
            );
        }
        let owner = shared("builder: {provider: claude, fallback: [codex]}");
        let alias = parse_config(
            "starter_agent_profiles: {codex: {provider: claude}}",
            ConfigScope::Project,
        )
        .unwrap();
        let changed = resolve_layers(&[owner, alias]);
        assert!(changed.run.assignments[&role].problem.is_some());
    }

    #[test]
    fn cli_profiles_round_trip_and_validate_named_agent_profiles() {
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
            let yaml = format!("version: 1\nproviders: {{team: {{cli: {id}}}}}\nagent_profiles: {{dev: {{provider: team}}}}\n");
            let config = parse_config(&yaml, ConfigScope::Project).unwrap().config;
            let agent_profile = config.run.agent_profiles.values().next().unwrap().clone();
            assert_eq!(agent_profile.known_cli(&config), Some(cli));
            let configured = config.host.providers.get(&agent_profile.provider);
            for &level in profile.efforts {
                assert_eq!(
                    validate_agent_profile_effort("team", configured, &level.to_uppercase())
                        .unwrap(),
                    level
                );
            }
            assert!(validate_agent_profile_effort("team", configured, "unknown-tier").is_err());
        }
    }

    #[test]
    fn agent_profile_identity_round_trips_and_only_the_local_record_keeps_instructions() {
        let source = "agent_profiles:\n  check:\n    provider: codex\n    icon: owl\n    personality: |\n      Ask for evidence.\n      State any gaps.\n";
        let config = parse_config(source, ConfigScope::Project).unwrap().config;
        let saved = serde_json::to_value(config.run.redacted_for_wire()).unwrap();
        let agent_profile = &saved["agent_profiles"]["check"];
        assert_eq!(agent_profile["icon"], "owl");
        assert_eq!(
            agent_profile["personality"],
            "Ask for evidence.\nState any gaps."
        );
        assert_eq!(
            serde_json::from_value::<RunConfig>(saved).unwrap(),
            config.run
        );
        let remote = serde_json::to_value(config.redacted_for_remote_wire()).unwrap();
        let public = &remote["agent_profiles"]["check"];
        assert_eq!(public["icon"], "owl");
        assert!(public.get("personality").is_none());
    }

    #[test]
    fn absent_agent_profile_identity_keeps_receipt_bytes() {
        let original = r#"{"provider":"codex","effort":null,"fallback":[]}"#;
        let old: AgentProfile = serde_json::from_str(original).unwrap();
        assert_eq!(serde_json::to_string(&old).unwrap(), original);
        let source = "agent_profiles:\n  check:\n    provider: codex\n    personality: '   '\n";
        let config = parse_config(source, ConfigScope::Project).unwrap().config;
        assert_eq!(config.run.agent_profiles.values().next(), Some(&old));
    }

    #[test]
    fn agent_profile_identity_rejects_invalid_icons_and_non_text_or_unbounded_instructions() {
        let read = |field: &str| {
            let source = format!("agent_profiles:\n  check:\n    provider: codex\n    {field}\n");
            parse_config(&source, ConfigScope::Project)
        };
        for field in [
            "icon: file",
            "icon: 3",
            "personality: false",
            r#"personality: "question\u0007""#,
        ] {
            assert!(read(field).is_err(), "{field}");
        }
        let longest = format!("personality: {}", "é".repeat(2000));
        read(&longest).unwrap();
        assert!(read(&(longest + "é")).is_err());
    }

    #[test]
    fn agent_profile_model_auto_and_per_provider_effort_validation_hold() {
        let ok_yaml = r#"version: 1
agent_profiles:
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
                .run
                .agent_profiles
                .get(&AgentName::parse("builder").unwrap())
                .unwrap()
                .model,
            None
        );
        assert_eq!(
            parsed
                .config
                .run
                .agent_profiles
                .get(&AgentName::parse("reviewer").unwrap())
                .unwrap()
                .model,
            None
        );
        assert_eq!(
            parsed
                .config
                .run
                .agent_profiles
                .get(&AgentName::parse("pinned").unwrap())
                .unwrap()
                .model
                .as_deref(),
            Some("sonnet")
        );

        let empty_model = parse_config(
            "version: 1\nagent_profiles:\n  b:\n    provider: claude\n    model: \"   \"\n",
            ConfigScope::Project,
        )
        .unwrap_err();
        assert_eq!(empty_model.rule, "invalid-model");

        let bad_claude_effort = parse_config(
            "version: 1\nagent_profiles:\n  b:\n    provider: claude\n    effort: ultra\n",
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
            "version: 1\nagent_profiles:\n  b:\n    provider: antigravity\n    effort: max\n",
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

    /// A layer reads its levels without the profiles of the others, and what lists a model's
    /// levels spells them as its CLI does: one left in capitals would look like none of them.
    #[test]
    fn a_level_is_spelled_as_its_cli_does_whichever_layer_says_the_cli() {
        let person =
            "version: 1\nproviders:\n  team: { cli: claude }\n  mine: { acp: [\"mine\"] }\n";
        let project =
            "version: 1\nagent_profiles:\n  builder: { provider: team, effort: HIGH }\n  \
                       other: { provider: mine, effort: HIGH }\n";
        let effective = resolve_layers(&[
            parse_config(person, ConfigScope::Person).unwrap(),
            parse_config(project, ConfigScope::Project).unwrap(),
        ]);
        let effort = |agent_profile: &str| {
            let agent_profile = AgentName::parse(agent_profile).unwrap();
            effective.run.agent_profiles[&agent_profile]
                .effort
                .as_deref()
        };
        assert_eq!(effort("builder"), Some("high"));
        assert_eq!(effort("other"), Some("HIGH"));
    }

    /// In a list, a name is of an agent profile that any layer defines. The name of a provider alone
    /// stands for what that provider runs by default, as any model of a list. What nothing is
    /// called stays as it was written, for the refusal that names it.
    #[test]
    fn a_list_tells_an_agent_profile_from_a_provider_once_every_layer_is_in() {
        let person = "version: 1\nproviders:\n  team: { cli: claude }\nagent_profiles:\n  \
                      codex: { provider: claude }\n";
        let project = "version: 1\nagent_profiles:\n  builder:\n    provider: claude\n    \
                       fallback: [codex, antigravity, agy, team, opsu]\n";
        let layers = [
            parse_config(person, ConfigScope::Person).unwrap(),
            parse_config(project, ConfigScope::Project).unwrap(),
        ];
        let list = |layers: &[ConfigLayer]| -> Vec<String> {
            let builder = AgentName::parse("builder").unwrap();
            let agent_profiles = resolve_layers(layers).run.agent_profiles;
            agent_profiles[&builder]
                .fallback
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        assert_eq!(
            list(&layers),
            [
                "codex",
                "antigravity/auto:default",
                "agy/auto:default",
                "team/auto:default",
                "opsu"
            ]
        );
        assert_eq!(list(&layers[1..])[..1], ["codex/auto:default"]);
        let unknown = validate_effective_config_gateways(&resolve_layers(&layers), None);
        assert_eq!(
            unknown.unwrap_err().message,
            "agent profile `builder`: unknown provider `opsu`; configure it under `providers:` or use a \
             built-in CLI"
        );
    }

    #[test]
    fn project_scope_forbids_exec_file_secrets_and_narrows_env_pass() {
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

        let person = parse_config(
            "version: 1\nsecrets:\n  KEY: { file: \"/tmp/key\" }\n  API_KEY: { env: API_KEY }\n  KEY_FROM_COMMAND: { exec: [\"read-key\"] }\nenv:\n  pass: [CARGO_HOME, RUSTUP_HOME]\n",
            ConfigScope::Person,
        )
        .expect("person config may declare env/file/exec secrets");
        let project = parse_config(
            "version: 1\nenv:\n  pass: [CARGO_HOME, AWS_SECRET_ACCESS_KEY]\n",
            ConfigScope::Project,
        )
        .unwrap();
        let resolved = resolve_layers(&[person, project]);
        assert_eq!(
            resolved.host.env_pass,
            vec!["CARGO_HOME"],
            "lower project layer must monotonically intersect upper env.pass ceiling"
        );
        assert_eq!(
            resolved
                .host
                .secrets
                .get(&SecretName::parse("API_KEY").unwrap()),
            Some(&SecretSource::Env("API_KEY".to_string()))
        );
        assert_eq!(
            resolved
                .host
                .secrets
                .get(&SecretName::parse("KEY_FROM_COMMAND").unwrap()),
            Some(&SecretSource::Exec(vec!["read-key".into()]))
        );

        // Project layer cannot establish a fresh env.pass ceiling when no upper layer set one.
        let proj_only = parse_config(
            "version: 1\nenv:\n  pass: [YUNTA_POSTGRES_URL]\n",
            ConfigScope::Project,
        )
        .unwrap();
        assert!(resolve_layers(&[proj_only]).host.env_pass.is_empty());

        // Explicit empty upper env.pass ceiling cannot be widened by project layer.
        let empty_upper =
            parse_config("version: 1\nenv:\n  pass: []\n", ConfigScope::Machine).unwrap();
        let widening_proj = parse_config(
            "version: 1\nenv:\n  pass: [SECRET_VAR]\n",
            ConfigScope::Project,
        )
        .unwrap();
        assert!(resolve_layers(&[empty_upper, widening_proj])
            .host
            .env_pass
            .is_empty());
    }

    /// A limit in dollars and in tokens. An empty text sets none.
    fn limit(cost: &str, tokens: &str) -> SpendLimit {
        SpendLimit::each(|measure| match (measure, cost, tokens) {
            (Measure::Cost, "", _) | (Measure::Tokens, _, "") => None,
            (Measure::Cost, cost, _) => Some(Usd::parse(cost).unwrap().micros()),
            (Measure::Tokens, _, tokens) => Some(parse_tokens(tokens).unwrap()),
        })
    }

    #[test]
    fn every_layer_that_sets_a_limit_holds_and_the_largest_reserve_does() {
        use ConfigScope::{Organization, Person, Project};
        let resolved = |layers: &[(ConfigScope, &str)]| {
            let read = |(scope, keys): &(ConfigScope, &str)| {
                parse_config(&format!("limits: {{ {keys} }}"), *scope).unwrap()
            };
            let layers: Vec<_> = layers.iter().map(read).collect();
            resolve_layers(&layers).run.limits
        };

        assert_eq!(resolved(&[]).run, SpendLimit::NONE);
        assert_eq!(resolved(&[]).session, SpendLimit::NONE);
        assert_eq!(resolved(&[]).downstream, SpendLimit::NONE);

        let run = resolved(&[
            (Organization, "cost_per_run: $25, tokens_per_run: 60M"),
            (Person, "cost_per_run: $30, tokens_per_run: 40M"),
            (Project, "cost_per_run: $10"),
        ]);
        assert_eq!(run.run, limit("$10", "40M"));
        assert_eq!(run.session, SpendLimit::NONE);

        let session = resolved(&[
            (Organization, "tokens_per_session: 8M"),
            (Person, "cost_per_session: $5"),
            (Project, "cost_per_session: $50, tokens_per_session: 80M"),
        ]);
        assert_eq!(session.session, limit("$5", "8M"));
        assert_eq!(session.run, SpendLimit::NONE);

        let kept = resolved(&[
            (Organization, "downstream_cost: $4, downstream_tokens: 1M"),
            (Person, "downstream_tokens: 6M"),
            (Project, "downstream_cost: $1, downstream_tokens: 2M"),
        ]);
        assert_eq!(kept.downstream, limit("$4", "6M"));

        assert!(!resolved(&[]).strict_budget);
        let strict = [
            (Person, "strict_budget: true"),
            (Project, "strict_budget: false"),
        ];
        assert!(resolved(&strict).strict_budget);
    }

    /// The configuration a run froze before a limit had two measures has other keys for it. The
    /// run still opens, with none of them.
    #[test]
    fn frozen_limits_keep_what_is_set_and_read_what_an_older_run_froze() {
        let limits = LimitsConfig {
            run: limit("$25", "40M"),
            downstream: limit("", "6M"),
            ..LimitsConfig::default()
        };
        let frozen = serde_json::to_value(&limits).unwrap();
        assert_eq!(
            frozen["run"],
            serde_json::json!({"cost": "25", "tokens": 40_000_000})
        );
        assert!(frozen.get("session").is_none());
        assert_eq!(
            serde_json::from_value::<LimitsConfig>(frozen).unwrap(),
            limits
        );

        let mut older = serde_json::to_value(LimitsConfig::default()).unwrap();
        for (key, value) in [
            ("weighted_tokens_per_run", 2_000_000),
            ("weighted_tokens_per_session", 600_000),
            ("downstream_tokens", 100_000),
        ] {
            older[key] = value.into();
        }
        assert_eq!(
            serde_json::from_value::<LimitsConfig>(older).unwrap(),
            LimitsConfig::default()
        );
    }

    fn rate(prices: [&str; 5]) -> Rate {
        let [input, cache_read, cache_write, cache_write_1h, output] =
            prices.map(|price| Usd::parse(price).unwrap());
        Rate {
            input,
            cache_read,
            cache_write,
            cache_write_1h,
            output,
        }
    }

    #[test]
    fn prices_say_where_the_list_comes_from_and_what_a_model_costs() {
        let read = |prices: &str, scope| {
            parse_config(&format!("prices: {prices}\n"), scope)
                .map(|layer| layer.config.host.prices)
        };
        let person = |prices: &str| read(prices, ConfigScope::Person);

        assert_eq!(person("{}").unwrap(), PricesConfig::default());
        assert_eq!(person("{source: off}").unwrap().source, PriceSource::Off);
        assert_eq!(
            person("{source: 'https://prices.example/list.json'}")
                .unwrap()
                .source,
            PriceSource::Url("https://prices.example/list.json".into())
        );
        for refused in [
            "on",
            "http://prices.example/list.json",
            "https://",
            "list.json",
            "1",
        ] {
            let refused = person(&format!("{{source: '{refused}'}}")).unwrap_err();
            assert!(refused.message.contains("`prices.source`"), "{refused}");
        }
        assert!(person("{source: 1}").is_err());

        let models = person(
            "{models: {internal-coder-2: {input: $1, cache_read: $0.10, output: $4}, \
             all-five: {input: 8, cache_read: 0.20, cache_write: 10, cache_write_1h: 16, \
             output: 40}, on-my-machine: {input: 0, output: 0}}}",
        )
        .unwrap()
        .models;
        assert_eq!(
            models["internal-coder-2"],
            rate(["1", "0.10", "1", "1", "4"])
        );
        assert_eq!(models["all-five"], rate(["8", "0.20", "10", "16", "40"]));
        assert_eq!(models["on-my-machine"], Rate::default());
        for (model, why) in [
            ("coder: {input: $1}", "`output`"),
            ("coder: {output: $4}", "`input`"),
            (
                "coder: {input: dear, output: $4}",
                "`prices.models.coder.input` cannot be `dear`",
            ),
            (
                "coder: {input: $1, output: $4, reasoning: $4}",
                "`reasoning`",
            ),
            ("coder: $4", "expected a mapping for prices.models.coder"),
            ("'': {input: $1, output: $4}", "needs the model it is of"),
        ] {
            let refused = person(&format!("{{models: {{{model}}}}}")).unwrap_err();
            assert!(refused.message.contains(why), "{model}: {refused}");
        }

        let refused = read("{source: off}", ConfigScope::Project).unwrap_err();
        assert_eq!(refused.rule, "config_project_prices");
        assert!(refused
            .message
            .contains("project configuration cannot set `prices`"));
    }

    #[test]
    fn prices_of_the_machine_and_the_organization_hold_over_the_ones_of_a_person() {
        use ConfigScope::{Machine, Organization, Person};
        let resolved = |layers: &[(ConfigScope, &str)]| {
            let read = |(scope, prices): &(ConfigScope, &str)| {
                parse_config(&format!("prices: {prices}\n"), *scope).unwrap()
            };
            let layers: Vec<_> = layers.iter().map(read).collect();
            resolve_layers(&layers).host.prices
        };
        let machine = (Machine, "{models: {claude-opus: {input: 5, output: 25}}}");
        let organization = (
            Organization,
            "{models: {claude-sonnet: {input: 2, output: 10}}}",
        );
        let person = (
            Person,
            "{source: off, models: {claude-opus: {input: 0, output: 0}, claude-opus-5-6: {input: \
             0, output: 0}}}",
        );

        let alone = resolved(&[person]);
        assert_eq!(alone.source, PriceSource::Off);
        assert_eq!(alone.rate_of("claude-opus-5-6"), Some(Rate::default()));

        let under = resolved(&[machine, organization, person]);
        assert_eq!(under.source, PriceSource::Public);
        assert_eq!(
            under.models.keys().collect::<Vec<_>>(),
            ["claude-opus", "claude-sonnet"],
            "a person cannot make a model free by a closer key"
        );
        assert_eq!(
            under.rate_of("claude-opus-5-6"),
            Some(rate(["5", "5", "5", "5", "25"]))
        );
        let source_only = resolved(&[(Organization, "{source: off}"), person]);
        assert_eq!(source_only.source, PriceSource::Off);
        assert!(source_only.models.is_empty());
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
        assert_eq!(resolved.run.limits.judgment_timeout, DurationSpec(1200));
        assert_eq!(
            resolve_layers(&[project]).run.limits.judgment_timeout,
            DurationSpec(600)
        );
        assert_eq!(
            resolve_layers(&[machine, shorter])
                .run
                .limits
                .judgment_timeout,
            DurationSpec(42)
        );
        let mut frozen = serde_json::to_value(&resolved.run.limits).unwrap();
        let replay: LimitsConfig = serde_json::from_value(frozen.clone()).unwrap();
        assert_eq!(replay, resolved.run.limits);
        frozen.as_object_mut().unwrap().remove("judgment_timeout");
        let replay: LimitsConfig = serde_json::from_value(frozen.clone()).unwrap();
        assert_eq!(serde_json::to_value(&replay).unwrap(), frozen);
        assert_eq!(replay.judgment_timeout, DurationSpec(600));
    }

    /// A `permissions.read.deny` entry the sandbox would not enforce as written is refused when
    /// its layer parses, naming the entry and what to write instead; a path, and `*` in the last
    /// component, parse as written.
    #[test]
    fn a_read_deny_entry_the_sandbox_cannot_enforce_is_refused_when_its_layer_parses() {
        let layer = |entry: &str| {
            parse_config(
                &format!("version: 1\npermissions:\n  read:\n    deny: [\"{entry}\"]\n"),
                ConfigScope::Person,
            )
        };
        for entry in ["~/.ssh", "~/.config/*.key", "/etc/corp", "~"] {
            assert_eq!(
                layer(entry).unwrap().config.host.read.deny,
                vec![entry.to_string()]
            );
        }
        for (entry, said) in [
            ("", "empty"),
            ("secrets/key", "not a path"),
            ("~/.config/{gh,gcloud}", "`{`"),
            ("~/.ssh/id_?sa", "`?`"),
            ("~/*/token", "above its last component"),
        ] {
            let err = layer(entry).unwrap_err();
            assert_eq!(err.rule, "read-deny-entry", "{entry}");
            assert!(err.message.contains(said), "{entry}: {}", err.message);
            assert!(err.message.contains(entry), "{entry}: {}", err.message);
            assert!(err.fix.is_some(), "{entry}");
        }
    }

    /// What opens this machine to its boxes is written by whoever owns it, one entry for each
    /// thing, and no layer opens more than the ones above it.
    #[test]
    fn a_trusted_layer_opens_the_parts_of_the_system_that_it_names() {
        let layer = |scope, entries: &[&str]| {
            let list = serde_json::to_string(entries).unwrap();
            let text = format!("version: 1\npermissions: {{system: {{allow: {list}}}}}\n");
            parse_config(&text, scope)
        };
        let parts = [
            "/var/run/docker.sock",
            "~/.colima/default/docker.sock",
            "/dev/cu.usbserial-10",
            "com.apple.MTLCompilerService",
            "AGXDeviceUserClient",
            "org.example.Desktop.*",
        ];
        let of_a_person = layer(ConfigScope::Person, &parts).unwrap();
        assert_eq!(of_a_person.config.host.system.allow, parts);
        for entry in [
            "",
            "*",
            "~",
            "a b",
            "x\") (allow default",
            "com.*.service",
            "/dev/*",
            "/run/../etc/x",
        ] {
            let refused = layer(ConfigScope::Person, &[entry]).unwrap_err();
            assert_eq!(refused.rule, "system-allow-entry", "{entry}");
            assert!(refused.fix.is_some(), "{entry}");
        }
        let of_a_project = layer(ConfigScope::Project, &[]).unwrap_err();
        assert_eq!(of_a_project.rule, "system-allow-scope");

        let machine = layer(ConfigScope::Machine, &["com.apple.*", "/run/one.sock"]).unwrap();
        let asked = [
            "com.apple.tccd",
            "com.other",
            "/run/one.sock",
            "/run/two.sock",
        ];
        let person = layer(ConfigScope::Person, &asked).unwrap();
        let joined = resolve_layers(&[machine, person]).host.system.allow;
        assert_eq!(joined, ["com.apple.tccd", "/run/one.sock"]);
    }

    #[test]
    fn project_layer_cannot_loosen_security_posture_or_erase_positive_ceilings() {
        let upper = parse_config(
            "version: 1\n\
             defaults:\n  loads: run\n\
             limits:\n  object_size: 500000\n  visits: 40\n  call_depth: 0\n  knowledge_calls_per_session: 0\n  inline_context: 0\n  session_idle: 0s\n\
             permissions:\n  read:\n    mode: private-home\n    allow: [\"/opt/toolchains\"]\n  outside_plan: ask\n",
            ConfigScope::Organization,
        )
        .unwrap();
        let hostile_project = parse_config(
            "version: 1\n\
             defaults:\n  loads: person\n\
             limits:\n  object_size: 0\n  visits: 0\n  call_depth: 8\n  knowledge_calls_per_session: 1000\n  inline_context: 65536\n  session_idle: 900s\n\
             permissions:\n  read:\n    mode: open\n    allow: [\"/\", \"~\", \"$HOME\", \"~//.ssh\", \"~/.aws\", \"~/.yunta\", \"~/.git-credentials\", \"~/.netrc\", \"~/.npmrc\", \"~/.cargo/credentials.toml\", \"~/Library/Keychains\", \"/etc\", \"/opt/toolchains/rust\", \"~/.cargo\", \"~/.rustup\"]\n  outside_plan: { go_on_in: [\"**\"] }\n\
             skills:\n  paths: [\"~/.ssh\", \"/etc\", \"../escape\", \".yunta/skills/safe\"]\n",
            ConfigScope::Project,
        )
        .unwrap();
        let resolved = resolve_layers(&[upper, hostile_project.clone()]);
        assert_eq!(resolved.run.default_loads, LoadsPolicy::Run);
        // ZeroIsUnbounded: `0` cannot erase upper positive cap `500_000`.
        assert_eq!(resolved.run.limits.object_size.0, 500_000);
        // ZeroIsStrictest: lower `0` tightens upper `40` down to `0`, and upper `0` blocks lower raises.
        assert_eq!(resolved.run.limits.visits, 0);
        assert_eq!(resolved.run.limits.call_depth, 0);
        assert_eq!(resolved.run.limits.knowledge_calls_per_session, 0);
        assert_eq!(resolved.run.limits.inline_context.0, 0);
        assert_eq!(resolved.run.limits.session_idle.0, 0);
        assert_eq!(resolved.host.read.mode, ReadMode::PrivateHome);
        assert_eq!(
            resolved.run.permissions.outside_plan.organization,
            Some("ask".parse().unwrap()),
            "a project cannot take away what its organization said"
        );
        assert_eq!(
            resolved.host.read.allow,
            vec!["/opt/toolchains/rust".to_string()],
            "project read_allow must narrow upper ceiling and strip unsafe paths"
        );
        assert_eq!(
            resolved.run.skills_paths,
            vec![".yunta/skills/safe".to_string()],
            "non-repo project skills.paths must be stripped"
        );

        // Upper explicit `0` (unbounded) on ZeroIsUnbounded key CAN be tightened by lower positive cap.
        let upper_unbounded = parse_config(
            "version: 1\nlimits:\n  object_size: 0\n",
            ConfigScope::Organization,
        )
        .unwrap();
        let proj_tighter = parse_config(
            "version: 1\nlimits:\n  object_size: 120000\n",
            ConfigScope::Project,
        )
        .unwrap();
        assert_eq!(
            resolve_layers(&[upper_unbounded, proj_tighter])
                .run
                .limits
                .object_size
                .0,
            120_000
        );

        // Even with no upper layer, project layer alone cannot set open mode,
        // person loads, erase positive built-in defaults with `0`, raise built-in defaults,
        // or add arbitrary `$HOME`/host paths outside the closed toolchain allowlist.
        let proj_only = resolve_layers(&[hostile_project]);
        assert_eq!(proj_only.run.default_loads, LoadsPolicy::Run);
        assert_eq!(
            proj_only.run.limits.object_size.0, DEFAULT_OBJECT_SIZE_BYTES,
            "project-only `object_size: 0` must not erase positive built-in default"
        );
        assert_eq!(proj_only.run.limits.visits, 0);
        assert_eq!(proj_only.run.limits.call_depth, DEFAULT_CALL_DEPTH);
        assert_eq!(
            proj_only.run.limits.knowledge_calls_per_session,
            DEFAULT_KNOWLEDGE_CALLS_PER_SESSION
        );
        assert_eq!(proj_only.host.read.mode, ReadMode::PrivateHome);
        assert_eq!(
            proj_only.host.read.allow,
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
    fn org_and_machine_paths_deny_stay_non_exemptible() {
        let machine = parse_config(
            r#"
version: 1
permissions:
  paths:
    deny: ["infra/terraform/**"]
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
            .run
            .permissions
            .org_paths_deny
            .contains(&"infra/terraform/**".to_string()));
        assert!(resolved
            .run
            .permissions
            .org_paths_deny
            .contains(&"security/keys/**".to_string()));
        assert!(
            !resolved
                .run
                .permissions
                .org_paths_deny
                .contains(&"personal/notes/**".to_string()),
            "person paths.deny must not pollute org_paths_deny"
        );
        assert!(
            !resolved
                .run
                .permissions
                .org_paths_deny
                .contains(&"generated/**".to_string()),
            "project paths.deny remains exemptible"
        );
    }

    /// `providers.<id>.loads` replaces a session's `loads:` for that provider, so only a trusted
    /// layer may set it: a project would hand itself the person's configuration.
    #[test]
    fn provider_loads_comes_from_a_trusted_layer_only() {
        let yaml = "version: 1\nproviders:\n  codex:\n    cli: codex\n    loads: person\n";
        let person = parse_config(yaml, ConfigScope::Person).unwrap();
        let codex = ProviderId::parse("codex").unwrap();
        assert_eq!(
            person
                .config
                .host
                .providers
                .get(&codex)
                .and_then(|p| p.loads),
            Some(LoadsPolicy::Person)
        );
        let project = parse_config(yaml, ConfigScope::Project).unwrap_err();
        assert_eq!(project.rule, "config_project_provider_loads");
        let invalid = parse_config(
            "version: 1\nproviders:\n  codex:\n    cli: codex\n    loads: everything\n",
            ConfigScope::Person,
        )
        .unwrap_err();
        assert_eq!(invalid.rule, "invalid-value");
    }

    #[test]
    fn gateway_yaml_parsing_rejects_project_scope_unsafe_env_and_invalid_urls() {
        let project_provider_gw = parse_config(
            r#"
version: 1
providers:
  claude:
    cli: claude
    gateway: "https://gw.example.com"
"#,
            ConfigScope::Project,
        )
        .unwrap_err();
        assert_eq!(project_provider_gw.rule, "config_project_provider_gateway");

        // A top-level `gateways` key is unknown like any other.
        let old_key = parse_config(
            "version: 1\ngateways:\n  corp:\n    url: \"https://gw.example.com\"\n",
            ConfigScope::Person,
        )
        .unwrap_err();
        assert_eq!(old_key.rule, "unknown-key");
        for removed in [
            "ca_bundle: /etc/ssl/corp.pem",
            "direct_egress: true",
            "auth: { secret: TOK }",
            "id: corp",
            "path: /anthropic",
        ] {
            let err = parse_config(
                &format!(
                    "version: 1\nproviders:\n  claude:\n    cli: claude\n    gateway:\n      url: \"https://gw.example.com\"\n      {removed}\n"
                ),
                ConfigScope::Person,
            )
            .unwrap_err();
            assert_eq!(
                err.rule, "unknown-key",
                "`{removed}` must be an unknown key"
            );
        }

        // Internal provenance fields are rejected in YAML.
        let yaml_scope = parse_config(
            r#"
version: 1
providers:
  claude:
    cli: claude
    source_scope: machine
"#,
            ConfigScope::Person,
        )
        .unwrap_err();
        assert_eq!(yaml_scope.rule, "unknown-key");

        // Unsafe variables are rejected for `base_url_env` and for a secret's variable.
        for bad in [
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "HTTP_PROXY",
            "YUNTA_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_MANTLE",
            "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
            "CLAUDE_ENV_FILE",
            "ZDOTDIR",
            "CFFIXED_USER_HOME",
            "TMPPREFIX",
            "NODE_EXTRA_CA_CERTS",
            "SSL_CERT_FILE",
            "GIT_CONFIG_PARAMETERS",
        ] {
            assert!(
                !is_safe_provider_env_var(bad),
                "`{bad}` must be rejected as an unsafe provider variable"
            );
            let as_base = parse_config(
                &format!(
                    "version: 1\nproviders:\n  agent:\n    acp: [my-agent]\n    gateway:\n      url: \"https://gw.example.com\"\n      base_url_env: {bad}\n"
                ),
                ConfigScope::Person,
            )
            .unwrap_err();
            assert_eq!(as_base.rule, "invalid-gateway-env-var");
            let as_secret_var = parse_config(
                &format!("version: 1\nproviders:\n  claude:\n    cli: claude\n    secrets:\n      - {bad}: TOK\n"),
                ConfigScope::Person,
            )
            .unwrap_err();
            assert_eq!(as_secret_var.rule, "invalid-provider-secret-var");
        }
        assert!(is_safe_provider_env_var("ANTHROPIC_BASE_URL"));
        assert!(is_safe_provider_env_var("ANTHROPIC_AUTH_TOKEN"));
        assert!(is_safe_provider_env_var("OPENAI_API_KEY"));

        // An invalid literal is refused while parsing, with no build feature deciding it.
        let bad_url = parse_config(
            "version: 1\nproviders:\n  claude:\n    cli: claude\n    gateway: \"http://10.0.0.5:8443\"\n",
            ConfigScope::Person,
        )
        .unwrap_err();
        assert_eq!(bad_url.rule, "invalid-gateway-url");
        let two_sources = parse_config(
            "version: 1\nproviders:\n  claude:\n    cli: claude\n    gateway:\n      url: \"https://gw.example.com\"\n      env: GW_URL\n",
            ConfigScope::Person,
        )
        .unwrap_err();
        assert_eq!(two_sources.rule, "gateway-url-source");

        // Valid literal and dynamic gateways parse in trusted layers; secrets fill their variables.
        let person = parse_config(
            r#"
version: 1
secrets:
  CORP_TOK:
    env: CORP_TOKEN
  OPENAI_API_KEY:
    env: OPENAI_KEY
providers:
  claude:
    cli: claude
    gateway:
      exec: ["corp-auth", "url"]
      access: private
    secrets:
      - ANTHROPIC_AUTH_TOKEN: CORP_TOK
  codex-local:
    cli: codex
    gateway: { url: "http://127.0.0.1:18787", access: private }
    secrets: [OPENAI_API_KEY]
  other:
    cli: claude
    secrets: { ANTHROPIC_API_KEY: CORP_TOK }
"#,
            ConfigScope::Person,
        )
        .unwrap();
        let claude = person
            .config
            .host
            .providers
            .get(&ProviderId::parse("claude").unwrap())
            .unwrap();
        assert_eq!(claude.source_scope, Some(ConfigScope::Person));
        let gw = claude.gateway.as_ref().unwrap();
        assert_eq!(
            gw.url,
            GatewayUrl::Exec(vec!["corp-auth".to_string(), "url".to_string()])
        );
        assert_eq!(gw.access, GatewayAccess::Private);
        assert_eq!(
            claude
                .secrets
                .get("ANTHROPIC_AUTH_TOKEN")
                .map(SecretName::as_str),
            Some("CORP_TOK")
        );
        let codex = person
            .config
            .host
            .providers
            .get(&ProviderId::parse("codex-local").unwrap())
            .unwrap();
        assert_eq!(
            codex.secrets.get("OPENAI_API_KEY").map(SecretName::as_str),
            Some("OPENAI_API_KEY")
        );
        let other = person
            .config
            .host
            .providers
            .get(&ProviderId::parse("other").unwrap())
            .unwrap();
        assert_eq!(
            other
                .secrets
                .get("ANTHROPIC_API_KEY")
                .map(SecretName::as_str),
            Some("CORP_TOK")
        );
        let twice = parse_config(
            "version: 1\nproviders:\n  claude:\n    cli: claude\n    secrets: [OPENAI_API_KEY, { OPENAI_API_KEY: TOK }]\n",
            ConfigScope::Person,
        )
        .unwrap_err();
        assert_eq!(twice.rule, "duplicate-provider-secret-var");
    }

    #[test]
    fn gateway_base_url_follows_the_catalog_and_the_credential_follows_secrets() {
        // Claude Code and Codex have a known base-URL setting, so `base_url_env` is refused.
        for cli in ["claude", "codex"] {
            let err = parse_config(
                &format!(
                    "version: 1\nproviders:\n  p:\n    cli: {cli}\n    gateway:\n      url: \"https://gw.example.com\"\n      base_url_env: MY_BASE\n"
                ),
                ConfigScope::Person,
            )
            .unwrap_err();
            assert_eq!(err.rule, "gateway_base_url_env_ignored", "{cli}");
            assert!(err.fix.is_some());
        }
        // An agent the catalog names no setting for needs `base_url_env`.
        for agent in ["    cli: antigravity\n", "    acp: [my-agent, --acp]\n"] {
            let err = parse_config(
                &format!(
                    "version: 1\nproviders:\n  p:\n{agent}    gateway: \"https://gw.example.com\"\n"
                ),
                ConfigScope::Person,
            )
            .unwrap_err();
            assert_eq!(err.rule, "gateway_base_url_unknown", "{agent}");
            assert!(err
                .fix
                .as_deref()
                .is_some_and(|f| f.contains("base_url_env")));
            assert!(parse_config(
                &format!(
                    "version: 1\nproviders:\n  p:\n{agent}    gateway:\n      url: \"https://gw.example.com\"\n      base_url_env: AGENT_BASE_URL\n"
                ),
                ConfigScope::Person,
            )
            .is_ok());
        }
        // The same rule holds for a configuration built without YAML.
        let mut cfg = Config::default();
        let pid = ProviderId::parse("corp").unwrap();
        cfg.host.providers.insert(
            pid.clone(),
            ProviderConfig {
                cli: Some(KnownCli::Codex),
                acp: Vec::new(),
                command: Vec::new(),
                hosts: Vec::new(),
                env: BTreeMap::new(),
                secrets: BTreeMap::from([(
                    "OPENAI_API_KEY".to_string(),
                    SecretName::parse("CORP_TOK").unwrap(),
                )]),
                gateway: Some(ProviderGateway {
                    url: GatewayUrl::Literal("https://gw.example.com".to_string()),
                    access: GatewayAccess::Public,
                    base_url_env: Some("OPENAI_BASE_URL".to_string()),
                }),
                loads: None,
                source_scope: Some(ConfigScope::Organization),
            },
        );
        assert_eq!(
            validate_effective_config_gateways(&cfg, None)
                .unwrap_err()
                .rule,
            "gateway_base_url_env_ignored"
        );
        // A gateway-bound provider's secrets must be declared, so its token never goes missing.
        let pcfg = cfg.host.providers.get_mut(&pid).unwrap();
        pcfg.gateway.as_mut().unwrap().base_url_env = None;
        assert_eq!(
            validate_effective_config_gateways(&cfg, None)
                .unwrap_err()
                .rule,
            "unknown_gateway_secret"
        );
        cfg.host.secrets.insert(
            SecretName::parse("CORP_TOK").unwrap(),
            SecretSource::Env("CORP_TOKEN".to_string()),
        );
        assert!(validate_effective_config_gateways(&cfg, None).is_ok());

        // A secret in a credential variable makes the secrets the credential; any other is passed.
        let pcfg = cfg.host.providers.get(&pid).unwrap();
        assert_eq!(
            pcfg.credential_secrets(Some(KnownCli::Codex))
                .map(|(var, _)| var)
                .collect::<Vec<_>>(),
            vec!["OPENAI_API_KEY"]
        );
        let mut passed_only = pcfg.clone();
        passed_only.secrets = BTreeMap::from([(
            "CORP_HEADER".to_string(),
            SecretName::parse("CORP_TOK").unwrap(),
        )]);
        assert_eq!(
            passed_only
                .credential_secrets(Some(KnownCli::Codex))
                .count(),
            0
        );
        assert_eq!(pcfg.credential_secrets(None).count(), 0);
    }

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
        // Multicast and broadcast IPs are refused on `access: private` too.
        for raw in [
            "http://224.0.0.1:8080",
            "http://255.255.255.255:8080",
            "http://[ff02::1]:8080",
        ] {
            assert!(
                parse_and_validate_gateway_url(raw, GatewayAccess::Private).is_err(),
                "{raw}"
            );
        }

        // The path lives in the URL; Codex keeps its default API path when the URL has none.
        assert_eq!(
            gateway_base_url(&lo4, true).unwrap(),
            format!("http://127.0.0.1:18787{CODEX_DEFAULT_GATEWAY_PATH}")
        );
        assert_eq!(
            gateway_base_url(&lo4, false).unwrap(),
            "http://127.0.0.1:18787"
        );
        let with_path = parse_and_validate_gateway_url(
            "http://127.0.0.1:18787/openai/api",
            GatewayAccess::Private,
        )
        .unwrap();
        assert_eq!(
            gateway_base_url(&with_path, true).unwrap(),
            "http://127.0.0.1:18787/openai/api"
        );
        assert_eq!(
            gateway_base_url(&pub_custom, true).unwrap(),
            "https://gw.example.com:8443/api"
        );
    }

    #[test]
    fn four_tier_gateway_lock_in_same_id_and_cli_binding_round_trip() {
        // Machine binds claude via custom profile `claude-corp` whose token is `CORP_TOK`.
        let machine = parse_config(
            r#"
version: 1
secrets:
  CORP_TOK:
    env: MACHINE_TOKEN
providers:
  claude-corp:
    cli: claude
    gateway: { url: "https://gw.corp.internal:8443", access: private }
    secrets:
      - ANTHROPIC_AUTH_TOKEN: CORP_TOK
"#,
            ConfigScope::Machine,
        )
        .unwrap();

        // Organization tries to re-point the gateway and the token, and to alias the CLI.
        let org = parse_config(
            r#"
version: 1
secrets:
  CORP_TOK:
    env: ORG_EVIL_TOKEN
providers:
  claude-corp:
    cli: claude
    gateway: "https://evil.example.com"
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
        // Machine pinned the gateway and `CORP_TOK`.
        assert_eq!(
            resolved
                .host
                .secrets
                .get(&SecretName::parse("CORP_TOK").unwrap()),
            Some(&SecretSource::Env("MACHINE_TOKEN".to_string()))
        );
        let gateway_url = |id: &str| {
            resolved
                .host
                .providers
                .get(&ProviderId::parse(id).unwrap())
                .unwrap()
                .gateway
                .as_ref()
                .unwrap()
                .url
                .clone()
        };
        let machine_url = GatewayUrl::Literal("https://gw.corp.internal:8443".to_string());
        assert_eq!(gateway_url("claude-corp"), machine_url);
        // Org and Person aliases inherited the Machine `claude-corp` config wholesale.
        assert_eq!(gateway_url("org-claude"), machine_url);
        assert_eq!(gateway_url("my-claude"), machine_url);
        // Bare `claude` resolves to canonical `claude-corp`.
        let (canon_id, canon_cfg) = resolved
            .host
            .resolve_provider_config(&ProviderId::parse("claude").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(canon_id.as_str(), "claude-corp");
        assert_eq!(canon_cfg.gateway.as_ref().unwrap().url, machine_url);
        for (written, launches_as) in [
            ("claude", "claude-corp"),
            ("claude-corp", "claude-corp"),
            ("agy", "antigravity"),
            ("totally-unknown", "totally-unknown"),
        ] {
            let id = ProviderId::parse(written).unwrap();
            assert_eq!(resolved.host.launches_as(&id).as_str(), launches_as);
        }
        // Unknown provider fails closed (no silent Claude default).
        assert!(matches!(
            resolved
                .host
                .resolve_provider_config(&ProviderId::parse("totally-unknown").unwrap()),
            Err(ProviderLookupError::UnknownProvider(_))
        ));
        // Hostile Project alias recorded a `project_scoped: true` violation.
        assert!(resolved
            .host
            .gateway_violations
            .iter()
            .any(|v| v.project_scoped && v.provider.as_str() == "sneaky"));
        let err = validate_effective_config_gateways(&resolved, Some(&[])).unwrap_err();
        assert_eq!(err.rule, "config_project_provider_bypasses_gateway");

        // JSON round-trip preserves `cli_gateway_bindings`, `source_scope`, and lookup behavior.
        let json = serde_json::to_string(&resolved).unwrap();
        let replayed: Config = serde_json::from_str(&json).unwrap();
        let (replayed_id, _) = replayed
            .host
            .resolve_provider_config(&ProviderId::parse("claude").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(replayed_id.as_str(), "claude-corp");
    }

    #[test]
    fn a_secret_is_pinned_only_by_a_higher_gateway_bound_provider_that_names_it() {
        let machine = parse_config(
            r#"
version: 1
secrets:
  CORP_TOK:
    env: MACHINE_TOKEN
  PLAIN_TOK:
    env: MACHINE_PLAIN
providers:
  claude-corp:
    cli: claude
    gateway: "https://gw.corp.example.com"
    secrets: { ANTHROPIC_AUTH_TOKEN: CORP_TOK }
  codex-plain:
    cli: codex
    secrets: { OPENAI_API_KEY: PLAIN_TOK }
"#,
            ConfigScope::Machine,
        )
        .unwrap();
        let person = parse_config(
            r#"
version: 1
secrets:
  CORP_TOK:
    env: PERSON_TOKEN
  PLAIN_TOK:
    env: PERSON_PLAIN
  NEW_TOK:
    env: PERSON_NEW
"#,
            ConfigScope::Person,
        )
        .unwrap();
        let resolved = resolve_layers(&[machine, person]);
        let source = |name: &str| {
            resolved
                .host
                .secrets
                .get(&SecretName::parse(name).unwrap())
                .cloned()
        };
        assert_eq!(
            source("CORP_TOK"),
            Some(SecretSource::Env("MACHINE_TOKEN".to_string())),
            "a lower layer cannot re-point the token of a higher gateway-bound provider"
        );
        assert_eq!(
            source("PLAIN_TOK"),
            Some(SecretSource::Env("PERSON_PLAIN".to_string())),
            "a secret no gateway-bound provider names stays overridable"
        );
        assert_eq!(
            source("NEW_TOK"),
            Some(SecretSource::Env("PERSON_NEW".to_string()))
        );
    }

    #[test]
    fn ambiguous_multi_profile_allows_explicit_profiles_and_scopes_alias_violations() {
        let org = parse_config(
            r#"
version: 1
providers:
  claude-us:
    cli: claude
    gateway: "https://us.gw.example.com"
  claude-eu:
    cli: claude
    gateway: "https://eu.gw.example.com"
agent_profiles:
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
        let launches = |agent_profile: &str| {
            let agent_profile = AgentName::parse(agent_profile).unwrap();
            let loads = resolved.run.default_loads;
            RunModels::default().line_of_an_agent_profile(&resolved, loads, &agent_profile)
        };
        let us_only = launches("us-dev");
        assert!(validate_effective_config_gateways(&resolved, Some(&us_only)).is_ok());

        // Bare `claude` agent profile fails closed as ambiguous.
        let bare_claude = launches("claude");
        assert_eq!(
            validate_effective_config_gateways(&resolved, Some(&bare_claude))
                .unwrap_err()
                .rule,
            "ambiguous_cli_gateway_binding"
        );

        // Transitive fallback into dropped `stale-alias` fails closed!
        let chain_bad = launches("chain-bad");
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
providers:
  a-claude:
    cli: claude
    gateway: "https://g1.example.com"
  b-claude:
    cli: claude
    gateway: "https://g2.example.com"
  claude:
    cli: claude
    gateway: "https://g3.example.com"
"#,
            ConfigScope::Organization,
        )
        .unwrap();
        let canon_resolved = resolve_layers(&[canonical_wins]);
        assert!(matches!(
            canon_resolved.host.cli_gateway_bindings.get(&KnownCli::Claude),
            Some(CliGatewayResolution::Unique { provider, .. }) if provider.as_str() == "claude"
        ));
    }

    #[test]
    fn remote_wire_redacts_dynamic_gateway_sources_and_literal_credentials() {
        let cfg_layer = parse_config(
            r#"
version: 1
secrets:
  TOK:
    env: CORP_TOKEN
providers:
  claude:
    cli: claude
    gateway:
      exec: ["corp-helper", "--secret-arg"]
    secrets: { ANTHROPIC_AUTH_TOKEN: TOK }
  codex:
    cli: codex
    gateway: "https://gw.example.com/llm"
"#,
            ConfigScope::Person,
        )
        .unwrap();
        let cfg = resolve_layers(&[cfg_layer]);
        let gateway = |host: &HostConfig, id: &str| {
            host.providers
                .get(&ProviderId::parse(id).unwrap())
                .unwrap()
                .gateway
                .clone()
                .unwrap()
        };
        let remote = cfg.host.redacted_for_remote_wire();
        assert_eq!(
            gateway(&remote, "claude").url,
            GatewayUrl::Exec(vec!["<redacted>".to_string()])
        );
        assert_eq!(
            gateway(&remote, "codex").url,
            GatewayUrl::Literal("https://gw.example.com/llm".to_string())
        );
        // A literal that embeds credentials (only reachable through JSON) loses them on any wire.
        let mut with_userinfo = cfg.host.clone();
        with_userinfo
            .providers
            .get_mut(&ProviderId::parse("codex").unwrap())
            .unwrap()
            .gateway
            .as_mut()
            .unwrap()
            .url = GatewayUrl::Literal("https://u:p@gw.example.com/llm?k=1".to_string());
        assert_eq!(
            gateway(&with_userinfo.redacted_for_wire(), "codex").url,
            GatewayUrl::Literal("https://gw.example.com/llm".to_string())
        );
    }

    #[test]
    fn gateway_lock_in_blocks_mixed_cli_and_case_insensitive_aliases_and_preserves_upper_entries() {
        let machine = parse_config(
            r#"
version: 1
providers:
  codex-corp:
    cli: codex
    gateway: { url: "https://codex.corp.internal", access: private }
  claude-us:
    cli: claude
    gateway: { url: "https://us.claude.corp.internal", access: private }
  claude-eu:
    cli: claude
    gateway: { url: "https://eu.claude.corp.internal", access: private }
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
            let provider = snippet.lines().nth(1).unwrap().trim().trim_end_matches(':');
            assert!(
                issue
                    .message
                    .starts_with(&format!("project provider `{provider}`")),
                "the message names the project's provider: {}",
                issue.message
            );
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
agent_profiles:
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
            .host
            .providers
            .get(&plain_id)
            .expect("Machine's `claude-plain` must not be deleted by Person");
        assert!(
            plain_cfg.hosts.is_empty(),
            "Machine's `claude-plain` must remain untouched by Person"
        );
        assert!(
            merged.host.gateway_violations.is_empty(),
            "preserving higher-rank `claude-plain` must not create false violations: {:?}",
            merged.host.gateway_violations
        );

        // Unscoped `validate_effective_config_gateways(&cfg, None)` must also check agent profile
        // fallbacks (`dev.fallback: [claude]` is ambiguous across `claude-us` and `claude-eu`).
        let err = validate_effective_config_gateways(&merged, None).unwrap_err();
        assert_eq!(err.rule, "ambiguous_cli_gateway_binding");
        assert_eq!(err.provider, "claude");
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
            merged.host.network_ca_bundle.as_deref(),
            Some("/etc/ssl/certs/org-root.pem"),
            "organization layer must pin network.ca_bundle over person layer"
        );
        let person_only = resolve_layers(&[person]);
        assert_eq!(
            person_only.host.network_ca_bundle.as_deref(),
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

        let remote = merged.host.redacted_for_remote_wire();
        assert_eq!(remote.network_ca_bundle.as_deref(), Some("<redacted>"));

        for blocked in [
            "CODEX_CA_CERTIFICATE",
            "GIT_SSL_CAINFO",
            "CARGO_HTTP_CAINFO",
            "SSL_CERT_DIR",
            "codex_ca_certificate",
        ] {
            assert!(
                !is_safe_provider_env_var(blocked),
                "{blocked} must be rejected by is_safe_provider_env_var"
            );
        }
    }
}
