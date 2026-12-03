//! Layered config: one file per layer — the repository's
//! `.yunta/config.yaml`, the user's under the state root, the
//! organization's — each parsed into a [`ConfigLayer`], whose fields are
//! the config keys, and merged into one value of the same type. Every key
//! has its consumer or a refusal in `check`; none is accepted and silently
//! ignored.
//!
//! Merge semantics: maps merge key by key, the more specific layer
//! winning per key; lists (a runner's candidates, the `format:` rules) are
//! replaced whole rather than concatenated, except `secrets:`, to which
//! every layer adds names. Precedence is repo > user > org — with one
//! deliberate exception: `permissions` inverts it, the org
//! layer is a ceiling and lower layers only narrow (see
//! [`PermissionsConfig`] and [`permission_layer_conflicts`]).
//!
//! Adding a key: its field, with a `///` saying what it holds, on
//! [`ConfigLayer`] or on the section type that holds it (`sections.rs`);
//! its merge in `merge.rs`, which spells out every field it merges one by
//! one, so such a key does not compile until its merge is chosen; its
//! consumer, with the default it falls back to in a `resolved_*` method
//! here — the one place that default lives — and a [`ConfigKey`] when a
//! node cannot run without it; a value in
//! `crates/core/tests/fixtures/reference-config.yaml`, which the user
//! reference shows byte for byte: the CLI's `doc_claims` test fails until
//! the reference's copy matches the file and every key path of the schema
//! has a value there. Then `cargo xtask schema`, and
//! `crates/core/schemas/config.json` changes with the key.

mod env;
mod keys;
mod merge;
mod permissions;
mod pool;
mod sections;

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::ids::{CommandName, McpServerName, ProviderId, RunnerName, SharedDirVar};
use crate::workflow::{Node, OnInterrupt};
use env::expand_path;
use merge::merge;

pub use env::{
    user_knowledge_dir, user_state_root, Env, HomeExpansionError, ProcessSecrets, Redactor,
    SecretSource, ShortSecret, MIN_SECRET_CHARS, REDACTED,
};
pub use keys::ConfigKey;
pub use permissions::{
    network_asked, permission_layer_conflicts, CommandPermissions, NetworkPermissions,
    PackExecutorPolicy, PackPermissions, PermissionsConfig, PublisherPermissions,
};
pub use pool::{DiskShare, PoolConfig};
pub use sections::{
    is_default_isolation, BaselineConfig, CoverageConfig, DefaultOnFailure, DefaultsConfig,
    ExecutorKind, ExecutorRegistration, ForgeConfig, FormatRule, GitHubForgeConfig, Isolation,
    LimitsConfig, McpServerConfig, PacksConfig, PathsConfig, PricingEntry, ProjectConfig,
    ProviderConfig, ProviderProtocol, RunnerCandidate, SkillsConfig, StorageConfig, TerminalConfig,
};

/// One config layer as parsed from a single file (project/user/org), and
/// also the type of the merged result — merging never needs to invent
/// fields, only combine what layers actually set.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigLayer {
    /// `version: 1` (reference config) — the layer file's own format
    /// version. The loader refuses any value this binary doesn't speak.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runners: Option<BTreeMap<RunnerName, Vec<RunnerCandidate>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub providers: Option<BTreeMap<ProviderId, ProviderConfig>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<BTreeMap<McpServerName, McpServerConfig>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ProjectConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<StorageConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<PathsConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defaults: Option<DefaultsConfig>,
    /// `commands:` — `{name: command}`, what this project runs for each
    /// capability a workflow names (`run: { command: lint }`). The name
    /// is the workflow's, the text the project's: a pack asks for "the
    /// lint" and the project says which tool that is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commands: Option<BTreeMap<CommandName, String>>,
    /// `format:` — which project command formats which files, run on what
    /// a session writes the moment it writes it. The first rule whose
    /// paths match a file formats it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<Vec<FormatRule>>,
    /// `shared_dirs:` — `{VARIABLE: directory}`, directories every
    /// command and every session of a run shares: each is exported under
    /// its variable and stays writable inside every session that may
    /// write, so a build cache outlives the checkout each task works in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_dirs: Option<BTreeMap<SharedDirVar, PathBuf>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<BaselineConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<CoverageConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<SkillsConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<PermissionsConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<LimitsConfig>,
    /// `terminal:` — how a live view speaks to the terminal it runs on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<TerminalConfig>,
    /// `pricing:` — `{model: cost_per_1k_tokens}`, an
    /// optional currency conversion `yunta stats` and the receipt add
    /// *alongside* their token figures, never in place of them. Absent
    /// means everything stays in tokens — the engine has no opinion of
    /// its own on what a token costs, and never invents one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<BTreeMap<String, PricingEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge: Option<ForgeConfig>,
    /// `packs:` — pack distribution settings such as URL prefix mirrors.
    /// Mirror entries are read exclusively from machine layers (`org` and `user`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packs: Option<PacksConfig>,
    /// `secrets:` — env var *names* a session may receive; values
    /// only ever come from the process environment at spawn time, and
    /// nothing undeclared reaches a session's env at all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
}

impl ConfigLayer {
    /// A config layer as its file's `text` holds it.
    ///
    /// Every crate that reads a layer reads it through here: the generic
    /// reader is built in each crate that names it, so one concrete reader
    /// keeps one copy of what reads a layer in the binary.
    pub fn read(text: &str) -> Result<ConfigLayer, crate::yaml::YamlError> {
        crate::yaml::parse(text)
    }

    /// Every `format:` rule, in the order a file is matched against them.
    pub fn format_rules(&self) -> &[FormatRule] {
        self.format.as_deref().unwrap_or_default()
    }

    /// The paths no run may write, as `permissions.paths.deny` declares
    /// them across every layer.
    pub fn denied_paths(&self) -> &[crate::ScopeGlob] {
        self.permissions
            .as_ref()
            .and_then(|permissions| permissions.paths.as_ref())
            .map_or(&[], |paths| paths.deny.as_slice())
    }

    /// The network permissions this layer declares: the project's default
    /// and its own `permissions.network`, as `network_asked` reads them.
    pub fn network_permissions(&self) -> Option<NetworkPermissions> {
        self.permissions
            .as_ref()
            .and_then(|permissions| permissions.network)
    }

    /// Every secret name this layer declares, each once, at its first place:
    /// `secrets:` in order, then each MCP server's `auth_env`, then the forge's
    /// GitHub `token_env`.
    pub fn secret_names(&self) -> Vec<String> {
        let declared = self
            .secrets
            .iter()
            .cloned()
            .chain(
                self.mcp_servers
                    .iter()
                    .flatten()
                    .filter_map(|(_, server)| server.auth_env.clone()),
            )
            .chain(
                self.forge
                    .as_ref()
                    .and_then(|forge| forge.github.as_ref())
                    .map(|github| github.token_env.clone()),
            );
        let mut names: Vec<String> = Vec::new();
        for name in declared {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }

    /// Every shared directory, and the variable it is exported under.
    pub fn shared_dirs(&self) -> impl Iterator<Item = (&SharedDirVar, &std::path::Path)> {
        self.shared_dirs
            .iter()
            .flatten()
            .map(|(var, dir)| (var, dir.as_path()))
    }

    /// The text of the project's command `name`, if it declares one.
    pub fn command(&self, name: &CommandName) -> Option<&str> {
        self.commands.as_ref()?.get(name).map(String::as_str)
    }

    /// Checkout-relative globs declared under `providers.*.protected_paths`,
    /// deduplicated in key order.
    pub fn provider_protected_paths(&self) -> Vec<crate::ScopeGlob> {
        let mut paths = Vec::new();
        for config in self.providers.iter().flatten().map(|(_, config)| config) {
            for glob in &config.protected_paths {
                if !paths.contains(glob) {
                    paths.push(glob.clone());
                }
            }
        }
        paths
    }

    /// Expands a leading `~` in every path this layer declares —
    /// `providers.<id>.command`, `storage.path`, `paths.runs`,
    /// `paths.worktrees`, `skills.paths[]`, `shared_dirs.<VAR>` — against
    /// `home`, so no consumer ever sees a literal `~`. `home: None` makes
    /// any such path an error naming the field, and a shared directory
    /// left relative is one too.
    pub fn expand_home(
        &mut self,
        home: Option<&std::path::Path>,
    ) -> Result<(), HomeExpansionError> {
        if let Some(providers) = &mut self.providers {
            for (id, settings) in providers.iter_mut() {
                if let Some(command) = &mut settings.command {
                    expand_path(command, home, &format!("providers.{id}.command"))?;
                }
            }
        }
        if let Some(path) = self
            .storage
            .as_mut()
            .and_then(|storage| storage.path.as_mut())
        {
            expand_path(path, home, "storage.path")?;
        }
        for (var, dir) in self.shared_dirs.iter_mut().flatten() {
            let field = format!("shared_dirs.{var}");
            expand_path(dir, home, &field)?;
            if dir.is_relative() {
                return Err(HomeExpansionError::Relative {
                    field,
                    path: dir.display().to_string(),
                });
            }
        }
        if let Some(paths) = &mut self.paths {
            if let Some(runs) = &mut paths.runs {
                expand_path(runs, home, "paths.runs")?;
            }
            if let Some(worktrees) = &mut paths.worktrees {
                expand_path(worktrees, home, "paths.worktrees")?;
            }
        }
        if let Some(skills) = &mut self.skills {
            for (index, path) in skills.paths.iter_mut().enumerate() {
                expand_path(path, home, &format!("skills.paths[{index}]"))?;
            }
        }
        if let Some(packs) = &mut self.packs {
            expand_pack_mirrors(packs, home)?;
        }
        Ok(())
    }

    /// Merges layers in increasing order of precedence — pass
    /// `[org, user, repo]` so the last one's keys win (the default
    /// precedence; `permissions` inverts this).
    pub fn merge_layers(layers: impl IntoIterator<Item = ConfigLayer>) -> ConfigLayer {
        layers.into_iter().fold(ConfigLayer::default(), merge)
    }

    /// The runner a node that takes a session resolves: its own `runner:`,
    /// else `defaults.runner`. The one place that fallback lives, so the
    /// freeze, `check`, the startup refusal and the node's own resolution
    /// name the same runner.
    pub fn runner_role<'a>(&'a self, node: &'a Node) -> Option<&'a RunnerName> {
        node.runner
            .as_ref()
            .or_else(|| self.defaults.as_ref()?.runner.as_ref())
    }

    /// `defaults.isolation`, with the schema's own default (`worktree`)
    /// applied — the one place that default lives, so nothing downstream
    /// re-invents "absent means what?".
    pub fn resolved_isolation(&self) -> Isolation {
        self.defaults
            .as_ref()
            .and_then(|defaults| defaults.isolation)
            .unwrap_or_default()
    }

    /// `defaults.max_parallel_nodes`, with the schema's own default (`1`,
    /// sequential — same place the default lives, same reasoning as
    /// `resolved_isolation`).
    pub fn resolved_max_parallel_nodes(&self) -> u32 {
        self.defaults
            .as_ref()
            .and_then(|defaults| defaults.max_parallel_nodes)
            .unwrap_or(1)
    }

    /// `defaults.on_interrupt`, with the schema's own default
    /// (`restart_node`) applied — a node's own `on_interrupt` still wins
    /// over this when it declares one.
    pub fn resolved_on_interrupt(&self) -> OnInterrupt {
        self.defaults
            .as_ref()
            .and_then(|defaults| defaults.on_interrupt)
            .unwrap_or_default()
    }

    /// `defaults.on_failure`, with the schema's own default (`pause`)
    /// applied — what a failed node with no `on_failure:` reroute of its
    /// own does to the run: `pause` freezes it resumable, `abort` closes
    /// it failed at once, `continue` skips the failed node's dependents
    /// and closes failed once the rest of the graph has run.
    pub fn resolved_on_failure(&self) -> DefaultOnFailure {
        self.defaults
            .as_ref()
            .and_then(|defaults| defaults.on_failure)
            .unwrap_or(DefaultOnFailure::Pause)
    }

    /// `defaults.timeout_minutes` as a session `Budget.timeout` — no
    /// hidden default: absent means the session runs without a time bound,
    /// and a run-tool call's window for such a session is one hour.
    pub fn resolved_session_timeout(&self) -> Option<std::time::Duration> {
        self.defaults
            .as_ref()
            .and_then(|defaults| defaults.timeout_minutes)
            .map(|minutes| std::time::Duration::from_secs(minutes * 60))
    }

    /// `limits.max_workflow_depth`, with the reference default (`4`)
    /// applied — how many `kind: workflow` nesting levels below the
    /// root run are allowed (a configurable maximum depth, checked
    /// statically at graph-build time and again at runtime when a
    /// child run is created).
    pub fn resolved_max_workflow_depth(&self) -> u32 {
        self.limits
            .as_ref()
            .and_then(|limits| limits.max_workflow_depth)
            .unwrap_or(4)
    }

    /// `limits.max_loop_iterations`, with the reference default (`12`)
    /// applied — the only net under a tasks document whose state oscillates
    /// forever, so "absent" means the reference cap, never "unbounded".
    pub fn resolved_max_loop_iterations(&self) -> u32 {
        self.limits
            .as_ref()
            .and_then(|limits| limits.max_loop_iterations)
            .unwrap_or(12)
    }

    /// `limits.max_expansion_files`, with the reference default (`5`)
    /// applied — the ceiling above which a `rules`-mode scope expansion
    /// is no longer "a small, adjacent set" and is denied. Same "the
    /// default lives here" convention as [`ConfigLayer::resolved_isolation`].
    pub fn resolved_max_expansion_files(&self) -> usize {
        self.limits
            .as_ref()
            .and_then(|limits| limits.max_expansion_files)
            .unwrap_or(5)
    }

    /// `limits.inline_context_bytes`, with the reference default
    /// (`32000`) applied — same "the default lives here" convention as
    /// [`ConfigLayer::resolved_isolation`].
    pub fn resolved_inline_context_bytes(&self) -> u64 {
        self.limits
            .as_ref()
            .and_then(|limits| limits.inline_context_bytes)
            .unwrap_or(32_000)
    }

    /// `terminal.bell`: whether a run that asks its person something rings. Off
    /// unless set.
    pub fn terminal_bell(&self) -> bool {
        self.terminal
            .as_ref()
            .and_then(|terminal| terminal.bell)
            .unwrap_or(false)
    }
}

fn expand_pack_mirrors(
    packs: &mut PacksConfig,
    home: Option<&std::path::Path>,
) -> Result<(), HomeExpansionError> {
    for (prefix, target) in packs.mirrors.iter_mut() {
        if target.starts_with('~') {
            let field = format!("packs.mirrors.{prefix}");
            let had_trailing_slash = target.ends_with('/');
            let mut path = PathBuf::from(target.as_str());
            expand_path(&mut path, home, &field)?;
            let mut expanded = path.into_os_string().into_string().map_err(|os| {
                HomeExpansionError::OtherUser {
                    field,
                    path: os.to_string_lossy().into_owned(),
                }
            })?;
            if had_trailing_slash && !expanded.ends_with('/') {
                expanded.push('/');
            }
            *target = expanded;
        }
    }
    Ok(())
}
