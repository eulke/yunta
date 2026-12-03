//! The sections of a config layer that are plain data: `runners`,
//! `providers`, `mcp_servers`, `forge`, `storage`, `project`, `paths`,
//! `defaults`, `limits`, `pricing`, `baseline`, `coverage` and `skills`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::ids::{
    AgentName, CommandName, ExecutorName, GitHubRepo, ModelName, ProviderId, RunnerName, SkillName,
};
use crate::workflow::{Effort, OnInterrupt};

/// One candidate of a runner in `runners:`: the provider, and optionally the
/// model it asks that provider's CLI for, an agent and an effort.
///
/// Three words, three things. A provider is the integration with one agent
/// CLI (`claude-code`, `codex`, `mock`, or a custom provider entry); a runner
/// is the binding a node asks for by name — the role a workflow needs,
/// `runner: planner`, which the project's config fills with the CLIs it has;
/// an agent is a set of instructions the run owns, added to the CLI's own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunnerCandidate {
    pub provider: ProviderId,
    /// The model its sessions are opened on; absent leaves it to the CLI,
    /// which runs its own default. Not the model a session reported, which
    /// the log keeps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelName>,
    /// The agent this candidate's sessions work under; a node's own
    /// `agent:` wins over it, so the candidates of one runner may each
    /// pair their provider with an agent of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentName>,
    /// How long the model reasons, unless the node says otherwise; absent
    /// leaves it to the CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
}

/// One rule of `format:`: the files a project command formats the moment a
/// session writes one of them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FormatRule {
    /// The files it formats, as scope globs.
    pub paths: Vec<crate::ScopeGlob>,
    /// The project command that formats them, handed every path as an
    /// argument.
    pub run: CommandName,
}

/// One server in `mcp_servers:` — a streamable-HTTP endpoint plus the
/// *name* of an env var carrying the bearer token, never the token
/// itself (secrets are
/// env var names in config, values only ever come from the process
/// environment at resolve time).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_env: Option<String>,
}

/// `forge:` — the team's forge, so `check` can tell a
/// `kind: gate` with `external:` apart from one with nowhere to
/// actually publish. GitHub only in v1, same "closed enum over an open
/// abstraction" stance `ForgeKind` takes on the workflow side — a
/// second forge is a new field here, not a schema break. `token_env`
/// names an env var, never carries the token itself (same
/// convention as `McpServerConfig::auth_env`); its absence at *runtime*
/// (not at `check` time — see [`GitHubForgeConfig`]) is exactly what
/// makes a machine with no credentials at all work:
/// degrade to console, don't refuse to exist.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ForgeConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github: Option<GitHubForgeConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitHubForgeConfig {
    pub repo: GitHubRepo,
    /// The environment variable holding the token; its value never
    /// enters the config.
    pub token_env: String,
    /// The git remote a run pushes its branch to for a pull request;
    /// `origin` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
}

impl GitHubForgeConfig {
    /// The git remote a run pushes to.
    pub fn remote(&self) -> &str {
        self.remote.as_deref().unwrap_or("origin")
    }
}

/// Wire protocol spoken with a configured provider: `acp` (Agent Client
/// Protocol over JSON-RPC stdio), `codex_app_server` (Codex CLI),
/// `claude_control` (Claude Code CLI), or `mock` (scripted fixture driver).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProtocol {
    Acp,
    CodexAppServer,
    ClaudeControl,
    Mock,
}

/// Configuration for a provider under `providers.<id>`: protocol selection,
/// optional executable path override, CLI arguments, extra environment
/// variables, checkout paths protected as agent configuration, and
/// provider-specific `settings`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// Wire protocol spoken with this provider. Optional on built-in overrides
    /// (e.g. setting `providers.claude-code.command` without repeating the
    /// protocol).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<ProviderProtocol>,
    /// Executable path or command name override (`~` expands against `$HOME`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<PathBuf>,
    /// Extra CLI arguments passed to the provider executable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Extra environment variables passed to the provider process.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Checkout-relative globs protected as agent configuration across runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected_paths: Vec<crate::ScopeGlob>,
    /// Provider-specific settings with no portable expression; validated by
    /// the driver in `probe()` and session open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<serde_json::Map<String, serde_json::Value>>,
}

/// `storage:` — SQLite is the only storage engine.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_days: Option<u32>,
    /// What the project's checkouts may keep of the disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<super::PoolConfig>,
}

/// `project:` — backs the `{{project.*}}` template namespace, the
/// reference config's own three fields. `base_branch` is also the branch
/// a `pull_request` node opens its pull request into.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_prefix: Option<String>,
}

/// `paths:` — where a run's state lives: its run directory and its
/// worktree.
///
/// What a team shares is versioned in its repository, under `.yunta/`:
/// config, workflows, skills, agents, knowledge and packs. A run's state
/// belongs to whoever runs it: by default under the user state root
/// (`~/.yunta`, or `$YUNTA_HOME`), outside every repository, where an
/// agent's git commands in its checkout never reach it. `YUNTA_HOME` is an
/// environment override applied when resolving the merged config, not a
/// field of it, and a run freezes the roots it resolved
/// ([`crate::FrozenPaths`]), so a later change to either never loses it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PathsConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktrees: Option<PathBuf>,
}

/// Whether a unit of work gets a working tree of its own, or works in
/// the one it was handed.
///
/// `worktree` (the default) gives it a checkout of its own, so runs work
/// beside each other and beside the person; `none` works directly in the
/// checkout it was given — legitimate for watching an agent edit live, for
/// CI already inside an ephemeral container, or for a tree too costly to
/// set up twice. A first-level run under `none` starts only from a clean
/// checkout, since the diff its scope is audited by could not tell the
/// agent's change from the person's, and holds that checkout's lock, so
/// no second run works there at once; its manifest records the isolation
/// it ran with.
///
/// One word for every level, run and `kind: workflow` node alike:
/// `none` is true wherever it is written, while a word naming a parent
/// would not be — a first-level run has no parent unit, it has a
/// person's checkout. `container` is not a value at all; it is not
/// designed. (A node that wants a tree of its own declares `scope:`,
/// which is what asks for one.)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Isolation {
    #[default]
    Worktree,
    None,
}

impl Isolation {
    /// The word this repository retired, and what it is now called.
    ///
    /// Read by whoever tolerates it — a manifest frozen while that word
    /// was current — so the retirement is stated once and the two halves
    /// of it cannot disagree.
    pub const RETIRED: (&'static str, &'static str) = ("inherit", "none");
}

impl<'de> Deserialize<'de> for Isolation {
    /// Author input is held to the one vocabulary, and a document that
    /// uses the retired word is told what replaced it rather than what
    /// the alternatives are: `inherit` said "the tree of whoever made
    /// me", which is what `none` says at every level.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let word = String::deserialize(deserializer)?;
        let (retired, replacement) = Isolation::RETIRED;
        match word.as_str() {
            "worktree" => Ok(Isolation::Worktree),
            "none" => Ok(Isolation::None),
            other if other == retired => Err(serde::de::Error::custom(format!(
                "`{retired}` is no longer an isolation: write `{replacement}`, which says \
                 the same thing at every level"
            ))),
            other => Err(serde::de::Error::custom(format!(
                "unknown isolation `{other}`: expected `worktree` or `none`"
            ))),
        }
    }
}

/// Whether this isolation is the one a document that says nothing gets,
/// so the default is never written down.
pub fn is_default_isolation(isolation: &Isolation) -> bool {
    *isolation == Isolation::default()
}

/// `defaults:` — what a run and its nodes fall back to. Each field
/// has its consumer: `isolation`, `max_parallel_nodes`,
/// `on_interrupt`, `runner` (a node that declares none),
/// `timeout_minutes` (`Budget.timeout`), `on_failure` (what a failed
/// node does to the run).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DefaultsConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<Isolation>,
    /// The runner a node without `runner:` resolves through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<RunnerName>,
    /// Per-session budget of time the host is awake (`Budget.timeout`),
    /// in minutes, the scale of a whole session. A suspended host spends
    /// none of it, and the run's log
    /// records the suspension.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_minutes: Option<u64>,
    /// What a failed node without its own `on_failure:` reroute does
    /// to the run. Absent is `pause`, the schema's own default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_failure: Option<DefaultOnFailure>,
    /// How many DAG nodes with no dependency on each other the scheduler
    /// may run at once. Absent means the schema's own default of
    /// `1`, not "unbounded" — the same rationale applies to
    /// `concurrency` in loops: nobody
    /// should discover parallel token spend by reading the bill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_parallel_nodes: Option<u32>,
    /// Fallback `on_interrupt` a node without its own
    /// override resolves to. Same default (`restart_node`) as the
    /// schema's own, so absent here changes nothing either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_interrupt: Option<OnInterrupt>,
}

/// `defaults.on_failure` values: `pause` freezes the
/// run resumable, `abort` closes it failed at once, and `continue` skips
/// the failed node's dependents and closes failed once the rest of the
/// graph has run — `abort` for CI, `continue` for a run that explores.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DefaultOnFailure {
    Pause,
    Abort,
    Continue,
}

/// One `pricing:` entry (reference shape): a struct rather than a
/// bare number so a later per-direction price is a field addition, not
/// a schema break.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PricingEntry {
    pub cost_per_1k_tokens: f64,
}

/// `limits:` — declared budgets and guards. Every field is
/// optional: an absent limit means "no cap", never a hidden default —
/// except where a limit has a default of its own
/// ([`ConfigLayer::resolved_max_loop_iterations`](super::ConfigLayer::resolved_max_loop_iterations),
/// [`ConfigLayer::resolved_inline_context_bytes`](super::ConfigLayer::resolved_inline_context_bytes)),
/// which lives in its `resolved_*` method and nowhere else. Budgets are
/// advisory ceilings the engine enforces by escalation/diagnostic, never OS
/// enforcement.
///
/// A limit is an integer: `2000000`, or `2_000_000` with its digits
/// grouped, which reads as the same number — never as a string that
/// leaves a run without its limit.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LimitsConfig {
    /// Run-wide token budget: exceeded → escalation
    /// (`continue`/`abort`), or `run_paused { reason: budget }` with no
    /// surface to ask.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens_per_run: Option<u64>,
    /// Ceiling on loop-node iterations — the only net under a tasks document
    /// whose state oscillates forever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_loop_iterations: Option<u32>,
    /// Best-effort cap on simultaneously non-terminal runs, checked at
    /// run creation — a soft budget, not a safety limit (two concurrent
    /// `yunta run` invocations can both pass the check).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_runs: Option<u32>,
    /// Ceiling on workflow-invoking-workflow nesting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_workflow_depth: Option<u32>,
    /// How many files a `rules`-mode scope expansion may touch before it
    /// is denied as no longer "a small, adjacent set" — absent means the
    /// reference default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_expansion_files: Option<usize>,
    /// Guard against runaway artifacts at close: an artifact over
    /// this size fails the node with a diagnostic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_artifact_bytes: Option<u64>,
    /// Context sources at or under this size are inlined into the
    /// prompt; larger ones are referenced by path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_context_bytes: Option<u64>,
}

/// `terminal:` — how a live view speaks to the terminal it runs on.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TerminalConfig {
    /// Rings the terminal's bell when a run asks its person something. Off
    /// unless set: the window's title says so either way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bell: Option<bool>,
}

/// `baseline:` — backs the `baseline_compare` check kind; the suite the engine
/// runs and re-runs to catch regressions ("no regressions" as a comparison
/// of data, never an agent's claim).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BaselineConfig {
    pub suite: String,
    /// Project commands measured beside the suite, on the same tree: each
    /// that passes there holds every task of a loop as a guard, as the
    /// suite does — the project's lint, for one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held: Vec<CommandName>,
}

/// `coverage:` — backs the `coverage_gate` check kind; `cmd`'s stdout must
/// contain a bare percentage (`NN[.NN]%`); the last match found is taken
/// as the measured coverage. Not specified any more precisely than
/// "measured and compared by the engine" — a permissive,
/// documented convention rather than inventing a stricter parsing
/// contract with no source to check it against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CoverageConfig {
    pub cmd: String,
    pub threshold: f64,
}

/// `skills:` — the executors a `kind: executor` node runs, by the name its
/// `executor:` gives; where the skills a node names are found; and the
/// skills every session mounts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SkillsConfig {
    #[serde(default)]
    pub executors: Vec<ExecutorRegistration>,
    /// Directories skill names resolve against, in order — the repo's
    /// first. Absent means the convention default, `.yunta/skills`
    /// (where `yunta init` installs the mechanism skill).
    #[serde(default)]
    pub paths: Vec<PathBuf>,
    /// Skill names mounted on every session, before any node's own
    /// list.
    #[serde(default)]
    pub always: Vec<SkillName>,
}

/// One `skills.executors:` entry — `name` is what a `kind: executor`
/// node's own `executor:` field references.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExecutorRegistration {
    pub name: ExecutorName,
    pub kind: ExecutorKind,
    pub path: PathBuf,
}

/// What an executor is: a `binary`, written in any language, that speaks
/// JSON over its stdin and stdout. An enum with one variant rather than a
/// bare string, so a second kind lands with every match on it checked and
/// nothing else is silently accepted. Not WASM: it would sandbox an
/// executor at the price of a toolchain and of the languages one can be
/// written in, while whether a pack's executors run at all is already
/// `permissions.packs.executors`'s to decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExecutorKind {
    Binary,
}

/// `packs:` — machine-governed pack distribution settings, including URL
/// prefix mirrors read exclusively from org and user config layers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PacksConfig {
    /// Canonical source prefix to mirror target URL or local path.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mirrors: BTreeMap<String, String>,
}
