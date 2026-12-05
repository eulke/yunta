//! The real `codex` adapter: spawns `codex exec --json` headless,
//! streams its JSONL into `AgentEvent`s (`parse.rs`), and maps yunta's
//! portable request fields onto the CLI's own flags (`plan`).
//!
//! What the run configures reaches the CLI as `-c` overrides of this
//! invocation alone (`config.rs`), never written to the person's own
//! `config.toml`. A confined session's commands run under a permission profile
//! of its own (`profile.rs`); the lowest Codex measured to honor its keys is
//! 0.157.0, so `probe()` reports an older CLI, or one whose version does not
//! read, as unhealthy. An agent's instructions join the CLI's own as
//! `developer_instructions`, and the run's tools are an HTTP server whose
//! bearer the CLI reads from its environment. Automated tests use a scripted
//! CLI; a live Codex probe is run separately when the binary and credentials
//! are available.
//!
//! **`resume_session` is a fixed `true`, not computed from `probe()`.**
//! `CodexAdapter::new` is synchronous and `capabilities()` is fixed at
//! construction, with no I/O needed to report it, so it has no access to an
//! async probe result. `claude_code` does not attempt this either.
//! `codex exec resume` is a documented, stable subcommand at the CLI version
//! this was written against, so declaring the capability unconditionally is
//! accurate at that version; version-gating it for real would need an async
//! constructor threaded through `real_adapters()`, a bigger change than this
//! one adapter justifies on its own.

mod config;
mod parse;
mod profile;
mod session;
pub(crate) mod settings;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use yunta_core::fence::Coverage;
use yunta_core::port::session::SessionEnv;
use yunta_core::port::{
    AgentEvent, AgentSession, PolicyBroker, ProbeReport, ProviderRuntime, RunToolsEndpoint,
    SessionOpenRequest,
};
use yunta_core::process::subprocess::{self, LineParser};
use yunta_core::process::SearchPath;
use yunta_core::{
    AdapterError, Capabilities, EditSandbox, FenceLevel, ProviderConfig, ProviderId,
    ProviderProtocol, Result, SessionId, TieredCapabilities, ToolNaming,
};

use crate::action::Checkout;
use crate::driver::ProtocolDriver;
use crate::mount::MountPlan;
use crate::session::Plan;
use config::ConfigOverride;
use session::CodexSession;

/// The id config names this provider by default.
pub static ID: ProviderId = ProviderId::from_static("codex");

/// Where the CLI discovers a project's skills, relative to the session's
/// working directory.
const SKILLS_MOUNT: &str = ".agents/skills";

/// The variable the CLI reads the per-run bearer token from. Naming the
/// variable in the config, rather than inlining the token, is what keeps
/// the credential out of `argv` — which `ps` shows to any local process.
const TOKEN_VAR: &str = "YUNTA_RUN_TOOLS_TOKEN";

pub struct CodexAdapter {
    id: ProviderId,
    binary: PathBuf,
    /// The typed reading of `settings`, or the error it produced —
    /// reported by `probe()`, where a misconfiguration is diagnosed before
    /// any session is opened.
    settings: Result<settings::CodexSettings>,
    /// The provider configuration as written, which every launch plans from.
    raw: ProviderConfig,
}

impl CodexAdapter {
    pub fn new(config: &ProviderConfig) -> Self {
        Self::with_id(ID.clone(), config)
    }

    pub fn with_id(id: ProviderId, config: &ProviderConfig) -> Self {
        Self {
            binary: config
                .command
                .clone()
                .unwrap_or_else(|| PathBuf::from("codex")),
            settings: settings::CodexSettings::read(&id, config),
            id,
            raw: config.clone(),
        }
    }

    fn open_with(
        &self,
        req: SessionOpenRequest,
        resume: Option<&SessionId>,
    ) -> Result<Box<dyn AgentSession>> {
        let planned = plan(&self.id, &self.raw, &req, resume)?;
        planned.write_scratch(&self.id)?;
        let mounts = planned.mounts.install(&self.id)?;
        Ok(Box::new(CodexSession::new(
            self.id.clone(),
            self.binary.clone(),
            self.raw.clone(),
            req,
            resume,
            mounts,
        )))
    }
}

/// What one launch of this CLI asks for, as data, before anything is
/// written: its arguments, environment, scratch files, mounts, and the
/// coverage its sandbox leaves.
pub(crate) fn plan(
    id: &ProviderId,
    config: &ProviderConfig,
    req: &SessionOpenRequest,
    resume: Option<&SessionId>,
) -> Result<Plan> {
    // Settings that do not read fail the session rather than fall back: a
    // `sandbox:` nobody could parse would run the agent under a confinement
    // the team never asked for, and silently.
    settings::CodexSettings::read(id, config).map_err(|unreadable| {
        AdapterError::UnreadableSettings {
            adapter: id.clone(),
            detail: unreadable.to_string(),
        }
    })?;
    let overrides = profile::overrides(&req.confinement, &req.cwd).map_err(|source| {
        AdapterError::FenceUnbuildable {
            adapter: id.clone(),
            source,
        }
    })?;
    Ok(Plan {
        args: argv(config, req, resume, overrides),
        env: session_env(config, req),
        scratch: Vec::new(),
        mounts: MountPlan::of(SKILLS_MOUNT, req),
        coverage: req.confinement.coverage(&req.cwd),
        checkout: Checkout::at(&req.cwd),
    })
}

/// The arguments one launch passes: the run's flags and configuration, then
/// the resume, then the marker that reads the prompt from stdin.
fn argv(
    config: &ProviderConfig,
    req: &SessionOpenRequest,
    resume: Option<&SessionId>,
    profile_args: Vec<String>,
) -> Vec<String> {
    let mut args = vec!["exec".to_string(), "--json".to_string()];
    args.extend(config.args.iter().cloned());
    if let Some(model) = &req.model {
        args.push("--model".to_string());
        args.push(model.to_string());
    }
    args.extend(profile_args);
    args.extend(config_overrides(req));
    // An isolated session loads none of the person's own configuration
    // or rules; its credentials stay theirs.
    if req.cli_config == yunta_core::CliConfig::Isolated {
        args.push("--ignore-user-config".to_string());
        args.push("--ignore-rules".to_string());
    }
    // `exec`'s own options are declared on the parent command and
    // are not `global`, so clap reads one that follows `resume` as
    // an unexpected argument and the invocation dies before a
    // session opens: the subcommand goes last, with only its own
    // arguments after it.
    if let Some(session_id) = resume {
        args.push("resume".to_string());
        args.push(session_id.as_str().to_string());
    }
    // `-` makes the CLI read the prompt from stdin, so nothing of
    // it shows in the process list.
    args.push("-".to_string());
    args
}

/// The environment one session's CLI runs in: `config.env`, the request's
/// own, and the bearer variable for run tools. Credentials go in `secret`,
/// which a log never carries.
fn session_env(config: &ProviderConfig, req: &SessionOpenRequest) -> SessionEnv {
    let mut env = req.env.clone();
    for (key, value) in &config.env {
        env.plain
            .entry(key.clone())
            .or_insert_with(|| value.clone());
    }
    // The credential the config names, placed where a secret is allowed
    // to travel: the child's own environment.
    if let Some(endpoint) = &req.run_tools_endpoint {
        env.secret
            .insert(TOKEN_VAR.to_string(), endpoint.token.clone());
    }
    env
}

/// The `-c` overrides one request needs, in the order they are written.
///
/// The effort, the agent's instructions and the run's own tools are
/// settings of the CLI's config file, which `-c` overrides for this
/// invocation alone rather than writing to the user's own
/// `~/.codex/config.toml`.
fn config_overrides(req: &SessionOpenRequest) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(effort) = req.effort {
        args.extend(ConfigOverride::string("model_reasoning_effort", effort.as_str()).into_args());
    }
    // The agent's instructions join the CLI's own, the key a profile
    // carries them in.
    if let Some(agent) = &req.agent {
        args.extend(
            ConfigOverride::string("developer_instructions", &agent.instructions).into_args(),
        );
    }
    if let Some(endpoint) = &req.run_tools_endpoint {
        args.extend(run_tools_overrides(&endpoint.url, &req.budget));
    }
    // The CLI builds its commands' environment from this policy; `set` is
    // added after its own filters, so the session's mark reaches them.
    args.extend(
        ConfigOverride::string(
            format!(
                "shell_environment_policy.set.{}",
                yunta_core::process::mark::MARK_VAR
            ),
            req.mark.as_str(),
        )
        .into_args(),
    );
    args
}

/// The per-run server reaches the CLI as an external MCP server over
/// streamable HTTP: `url` is the key that selects that transport, and the
/// credential travels as the name of the variable the CLI reads it from.
fn run_tools_overrides(url: &str, budget: &yunta_core::port::Budget) -> Vec<String> {
    let server = RunToolsEndpoint::SERVER_NAME;
    [
        ConfigOverride::string(format!("mcp_servers.{server}.url"), url),
        ConfigOverride::string(
            format!("mcp_servers.{server}.bearer_token_env_var"),
            TOKEN_VAR,
        ),
        ConfigOverride::string(
            format!("mcp_servers.{server}.default_tools_approval_mode"),
            "approve",
        ),
        // A call can run a task's criteria; the CLI waits for it as long
        // as the session may run.
        ConfigOverride::float(
            format!("mcp_servers.{server}.tool_timeout_sec"),
            RunToolsEndpoint::call_timeout(budget).as_secs_f64(),
        ),
    ]
    .into_iter()
    .flat_map(ConfigOverride::into_args)
    .collect()
}

/// The CLI's JSONL, one event list per line. The last note seen is what a
/// turn's completion reports as its summary, so it travels from line to line.
pub(crate) struct CodexParser {
    last_message: String,
    /// What the sandbox this session runs under actually fenced — computed
    /// once, when the session was planned.
    fence: Coverage,
    /// The tree the session works in, which its paths are read against.
    checkout: Checkout,
}

impl CodexParser {
    pub(crate) fn new(fence: Coverage, checkout: Checkout) -> Self {
        Self {
            last_message: String::new(),
            fence,
            checkout,
        }
    }
}

impl LineParser for CodexParser {
    fn parse(&mut self, line: &str) -> Vec<AgentEvent> {
        let events = parse::parse_line(line, &self.last_message, &self.fence, &self.checkout);
        if let Some(text) = events.iter().rev().find_map(|event| match event {
            AgentEvent::Note { text } => Some(text.clone()),
            _ => None,
        }) {
            self.last_message = text;
        }
        events
    }
}

/// What this CLI declares.
pub(crate) fn capabilities() -> Capabilities {
    Capabilities {
        resume_session: true,
        // Mounted by each launch into the session cwd's own
        // `.agents/skills/` — where the CLI discovers a project's skills.
        skills: true,
        // Commands and edits stay confined by the process's sandbox until the
        // persistent app-server driver enables in-memory approval callbacks.
        fence: FenceLevel::Filesystem,
        permission_profiles: true,
        // A named agent's instructions reach the CLI the way a profile
        // carries them, as `developer_instructions`.
        custom_agents: true,
        usage_reporting: true,
        // The per-run MCP server reaches the CLI as an external
        // streamable-HTTP server, configured by `-c` overrides.
        run_tools: true,
        // The session's profile keeps it off the network unless its
        // request opens it; an unconfined session cannot close it, so
        // the confinement refuses one whose network is closed.
        network_isolation: true,
        // The CLI names an MCP server's tools `mcp__<server>__<tool>`
        // with the server's `-` written `_`: a session finds
        // `mcp__yunta_run__yunta_task`, never `yunta_task`.
        tool_naming: ToolNaming::McpPrefixedUnderscored,
        // The CLI reports a turn's usage when the turn completes, so the
        // token cap is checked when the session completes, not line by line.
        mid_session_token_cap: false,
    }
}

/// The trees of a checkout this CLI loads its configuration from: the
/// `.codex/` tree, with its config, and the skills root under
/// `.agents/`, which is all of that tree it scans. A tree covers every file
/// under it, including files a session creates later.
pub(crate) fn own_config() -> Vec<yunta_core::ScopeGlob> {
    [".codex/**".to_string(), format!("{SKILLS_MOUNT}/**")]
        .iter()
        .filter_map(|tree| tree.parse().ok())
        .collect()
}

/// The `sandbox` an `edit` session's commands run under, as the settings
/// name it: `workspace-write` when they name none. A setting that does not
/// read is refused when the session is planned.
pub(crate) fn edit_sandbox(id: &ProviderId, config: &ProviderConfig) -> EditSandbox {
    settings::CodexSettings::read(id, config)
        .ok()
        .and_then(|typed| typed.sandbox)
        .unwrap_or_default()
}

#[async_trait]
impl ProtocolDriver for CodexAdapter {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    fn protocol(&self) -> ProviderProtocol {
        ProviderProtocol::CodexAppServer
    }

    fn tiered_capabilities(&self) -> TieredCapabilities {
        TieredCapabilities::fixed(capabilities())
    }

    fn own_config(&self) -> Vec<yunta_core::ScopeGlob> {
        let mut paths = own_config();
        for glob in &self.raw.protected_paths {
            if !paths.contains(glob) {
                paths.push(glob.clone());
            }
        }
        paths
    }

    fn edit_sandbox(&self) -> EditSandbox {
        edit_sandbox(&self.id, &self.raw)
    }

    fn staged_paths(&self, req: &SessionOpenRequest) -> Vec<PathBuf> {
        plan(&self.id, &self.raw, req, None)
            .map(|plan| plan.mounts.staged())
            .unwrap_or_default()
    }

    fn service_vars(&self) -> &'static [&'static str] {
        &[
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
            "OPENAI_BASE_URL",
        ]
    }

    fn validate_settings(&self) -> Result<()> {
        settings::CodexSettings::read(&self.id, &self.raw).map(|_| ())
    }

    async fn probe(&self, search_path: &SearchPath) -> Result<ProbeReport> {
        if let Err(e) = &self.settings {
            return Err(AdapterError::Adapter {
                adapter: self.id.clone(),
                message: e.to_string(),
            });
        }
        Ok(profile::held_to_floor(
            subprocess::probe_version(&self.binary, search_path).await,
        ))
    }

    async fn reachable(
        &self,
        req: &SessionOpenRequest,
        shell: &std::collections::BTreeMap<String, String>,
    ) -> Option<bool> {
        crate::reach::answers(req, shell, "OPENAI_BASE_URL", "api.openai.com").await
    }

    async fn open_session(
        &self,
        req: SessionOpenRequest,
        _broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        self.open_with(req, None)
    }

    async fn resume_session(
        &self,
        session: &SessionId,
        req: SessionOpenRequest,
        _broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        self.open_with(req, Some(session))
    }
}

#[async_trait]
impl ProviderRuntime for CodexAdapter {
    fn id(&self) -> &ProviderId {
        ProtocolDriver::id(self)
    }

    fn capabilities(&self) -> Capabilities {
        capabilities()
    }

    fn tiered_capabilities(&self) -> TieredCapabilities {
        ProtocolDriver::tiered_capabilities(self)
    }

    fn staged_paths(&self, req: &SessionOpenRequest) -> Vec<PathBuf> {
        ProtocolDriver::staged_paths(self, req)
    }

    async fn probe(&self, search_path: &SearchPath) -> Result<ProbeReport> {
        ProtocolDriver::probe(self, search_path).await
    }

    fn own_config(&self) -> Vec<yunta_core::ScopeGlob> {
        ProtocolDriver::own_config(self)
    }

    fn edit_sandbox(&self) -> EditSandbox {
        ProtocolDriver::edit_sandbox(self)
    }

    fn service_vars(&self) -> &'static [&'static str] {
        ProtocolDriver::service_vars(self)
    }

    async fn reachable(
        &self,
        req: &SessionOpenRequest,
        shell: &std::collections::BTreeMap<String, String>,
    ) -> Option<bool> {
        ProtocolDriver::reachable(self, req, shell).await
    }

    async fn open_session(
        &self,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        ProtocolDriver::open_session(self, req, broker).await
    }

    async fn resume_session(
        &self,
        session: &SessionId,
        req: SessionOpenRequest,
        broker: Arc<dyn PolicyBroker>,
    ) -> Result<Box<dyn AgentSession>> {
        ProtocolDriver::resume_session(self, session, req, broker).await
    }
}
