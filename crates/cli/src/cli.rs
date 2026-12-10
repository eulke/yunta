//! Complete `clap` command grammar and `clap_complete` shell completion
//! generator for the `yunta` CLI.

use std::path::PathBuf;

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use surco_cli::ColorWhen;

/// Yunta: a workflow engine for software teams working with coding agents.
#[derive(Debug, Clone, Parser)]
#[command(name = "yunta", version, about, long_about = None)]
pub struct Cli {
    /// Subcommand to execute; omit on a terminal to open the interactive TUI.
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Print the raw protocol JSON view instead of formatted output.
    #[arg(long, global = true)]
    pub json: bool,

    /// When to color terminal output (`auto`, `always`, or `never`).
    #[arg(long, global = true, value_enum, default_value_t = ColorArg::Auto)]
    pub color: ColorArg,

    /// Local daemon Unix socket path (overrides `YUNTA_SOCKET`).
    #[arg(long, global = true, value_name = "PATH")]
    pub socket: Option<String>,

    /// Remote Yunta server endpoint (overrides `YUNTA_SERVER`).
    #[arg(long, global = true, value_name = "URL")]
    pub server: Option<String>,

    /// Bearer token for authenticating to a remote server (overrides `YUNTA_TOKEN`).
    #[arg(long, global = true, value_name = "TOKEN")]
    pub token: Option<String>,
}

impl Cli {
    /// Extracts the global client flags from the parsed invocation.
    #[must_use]
    pub fn global_flags(&self) -> GlobalFlags {
        GlobalFlags {
            json: self.json,
            color: self.color.into(),
            socket: self.socket.clone(),
            server: self.server.clone(),
            token: self.token.clone(),
        }
    }
}

/// Global client flags accepted anywhere on the command line.
#[derive(Debug, Clone)]
pub struct GlobalFlags {
    pub json: bool,
    pub color: ColorWhen,
    pub socket: Option<String>,
    pub server: Option<String>,
    pub token: Option<String>,
}

/// Color output preference for `--color`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum ColorArg {
    #[default]
    Auto,
    Always,
    Never,
}

impl From<ColorArg> for ColorWhen {
    fn from(value: ColorArg) -> Self {
        match value {
            ColorArg::Auto => Self::Auto,
            ColorArg::Always => Self::Always,
            ColorArg::Never => Self::Never,
        }
    }
}

/// Starter workflow shape for `yunta new`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum WorkflowShape {
    #[default]
    #[value(name = "one-node")]
    OneNode,
    #[value(name = "lint-fix")]
    LintFix,
    Tasks,
}

impl WorkflowShape {
    /// Canonical shape name string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OneNode => "one-node",
            Self::LintFix => "lint-fix",
            Self::Tasks => "tasks",
        }
    }
}

/// Output format for `yunta graph`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum GraphFormat {
    #[default]
    Diagram,
    Mermaid,
    Dot,
}

/// Static check profile for `yunta check`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum CheckProfileArg {
    #[default]
    Standard,
    #[value(name = "untrusted-safe")]
    UntrustedSafe,
}

impl CheckProfileArg {
    /// Canonical wire profile string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::UntrustedSafe => "untrusted-safe",
        }
    }
}

/// Gate asking override for `yunta run --ask`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AskArg {
    #[value(name = "when-needed")]
    WhenNeeded,
    Always,
}

/// Cap kind accepted by `yunta grant` and `yunta resume --grant`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum CapArg {
    #[default]
    Tokens,
    Visits,
    #[value(name = "wall_time", alias = "wall-time")]
    WallTime,
}

impl CapArg {
    /// Canonical wire cap name matching `RunGrantParams.cap`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tokens => "tokens",
            Self::Visits => "visits",
            Self::WallTime => "wall_time",
        }
    }
}

/// Configuration layer scope for `yunta config save` and `yunta check --config`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum ConfigScopeArg {
    #[default]
    Project,
    Person,
}

impl ConfigScopeArg {
    /// Canonical wire scope string matching `ConfigSaveParams.scope`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Person => "person",
        }
    }
}

/// Role argument for `yunta token create`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum RoleArg {
    #[default]
    Viewer,
    Runner,
    Approver,
    Admin,
    Worker,
    #[value(name = "bridge_relay", alias = "bridge-relay")]
    BridgeRelay,
    Deployer,
}

impl RoleArg {
    /// Canonical wire role string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Runner => "runner",
            Self::Approver => "approver",
            Self::Admin => "admin",
            Self::Worker => "worker",
            Self::BridgeRelay => "bridge_relay",
            Self::Deployer => "deployer",
        }
    }
}

/// Token purpose for `yunta token create`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum TokenPurposeArg {
    #[default]
    Service,
    #[value(name = "gate_link", alias = "gate-link")]
    GateLink,
    Web,
}

impl TokenPurposeArg {
    /// Canonical wire purpose string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Service => "service",
            Self::GateLink => "gate_link",
            Self::Web => "web",
        }
    }
}

/// Schedule overlap policy for `yunta schedule set`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum ScheduleOverlapArg {
    #[default]
    Skip,
    Queue,
    Allow,
}

impl ScheduleOverlapArg {
    /// Canonical wire overlap string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Queue => "queue",
            Self::Allow => "allow",
        }
    }
}

/// Schedule catchup policy for `yunta schedule set`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum ScheduleCatchupArg {
    #[default]
    Skip,
    Once,
}

impl ScheduleCatchupArg {
    /// Canonical wire catchup string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Once => "once",
        }
    }
}

/// Deployment outcome for `yunta deployment status`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum DeploymentOutcomeArg {
    #[default]
    Deployed,
    #[value(name = "rolled_back", alias = "rolled-back")]
    RolledBack,
    Failed,
}

impl DeploymentOutcomeArg {
    /// Canonical wire outcome string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deployed => "deployed",
            Self::RolledBack => "rolled_back",
            Self::Failed => "failed",
        }
    }
}

/// Shell target for `yunta completions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    #[value(name = "powershell", alias = "pwsh")]
    PowerShell,
    Elvish,
}

impl From<CompletionShell> for Shell {
    fn from(value: CompletionShell) -> Self {
        match value {
            CompletionShell::Bash => Self::Bash,
            CompletionShell::Zsh => Self::Zsh,
            CompletionShell::Fish => Self::Fish,
            CompletionShell::PowerShell => Self::PowerShell,
            CompletionShell::Elvish => Self::Elvish,
        }
    }
}

/// Validated `KEY=VALUE` pair for repeatable CLI flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyValue {
    pub key: String,
    pub value: String,
}

/// Parses a `KEY=VALUE` flag argument, rejecting missing `=` or empty keys.
pub fn parse_key_value(raw: &str) -> Result<KeyValue, String> {
    let Some((key, value)) = raw.split_once('=') else {
        return Err(format!("expected `KEY=VALUE`, got `{raw}`"));
    };
    if key.trim().is_empty() {
        return Err(format!("empty key in `{raw}`"));
    }
    Ok(KeyValue {
        key: key.to_string(),
        value: value.to_string(),
    })
}

/// All top-level commands of the `yunta` CLI.
#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Prepare the repository for Yunta.
    Init {
        /// Overwrite existing config and starter pack.
        #[arg(short, long)]
        force: bool,
    },

    /// Manage registered projects.
    Project {
        #[command(subcommand)]
        action: ProjectAction,
    },

    /// Create a workflow from a skeleton.
    New {
        /// Workflow name without `.yaml` extension.
        workflow: String,
        /// Skeleton shape to generate.
        #[arg(long, value_enum, default_value_t = WorkflowShape::OneNode)]
        shape: WorkflowShape,
        /// Overwrite an existing workflow via checked save.
        #[arg(short, long)]
        force: bool,
        /// Save in the personal layer (`~/.yunta/workflows`).
        #[arg(short, long, conflicts_with = "project")]
        global: bool,
        /// Save in another registered project.
        #[arg(long, value_name = "NAME")]
        project: Option<String>,
    },

    /// Show a workflow's inputs, gates, and revision.
    Show {
        /// Workflow name or `publisher/workflow` ref.
        workflow: String,
        /// Read from the personal layer (`~/.yunta/workflows`).
        #[arg(short, long, conflicts_with = "project")]
        global: bool,
        /// Read from another registered project.
        #[arg(long, value_name = "NAME")]
        project: Option<String>,
    },

    /// Check a workflow or config file without running.
    Check(CheckArgs),

    /// Show a workflow's dependency graph.
    Graph {
        /// Workflow name to graph.
        workflow: String,
        /// Paint the graph with a run's live node states.
        #[arg(long, value_name = "RUN")]
        run: Option<String>,
        /// Output format (`diagram`, `mermaid`, or `dot`).
        #[arg(short = 'f', long, value_enum, default_value_t = GraphFormat::Diagram)]
        format: GraphFormat,
    },

    /// List discoverable workflows or recorded runs.
    List {
        /// List runs instead of workflows.
        #[arg(short, long)]
        runs: bool,
        /// Include finished and closed runs.
        #[arg(short, long)]
        all: bool,
    },

    /// Start a workflow run.
    Run(RunArgs),

    /// Show where a run stands.
    Status {
        /// Run id or prefix.
        run: String,
        /// Follow run updates until completion.
        #[arg(short, long)]
        follow: bool,
        /// Inspect a specific node path.
        #[arg(long, value_name = "NODE")]
        node: Option<String>,
    },

    /// Inspect, annotate, or resolve a waiting decision.
    Decide(DecideArgs),

    /// Steer or interrupt a live session.
    Say {
        /// Run id.
        run: String,
        /// Interrupt the active session turn.
        #[arg(long)]
        interrupt: bool,
        /// Target a specific session id.
        #[arg(long, value_name = "SESSION")]
        session: Option<String>,
        /// Message text to deliver to the session.
        #[arg(value_name = "MESSAGE")]
        message: Vec<String>,
    },

    /// Stop a running or waiting run.
    Stop {
        /// Run id.
        run: String,
    },

    /// Resume a stopped run.
    Resume {
        /// Run id.
        run: String,
        /// Grant additional cap units before resuming.
        #[arg(long, value_name = "AMOUNT")]
        grant: Option<u64>,
        /// Cap kind for `--grant` (`tokens`, `visits`, `wall_time`).
        #[arg(long, value_enum, default_value_t = CapArg::Tokens)]
        cap: CapArg,
        /// Override runner name on resume.
        #[arg(long, value_name = "RUNNER")]
        runner: Option<String>,
    },

    /// Raise a cap on a live or stopped run.
    Grant {
        /// Run id.
        run: String,
        /// Additional cap units to grant.
        amount: u64,
        /// Cap kind (`tokens`, `visits`, or `wall_time`).
        #[arg(long, value_enum, default_value_t = CapArg::Tokens)]
        cap: CapArg,
    },

    /// Close a run without finishing.
    Close {
        /// Run id.
        run: String,
    },

    /// Query the forge now for a run's pull request.
    Sync {
        /// Run id.
        run: String,
    },

    /// Show the receipt of a run.
    Receipt {
        /// Run id.
        run: String,
    },

    /// Verify a run receipt or merge queue item.
    Verify {
        /// Run id to verify.
        #[arg(required_unless_present = "queue_item", conflicts_with = "queue_item")]
        run: Option<String>,
        /// Verify a merge queue rejudgment receipt instead.
        #[arg(long, value_name = "ITEM_ID")]
        queue_item: Option<String>,
    },

    /// Show token and wall-clock statistics.
    Stats {
        /// Optional run id to inspect.
        run: Option<String>,
        /// Filter statistics by workflow name.
        #[arg(short, long, value_name = "WORKFLOW")]
        workflow: Option<String>,
    },

    /// Inspect run events or the public event stream.
    Events(EventsArgs),

    /// Open the web workspace in a browser.
    Open {
        /// Optional run id to open directly.
        run: Option<String>,
    },

    /// Manage installed workflow packs.
    Pack {
        #[command(subcommand)]
        action: PackAction,
    },

    /// Inspect configured coding agent providers.
    Provider {
        #[command(subcommand)]
        action: ProviderAction,
    },

    /// Show or save Yunta configuration.
    Config {
        #[command(subcommand)]
        action: Option<ConfigAction>,
    },

    /// Manage recurring workflow schedules.
    Schedule {
        #[command(subcommand)]
        action: ScheduleAction,
    },

    /// Manage outbound signed webhooks.
    Webhook {
        #[command(subcommand)]
        action: WebhookAction,
    },

    /// Inspect or save organization policy.
    Policy {
        #[command(subcommand)]
        action: Option<PolicyAction>,
    },

    /// Export protocol authorization audit logs.
    Audit {
        #[command(subcommand)]
        action: AuditAction,
    },

    /// Check daemon health, sandbox, and providers.
    Doctor {
        /// Spend one turn per runner to prove login works.
        #[arg(long)]
        session: bool,
        /// Rebuild read projections from the event log.
        #[arg(long)]
        rebuild: bool,
        /// Run a command inside the project confinement box.
        #[arg(long = "box")]
        box_mode: bool,
        /// Command and arguments executed by `--box`.
        #[arg(last = true, value_name = "CMD")]
        command: Vec<String>,
    },

    /// Reclaim stale worktrees and unreferenced blobs.
    Gc {
        /// Report what would be removed without deleting.
        #[arg(long)]
        dry_run: bool,
    },

    /// Build a redacted diagnostic bundle.
    Diagnose {
        /// Optional run id to include event kinds for.
        run: Option<String>,
    },

    /// Back up daemon database and objects.
    Backup {
        /// Destination directory on the daemon host.
        destination: PathBuf,
    },

    /// Restore a backup while the daemon is stopped.
    #[cfg(unix)]
    Restore {
        /// Backup directory containing `yunta.db`.
        source: PathBuf,
    },

    /// Manage the local or remote Yunta daemon.
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },

    /// Manage remote server access tokens.
    Token {
        #[command(subcommand)]
        action: TokenAction,
    },

    /// Show JSON schemas for workflow documents.
    Schema {
        /// Optional document kind name.
        document: Option<String>,
    },

    /// Preview workspace branch and worktree naming.
    Workspace {
        #[command(subcommand)]
        action: WorkspaceAction,
    },

    /// Submit normalized inbound work items.
    Ingest {
        #[command(subcommand)]
        action: IngestAction,
    },

    /// Inspect and query federated knowledge sources.
    Knowledge {
        #[command(subcommand)]
        action: KnowledgeAction,
    },

    /// Manage continuous learning signals and proposals.
    Learning {
        #[command(subcommand)]
        action: LearningAction,
    },

    /// Query factory health metrics and flaky tests.
    Metrics {
        #[command(subcommand)]
        action: MetricsAction,
    },

    /// Manage the PR-only merge queue.
    #[command(name = "merge-queue", visible_alias = "queue")]
    MergeQueue {
        #[command(subcommand)]
        action: MergeQueueAction,
    },

    /// Manage multi-repository initiatives.
    Initiative {
        #[command(subcommand)]
        action: InitiativeAction,
    },

    /// Inspect or promote gradual adoption levels.
    Adoption {
        #[command(subcommand)]
        action: AdoptionAction,
    },

    /// Report deployment outcomes for adoption checks.
    Deployment {
        #[command(subcommand)]
        action: DeploymentAction,
    },

    /// Open the interactive terminal interface.
    Tui,

    /// Run the control MCP server over stdio.
    Mcp,

    /// Authenticate with a remote Yunta server.
    Login {
        /// OIDC issuer URL (optional when server advertises one).
        #[arg(long, value_name = "URL")]
        issuer: Option<String>,
        /// OIDC client identifier.
        #[arg(long, value_name = "ID")]
        client_id: Option<String>,
    },

    /// Run a forge or chat bridge daemon.
    #[cfg(unix)]
    Bridge {
        #[command(subcommand)]
        target: BridgeTarget,
    },

    /// Generate shell completion scripts.
    Completions {
        /// Target shell (`bash`, `zsh`, `fish`, `powershell`, `elvish`).
        #[arg(value_enum)]
        shell: CompletionShell,
    },

    /// Internal stdio-to-socket MCP bridge for confined sessions.
    #[cfg(unix)]
    #[command(name = "session-bridge", hide = true)]
    SessionBridge,

    /// Internal Linux confinement proxy forwarder helper.
    #[cfg(unix)]
    #[command(name = "sandbox-helper", hide = true)]
    SandboxHelper {
        /// Unix socket path connected to the host egress proxy.
        #[arg(long, value_name = "PATH")]
        proxy_socket: PathBuf,
        /// Per-session proxy authentication token.
        #[arg(long, value_name = "TOKEN")]
        proxy_token: String,
        /// Confined child command and arguments.
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
}

/// Arguments for `yunta check`.
#[derive(Debug, Clone, Args)]
pub struct CheckArgs {
    /// Workflow name or path to a workflow YAML file.
    #[arg(required_unless_present = "config", conflicts_with = "config")]
    pub workflow: Option<String>,
    /// Check a configuration YAML file instead of a workflow.
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// Configuration scope used with `--config` (`project` or `person`).
    #[arg(long, value_enum)]
    pub scope: Option<ConfigScopeArg>,
    /// Static verification profile (`standard` or `untrusted-safe`).
    #[arg(long, value_enum, default_value_t = CheckProfileArg::Standard)]
    pub profile: CheckProfileArg,
}

/// Arguments for `yunta run`.
#[derive(Debug, Clone, Args)]
pub struct RunArgs {
    /// Workflow name or `publisher/workflow` ref.
    pub workflow: String,
    /// Optional work request prompt.
    pub request: Option<String>,
    /// Workflow input as `KEY=VALUE` or `KEY=@file`.
    #[arg(short = 'i', long = "input", value_name = "KEY=VALUE", value_parser = parse_key_value)]
    pub inputs: Vec<KeyValue>,
    /// Pre-answer a gate option as `GATE=OPTION`.
    #[arg(short = 'g', long = "gate", value_name = "GATE=OPTION", value_parser = parse_key_value)]
    pub gates: Vec<KeyValue>,
    /// Override gate asking policy (`when-needed` or `always`).
    #[arg(long, value_enum)]
    pub ask: Option<AskArg>,
    /// Git ref to use as the run base commit.
    #[arg(long, value_name = "REF")]
    pub base: Option<String>,
    /// Include uncommitted working tree changes.
    #[arg(long)]
    pub with_changes: bool,
    /// Override a runner mapping as `ROLE=RUNNER`.
    #[arg(long = "runner", value_name = "ROLE=RUNNER", value_parser = parse_key_value)]
    pub runners: Vec<KeyValue>,
    /// Start the run and return immediately.
    #[arg(short, long)]
    pub detach: bool,
    /// Idempotency key for deduplicating retries.
    #[arg(long, value_name = "KEY")]
    pub idempotency_key: Option<String>,
}

/// Arguments for `yunta decide`.
#[derive(Debug, Clone, Args)]
pub struct DecideArgs {
    /// Run id.
    pub run: String,
    /// Option id to resolve the decision with.
    pub option: Option<String>,
    /// Explicit decision id when several are open.
    #[arg(long, value_name = "ID")]
    pub decision: Option<String>,
    /// Optional response note for the chosen option.
    #[arg(short, long, value_name = "TEXT")]
    pub text: Option<String>,
    /// JSON file containing structured question answers.
    #[arg(long, value_name = "FILE")]
    pub answers: Option<PathBuf>,
    /// Attach a note to a plan part (`[lines@]part text`).
    #[arg(
        short = 'n',
        long = "note",
        num_args = 2,
        value_names = ["PART", "TEXT"],
        action = clap::ArgAction::Append
    )]
    pub notes: Vec<String>,
}

/// Arguments for `yunta events`.
#[derive(Debug, Clone, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct EventsArgs {
    #[command(subcommand)]
    pub action: Option<EventsAction>,
    /// Run id whose raw event log to inspect.
    #[arg(conflicts_with = "public")]
    pub run: Option<String>,
    /// Read the public outward event stream instead.
    #[arg(long)]
    pub public: bool,
    /// Start reading public events after this cursor.
    #[arg(long, value_name = "CURSOR", requires = "public")]
    pub since: Option<u64>,
    /// Reader name for public cursor tracking.
    #[arg(
        long = "as",
        visible_alias = "reader",
        value_name = "NAME",
        requires = "public"
    )]
    pub reader: Option<String>,
    /// Acknowledge public events through this cursor.
    #[arg(long, value_name = "CURSOR", requires = "public", requires = "reader")]
    pub ack: Option<u64>,
    /// Maximum number of public events to return.
    #[arg(long, value_name = "N", requires = "public")]
    pub limit: Option<usize>,
}

/// Subcommands under `yunta events`.
#[derive(Debug, Clone, Subcommand)]
pub enum EventsAction {
    /// Acknowledge public events through a cursor.
    Ack {
        /// Reader identifier.
        reader: String,
        /// Last processed event position.
        cursor: u64,
    },
}

/// Subcommands under `yunta project`.
#[derive(Debug, Clone, Subcommand)]
pub enum ProjectAction {
    /// List registered projects.
    List,
    /// Register a project by name and optional path.
    Add {
        /// Project identifier.
        name: String,
        /// Filesystem path or git URL (defaults to cwd).
        path: Option<String>,
    },
    /// Remove a registered project.
    Remove {
        /// Project identifier.
        name: String,
    },
    /// Show details of a registered project.
    #[command(visible_alias = "get")]
    Show {
        /// Project identifier (defaults to `default`).
        name: Option<String>,
    },
}

/// Subcommands under `yunta pack`.
#[derive(Debug, Clone, Subcommand)]
pub enum PackAction {
    /// List installed packs.
    List {
        /// List packs in the personal layer (`~/.yunta/packs`).
        #[arg(short, long)]
        global: bool,
    },
    /// Install a pack from a local directory or origin.
    Add {
        /// Path to the pack directory.
        source: String,
        /// Install in the personal layer (`~/.yunta/packs`).
        #[arg(short, long)]
        global: bool,
        /// Accept derived pack capabilities without prompting.
        #[arg(short, long)]
        yes: bool,
    },
    /// Update an installed pack.
    Update {
        /// Path to the updated pack directory.
        source: Option<String>,
        /// Alternate origin path for the pack update.
        #[arg(long, value_name = "SOURCE")]
        from: Option<String>,
        /// Update in the personal layer (`~/.yunta/packs`).
        #[arg(short, long)]
        global: bool,
        /// Accept capability changes without prompting.
        #[arg(short, long)]
        yes: bool,
    },
    /// Remove an installed pack.
    Remove {
        /// Pack name to remove.
        name: String,
        /// Remove from the personal layer (`~/.yunta/packs`).
        #[arg(short, long)]
        global: bool,
    },
    /// Verify pack manifests, hashes, and signatures.
    Audit {
        /// Audit packs in the personal layer (`~/.yunta/packs`).
        #[arg(short, long)]
        global: bool,
        /// Audit packs referenced by a specific run.
        #[arg(long, value_name = "RUN")]
        run: Option<String>,
    },
    /// Scaffold a new empty workflow pack.
    New {
        /// Name of the new pack.
        name: String,
        /// Create inside the personal layer (`~/.yunta/packs`).
        #[arg(short, long)]
        global: bool,
    },
}

/// Subcommands under `yunta provider`.
#[derive(Debug, Clone, Subcommand)]
pub enum ProviderAction {
    /// List known providers and binary status.
    List,
    /// List default models per provider.
    Models,
    /// Show provider binary availability and hosts.
    Status,
}

/// Subcommands under `yunta config`.
#[derive(Debug, Clone, Subcommand)]
pub enum ConfigAction {
    /// Show resolved effective configuration.
    Show,
    /// Validate and save a configuration YAML file.
    Save {
        /// Path to the configuration YAML file.
        file: PathBuf,
        /// Target configuration layer (`project` or `person`).
        #[arg(long, value_enum, default_value_t = ConfigScopeArg::Project)]
        scope: ConfigScopeArg,
        /// Expected SHA-256 revision for compare-and-swap save.
        #[arg(long, value_name = "SHA256")]
        expected: Option<String>,
    },
}

/// Subcommands under `yunta schedule`.
#[derive(Debug, Clone, Subcommand)]
pub enum ScheduleAction {
    /// List configured schedules.
    List,
    /// Create or update a workflow schedule.
    Set {
        /// Schedule identifier.
        name: String,
        /// Workflow name to run.
        workflow: String,
        /// Five-field cron expression.
        cron: String,
        /// Behavior when a prior scheduled run is still alive.
        #[arg(long, value_enum, default_value_t = ScheduleOverlapArg::Skip)]
        overlap: ScheduleOverlapArg,
        /// Missed firing policy after downtime.
        #[arg(long, value_enum, default_value_t = ScheduleCatchupArg::Skip)]
        catchup: ScheduleCatchupArg,
    },
    /// Remove a configured schedule.
    Remove {
        /// Schedule identifier.
        name: String,
    },
    /// Trigger a schedule immediately.
    Fire {
        /// Schedule identifier.
        name: String,
        /// Optional explicit firing epoch timestamp in milliseconds.
        #[arg(long, value_name = "MS")]
        fire_at_ms: Option<i64>,
    },
}

/// Subcommands under `yunta webhook`.
#[derive(Debug, Clone, Subcommand)]
pub enum WebhookAction {
    /// List configured outbound webhooks.
    List,
    /// Register or update a signed webhook endpoint.
    Set {
        /// Webhook identifier.
        name: String,
        /// Destination HTTP or HTTPS URL.
        url: String,
        /// HMAC-SHA256 signing secret.
        secret: String,
    },
    /// Remove a configured webhook.
    Remove {
        /// Webhook identifier.
        name: String,
    },
}

/// Subcommands under `yunta policy`.
#[derive(Debug, Clone, Subcommand)]
pub enum PolicyAction {
    /// Show active organization policy and signing info.
    Status,
    /// Validate and apply an organization policy JSON file.
    Save {
        /// Path to the policy JSON file.
        file: PathBuf,
        /// Optional signed bundle TTL in milliseconds.
        #[arg(long, value_name = "MS")]
        ttl_ms: Option<i64>,
    },
}

/// Subcommands under `yunta audit`.
#[derive(Debug, Clone, Subcommand)]
pub enum AuditAction {
    /// Export protocol authorization audit records.
    Export {
        /// Start from audit sequence number.
        #[arg(long, value_name = "SEQ")]
        since: Option<u64>,
        /// Maximum number of records to return.
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Print raw JSON Lines output.
        #[arg(long)]
        jsonl: bool,
    },
}

/// Subcommands under `yunta daemon`.
#[derive(Debug, Clone, Subcommand)]
pub enum DaemonAction {
    /// Show daemon status, uptime, and sandbox backend.
    Status,
    /// Stop the running daemon cleanly.
    Stop,
    /// Restart the daemon and resume active runs.
    Restart,
    /// Start the local daemon process in the foreground.
    #[cfg(unix)]
    Start {
        /// Optional HTTP bind address (`host:port`) for remote mode.
        #[arg(long, value_name = "ADDR")]
        listen: Option<String>,
    },
    /// Print launchd or systemd service definition.
    #[cfg(unix)]
    Install,
}

/// Subcommands under `yunta token`.
#[derive(Debug, Clone, Subcommand)]
pub enum TokenAction {
    /// List registered tokens without secret values.
    List,
    /// Create a bearer token for a service or script.
    Create {
        /// Human-readable token name.
        name: String,
        /// Role assigned to this token.
        #[arg(long, value_enum, default_value_t = RoleArg::Viewer)]
        role: RoleArg,
        /// Optional project scope restriction.
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
        /// Token purpose (`service`, `gate_link`, or `web`).
        #[arg(long, value_enum, default_value_t = TokenPurposeArg::Service)]
        purpose: TokenPurposeArg,
        /// Optional expiration epoch timestamp in milliseconds.
        #[arg(long, value_name = "MS")]
        expires: Option<i64>,
    },
    /// Revoke an active bearer token by id.
    Revoke {
        /// Token id.
        id: String,
    },
}

/// Subcommands under `yunta workspace`.
#[derive(Debug, Clone, Subcommand)]
pub enum WorkspaceAction {
    /// Preview resolved branch and worktree paths.
    Preview {
        /// Branch name template override.
        #[arg(long, value_name = "TEMPLATE")]
        template: Option<String>,
        /// Fallback branch template when variables are absent.
        #[arg(long, value_name = "TEMPLATE")]
        fallback: Option<String>,
        /// Worktree relative path template override.
        #[arg(long, value_name = "TEMPLATE")]
        worktree: Option<String>,
        /// Simulated work item key (for example `PROJ-123`).
        #[arg(long = "key", visible_alias = "work-item", value_name = "KEY")]
        work_key: Option<String>,
        /// Simulated work item title.
        #[arg(long = "title", value_name = "TITLE")]
        work_title: Option<String>,
        /// Workflow name used for template variables.
        #[arg(long, default_value = "fragua", value_name = "WORKFLOW")]
        workflow: String,
        /// Simulated run id.
        #[arg(long, default_value = "01ARZ3NDEKTSV4RRFFQ69G5FAV", value_name = "RUN")]
        run: String,
        /// Existing active branch names to test collision handling.
        #[arg(long = "existing", value_name = "BRANCH")]
        existing: Vec<String>,
    },
}

/// Subcommands under `yunta ingest`.
#[derive(Debug, Clone, Subcommand)]
pub enum IngestAction {
    /// Submit a normalized work item envelope JSON file.
    Submit {
        /// Path to the `WorkItemEnvelope` JSON file.
        envelope: PathBuf,
        /// Optional incident deduplication cooldown in milliseconds.
        #[arg(long, value_name = "MS")]
        cooldown_ms: Option<i64>,
    },
}

/// Subcommands under `yunta knowledge`.
#[derive(Debug, Clone, Subcommand)]
pub enum KnowledgeAction {
    /// List configured federated knowledge sources.
    Sources,
    /// Preview compiled knowledge bundle and pins.
    Resolve {
        /// Optional project id for RBAC evaluation.
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
        /// Maximum compiled byte budget.
        #[arg(long, value_name = "BYTES")]
        budget: Option<usize>,
    },
    /// Search authorized knowledge sources.
    Search {
        /// Search query string.
        query: String,
        /// Restrict search to one source id.
        #[arg(long, value_name = "SOURCE")]
        source: Option<String>,
        /// Maximum number of hits to return.
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Optional project id for RBAC evaluation.
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
    },
    /// Read a line slice from a knowledge document.
    Get {
        /// Knowledge source id.
        source: String,
        /// Document relative path inside the source.
        path: String,
        /// 1-based starting line number.
        #[arg(long, value_name = "LINE")]
        start: Option<usize>,
        /// Maximum number of lines to return.
        #[arg(long, value_name = "N")]
        max_lines: Option<usize>,
        /// Optional project id for RBAC evaluation.
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
    },
    /// Synchronize configured knowledge mirrors.
    Sync {
        /// Optional source id to synchronize (defaults to all).
        source: Option<String>,
    },
}

/// Subcommands under `yunta learning`.
#[derive(Debug, Clone, Subcommand)]
pub enum LearningAction {
    /// List recorded learning signals and clusters.
    Signals {
        /// Start after this signal sequence number.
        #[arg(long, value_name = "SEQ")]
        since: Option<u64>,
        /// Maximum number of signals to return.
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
    },
    /// List learning Draft PR proposals.
    Proposals,
    /// Dismiss a proposal and start its reject cooldown.
    Dismiss {
        /// Proposal identifier.
        proposal_id: String,
        /// Optional explicit cooldown duration in milliseconds.
        #[arg(long, value_name = "MS")]
        cooldown_ms: Option<i64>,
    },
    /// Trigger a learning synthesis cycle.
    Trigger {
        /// Optional target knowledge source id.
        target_source_id: Option<String>,
    },
    /// Purge learning signals recorded for a run.
    #[command(name = "purge-run")]
    PurgeRun {
        /// Run id to purge.
        run_id: String,
    },
    /// Purge learning signals attributed to an actor.
    #[command(name = "purge-actor")]
    PurgeActor {
        /// Actor id to purge.
        actor_id: String,
    },
}

/// Subcommands under `yunta metrics`.
#[derive(Debug, Clone, Subcommand)]
pub enum MetricsAction {
    /// Show the four factory health metric quadrants.
    Summary,
    /// List observed and quarantined flaky tests.
    Flaky,
    /// Export OpenMetrics exposition text and summary.
    Export,
}

/// Subcommands under `yunta merge-queue`.
#[derive(Debug, Clone, Subcommand)]
pub enum MergeQueueAction {
    /// Show merge queue mode and queued items.
    Status {
        /// Filter queue status by project id.
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
    },
    /// Enqueue a pull request into the merge queue.
    Enqueue {
        /// Pull request number.
        #[arg(long, value_name = "NUMBER")]
        pr: u64,
        /// Run id backing this pull request.
        #[arg(long, value_name = "RUN")]
        run: String,
        /// Pull request head branch name.
        #[arg(long, value_name = "BRANCH")]
        branch: String,
        /// Target base branch name.
        #[arg(long, default_value = "main", value_name = "BRANCH")]
        target: String,
        /// Expected pull request head commit SHA.
        #[arg(long, default_value = "HEAD", value_name = "SHA")]
        sha: String,
        /// Optional project id.
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
    },
    /// Pause a queued merge item.
    Pause {
        /// Merge queue item id.
        item_id: String,
    },
    /// Resume a paused merge queue item.
    Resume {
        /// Merge queue item id.
        item_id: String,
    },
    /// Evict an item from the merge queue.
    Evict {
        /// Merge queue item id.
        item_id: String,
        /// Reason recorded for eviction.
        #[arg(long, default_value = "manual eviction", value_name = "REASON")]
        reason: String,
    },
}

/// Subcommands under `yunta initiative`.
#[derive(Debug, Clone, Subcommand)]
pub enum InitiativeAction {
    /// List defined multi-repository initiatives.
    List,
    /// Define a new initiative from a JSON spec file.
    Define {
        /// Path to the `InitiativeSpec` JSON file.
        spec: PathBuf,
    },
    /// Validate an initiative DAG JSON spec file.
    Check {
        /// Path to the `InitiativeSpec` JSON file.
        spec: PathBuf,
    },
    /// Start a defined initiative.
    Start {
        /// Initiative id.
        id: String,
    },
    /// Show initiative state and stage statuses.
    Get {
        /// Initiative id.
        id: String,
    },
    /// Pause a running initiative.
    Pause {
        /// Initiative id.
        id: String,
    },
    /// Resume a paused initiative.
    Resume {
        /// Initiative id.
        id: String,
    },
    /// Abort an initiative and list revert targets.
    Abort {
        /// Initiative id.
        id: String,
    },
}

/// Subcommands under `yunta adoption`.
#[derive(Debug, Clone, Subcommand)]
pub enum AdoptionAction {
    /// Show current and effective adoption level.
    Status {
        /// Optional project id.
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
        /// Optional pack reference (`publisher/name`).
        #[arg(long, value_name = "PACK")]
        pack: Option<String>,
    },
    /// Promote a pack to a target adoption level.
    Promote {
        /// Pack reference (`publisher/name`).
        pack_ref: String,
        /// Target adoption level (`0` to `3`).
        level: u8,
        /// Optional project id.
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
    },
}

/// Subcommands under `yunta deployment`.
#[derive(Debug, Clone, Subcommand)]
pub enum DeploymentAction {
    /// Report a deployment outcome for a merged commit.
    Status {
        /// Merged commit SHA.
        #[arg(long, value_name = "SHA")]
        sha: String,
        /// Deployment environment name.
        #[arg(long = "env", default_value = "production", value_name = "ENV")]
        environment: String,
        /// Deployment outcome (`deployed`, `rolled_back`, `failed`).
        #[arg(long, value_enum, default_value_t = DeploymentOutcomeArg::Deployed)]
        outcome: DeploymentOutcomeArg,
        /// Optional project id.
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
    },
}

/// Bridge targets supported by `yunta bridge`.
#[cfg(unix)]
#[derive(Debug, Clone, Subcommand)]
pub enum BridgeTarget {
    /// Run the GitHub webhook and pull request bridge.
    Github {
        /// Address to listen for GitHub webhooks.
        #[arg(long, default_value = "127.0.0.1:8781", value_name = "ADDR")]
        listen: String,
        /// GitHub webhook HMAC-SHA256 secret.
        #[arg(long, value_name = "SECRET")]
        webhook_secret: Option<String>,
    },
    /// Run the Jira bidirectional sync bridge.
    Jira {
        /// Address to listen for Jira webhooks.
        #[arg(long, default_value = "127.0.0.1:8782", value_name = "ADDR")]
        listen: String,
        /// Jira webhook verification secret.
        #[arg(long, value_name = "SECRET")]
        webhook_secret: Option<String>,
    },
    /// Run the Slack events and thread bridge.
    Slack {
        /// Address to listen for Slack webhook events.
        #[arg(long, default_value = "127.0.0.1:8783", value_name = "ADDR")]
        listen: String,
        /// Slack signing secret.
        #[arg(long, value_name = "SECRET")]
        signing_secret: Option<String>,
    },
}

/// Generates a rich `clap_complete` completion script covering every command,
/// subcommand, and flag of `yunta`.
pub fn completions_script(shell: &str) -> Result<String, String> {
    let target = match shell.to_ascii_lowercase().as_str() {
        "bash" => Shell::Bash,
        "zsh" => Shell::Zsh,
        "fish" => Shell::Fish,
        "powershell" | "pwsh" => Shell::PowerShell,
        "elvish" => Shell::Elvish,
        other => {
            return Err(format!(
                "yunta completions: unsupported shell `{other}` (expected bash, zsh, fish, powershell, or elvish)"
            ));
        }
    };
    let mut cmd = Cli::command();
    let mut buf = Vec::new();
    clap_complete::generate(target, &mut cmd, "yunta", &mut buf);
    String::from_utf8(buf)
        .map_err(|e| format!("yunta completions: generated non-UTF-8 output: {e}"))
}
