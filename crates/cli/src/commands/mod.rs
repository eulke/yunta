//! Protocol method routing and Surco terminal rendering for the `yunta` CLI.
//!
//! Every non-internal protocol [`Method`] maps to a typed `clap` subcommand in
//! [`crate::cli`] so CLI and MCP share the exact same daemon protocol and event
//! semantics.

mod bridges;
mod config;
mod models;
mod ops;
mod organizations;
mod platform;
#[cfg(unix)]
pub(crate) mod practice;
#[cfg(unix)]
pub use self::practice::prepare_practice;
mod routing;
mod runs;
#[cfg(test)]
mod tests;
mod workflows;

use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use clap::Parser;
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use surco_cli::{ColorWhen, EnvNames, Terminal, TerminalEnv};
use surco_core::Document;
use tokio::sync::broadcast;
use yunta_domain::event::CapKind;
use yunta_domain::id::Timestamp;
use yunta_domain::mark::Marked;
use yunta_domain::meter::Meter;
use yunta_domain::spend::{Rate, Usd};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{Method, Refresh, WorkflowUsageParams};
use yunta_protocol::rpc::RpcNotification;
use yunta_protocol::usage::{
    ModelPriceView, ProviderPricesView, ProviderQuotasView, WorkflowUsageView,
};
use yunta_protocol::views::{PreflightReport, WorkflowGraphView};
use yunta_render::plan::card::Reading;

#[cfg(unix)]
pub use self::bridges::{connector_catalog, install_bridge, remove_bridge, run_bridge};
pub use self::runs::open_in_system_browser;
pub use crate::cli::{completions_script, GlobalFlags};
use crate::cli::{Cli, ColorArg, Command, MetricsAction, ProviderAction, WorkflowAction};
use crate::help::HelpStyle;

/// Environment variable names consulted for Surco terminal policy detection.
pub const YUNTA_ENV_NAMES: EnvNames = EnvNames::new(
    "YUNTA_LOOK",
    "YUNTA_HYPERLINKS",
    "YUNTA_GLYPHS",
    "YUNTA_MOTION",
);

fn read_process_env(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// Measured TTY status, terminal column width, and optional shell environment lookup.
#[derive(Clone, Copy)]
pub struct StreamContext {
    pub stdout_tty: bool,
    pub stderr_tty: bool,
    pub measured_columns: Option<usize>,
    pub(crate) env_lookup: Option<fn(&str) -> Option<String>>,
}

impl std::fmt::Debug for StreamContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamContext")
            .field("stdout_tty", &self.stdout_tty)
            .field("stderr_tty", &self.stderr_tty)
            .field("measured_columns", &self.measured_columns)
            .field("has_env_lookup", &self.env_lookup.is_some())
            .finish()
    }
}

impl PartialEq for StreamContext {
    fn eq(&self, other: &Self) -> bool {
        self.stdout_tty == other.stdout_tty
            && self.stderr_tty == other.stderr_tty
            && self.measured_columns == other.measured_columns
    }
}

impl Eq for StreamContext {}

impl StreamContext {
    /// Probes real process stdout/stderr TTY state and terminal column width.
    #[must_use]
    pub fn detect() -> Self {
        let stdout_tty = std::io::stdout().is_terminal();
        let stderr_tty = std::io::stderr().is_terminal();
        let measured_columns = if stdout_tty || stderr_tty {
            surco_tty::terminal_size()
                .ok()
                .map(|(cols, _rows)| usize::from(cols))
                .filter(|&c| c > 0)
        } else {
            None
        };
        Self {
            stdout_tty,
            stderr_tty,
            measured_columns,
            env_lookup: Some(read_process_env),
        }
    }

    /// Non-interactive stream context for deterministic unit tests (does not read ambient shell env).
    #[must_use]
    pub const fn non_tty() -> Self {
        Self {
            stdout_tty: false,
            stderr_tty: false,
            measured_columns: None,
            env_lookup: None,
        }
    }

    /// Overrides the shell environment lookup (used by deterministic tests for proxy advisories).
    #[must_use]
    pub const fn with_env_lookup(mut self, lookup: fn(&str) -> Option<String>) -> Self {
        self.env_lookup = Some(lookup);
        self
    }

    /// Reads an ambient shell environment variable through the configured lookup, if any.
    #[must_use]
    pub(crate) fn env_var(self, key: &str) -> Option<String> {
        self.env_lookup.and_then(|lookup| lookup(key))
    }

    /// Computes `(stdout_style, stderr_style)` honoring `color` and environment variables.
    #[must_use]
    pub fn stream_paints(self, color: ColorWhen) -> (HelpStyle, HelpStyle) {
        let env = TerminalEnv::from_lookup(
            |k| self.env_var(k),
            &YUNTA_ENV_NAMES,
            self.stdout_tty,
            self.stderr_tty,
        );
        let theme = env.theme();
        (
            HelpStyle::new(theme, env.color_depth(self.stdout_tty, color)),
            HelpStyle::new(theme, env.color_depth(self.stderr_tty, color)),
        )
    }
}

/// Async transport used by CLI commands to invoke daemon RPC methods.
pub trait CliTransport: Send + Sync {
    /// Role of the active connection, if the handshake advertises one.
    fn connected_role(&self) -> Option<yunta_protocol::methods::Role> {
        None
    }

    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> BoxFuture<'a, Result<Value, ProtocolError>>;

    /// Optional push subscription channel for live run following (`yunta run`,
    /// `yunta status --follow`). Returns `Ok(Some(rx))` when push notifications
    /// are available, or `Ok(None)` to fall back to `run.get` polling.
    fn subscribe_topic<'a>(
        &'a self,
        _topic: &'a str,
        _since_revision: Option<u64>,
    ) -> BoxFuture<'a, Result<Option<broadcast::Receiver<RpcNotification>>, ProtocolError>> {
        Box::pin(async { Ok(None) })
    }

    /// Best-effort unsubscribe from a topic previously subscribed via [`Self::subscribe_topic`].
    fn unsubscribe_topic<'a>(&'a self, _topic: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

/// Captured CLI invocation result for both `main()` and in-process parity tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: u8,
}

impl CliOutput {
    pub(crate) fn ok(stdout: String) -> Self {
        Self {
            stdout,
            stderr: String::new(),
            exit_code: 0,
        }
    }

    pub(crate) fn err(stderr: String, exit_code: u8) -> Self {
        Self {
            stdout: String::new(),
            stderr,
            exit_code,
        }
    }

    fn json_error(error: &ProtocolError, exit_code: u8) -> Self {
        let json = serde_json::to_string_pretty(error).unwrap_or_else(|_| {
            json!({"code": "internal", "problem": "Yunta could not format the error."}).to_string()
        });
        Self::err(format!("{json}\n"), exit_code)
    }
}

/// Execution context threaded through command handlers to avoid repeating
/// transport, stream, and flag arguments.
pub(crate) struct CommandCtx<'a> {
    pub flags: &'a GlobalFlags,
    pub stream: StreamContext,
    pub transport: &'a dyn CliTransport,
}

impl<'a> CommandCtx<'a> {
    pub(crate) fn human_terminal(&self) -> bool {
        self.stream.stdout_tty && !self.flags.json && !self.flags.tsv
    }

    pub(crate) fn is_remote_target(&self) -> bool {
        self.flags
            .server
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || std::env::var("YUNTA_SERVER")
                .ok()
                .is_some_and(|s| !s.trim().is_empty())
    }

    pub(crate) fn absolutize_local_path(&self, raw: &Path) -> PathBuf {
        if cfg!(not(unix)) || self.is_remote_target() || raw.is_absolute() {
            return raw.to_path_buf();
        }
        let joined = std::env::current_dir()
            .map(|cwd| cwd.join(raw))
            .unwrap_or_else(|_| raw.to_path_buf());
        if joined.exists() {
            std::fs::canonicalize(&joined).unwrap_or(joined)
        } else {
            joined
        }
    }

    pub(crate) fn absolutize_local_path_or_source(&self, raw: &str) -> String {
        if cfg!(not(unix)) || self.is_remote_target() {
            return raw.to_string();
        }
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.contains("://")
            || trimmed.starts_with("git@")
            || Path::new(trimmed).is_absolute()
        {
            return raw.to_string();
        }
        let p = Path::new(trimmed);
        let looks_local = trimmed == "."
            || trimmed == ".."
            || trimmed.starts_with("./")
            || trimmed.starts_with("../")
            || trimmed.starts_with(".\\")
            || trimmed.starts_with("..\\")
            || p.exists();
        if !looks_local {
            return raw.to_string();
        }
        self.absolutize_local_path(p).to_string_lossy().into_owned()
    }

    pub(crate) async fn invoke(
        &self,
        method: Method,
        params: Value,
    ) -> Result<Value, ProtocolError> {
        self.transport.invoke(method, params).await
    }

    pub(crate) async fn exec(&self, method: Method, params: Value) -> CliOutput {
        self.exec_with_graph_format(method, params, None).await
    }

    pub(crate) async fn exec_with_graph_format(
        &self,
        method: Method,
        params: Value,
        graph_format: Option<&str>,
    ) -> CliOutput {
        match self.invoke(method, params).await {
            Ok(val) => self.show(method, &val, graph_format).await,
            Err(err) => self.render_error(&err),
        }
    }

    /// [`Self::format_output`], and how the run in `val` goes on when it stopped on a session.
    pub(crate) async fn show(
        &self,
        method: Method,
        val: &Value,
        graph_format: Option<&str>,
    ) -> CliOutput {
        let mut out = self.format_output(method, val, graph_format);
        if !self.flags.json && !self.flags.tsv && out.exit_code == 0 {
            let way_on = models::way_on(self, method, val).await;
            out.stdout.push_str(&way_on.unwrap_or_default());
        }
        out
    }

    /// Whether the role of this connection may call `method`, when the server says which it has.
    pub(crate) fn can(&self, method: Method) -> bool {
        let role = self.transport.connected_role();
        role.is_none_or(|role| role.can_invoke(method))
    }

    pub(crate) fn format_output(
        &self,
        method: Method,
        val: &Value,
        graph_format: Option<&str>,
    ) -> CliOutput {
        if self.human_terminal() {
            if let Some(summary) = runs::terminal_summary(self, method, val) {
                return CliOutput::ok(summary);
            }
        }
        let mut out = format_method_output(method, val, self.flags, self.stream, graph_format);
        if !self.flags.json && !self.flags.tsv && out.exit_code == 0 {
            runs::append_next_command(self, method, val, &mut out.stdout);
        }
        out
    }

    pub(crate) fn render_error(&self, err: &ProtocolError) -> CliOutput {
        render_error_output(err, self.flags, self.stream)
    }

    pub(crate) fn render_error_with_code(&self, err: &ProtocolError, exit_code: u8) -> CliOutput {
        render_error_output_with_code(err, exit_code, self.flags, self.stream)
    }

    pub(crate) fn render_usage_error(
        &self,
        rule: &str,
        human_stderr: &str,
        exit_code: u8,
    ) -> CliOutput {
        let err = ProtocolError::invalid(rule, human_stderr.trim());
        render_error_output_with_code(&err, exit_code, self.flags, self.stream)
    }

    pub(crate) fn reading(&self) -> Reading {
        reading_of(self.flags, false, self.stream)
    }

    pub(crate) fn draw(&self, doc: &Document, is_stderr: bool) -> String {
        draw_doc(doc, self.flags, is_stderr, self.stream)
    }
}

/// Interactive terminal auto-open target derived from parsed CLI args, TTY state, and environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoOpenTarget {
    /// Stay strictly non-interactive and execute as a CLI command.
    None,
    /// Open the interactive Inbox.
    Inbox,
    /// Open the interactive TUI directly on the target run's map (`yunta status <run>`).
    Run(String),
    /// Open the interactive TUI directly on the target run's waiting decision (`yunta decide <run>`).
    Decide(String),
}

fn env_flag_truthy(val: Option<String>) -> bool {
    val.is_some_and(|raw| {
        let trimmed = raw.trim();
        !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
    })
}

/// Decides whether `cli` should automatically open the interactive TUI rather than
/// printing a one-shot CLI view.
///
/// Always returns [`AutoOpenTarget::None`] when `--json`, `--tsv`, or `--no-tui` is set,
/// stdin or stdout is not a TTY, `TERM=dumb`, `CI` is truthy, `YUNTA_NO_TUI` is truthy,
/// or non-interactive flags (`--follow`, `--node`, `--full`, `[option]`, `--decision`, `--note`,
/// `--text`, `--answers`) are present.
#[must_use]
pub fn determine_auto_open_tui(
    cli: &Cli,
    stdin_tty: bool,
    stdout_tty: bool,
    env: impl Fn(&str) -> Option<String>,
) -> AutoOpenTarget {
    if cli.json
        || cli.tsv
        || cli.no_tui
        || !stdin_tty
        || !stdout_tty
        || env("TERM").as_deref() == Some("dumb")
        || env_flag_truthy(env("CI"))
        || env_flag_truthy(env("YUNTA_NO_TUI"))
    {
        return AutoOpenTarget::None;
    }

    match &cli.command {
        None => AutoOpenTarget::Inbox,
        Some(Command::Status {
            run,
            follow: false,
            node: None,
            full: false,
        }) => AutoOpenTarget::Run(run.clone()),
        Some(Command::Decide(args))
            if args.option.is_none()
                && args.decision.is_none()
                && args.text.is_none()
                && args.answers.is_none()
                && args.notes.is_empty() =>
        {
            AutoOpenTarget::Decide(args.run.clone())
        }
        _ => AutoOpenTarget::None,
    }
}

/// Returns the CLI command name that owns `method`, or `None` for internal
/// transport, bridge and worker methods.
#[must_use]
pub const fn cli_command_for_method(method: Method) -> Option<&'static str> {
    match method {
        Method::Initialize
        | Method::Subscribe
        | Method::Unsubscribe
        | Method::DeliveryClaim
        | Method::BridgeRegister
        | Method::ConnectorList
        | Method::ConnectorDeliveryProvider
        | Method::ConnectorSetDeliveryProvider
        | Method::ConnectorDelivery
        | Method::ConnectorProjectSources
        | Method::ConnectorSetProjectSources
        | Method::ConnectorSetDelivery
        | Method::ConnectorInstall
        | Method::ConnectorAuthorize
        | Method::ConnectorComplete
        | Method::ConnectorConfigure
        | Method::ConnectorControl
        | Method::ConnectorAccess
        | Method::ConnectorPreview
        | Method::ConnectorRemove
        | Method::ConnectorChoices
        | Method::ConnectorPullRequestChanged
        | Method::RunLink
        | Method::WorkerRegister
        | Method::WorkerClaim
        | Method::WorkerHeartbeat
        | Method::WorkerAppendEvents
        | Method::WorkerVoiceStream
        | Method::WorkerControlStream
        | Method::WorkerRelease
        | Method::BlobPresignPut
        | Method::BlobPresignGet => None,
        Method::ProjectInit => Some("init"),
        Method::ProjectList => Some("project list"),
        Method::ProjectAdd => Some("project add"),
        Method::ProjectRemove => Some("project remove"),
        Method::ProjectGet => Some("project show"),
        Method::OrganizationList => Some("organization list"),
        Method::OrganizationSave => Some("organization save"),
        Method::OrganizationRemove => Some("organization remove"),
        Method::TeamList => Some("team list"),
        Method::TeamSave => Some("team save"),
        Method::TeamRemove => Some("team remove"),
        Method::WorkflowList => Some("list"),
        Method::WorkflowGet => Some("show"),
        Method::WorkflowCheck => Some("check"),
        Method::WorkflowGraph => Some("graph"),
        Method::WorkflowSave => Some("new"),
        Method::WorkflowUsage => Some("workflow usage"),
        Method::DocumentShape => Some("schema"),
        Method::RunPreflight => Some("run"),
        Method::RunStart => Some("run"),
        Method::RunGet => Some("status"),
        Method::RunList => Some("list --runs"),
        Method::RunStop => Some("stop"),
        Method::RunResume => Some("resume"),
        Method::RunClose => Some("close"),
        Method::RunDelete => Some("delete"),
        Method::RunPrune => Some("prune"),
        Method::RunGrant => Some("grant"),
        Method::RunGrantPreview => Some("grant --preview"),
        Method::RunSync => Some("sync"),
        Method::RunEvents => Some("events"),
        Method::RunReceipt => Some("receipt"),
        Method::RunThread => Some("read"),
        Method::RunVoice => Some("read --step"),
        Method::RunPlan => Some("read --plan"),
        Method::RunChanges => Some("changes"),
        Method::SideChatGet | Method::SideChatAsk | Method::SideChatStop => Some("ask"),
        Method::RunStats => Some("stats"),
        Method::RunVerify => Some("verify"),
        Method::DecisionList => Some("decide"),
        Method::DecisionGet => Some("decide"),
        Method::DecisionNote => Some("decide --note"),
        Method::DecisionMarkOpened => Some("decide --mark-opened"),
        Method::DecisionResolve => Some("decide"),
        Method::SessionSteer => Some("say"),
        Method::SessionInterrupt => Some("say --interrupt"),
        Method::PackAdd => Some("pack add"),
        Method::PackUpdate => Some("pack update"),
        Method::PackRemove => Some("pack remove"),
        Method::PackList => Some("pack list"),
        Method::PackAudit => Some("pack audit"),
        Method::PackNew => Some("pack new"),
        Method::ProviderList => Some("provider list"),
        Method::ProviderModels => Some("provider models"),
        Method::ProviderPrices => Some("provider prices"),
        Method::ProviderQuotas => Some("provider plans"),
        Method::ProviderStatus => Some("provider status"),
        Method::ProviderProbe => Some("provider probe"),
        Method::SettingsList => Some("settings list"),
        Method::SettingsGet => Some("settings show"),
        Method::SettingsEdit => Some("settings set --dry-run"),
        Method::SettingsSave => Some("settings set"),
        Method::ConfigGet => Some("config show"),
        Method::ConfigEdit => Some("config set --dry-run"),
        Method::ConfigCheck => Some("check --config"),
        Method::ConfigSave => Some("config save"),
        Method::DaemonStatus => Some("daemon status"),
        Method::DaemonRestart => Some("daemon restart"),
        Method::DaemonStop => Some("daemon stop"),
        Method::DaemonGc => Some("gc"),
        Method::DaemonRebuild => Some("doctor --rebuild"),
        Method::DaemonBackup => Some("backup"),
        Method::DaemonDiagnose => Some("diagnose"),
        Method::MigrationPlan => Some("migrate --check"),
        Method::MigrationApply => Some("migrate --apply"),
        Method::BoxRun => Some("doctor --box"),
        Method::TokenCreate => Some("token create"),
        Method::TokenList => Some("token list"),
        Method::TokenRevoke => Some("token revoke"),
        Method::ScheduleList => Some("schedule list"),
        Method::ScheduleSet => Some("schedule set"),
        Method::ScheduleRemove => Some("schedule remove"),
        Method::ScheduleFire => Some("schedule fire"),
        Method::EventsSince => Some("events --public"),
        Method::EventsAck => Some("events ack"),
        Method::WebhookList => Some("webhook list"),
        Method::WebhookSet => Some("webhook set"),
        Method::WebhookRemove => Some("webhook remove"),
        Method::BridgeList => Some("bridge list"),
        Method::BridgeForget => Some("bridge forget"),
        Method::IdentityList => Some("identity list"),
        Method::IdentityLink => Some("identity link"),
        Method::IdentityUnlink => Some("identity unlink"),
        Method::PolicyStatus => Some("policy status"),
        Method::PolicySave => Some("policy save"),
        Method::AuditExport => Some("audit export"),
        Method::WorkspaceList => Some("workspace list"),
        Method::WorkspaceEnabled => Some("workspace enabled"),
        Method::WorkspaceSave => Some("workspace save"),
        Method::WorkspaceRemove => Some("workspace remove"),
        Method::WorkList => Some("work list"),
        Method::WorkSubmit => Some("work submit"),
        Method::WorkRespond => Some("work respond"),
        Method::WorkspacePreview => Some("workspace preview"),
        Method::WorkspaceWorkflows => Some("workspace workflows"),
        Method::WorkDiagnose => Some("work diagnose"),
        Method::KnowledgeSources => Some("knowledge sources"),
        Method::KnowledgeResolve => Some("knowledge resolve"),
        Method::KnowledgeSearch => Some("knowledge search"),
        Method::KnowledgeGet => Some("knowledge get"),
        Method::KnowledgeSync => Some("knowledge sync"),
        Method::IngestionSubmit => Some("ingest submit"),
        Method::AdoptionStatus => Some("adoption status"),
        Method::AdoptionPromote => Some("adoption promote"),
        Method::MetricsSummary => Some("metrics summary"),
        Method::MetricsFlaky => Some("metrics flaky"),
        Method::MetricsExport => Some("metrics export"),
        Method::LearningSignals => Some("learning signals"),
        Method::LearningProposals => Some("learning proposals"),
        Method::LearningDismiss => Some("learning dismiss"),
        Method::LearningTrigger => Some("learning trigger"),
        Method::LearningPurgeRun => Some("learning purge-run"),
        Method::LearningPurgeActor => Some("learning purge-actor"),
        Method::MergeQueueEnqueue => Some("merge-queue enqueue"),
        Method::MergeQueueStatus => Some("merge-queue status"),
        Method::MergeQueuePause => Some("merge-queue pause"),
        Method::MergeQueueResume => Some("merge-queue resume"),
        Method::MergeQueueEvict => Some("merge-queue evict"),
        Method::MergeQueueVerify => Some("verify --queue-item"),
        Method::InitiativeDefine => Some("initiative define"),
        Method::InitiativeCheck => Some("initiative check"),
        Method::InitiativeStart => Some("initiative start"),
        Method::InitiativeGet => Some("initiative get"),
        Method::InitiativeList => Some("initiative list"),
        Method::InitiativePause => Some("initiative pause"),
        Method::InitiativeResume => Some("initiative resume"),
        Method::InitiativeAbort => Some("initiative abort"),
        Method::DeploymentStatus => Some("deployment status"),
    }
}

#[derive(Debug, Parser)]
#[command(
    disable_help_flag = true,
    disable_version_flag = true,
    ignore_errors = true
)]
struct ColorPrescan {
    #[arg(long, value_enum, overrides_with = "color")]
    color: Option<ColorArg>,
}

/// Pre-scans argv for `--color <when>` or `--color=<when>` via `clap` before full
/// parsing completes so help and usage errors respect the caller's color preference.
#[must_use]
pub fn prescan_color_when(args: &[OsString]) -> ColorWhen {
    let before_terminator = args.split(|arg| arg == "--").next().unwrap_or(args);
    let mut filtered = Vec::with_capacity(before_terminator.len());
    if let Some(bin) = before_terminator.first() {
        filtered.push(bin.clone());
    }
    let mut i = 1;
    while let Some(arg) = before_terminator.get(i) {
        if arg == "--color" {
            filtered.push(arg.clone());
            if let Some(val) = before_terminator.get(i + 1) {
                filtered.push(val.clone());
                i += 2;
                continue;
            }
        } else if arg.to_str().is_some_and(|s| s.starts_with("--color=")) {
            filtered.push(arg.clone());
        }
        i += 1;
    }
    ColorPrescan::try_parse_from(filtered)
        .ok()
        .and_then(|parsed| parsed.color)
        .map_or(ColorWhen::Auto, ColorWhen::from)
}

/// Pre-scans argv before `--` to detect whether `--json` was requested even when
/// full `clap` argument parsing fails.
#[must_use]
pub fn prescan_json_flag(args: &[OsString]) -> bool {
    let before_terminator = args.split(|arg| arg == "--").next().unwrap_or(args);
    before_terminator.iter().skip(1).any(|arg| arg == "--json")
}

/// Renders a `clap::Error` respecting `--json` (emitting pure JSON on stderr with exit `2`
/// for parse failures while keeping help/version on stdout with exit `0`).
#[must_use]
pub fn render_clap_error_output(err: &clap::Error, json_mode: bool) -> CliOutput {
    let code = u8::try_from(err.exit_code()).unwrap_or(2);
    if !err.use_stderr() {
        return CliOutput::ok(err.render().ansi().to_string());
    }
    if json_mode {
        return CliOutput::json_error(&usage_error(err), code.max(2));
    }
    CliOutput::err(err.render().ansi().to_string(), code)
}

fn usage_error(err: &clap::Error) -> ProtocolError {
    use clap::error::{ContextKind, ErrorKind};

    let problem = if let Some(command) = err.get(ContextKind::InvalidSubcommand) {
        format!("Unknown command `{command}`.")
    } else if let Some(arg) = err.get(ContextKind::InvalidArg) {
        match err.kind() {
            ErrorKind::UnknownArgument => format!("Unexpected argument `{arg}`."),
            ErrorKind::MissingRequiredArgument => format!("The command requires {arg}."),
            ErrorKind::ArgumentConflict => format!("`{arg}` conflicts with another argument."),
            _ => format!("Invalid value for `{arg}`."),
        }
    } else {
        err.kind()
            .as_str()
            .unwrap_or("Invalid command line.")
            .to_owned()
    };
    // clap can put a guessed replacement flag in the usage line.
    let usage = err
        .get(ContextKind::Usage)
        .filter(|_| err.get(ContextKind::SuggestedArg).is_none());
    let fix = if let Some(values) = err.get(ContextKind::ValidValue) {
        format!("Choose one of {values}.")
    } else if let Some(usage) = usage {
        usage.to_string()
    } else {
        "Run `yunta --help` to see the available commands and options.".to_owned()
    };
    ProtocolError::invalid("cli_usage", problem).with_fix(fix)
}

/// Parses a `--note` address such as `step:global-flag` or
/// `4-6@step:global-flag:crates/cli/src/pack.rs` into `(Part, Option<Passage>)`.
pub use yunta_protocol::methods::parse_note_address;

/// Parses `raw_args` (without `argv[0]`) through `clap` and executes the command
/// against `transport` using detected process TTY state.
pub async fn run_cli_with_transport(
    raw_args: &[String],
    transport: &dyn CliTransport,
) -> CliOutput {
    run_cli_with_context(raw_args, transport, StreamContext::detect()).await
}

/// Parses `raw_args` (without `argv[0]`) through `clap` and executes the command
/// against `transport` under an explicit [`StreamContext`].
pub async fn run_cli_with_context(
    raw_args: &[String],
    transport: &dyn CliTransport,
    stream: StreamContext,
) -> CliOutput {
    let mut argv: Vec<OsString> = Vec::with_capacity(raw_args.len() + 1);
    argv.push(OsString::from("yunta"));
    argv.extend(raw_args.iter().map(OsString::from));

    let color = prescan_color_when(&argv);
    let (stdout_paint, stderr_paint) = stream.stream_paints(color);
    match crate::help::parse_cli(&argv, stdout_paint, stderr_paint) {
        Ok(cli) => execute_parsed(cli, transport, stream).await,
        Err(err) => render_clap_error_output(&err, prescan_json_flag(&argv)),
    }
}

async fn handle_list_runs(ctx: &CommandCtx<'_>, all: bool) -> CliOutput {
    let val = match ctx.invoke(Method::RunList, json!({ "all": all })).await {
        Ok(v) => v,
        Err(err) => return ctx.render_error(&err),
    };
    if !all && !ctx.flags.json && !ctx.flags.tsv {
        if let Ok(page) = serde_json::from_value::<
            yunta_protocol::views::Page<yunta_protocol::views::RunView>,
        >(val.clone())
        {
            if !page.items.is_empty() {
                let all_val = match ctx.invoke(Method::RunList, json!({ "all": true })).await {
                    Ok(v) => v,
                    Err(err) => return ctx.render_error(&err),
                };
                let all_ids: Vec<yunta_domain::id::RunId> = match serde_json::from_value::<
                    yunta_protocol::views::Page<yunta_protocol::views::RunView>,
                >(all_val)
                {
                    Ok(p) => p.items.into_iter().map(|r| r.id).collect(),
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to decode full run list");
                        return ctx.render_error(&ProtocolError::internal(
                            "The daemon returned an unreadable run list.",
                        ));
                    }
                };
                let doc = yunta_render::views::render_run_list_with_all_ids(&page.items, &all_ids);
                return CliOutput::ok(ctx.draw(&doc, false));
            }
        }
    }
    ctx.format_output(Method::RunList, &val, None)
}

/// What `--refresh` asks for. Without it the daemon asks for what it has not looked at in a while.
const fn asked_now(refresh: bool) -> Refresh {
    if refresh {
        Refresh::Now
    } else {
        Refresh::WhenOld
    }
}

/// Executes an already-parsed [`Cli`] command against `transport`.
pub async fn execute_parsed(
    cli: Cli,
    transport: &dyn CliTransport,
    stream: StreamContext,
) -> CliOutput {
    let flags = cli.global_flags();
    let ctx = CommandCtx {
        flags: &flags,
        stream,
        transport,
    };

    let Some(command) = cli.command else {
        return handle_list_runs(&ctx, false).await;
    };

    match command {
        Command::Init { force, dry_run } => {
            #[cfg(unix)]
            if !ctx.is_remote_target() {
                if let Ok(cwd) = std::env::current_dir() {
                    if yunta_client::socket::is_unsafe_implicit_project_root(&cwd) {
                        let resolved = yunta_client::socket::resolve_local_project_root(&cwd);
                        let err = ProtocolError::refused(
                            "unsafe_project_root",
                            format!("Refusing to initialize a project at `{}`.", resolved.display()),
                        )
                        .with_fix(
                            "Move into a git repository directory instead of `/` or your home directory.",
                        );
                        return ctx.render_error(&err);
                    }
                }
            }
            ctx.exec(
                Method::ProjectInit,
                json!({ "force": force, "dry_run": dry_run }),
            )
            .await
        }
        Command::Project { action } => workflows::handle_project(&ctx, action).await,
        Command::Organization { action } => organizations::handle_organization(&ctx, action).await,
        Command::Team { action } => organizations::handle_team(&ctx, action).await,
        Command::New(args) => workflows::handle_new(&ctx, args).await,
        Command::Show {
            workflow,
            global,
            project,
        } => workflows::handle_show(&ctx, workflow, global, project).await,
        Command::Check(args) => workflows::handle_check(&ctx, args).await,
        Command::Graph {
            workflow,
            run,
            format,
        } => workflows::handle_graph(&ctx, workflow, run, format).await,
        Command::List { runs, all } => {
            if runs {
                handle_list_runs(&ctx, all).await
            } else {
                ctx.exec(Method::WorkflowList, json!({})).await
            }
        }
        Command::Workflow {
            action: WorkflowAction::Usage { workflow, project },
        } => {
            let params = WorkflowUsageParams { project, workflow };
            ctx.exec(Method::WorkflowUsage, json!(params)).await
        }
        Command::Run(args) => runs::handle_run(&ctx, args).await,
        Command::Status {
            run,
            follow,
            node,
            full,
        } => runs::handle_status(&ctx, run, follow, node, full).await,
        Command::Read {
            run,
            step,
            plan,
            visit,
        } => runs::handle_read(&ctx, run, step, plan, visit).await,
        Command::Changes { run, path } => {
            ctx.exec(Method::RunChanges, json!({ "run_id": run, "path": path }))
                .await
        }
        Command::Ask { run, question } => runs::handle_ask(&ctx, run, question).await,
        Command::Decide(args) => runs::handle_decide(&ctx, args).await,
        Command::Say {
            run,
            interrupt,
            session,
            message,
        } => runs::handle_say(&ctx, run, interrupt, session, message).await,
        Command::Stop { run } => ctx.exec(Method::RunStop, json!({ "run_id": run })).await,
        Command::Resume {
            run,
            grant,
            cap,
            agent_profile,
            model,
        } => {
            let grant = grant.map(|amount| {
                let cap = cap.unwrap_or_else(|| CapKind::of_amount(&amount));
                (cap, amount)
            });
            runs::handle_resume(&ctx, run, grant, agent_profile, model).await
        }
        Command::Grant {
            run,
            amount,
            cap,
            node,
            preview,
        } => runs::handle_grant(&ctx, run, amount, cap, node, preview).await,
        Command::Close { run } => ctx.exec(Method::RunClose, json!({ "run_id": run })).await,
        Command::Delete { run, force } => {
            ctx.exec(Method::RunDelete, json!({ "run_id": run, "force": force }))
                .await
        }
        Command::Prune {
            finished,
            dry_run,
            apply,
        } => {
            if !dry_run && !apply {
                return ctx.render_usage_error(
                    "missing_prune_mode",
                    "yunta prune: specify `--dry-run` to preview or `--apply` to delete eligible runs\n",
                    2,
                );
            }
            ctx.exec(
                Method::RunPrune,
                json!({ "include_finished": finished, "dry_run": dry_run }),
            )
            .await
        }
        Command::Sync { run } => ctx.exec(Method::RunSync, json!({ "run_id": run })).await,
        Command::Receipt { run } => ctx.exec(Method::RunReceipt, json!({ "run_id": run })).await,
        Command::Verify { run, queue_item } => {
            if let Some(item_id) = queue_item {
                ctx.exec(Method::MergeQueueVerify, json!({ "item_id": item_id }))
                    .await
            } else if let Some(run_id) = run {
                ctx.exec(Method::RunVerify, json!({ "run_id": run_id }))
                    .await
            } else {
                ctx.render_usage_error(
                    "missing_verify_target",
                    "yunta verify: specify `<run>` or `--queue-item <id>`\n",
                    2,
                )
            }
        }
        Command::Stats { run, workflow } => {
            ctx.exec(
                Method::RunStats,
                json!({ "run_id": run, "workflow": workflow }),
            )
            .await
        }
        Command::Events(args) => runs::handle_events(&ctx, args).await,
        Command::Open { run } => runs::handle_open(&ctx, run.as_deref()).await,
        Command::Pack { action } => ops::handle_pack(&ctx, action).await,
        Command::Provider { action } => match action {
            ProviderAction::List => ctx.exec(Method::ProviderList, json!({})).await,
            ProviderAction::Models { refresh } => {
                models::handle_provider_models(&ctx, refresh).await
            }
            ProviderAction::Prices { refresh } => {
                let refresh = asked_now(refresh);
                ctx.exec(Method::ProviderPrices, json!({ "refresh": refresh }))
                    .await
            }
            ProviderAction::Plans { refresh } => {
                let refresh = asked_now(refresh);
                ctx.exec(Method::ProviderQuotas, json!({ "refresh": refresh }))
                    .await
            }
            ProviderAction::Status => ctx.exec(Method::ProviderStatus, json!({})).await,
            ProviderAction::Probe {
                provider,
                loads,
                turn,
            } => {
                ctx.exec(
                    Method::ProviderProbe,
                    json!({ "provider": provider, "loads": loads, "turn": turn }),
                )
                .await
            }
        },
        Command::Settings { action } => config::handle_settings(&ctx, action).await,
        Command::Config { action } => ops::handle_config(&ctx, action).await,
        Command::Schedule { action } => ops::handle_schedule(&ctx, action).await,
        Command::Webhook { action } => ops::handle_webhook(&ctx, action).await,
        Command::Policy { action } => ops::handle_policy(&ctx, action).await,
        Command::Audit { action } => ops::handle_audit(&ctx, action).await,
        Command::Doctor {
            rebuild,
            box_mode,
            provider,
            command,
        } => ops::handle_doctor(&ctx, rebuild, box_mode, provider, command).await,
        Command::Gc { dry_run } => {
            ctx.exec(Method::DaemonGc, json!({ "dry_run": dry_run }))
                .await
        }
        Command::Diagnose { run, output } => ops::handle_diagnose(&ctx, run, output).await,
        Command::Backup { destination } => {
            let resolved = ctx.absolutize_local_path(&destination);
            ctx.exec(
                Method::DaemonBackup,
                json!({ "destination": resolved.to_string_lossy() }),
            )
            .await
        }
        Command::Migrate {
            check,
            apply,
            include_advisory,
            id,
            offline,
            postgres_url,
            postgres_schema,
        } => {
            if offline || postgres_url.is_some() || postgres_schema.is_some() {
                return ctx.render_usage_error(
                    "migrate_offline_requires_binary",
                    "yunta migrate: `--offline` and `--postgres-url` cannot be used against a remote server\n",
                    2,
                );
            }
            if apply {
                ctx.exec(
                    Method::MigrationApply,
                    json!({
                        "ids": id,
                        "include_advisory": include_advisory,
                        "expected_revisions": {},
                    }),
                )
                .await
            } else {
                let val = match ctx.invoke(Method::MigrationPlan, json!({})).await {
                    Ok(v) => v,
                    Err(err) => return ctx.render_error(&err),
                };
                let mut out = ctx.format_output(Method::MigrationPlan, &val, None);
                let ready = val.get("ready").and_then(Value::as_bool).unwrap_or(true);
                if check && !ready {
                    out.exit_code = 1;
                }
                out
            }
        }
        Command::Daemon { action } => ops::handle_daemon(&ctx, action).await,
        Command::Token { action } => ops::handle_token(&ctx, action).await,
        Command::Identity { action } => bridges::handle_identity(&ctx, action).await,
        Command::Bridge { action } => {
            #[cfg(unix)]
            let installed = crate::bridges::Installed::in_data(&crate::default_data_dir()).names();
            #[cfg(not(unix))]
            let installed = [];
            bridges::handle_bridge(&ctx, &installed, action).await
        }
        Command::Schema { document } => {
            ctx.exec(Method::DocumentShape, json!({ "kind": document }))
                .await
        }
        Command::Work { action } => platform::handle_work(&ctx, action).await,
        Command::Workspace { action } => platform::handle_workspace(&ctx, action).await,
        Command::Ingest { action } => platform::handle_ingest(&ctx, action).await,
        Command::Knowledge { action } => platform::handle_knowledge(&ctx, action).await,
        Command::Learning { action } => platform::handle_learning(&ctx, action).await,
        Command::Metrics { action } => {
            let method = match action {
                MetricsAction::Summary => Method::MetricsSummary,
                MetricsAction::Flaky => Method::MetricsFlaky,
                MetricsAction::Export => Method::MetricsExport,
            };
            ctx.exec(method, json!({})).await
        }
        Command::MergeQueue { action } => platform::handle_merge_queue(&ctx, action).await,
        Command::Initiative { action } => platform::handle_initiative(&ctx, action).await,
        Command::Adoption { action } => platform::handle_adoption(&ctx, action).await,
        Command::Deployment { action } => platform::handle_deployment(&ctx, action).await,
        Command::Completions { shell } => match completions_script(shell) {
            Ok(script) => CliOutput::ok(script),
            Err(msg) => ctx.render_usage_error("completions", &msg, 2),
        },
        Command::Login { .. } => ctx.render_usage_error(
            "login_requires_binary",
            "Configure `--server <url>` and `--token <tok>`, or use OIDC on a remote server.",
            2,
        ),
        Command::Logout => ctx.render_usage_error(
            "logout_requires_binary",
            "Run `yunta logout` via the `yunta` binary with `--server <url>` or `YUNTA_SERVER`.",
            2,
        ),
        Command::Tui | Command::Mcp => ctx.render_usage_error(
            "interactive_requires_binary",
            "Interactive `tui` and `mcp` commands must be started via the `yunta` binary.",
            2,
        ),
        #[cfg(unix)]
        Command::Practice(_) => ctx.render_usage_error(
            "local_practice_only",
            "Practice needs a local daemon. Omit `--server` and unset `YUNTA_SERVER`.",
            2,
        ),
        #[cfg(unix)]
        Command::Restore { .. } | Command::SessionBridge | Command::SandboxHelper { .. } => ctx
            .render_usage_error(
                "host_local_requires_binary",
                "Host-local commands must be started via the `yunta` binary.",
                2,
            ),
    }
}

/// The CLI process exit code of a preflight report: `0` when it is ok, `2` when the caller fixes
/// an issue by changing the request, `1` when only the machine, the configuration, the policy or
/// the workflow's own definition can.
pub(crate) fn preflight_exit_code(report: &PreflightReport) -> u8 {
    if report.ok() {
        0
    } else if report.issues.iter().any(|issue| issue.kind.caller_error()) {
        2
    } else {
        1
    }
}

/// Formats a successful RPC response via `yunta-render` + `surco-cli`, or raw JSON
/// when `--json` is set.
pub fn format_method_output(
    method: Method,
    val: &Value,
    flags: &GlobalFlags,
    stream: StreamContext,
    graph_format: Option<&str>,
) -> CliOutput {
    let validation_failed = matches!(method, Method::WorkflowCheck | Method::ConfigCheck)
        && val.get("ok").and_then(Value::as_bool) == Some(false);
    let preflight_exit_code = if method == Method::RunPreflight {
        match serde_json::from_value::<PreflightReport>(val.clone()) {
            Ok(report) => Some(preflight_exit_code(&report)),
            Err(_) if val.get("ok").and_then(Value::as_bool) == Some(false) => Some(1),
            Err(_) => None,
        }
    } else {
        None
    };
    let check_failed = (matches!(
        method,
        Method::RunVerify | Method::MergeQueueVerify | Method::InitiativeCheck | Method::PackAudit
    ) && val.get("ok").and_then(Value::as_bool) == Some(false))
        || (method == Method::ProviderProbe
            && serde_json::from_value::<yunta_protocol::methods::ProviderProbeResult>(val.clone())
                .map_or(true, |probe| !probe.ready()));
    let box_exit_code = if method == Method::BoxRun {
        match val.get("exit_code").and_then(Value::as_i64) {
            Some(0) => None,
            Some(code) => Some(u8::try_from(code).ok().filter(|&c| c != 0).unwrap_or(1)),
            // Signal-terminated or unknown exit status from `box.run` must not exit 0.
            None => Some(1),
        }
    } else {
        None
    };
    let exit_code = if let Some(code) = box_exit_code {
        code
    } else if let Some(code) = preflight_exit_code {
        code
    } else if validation_failed {
        2
    } else if check_failed {
        1
    } else {
        0
    };

    if method == Method::WorkflowGraph {
        if matches!(graph_format, Some("mermaid" | "dot")) && (flags.json || flags.tsv) {
            let err = ProtocolError::invalid(
                "conflicting_output_format",
                "`--format mermaid|dot` cannot be combined with `--json` or `--tsv`.",
            );
            return render_error_output_with_code(&err, 2, flags, stream);
        }
        if graph_format == Some("json") {
            let pretty = serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string());
            return CliOutput::ok(format!("{pretty}\n"));
        }
    }

    if flags.json {
        let pretty = serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string());
        return CliOutput {
            stdout: format!("{pretty}\n"),
            stderr: String::new(),
            exit_code,
        };
    }

    if flags.tsv {
        let tsv = format_tsv_output(method, val).unwrap_or_else(|| format_generic_tsv(val));
        return CliOutput {
            stdout: tsv,
            stderr: String::new(),
            exit_code,
        };
    }

    if method == Method::WorkflowGraph {
        if let Ok(graph) = serde_json::from_value::<WorkflowGraphView>(val.clone()) {
            match graph_format {
                Some("mermaid") => {
                    return CliOutput::ok(format!(
                        "{}\n",
                        yunta_render::views::format_graph_mermaid(&graph)
                    ));
                }
                Some("dot") => {
                    return CliOutput::ok(format!(
                        "{}\n",
                        yunta_render::views::format_graph_dot(&graph)
                    ));
                }
                _ => {
                    return CliOutput::ok(draw_doc(
                        &yunta_render::views::render_workflow_graph(&graph),
                        flags,
                        false,
                        stream,
                    ));
                }
            }
        }
    }

    let is_err = exit_code != 0;
    let reading = reading_of(flags, is_err, stream);
    if let Some(doc) = yunta_render::views::render_method_result(method, val, reading) {
        let rendered = draw_doc(&doc, flags, is_err, stream);
        if is_err {
            return CliOutput::err(rendered, exit_code);
        }
        return CliOutput::ok(rendered);
    }

    let pretty = serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string());
    CliOutput {
        stdout: format!("{pretty}\n"),
        stderr: String::new(),
        exit_code,
    }
}

/// Escapes one TSV field (`\\`, `\t`, `\n`, `\r`, and control characters) so records
/// are strictly pipe-safe with literal `\t` column separators and trailing `\n`.
fn escape_tsv_field(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out
}

pub(super) fn tsv_line(fields: &[String]) -> String {
    let escaped: Vec<String> = fields.iter().map(|f| escape_tsv_field(f)).collect();
    format!("{}\n", escaped.join("\t"))
}

/// The prices of a rate, in the order `yunta provider prices --tsv` has them.
const RATE_COLUMNS: [fn(&Rate) -> Usd; 5] = [
    |rate| rate.input,
    |rate| rate.cache_read,
    |rate| rate.cache_write,
    |rate| rate.cache_write_1h,
    |rate| rate.output,
];

/// What `meter` says was used, whole: dollars, then tokens. The dollars are empty when some of
/// the tokens have no price, hidden ones among them: the figure would pass for all of the cost.
fn used_columns(meter: Option<&Meter>) -> [String; 2] {
    let used = meter.map(|meter| meter.spent.plus(meter.in_progress));
    let used = used.unwrap_or_default();
    let cost = match used.unpriced_tokens {
        0 => used.cost.to_string(),
        _ => String::new(),
    };
    [cost, used.tokens.to_string()]
}

/// Formats protocol payloads into deterministic headerless TSV for `--tsv` pipelines.
fn format_tsv_output(method: Method, val: &Value) -> Option<String> {
    match method {
        Method::SettingsList => {
            let directory =
                serde_json::from_value::<yunta_protocol::settings::SettingsDirectory>(val.clone())
                    .ok()?;
            let mut out = String::new();
            for group in directory.items {
                out.push_str(&tsv_line(&[
                    yunta_render::method_views::settings_owner(&group.owner),
                    group.label,
                    group.can_manage.to_string(),
                    group.projects.join(", "),
                ]));
            }
            Some(out)
        }
        Method::SettingsGet => {
            let layer = serde_json::from_value::<yunta_protocol::settings::SharedSettingsSource>(
                val.clone(),
            )
            .ok()?;
            Some(tsv_line(&[
                yunta_render::method_views::settings_owner(&layer.owner),
                layer.revision.to_string(),
                layer.projects.join(", "),
                layer.source,
            ]))
        }
        Method::RunGet
        | Method::RunStart
        | Method::RunStop
        | Method::RunResume
        | Method::RunGrant
        | Method::RunClose
        | Method::RunSync
        | Method::DecisionResolve => {
            let run = runs::run_from_result(method, val)?;
            let status = yunta_render::views::run_word(&run).to_string();
            let req = run.request.as_deref().unwrap_or("");
            Some(tsv_line(&[
                run.id.as_str().to_string(),
                status,
                run.workflow,
                run.revision.to_string(),
                req.to_string(),
            ]))
        }
        Method::RunList => {
            let page = serde_json::from_value::<
                yunta_protocol::views::Page<yunta_protocol::views::RunView>,
            >(val.clone())
            .ok()?;
            let mut out = String::new();
            for run in yunta_render::views::ordered_runs(&page.items) {
                let status = yunta_render::views::run_word(run).to_string();
                let req = run.request.as_deref().unwrap_or("");
                out.push_str(&tsv_line(&[
                    run.id.as_str().to_string(),
                    status,
                    run.workflow.clone(),
                    run.revision.to_string(),
                    req.to_string(),
                ]));
            }
            Some(out)
        }
        Method::WorkflowList => {
            let page = serde_json::from_value::<
                yunta_protocol::views::Page<yunta_protocol::views::WorkflowSummaryView>,
            >(val.clone())
            .ok()?;
            let mut out = String::new();
            for wf in page.items {
                let place = match wf.place {
                    yunta_protocol::views::WorkflowPlace::Project => "project".to_string(),
                    yunta_protocol::views::WorkflowPlace::Person => "person".to_string(),
                    yunta_protocol::views::WorkflowPlace::OtherProject { project } => {
                        format!("project:{project}")
                    }
                };
                out.push_str(&tsv_line(&[
                    wf.name,
                    place,
                    wf.node_count.to_string(),
                    wf.description,
                ]));
            }
            Some(out)
        }
        Method::WorkflowGraph => {
            let graph = serde_json::from_value::<WorkflowGraphView>(val.clone()).ok()?;
            let mut out = String::new();
            for n in graph.nodes {
                out.push_str(&tsv_line(&[
                    "node".to_string(),
                    n.id,
                    n.kind,
                    n.standing
                        .map(|standing| standing.mark().word().to_string())
                        .unwrap_or_default(),
                    n.standby.to_string(),
                ]));
            }
            for e in graph.edges {
                out.push_str(&tsv_line(&[
                    "edge".to_string(),
                    e.from,
                    e.to,
                    e.kind,
                    e.label,
                ]));
            }
            Some(out)
        }
        Method::RunPrune => {
            let res =
                serde_json::from_value::<yunta_protocol::methods::RunPruneResult>(val.clone())
                    .ok()?;
            let action = if res.dry_run { "preview" } else { "pruned" };
            let mut out = String::new();
            for id in res.deleted_runs {
                out.push_str(&tsv_line(&[
                    action.to_string(),
                    id.as_str().to_string(),
                    res.removed_trees.len().to_string(),
                    res.reclaimed_bytes.to_string(),
                ]));
            }
            Some(out)
        }
        Method::DecisionList => {
            let page = serde_json::from_value::<
                yunta_protocol::views::Page<yunta_protocol::views::DecisionSummaryView>,
            >(val.clone())
            .ok()?;
            let mut out = String::new();
            for dec in page.items {
                let state = if dec.open {
                    "open".to_string()
                } else {
                    dec.resolved_option
                        .as_ref()
                        .map(|o| o.as_str().to_string())
                        .unwrap_or_else(|| "resolved".to_string())
                };
                out.push_str(&tsv_line(&[
                    dec.id.as_str().to_string(),
                    yunta_render::views::decision_kind_label(dec.kind).to_string(),
                    dec.node.as_str().to_string(),
                    state,
                    dec.note_count.to_string(),
                ]));
            }
            Some(out)
        }
        Method::DecisionGet => {
            let dec =
                serde_json::from_value::<yunta_protocol::views::DecisionView>(val.clone()).ok()?;
            let state = if dec.open { "open" } else { "resolved" };
            Some(tsv_line(&[
                dec.run.as_str().to_string(),
                dec.id.as_str().to_string(),
                yunta_render::views::decision_kind_label(dec.kind).to_string(),
                dec.node.as_str().to_string(),
                state.to_string(),
                dec.notes.len().to_string(),
            ]))
        }
        Method::DecisionNote => {
            let dec =
                serde_json::from_value::<yunta_protocol::views::DecisionView>(val.clone()).ok()?;
            let mut out = String::new();
            if let Some(last) = dec.notes.last() {
                let (p_start, p_end) = last.passage.map_or((String::new(), String::new()), |p| {
                    (p.start.to_string(), p.end.to_string())
                });
                out.push_str(&tsv_line(&[
                    dec.run.as_str().to_string(),
                    dec.id.as_str().to_string(),
                    last.part.to_string(),
                    p_start,
                    p_end,
                    last.text.clone(),
                ]));
            }
            Some(out)
        }
        Method::RunEvents => {
            let page = serde_json::from_value::<
                yunta_protocol::views::Page<yunta_domain::event::Event>,
            >(val.clone())
            .ok()?;
            let mut out = String::new();
            for ev in page.items {
                out.push_str(&tsv_line(&[
                    ev.seq.get().to_string(),
                    ev.body.kind_name().to_string(),
                    ev.actor.id.as_str().to_string(),
                    ev.at.as_millis().to_string(),
                ]));
            }
            Some(out)
        }
        Method::ProviderPrices => {
            let prices = serde_json::from_value::<ProviderPricesView>(val.clone()).ok()?;
            let line = |model: ModelPriceView| {
                let mut fields = vec![
                    model.provider.to_string(),
                    model.model,
                    tsv_scalar(&json!(model.over_context)),
                    tsv_scalar(&json!(model.source)),
                ];
                fields.extend(RATE_COLUMNS.map(|kind| {
                    let price = model.rate.as_ref().map(kind);
                    price.map_or_else(String::new, |price| price.to_string())
                }));
                tsv_line(&fields)
            };
            Some(prices.models.into_iter().map(line).collect())
        }
        Method::ProviderQuotas => {
            let quotas = serde_json::from_value::<ProviderQuotasView>(val.clone()).ok()?;
            let mut out = String::new();
            for quota in quotas.providers {
                for window in quota.windows {
                    out.push_str(&tsv_line(&[
                        quota.provider.to_string(),
                        window.id,
                        window.used_percent.to_string(),
                        tsv_scalar(&json!(window.resets_at)),
                    ]));
                }
            }
            Some(out)
        }
        Method::WorkflowUsage => {
            let past = serde_json::from_value::<WorkflowUsageView>(val.clone()).ok()?;
            let mut out = String::new();
            for run in past.runs {
                let [cost, tokens] = used_columns(run.meter.as_ref());
                out.push_str(&tsv_line(&[
                    "run".into(),
                    run.run.to_string(),
                    run.status.as_str().into(),
                    cost,
                    tokens,
                ]));
            }
            for step in past.steps {
                for session in step.sessions {
                    let [cost, tokens] = used_columns(session.meter.as_ref());
                    out.push_str(&tsv_line(&[
                        "session".into(),
                        session.run.to_string(),
                        step.node.to_string(),
                        cost,
                        tokens,
                    ]));
                }
            }
            Some(out)
        }
        Method::ProjectList => {
            let page =
                serde_json::from_value::<yunta_protocol::views::Page<String>>(val.clone()).ok()?;
            let mut out = String::new();
            for entry in page.items {
                let (name, path) = entry.split_once('=').unwrap_or((entry.as_str(), ""));
                out.push_str(&tsv_line(&[name.to_string(), path.to_string()]));
            }
            Some(out)
        }
        Method::OrganizationList => {
            let res =
                serde_json::from_value::<yunta_domain::organizations::OrganizationListResult>(
                    val.clone(),
                )
                .ok()?;
            let mut out = String::new();
            for org in res.items {
                out.push_str(&tsv_line(&[
                    org.id,
                    org.name,
                    org.revision.to_string(),
                    org.owners.join(","),
                    org.projects.join(","),
                ]));
            }
            Some(out)
        }
        Method::TeamList => {
            let res =
                serde_json::from_value::<yunta_domain::organizations::TeamListResult>(val.clone())
                    .ok()?;
            let mut out = String::new();
            for team in res.items {
                out.push_str(&tsv_line(&[
                    team.id,
                    team.name,
                    team.organization,
                    team.revision.to_string(),
                    team.members.join(","),
                    team.projects.join(","),
                ]));
            }
            Some(out)
        }
        Method::PackList => {
            let page = serde_json::from_value::<
                yunta_protocol::views::Page<yunta_protocol::views::PackSummary>,
            >(val.clone())
            .ok()?;
            let mut out = String::new();
            for pack in page.items {
                out.push_str(&tsv_line(&[
                    pack.publisher,
                    pack.name,
                    pack.version,
                    pack.source,
                ]));
            }
            Some(out)
        }
        Method::ProviderList | Method::ProviderStatus => {
            let providers =
                serde_json::from_value::<Vec<yunta_protocol::views::ProviderStatusView>>(
                    val.clone(),
                )
                .ok()?;
            let mut out = String::new();
            for p in providers {
                let said = yunta_render::model_picker::words_of_provider(&p);
                out.push_str(&tsv_line(&[
                    p.id,
                    p.binary,
                    said.to_owned(),
                    p.hosts.join(","),
                ]));
            }
            Some(out)
        }
        Method::ProviderProbe => {
            let probe =
                serde_json::from_value::<yunta_protocol::methods::ProviderProbeResult>(val.clone())
                    .ok()?;
            let mut out = String::new();
            for line in probe.plan.lines {
                let (state, last) = match line.problem {
                    Some(problem) => ("problem", problem.fix),
                    None => ("ok", line.detail.unwrap_or_default()),
                };
                out.push_str(&tsv_line(&[
                    "plan".to_string(),
                    line.part.as_str().to_string(),
                    state.to_string(),
                    line.text,
                    last,
                ]));
            }
            for step in probe.proof {
                out.push_str(&tsv_line(&[
                    "proof".to_string(),
                    step.step.as_str().to_string(),
                    step.state.as_str().to_string(),
                    step.text,
                    step.fix.unwrap_or_default(),
                ]));
            }
            out.push_str(&tsv_line(&["verdict".to_string(), probe.verdict]));
            Some(out)
        }
        Method::DaemonStatus => {
            let status =
                serde_json::from_value::<yunta_protocol::views::DaemonStatusView>(val.clone())
                    .ok()?;
            Some(tsv_line(&[
                status.version,
                status.uptime_secs.to_string(),
                status.sandbox_backend,
                status.live_runs.to_string(),
                status.waiting_runs.to_string(),
            ]))
        }
        _ => None,
    }
}

fn tsv_scalar(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .map(tsv_scalar)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(map) => map
            .iter()
            .flat_map(|(key, value)| tsv_pairs(key, value))
            .collect::<Vec<_>>()
            .join(";"),
    }
}

/// `key=value`. What an object holds inside another is `key.inner=value`, so a script that splits a
/// field on `;` and `=` finds each value with its place.
fn tsv_pairs(key: &str, value: &Value) -> Vec<String> {
    match value {
        Value::Object(inner) if !inner.is_empty() => inner
            .iter()
            .flat_map(|(name, value)| tsv_pairs(&format!("{key}.{name}"), value))
            .collect(),
        _ => vec![format!("{key}={}", tsv_scalar(value))],
    }
}

/// Converts arbitrary protocol JSON objects, pages, or arrays into clean headerless
/// tab-separated rows without dumping raw JSON strings into a single column.
fn format_generic_tsv(val: &Value) -> String {
    if let Some(items) = val.get("items").and_then(Value::as_array) {
        return format_generic_tsv_array(items);
    }
    if let Some(arr) = val.as_array() {
        return format_generic_tsv_array(arr);
    }
    if let Some(obj) = val.as_object() {
        let mut out = String::new();
        for (key, value) in obj {
            out.push_str(&tsv_line(&[key.clone(), tsv_scalar(value)]));
        }
        return out;
    }
    tsv_line(&[tsv_scalar(val)])
}

fn format_generic_tsv_array(items: &[Value]) -> String {
    let mut columns: Vec<String> = Vec::new();
    for item in items {
        if let Some(obj) = item.as_object() {
            for key in obj.keys() {
                if !columns.contains(key) {
                    columns.push(key.clone());
                }
            }
        }
    }
    let mut out = String::new();
    for item in items {
        if let Some(obj) = item.as_object() {
            let fields: Vec<String> = columns
                .iter()
                .map(|key| obj.get(key).map(tsv_scalar).unwrap_or_default())
                .collect();
            out.push_str(&tsv_line(&fields));
        } else {
            out.push_str(&tsv_line(&[tsv_scalar(item)]));
        }
    }
    out
}

/// Builds a clean [`ProtocolError`] for an unreadable local file without leaking raw OS error codes.
pub(crate) fn unreadable_file_error(path: &Path, err: &std::io::Error) -> ProtocolError {
    tracing::warn!(path = %path.display(), error = %err, "cannot read local file");
    if err.kind() == std::io::ErrorKind::NotFound {
        ProtocolError::new(
            ErrorCode::NotFound,
            Some("file_not_found"),
            format!(
                "Cannot read `{}` because it does not exist.",
                path.display()
            ),
        )
        .with_fix("Verify the file path and try again.")
    } else {
        ProtocolError::new(
            ErrorCode::Unavailable,
            Some("unreadable_file"),
            format!("Cannot read `{}`.", path.display()),
        )
        .with_fix("Check file permissions and try again.")
    }
}

/// Renders a [`ProtocolError`] to [`CliOutput`] honoring `--json`, `--verbose`, color, and TTY width.
#[must_use]
pub fn render_error_output(
    err: &ProtocolError,
    flags: &GlobalFlags,
    stream: StreamContext,
) -> CliOutput {
    let code = match (PreflightReport::of_refusal(err), err.code) {
        (Some(report), _) => preflight_exit_code(&report),
        (None, ErrorCode::Invalid | ErrorCode::Conflict) => 2,
        (None, _) => 1,
    };
    render_error_output_with_code(err, code, flags, stream)
}

/// Renders a [`ProtocolError`] to [`CliOutput`] with an explicit exit code, honoring `--json`,
/// `--verbose`, color, and TTY width.
#[must_use]
pub fn render_error_output_with_code(
    err: &ProtocolError,
    exit_code: u8,
    flags: &GlobalFlags,
    stream: StreamContext,
) -> CliOutput {
    if flags.json {
        CliOutput::json_error(err, exit_code)
    } else {
        let mut doc = yunta_render::views::render_error(err);
        if flags.verbose {
            let presented = yunta_render::views::present_error(err);
            for line in presented.technical.copy_text().lines() {
                doc = doc.with(surco_core::Block::Paragraph {
                    role: surco_tokens::TypeRole::Body,
                    wrap: surco_core::WrapMode::Wrap,
                    content: surco_core::RichText::toned(surco_tokens::Tone::Muted, line),
                });
            }
        }
        let rendered = draw_doc(&doc, flags, true, stream);
        CliOutput::err(rendered, exit_code)
    }
}

/// Default terminal row count assumed when only column width is known.
const DEFAULT_CLI_ROWS: u16 = 24;

/// Renders a Surco [`Document`] using real TTY detection, terminal width, and `--color`.
#[must_use]
pub fn draw_doc(
    doc: &Document,
    flags: &GlobalFlags,
    is_stderr: bool,
    stream: StreamContext,
) -> String {
    let terminal = terminal_of(flags, is_stderr, stream);
    let doc = yunta_render::columns::fitted(doc, usize::from(terminal.width()));
    let rendered = yunta_render::columns::plain_spaces(&terminal.draw(&doc));
    if rendered.is_empty() || rendered.ends_with('\n') {
        rendered
    } else {
        format!("{rendered}\n")
    }
}

/// When a page of this command is read, and in how many columns.
fn reading_of(flags: &GlobalFlags, is_stderr: bool, stream: StreamContext) -> Reading {
    let now = Timestamp::from_millis(jiff::Timestamp::now().as_millisecond());
    let width = terminal_of(flags, is_stderr, stream).width();
    Reading::at(now).in_columns(usize::from(width))
}

/// The terminal a page of this command goes to.
fn terminal_of(flags: &GlobalFlags, is_stderr: bool, stream: StreamContext) -> Terminal {
    let measured = stream
        .measured_columns
        .and_then(|c| u16::try_from(c).ok())
        .filter(|&c| c > 0)
        .map(|cols| (cols, DEFAULT_CLI_ROWS));
    let glyphs_override = flags.glyphs;
    let env = TerminalEnv::from_lookup_with_size(
        |k| {
            if k == YUNTA_ENV_NAMES.glyphs {
                if let Some(g) = glyphs_override {
                    return Some(match g {
                        surco_term::GlyphSet::Ascii => "ascii".to_string(),
                        surco_term::GlyphSet::Unicode => "unicode".to_string(),
                    });
                }
            }
            stream.env_var(k)
        },
        &YUNTA_ENV_NAMES,
        stream.stdout_tty,
        stream.stderr_tty,
        measured,
    );
    let tty = if is_stderr {
        stream.stderr_tty
    } else {
        stream.stdout_tty
    };
    Terminal::from_env(&env, tty, flags.color)
}

/// Service label registered with `launchd` and `systemd` user managers.
#[cfg(unix)]
pub const DAEMON_SERVICE_LABEL: &str = "dev.yunta.daemon";

/// Environment variable injected by Yunta's generated launchd plist and systemd user
/// service unit so `yunta daemon start` detects supervisor launches without false
/// positives from inherited `INVOCATION_ID` or GUI `XPC_SERVICE_NAME` values.
#[cfg(unix)]
pub const DAEMON_SUPERVISED_ENV: &str = "YUNTA_SUPERVISED";

/// Fallback `PATH` embedded into user service manifests when the installer's `PATH` is empty.
#[cfg(unix)]
pub const FALLBACK_SERVICE_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin";

/// Parameters describing the local user service manifest for `yunta daemon install`.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
pub struct DaemonServiceSpec<'a> {
    pub bin: &'a std::path::Path,
    pub socket: &'a std::path::Path,
    pub working_dir: &'a std::path::Path,
    pub home: &'a std::path::Path,
    pub path_env: &'a str,
    pub log_file: &'a std::path::Path,
}

/// Resolves a stable executable path for user service manifests so package-manager upgrades
/// (such as Homebrew moving `/opt/homebrew/Cellar/yunta/<ver>/bin/yunta`) do not break
/// installed units when a stable symlink (such as `/opt/homebrew/bin/yunta`) points to the
/// same binary.
#[cfg(unix)]
#[must_use]
pub fn resolve_stable_service_binary(
    current_exe: &std::path::Path,
    argv0: Option<&std::ffi::OsStr>,
    path_env: Option<&str>,
) -> std::path::PathBuf {
    let Ok(canon_exe) = std::fs::canonicalize(current_exe) else {
        return current_exe.to_path_buf();
    };
    let exe_name = current_exe
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_else(|| std::ffi::OsString::from("yunta"));

    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Some(arg0) = argv0 {
        let p = std::path::Path::new(arg0);
        if p.is_absolute() {
            candidates.push(p.to_path_buf());
        } else if p.components().count() > 1 {
            if let Ok(cwd) = std::env::current_dir() {
                candidates.push(cwd.join(p));
            }
        }
    }
    if let Some(raw_path) = path_env {
        for dir in std::env::split_paths(raw_path) {
            if dir.is_absolute() {
                candidates.push(dir.join(&exe_name));
            }
        }
    }
    for fixed in [
        std::path::Path::new("/opt/homebrew/bin"),
        std::path::Path::new("/usr/local/bin"),
    ] {
        candidates.push(fixed.join(&exe_name));
    }

    for cand in candidates {
        if cand == current_exe {
            continue;
        }
        if let Ok(canon_cand) = std::fs::canonicalize(&cand) {
            if canon_cand == canon_exe {
                // Prefer a symlinked stable entry point over a dereferenced Cellar/versioned target.
                if std::fs::symlink_metadata(&cand).is_ok_and(|m| m.file_type().is_symlink()) {
                    return cand;
                }
            }
        }
    }
    current_exe.to_path_buf()
}

/// Renders a launchd XML plist for `yunta daemon install` via `plist` with explicit
/// `WorkingDirectory`, `EnvironmentVariables` (`HOME`, `PATH`), log paths, and `KeepAlive`.
#[cfg(unix)]
pub fn daemon_launchd_plist_with_spec(spec: &DaemonServiceSpec<'_>) -> Result<String, String> {
    let bin_s = spec.bin.display().to_string();
    let sock_s = spec.socket.display().to_string();
    let wd_s = spec.working_dir.display().to_string();
    let home_s = spec.home.display().to_string();
    let log_s = spec.log_file.display().to_string();
    let path_s = if spec.path_env.trim().is_empty() {
        FALLBACK_SERVICE_PATH
    } else {
        spec.path_env
    };
    if [&bin_s, &sock_s, &wd_s, &home_s, &log_s]
        .into_iter()
        .any(|s| s.chars().any(char::is_control))
        || path_s.chars().any(char::is_control)
    {
        return Err(
            "service manifest paths and environment cannot contain control characters".to_string(),
        );
    }

    let mut env_dict = plist::Dictionary::new();
    env_dict.insert("HOME".to_string(), plist::Value::String(home_s));
    env_dict.insert("PATH".to_string(), plist::Value::String(path_s.to_string()));
    env_dict.insert(
        DAEMON_SUPERVISED_ENV.to_string(),
        plist::Value::String("1".to_string()),
    );

    let mut dict = plist::Dictionary::new();
    dict.insert(
        "Label".to_string(),
        plist::Value::String(DAEMON_SERVICE_LABEL.to_string()),
    );
    dict.insert(
        "ProgramArguments".to_string(),
        plist::Value::Array(vec![
            plist::Value::String(bin_s),
            plist::Value::String("daemon".to_string()),
            plist::Value::String("start".to_string()),
            plist::Value::String("--socket".to_string()),
            plist::Value::String(sock_s),
        ]),
    );
    dict.insert("WorkingDirectory".to_string(), plist::Value::String(wd_s));
    dict.insert(
        "EnvironmentVariables".to_string(),
        plist::Value::Dictionary(env_dict),
    );
    dict.insert(
        "StandardOutPath".to_string(),
        plist::Value::String(log_s.clone()),
    );
    dict.insert("StandardErrorPath".to_string(), plist::Value::String(log_s));
    // `KeepAlive: true` keeps supervisor-aware upgrades coherent: when an updated CLI triggers
    // `daemon.stop { only_if_idle: true }`, launchd immediately respawns the updated binary at
    // the stable symlink path (`RespawnedBySupervisor`).
    dict.insert("KeepAlive".to_string(), plist::Value::Boolean(true));
    dict.insert("RunAtLoad".to_string(), plist::Value::Boolean(true));

    let mut buf = Vec::new();
    plist::Value::Dictionary(dict)
        .to_writer_xml(&mut buf)
        .map_err(|err| format!("failed serializing launchd plist: {err}"))?;
    if !buf.ends_with(b"\n") {
        buf.push(b'\n');
    }
    String::from_utf8(buf).map_err(|err| format!("launchd plist is not UTF-8: {err}"))
}

/// Renders a launchd XML plist for `yunta daemon install` using the current user's
/// `$HOME`, `$PATH`, and default service log path.
#[cfg(unix)]
pub fn daemon_launchd_plist(
    bin: &std::path::Path,
    socket: &std::path::Path,
) -> Result<String, String> {
    let home = default_service_home_dir();
    let log_file = crate::default_data_dir().join("logs").join("service.log");
    let path_env = std::env::var("PATH").unwrap_or_else(|_| FALLBACK_SERVICE_PATH.to_string());
    daemon_launchd_plist_with_spec(&DaemonServiceSpec {
        bin,
        socket,
        working_dir: &home,
        home: &home,
        path_env: &path_env,
        log_file: &log_file,
    })
}

/// Renders a systemd user service unit with `systemd.syntax(7)` escaping, explicit
/// `WorkingDirectory`, `HOME`/`PATH`, append log routing, and `Restart=always` aligned with
/// supervisor-aware daemon upgrades.
#[cfg(unix)]
pub fn daemon_systemd_unit_with_spec(spec: &DaemonServiceSpec<'_>) -> Result<String, String> {
    let bin_s = spec.bin.display().to_string();
    let sock_s = spec.socket.display().to_string();
    let wd_s = spec.working_dir.display().to_string();
    let home_s = spec.home.display().to_string();
    let log_s = spec.log_file.display().to_string();
    let path_s = if spec.path_env.trim().is_empty() {
        FALLBACK_SERVICE_PATH
    } else {
        spec.path_env
    };
    if [&bin_s, &sock_s, &wd_s, &home_s, &log_s]
        .into_iter()
        .any(|s| s.chars().any(char::is_control))
        || path_s.chars().any(char::is_control)
    {
        return Err(
            "service manifest paths and environment cannot contain control characters".to_string(),
        );
    }
    if [&wd_s, &log_s].into_iter().any(|s| {
        s.ends_with('\\') || s.starts_with(char::is_whitespace) || s.ends_with(char::is_whitespace)
    }) {
        return Err(
            "systemd service working directory and log path cannot end with `\\` or have leading/trailing whitespace"
                .to_string(),
        );
    }
    let bin_arg = escape_systemd_exec_arg(&bin_s);
    let socket_arg = escape_systemd_exec_arg(&sock_s);
    let wd_arg = escape_systemd_unit_path(&wd_s);
    let home_env = escape_systemd_env_pair("HOME", &home_s);
    let path_env = escape_systemd_env_pair("PATH", path_s);
    let supervised_env = escape_systemd_env_pair(DAEMON_SUPERVISED_ENV, "1");
    let log_arg = escape_systemd_unit_path(&log_s);
    Ok(format!(
        "[Unit]\nDescription=Yunta local daemon\nStartLimitIntervalSec=30\nStartLimitBurst=5\n\n[Service]\nExecStart={bin_arg} daemon start --socket {socket_arg}\nWorkingDirectory={wd_arg}\nEnvironment={home_env}\nEnvironment={path_env}\nEnvironment={supervised_env}\nStandardOutput=append:{log_arg}\nStandardError=append:{log_arg}\nRestart=always\nRestartSec=1\n\n[Install]\nWantedBy=default.target\n"
    ))
}

/// Renders a systemd user service unit using the current user's `$HOME`, `$PATH`,
/// and default service log path.
#[cfg(unix)]
pub fn daemon_systemd_unit(
    bin: &std::path::Path,
    socket: &std::path::Path,
) -> Result<String, String> {
    let home = default_service_home_dir();
    let log_file = crate::default_data_dir().join("logs").join("service.log");
    let path_env = std::env::var("PATH").unwrap_or_else(|_| FALLBACK_SERVICE_PATH.to_string());
    daemon_systemd_unit_with_spec(&DaemonServiceSpec {
        bin,
        socket,
        working_dir: &home,
        home: &home,
        path_env: &path_env,
        log_file: &log_file,
    })
}

#[cfg(unix)]
fn default_service_home_dir() -> std::path::PathBuf {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            crate::default_person_dir()
                .parent()
                .map(std::path::Path::to_path_buf)
        })
        .unwrap_or_else(std::env::temp_dir)
}

#[cfg(unix)]
fn escape_systemd_exec_arg(raw: &str) -> String {
    let needs_quoting = raw.is_empty()
        || raw.chars().any(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\'' | '\\' | ';' | '$' | '%' | '&' | '|' | '<' | '>' | '`' | '*' | '?'
                )
        });
    let mut escaped = String::with_capacity(raw.len() + 2);
    if needs_quoting {
        escaped.push('"');
    }
    for ch in raw.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '%' => escaped.push_str("%%"),
            '$' => escaped.push_str("$$"),
            c => escaped.push(c),
        }
    }
    if needs_quoting {
        escaped.push('"');
    }
    escaped
}

#[cfg(unix)]
fn escape_systemd_unit_path(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch == '%' {
            out.push_str("%%");
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(unix)]
fn escape_systemd_env_pair(key: &str, val: &str) -> String {
    let mut out = String::with_capacity(key.len() + val.len() + 4);
    out.push('"');
    out.push_str(key);
    out.push('=');
    for ch in val.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Renders a local service unit manifest for `yunta daemon install` (launchd XML
/// plist on macOS, escaped systemd user unit on Linux).
#[cfg(unix)]
pub fn daemon_install_manifest_with_spec(spec: &DaemonServiceSpec<'_>) -> Result<String, String> {
    if cfg!(target_os = "macos") {
        daemon_launchd_plist_with_spec(spec)
    } else {
        daemon_systemd_unit_with_spec(spec)
    }
}

/// Renders a local service unit manifest using the current user's `$HOME`, `$PATH`,
/// and default service log path.
#[cfg(unix)]
pub fn daemon_install_manifest(
    bin: &std::path::Path,
    socket: &std::path::Path,
) -> Result<String, String> {
    if cfg!(target_os = "macos") {
        daemon_launchd_plist(bin, socket)
    } else {
        daemon_systemd_unit(bin, socket)
    }
}

#[cfg(test)]
mod box_run_exit_tests {
    use super::*;

    #[test]
    fn box_run_signal_termination_without_exit_code_exits_nonzero() {
        let flags = GlobalFlags {
            json: true,
            tsv: false,
            color: ColorWhen::Never,
            glyphs: None,
            socket: None,
            server: None,
            token: None,
            no_tui: false,
            verbose: false,
        };
        let stream = StreamContext {
            stdout_tty: false,
            stderr_tty: false,
            measured_columns: Some(80),
            env_lookup: None,
        };
        let signaled = format_method_output(
            Method::BoxRun,
            &json!({
                "exit_code": null,
                "stdout": "",
                "stderr": "killed",
                "backend": "seatbelt"
            }),
            &flags,
            stream,
            None,
        );
        assert_eq!(
            signaled.exit_code, 1,
            "signal-terminated box.run (`exit_code: null`) must exit non-zero"
        );
        let ok = format_method_output(
            Method::BoxRun,
            &json!({
                "exit_code": 0,
                "stdout": "ok\n",
                "stderr": "",
                "backend": "seatbelt"
            }),
            &flags,
            stream,
            None,
        );
        assert_eq!(ok.exit_code, 0);
    }
}
