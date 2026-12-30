//! Complete `clap` command grammar and `clap_complete` shell completion
//! generator for the `yunta` CLI.

mod args;
mod bridges;
mod ops;
mod organizations;
mod platform;
mod runs;

use std::path::PathBuf;

use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::Shell;
use surco_cli::ColorWhen;
use yunta_domain::event::CapKind;
use yunta_domain::model::ModelPick;

pub use self::args::{
    parse_key_value, AskArg, CapParser, CheckProfileArg, ColorArg, CompletionShell, ConfigScopeArg,
    DeploymentOutcomeArg, GlyphsArg, GraphFormat, KeyValue, RoleArg, ScheduleCatchupArg,
    ScheduleOverlapArg, TokenPurposeArg, WorkflowShape,
};
pub use self::bridges::{BridgeAction, IdentityAction};
#[cfg(unix)]
pub use self::ops::DaemonStartArgs;
pub use self::ops::{
    AuditAction, ConfigAction, ConfigKey, DaemonAction, PackAction, PolicyAction, ProjectAction,
    ProviderAction, ScheduleAction, TokenAction, WebhookAction,
};
pub use self::organizations::{OrganizationAction, TeamAction};
pub use self::platform::{
    AdoptionAction, DeploymentAction, IngestAction, InitiativeAction, KnowledgeAction,
    LearningAction, MergeQueueAction, MetricsAction, WorkAction, WorkspaceAction,
};
#[cfg(unix)]
pub use self::runs::PracticeArgs;
pub use self::runs::{CheckArgs, DecideArgs, EventsAction, EventsArgs, RunArgs, WorkflowAction};

/// Yunta: a workflow engine for software teams working with coding agents.
#[derive(Debug, Clone, Parser)]
#[command(name = "yunta", version, about, long_about = None)]
pub struct Cli {
    /// Subcommand to execute; omit on a terminal to open the interactive TUI.
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Print the raw protocol JSON view instead of formatted output.
    #[arg(long, global = true, conflicts_with = "tsv")]
    pub json: bool,

    /// Print headerless tab-separated machine records with zero ANSI escapes.
    #[arg(long, global = true, conflicts_with = "json")]
    pub tsv: bool,

    /// When to color terminal output (`auto`, `always`, or `never`).
    #[arg(long, global = true, value_enum, default_value_t = ColorArg::Auto)]
    pub color: ColorArg,

    /// Terminal glyph set (`auto`, `unicode`, or `ascii`).
    #[arg(long, global = true, value_enum, default_value_t = GlyphsArg::Auto)]
    pub glyphs: GlyphsArg,

    /// Local daemon Unix socket path (overrides `YUNTA_SOCKET`).
    #[arg(long, global = true, value_name = "PATH")]
    pub socket: Option<String>,

    /// Remote Yunta server endpoint (overrides `YUNTA_SERVER`).
    #[arg(long, global = true, value_name = "URL")]
    pub server: Option<String>,

    /// Bearer token for authenticating to a remote server (overrides `YUNTA_TOKEN`).
    #[arg(long, global = true, value_name = "TOKEN")]
    pub token: Option<String>,

    /// Stay in non-interactive CLI output instead of auto-opening the TUI.
    #[arg(long = "no-tui", global = true)]
    pub no_tui: bool,

    /// Show allowlisted technical details on errors.
    #[arg(long, global = true)]
    pub verbose: bool,
}

impl Cli {
    /// Extracts the global client flags from the parsed invocation.
    #[must_use]
    pub fn global_flags(&self) -> GlobalFlags {
        GlobalFlags {
            json: self.json,
            tsv: self.tsv,
            color: self.color.into(),
            glyphs: self.glyphs.to_glyph_set(),
            socket: self.socket.clone(),
            server: self.server.clone(),
            token: self.token.clone(),
            no_tui: self.no_tui,
            verbose: self.verbose,
        }
    }
}

/// Global client flags accepted anywhere on the command line.
#[derive(Debug, Clone)]
pub struct GlobalFlags {
    pub json: bool,
    pub tsv: bool,
    pub color: ColorWhen,
    pub glyphs: Option<surco_term::GlyphSet>,
    pub socket: Option<String>,
    pub server: Option<String>,
    pub token: Option<String>,
    pub no_tui: bool,
    pub verbose: bool,
}

/// All top-level commands of the `yunta` CLI.
#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Try a local Git project without an AI provider.
    #[cfg(unix)]
    Practice(PracticeArgs),

    /// Prepare the repository for Yunta.
    Init {
        /// Overwrite existing config and starter pack.
        #[arg(short, long)]
        force: bool,
        /// Preview the detected providers and `.yunta/config.yaml` without writing files.
        #[arg(long)]
        dry_run: bool,
    },

    /// Manage registered projects.
    Project {
        #[command(subcommand)]
        action: ProjectAction,
    },

    /// Manage organizations and project ownership.
    #[command(visible_alias = "org")]
    Organization {
        #[command(subcommand)]
        action: OrganizationAction,
    },

    /// Manage teams and member directories.
    Team {
        #[command(subcommand)]
        action: TeamAction,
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
        /// Workflow name to graph (optional when `--run` is specified).
        #[arg(required_unless_present = "run")]
        workflow: Option<String>,
        /// Paint the graph with a run's live node states.
        #[arg(long, value_name = "RUN")]
        run: Option<String>,
        /// Output format (`diagram`, `mermaid`, `dot`, or `json`).
        #[arg(short = 'f', long, value_enum, default_value_t = GraphFormat::Diagram)]
        format: GraphFormat,
    },

    /// See what past runs of a workflow used.
    Workflow {
        #[command(subcommand)]
        action: WorkflowAction,
    },

    /// List discoverable workflows or recorded runs.
    List {
        /// List runs instead of workflows.
        #[arg(short, long)]
        runs: bool,
        /// Include finished and closed runs.
        #[arg(short, long, requires = "runs")]
        all: bool,
    },

    /// Start a workflow run.
    Run(RunArgs),

    /// Show where a run stands.
    Status {
        /// Run id or unique suffix.
        run: String,
        /// Follow run updates until completion.
        #[arg(short, long)]
        follow: bool,
        /// Inspect a specific node path.
        #[arg(long, value_name = "NODE")]
        node: Option<String>,
        /// Show what each session and each step used too.
        #[arg(long, conflicts_with = "node")]
        full: bool,
    },

    /// Read a run, one of its steps, or its plan.
    Read {
        /// Run id or unique suffix.
        run: String,
        /// Read what this step said and did in its last visit.
        #[arg(long, value_name = "NODE", group = "part")]
        step: Option<String>,
        /// Read the plan the run follows, with its proofs.
        #[arg(long, group = "part")]
        plan: bool,
        /// Read this visit of the step, or the plan written in it. The first one is 1.
        #[arg(long, value_name = "N", requires = "part")]
        visit: Option<u32>,
    },

    /// Show the files a run changed.
    Changes {
        /// Run id or unique suffix.
        run: String,
        /// Show the changed lines of this file.
        path: Option<String>,
    },

    /// Ask about a run without touching it.
    Ask {
        /// Run id or unique suffix.
        run: String,
        /// The question. Without it, shows what you asked before.
        #[arg(value_name = "QUESTION")]
        question: Vec<String>,
    },

    /// Inspect, annotate, or resolve a waiting decision.
    Decide(DecideArgs),

    /// Steer or interrupt a live session.
    Say {
        /// Run id or unique suffix.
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
        /// Run id or unique suffix.
        run: String,
    },

    /// Resume a stopped run.
    Resume {
        /// Run id or unique suffix.
        run: String,
        /// Raise a limit of the whole run before it goes on. `$7` raises what it may cost, and
        /// `10M` the tokens it may use. With `--cap`, also `10m` of wall time or `512MiB` of
        /// memory. Quote dollars for the shell: `'$7'`.
        #[arg(long, value_name = "AMOUNT")]
        grant: Option<String>,
        /// The limit `--grant` raises.
        #[arg(long, value_parser = CapParser, requires = "grant")]
        cap: Option<CapKind>,
        /// Go on with another configured agent profile.
        #[arg(long, value_name = "PROFILE")]
        agent_profile: Option<String>,
        /// Go on with another model, from the step that stopped: `codex/gpt-6.3-astra` or
        /// `opus:high`. What is done stays.
        #[arg(long, value_name = "[WHERE=][PROVIDER/]MODEL[:EFFORT]")]
        model: Option<ModelPick>,
    },

    /// Raise a limit of a live or stopped run.
    Grant {
        /// Run id or unique suffix.
        run: String,
        /// How much more. `$7` raises what the run may cost, and `10M` or `600,000` the tokens it
        /// may use. With `--cap`, also `1h 30m` of wall time, `512MiB` of memory or disk, and `3`
        /// visits or processes. Quote dollars for the shell: `'$7'`.
        #[arg(required_unless_present = "preview")]
        amount: Option<String>,
        /// The limit to raise.
        #[arg(long, value_parser = CapParser)]
        cap: Option<CapKind>,
        /// The node whose limit rises. Without it the grant raises the limit at every node. The
        /// cost, the tokens and the visits of the whole run take no node.
        #[arg(long, value_name = "PATH")]
        node: Option<String>,
        /// Show the amounts to choose from and what the grant would do, without granting it.
        #[arg(long)]
        preview: bool,
    },

    /// Close a run without finishing.
    Close {
        /// Run id or unique suffix.
        run: String,
    },

    /// Permanently delete a run and its data.
    Delete {
        /// Run id or unique suffix.
        run: String,
        /// Force deletion of a stopped run and discard its worktree.
        #[arg(short, long)]
        force: bool,
    },

    /// Delete closed runs and reclaim disk space.
    Prune {
        /// Also delete finished runs in addition to closed runs.
        #[arg(long)]
        finished: bool,
        /// Preview what would be deleted without modifying state.
        #[arg(long, conflicts_with = "apply")]
        dry_run: bool,
        /// Explicitly confirm and execute deletion of eligible runs.
        #[arg(long, conflicts_with = "dry_run")]
        apply: bool,
    },

    /// Query the forge now for a run's pull request.
    Sync {
        /// Run id or unique suffix.
        run: String,
    },

    /// Show the receipt of a run.
    Receipt {
        /// Run id or unique suffix.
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

    /// Show what runs cost and the tokens they used.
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
        /// Rebuild read projections from the event log.
        #[arg(long, conflicts_with = "box_mode")]
        rebuild: bool,
        /// Run a command inside the project confinement box.
        #[arg(long = "box", conflicts_with = "rebuild")]
        box_mode: bool,
        /// Apply a provider's network gateway confinement to `--box`.
        // `requires` alone lets `--rebuild --provider` through: clap waives a requirement that
        // conflicts with an argument given.
        #[arg(
            long,
            value_name = "PROVIDER",
            requires = "box_mode",
            conflicts_with = "rebuild"
        )]
        provider: Option<String>,
        /// Command and arguments executed by `--box`.
        #[arg(last = true, value_name = "CMD", requires = "box_mode")]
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
        /// Write a compressed, checksummed `.tar.gz` diagnostic archive to this path.
        #[arg(short = 'o', long, value_name = "PATH")]
        output: Option<PathBuf>,
    },

    /// Back up daemon database and objects.
    Backup {
        /// Destination `.tar.gz` archive or directory on the daemon host.
        destination: PathBuf,
    },

    /// Restore a backup while the daemon is stopped.
    #[cfg(unix)]
    Restore {
        /// Backup `.tar.gz` archive or directory containing `yunta.db`.
        source: PathBuf,
    },

    /// Inspect or apply pending storage migrations.
    Migrate {
        /// Check for pending migrations and exit non-zero when action is required.
        #[arg(long, conflicts_with = "apply")]
        check: bool,
        /// Apply pending blocking migrations (creating a backup first).
        #[arg(long, conflicts_with = "check")]
        apply: bool,
        /// Include advisory migrations when applying without explicit `--id`.
        #[arg(long, requires = "apply")]
        include_advisory: bool,
        /// Apply only the named migration identifier (repeatable).
        #[arg(long = "id", value_name = "ID", requires = "apply")]
        id: Vec<String>,
        /// Operate directly against local SQLite files without contacting or starting a daemon.
        #[arg(long)]
        offline: bool,
        /// PostgreSQL connection string for direct operator migrations.
        #[arg(long, value_name = "DSN")]
        postgres_url: Option<String>,
        /// PostgreSQL schema name used with `--postgres-url` (defaults to `public`).
        #[arg(long, value_name = "SCHEMA")]
        postgres_schema: Option<String>,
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

    /// Link accounts of other tools to people here.
    Identity {
        #[command(subcommand)]
        action: IdentityAction,
    },

    /// Show JSON schemas for workflow documents.
    Schema {
        /// Optional document kind name.
        document: Option<String>,
    },

    /// Submit and track work across teams.
    Work {
        #[command(subcommand)]
        action: WorkAction,
    },

    /// Manage workspaces and preview Git names.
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
    #[command(
        after_help = "Connect from the repository and start a new client session.\n\n  codex mcp add yunta -- yunta mcp\n  claude mcp add --transport stdio yunta -- yunta mcp\n\nInspect workflow_list, check the target with run_preflight, then use run_start.\nUse run_get and decision_get to review. Show the user the decision_resolve preview before confirming. Use run_verify to check the receipt."
    )]
    Mcp,

    /// Authenticate with a remote Yunta server.
    Login {
        /// OIDC issuer URL (optional when server advertises one).
        #[arg(long, value_name = "URL")]
        issuer: Option<String>,
        /// OIDC client identifier.
        #[arg(long, value_name = "ID")]
        client_id: Option<String>,
        /// Use OAuth 2.0 Device Authorization Grant instead of local browser callback.
        #[arg(long)]
        device: bool,
        /// Print the authorization URL without launching the system browser.
        #[arg(long)]
        no_browser: bool,
        /// Space-separated OIDC scopes to request.
        #[arg(long, value_name = "SCOPE")]
        scope: Option<String>,
    },

    /// Clear saved credentials for a remote server.
    Logout,

    /// Manage the bridges to other tools.
    #[cfg_attr(
        unix,
        command(
            after_help = "A bridge is a program named `yunta-bridge-<name>`. None comes with Yunta.\n\n  yunta bridge install <name>\n  yunta bridge <name> --help\n\nOne that somebody else wrote runs the same way when it is in PATH, or once\nyou install it by its path. Each needs a token of the role `bridge_relay`,\nwhose name is the name of the bridge."
        )
    )]
    Bridge {
        #[command(subcommand)]
        action: BridgeAction,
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

    /// Internal Linux confinement proxy and ephemeral-environment forwarder helper.
    #[cfg(unix)]
    #[command(name = "sandbox-helper", hide = true)]
    SandboxHelper {
        /// Unix socket path connected to the host egress proxy, whose token is in the variable
        /// `YUNTA_PROXY_TOKEN`.
        #[arg(long, value_name = "PATH")]
        proxy_socket: Option<PathBuf>,
        /// Ephemeral environment Unix-socket forwarders (`<SERVICE>=<SOCKET_PATH>`).
        #[arg(long = "env-endpoint", value_name = "SERVICE=PATH")]
        env_endpoints: Vec<String>,
        /// Fixed loopback gateway forwarders (`<PORT>=<SOCKET_PATH>`).
        #[arg(long = "loopback-forward", value_name = "PORT=PATH")]
        loopback_forwards: Vec<String>,
        /// Confined child command and arguments.
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
}

/// Generates a rich `clap_complete` completion script covering every command,
/// subcommand, and flag of `yunta`.
pub fn completions_script(shell: CompletionShell) -> Result<String, String> {
    let target: Shell = shell.into();
    let mut cmd = Cli::command();
    let mut buf = Vec::new();
    clap_complete::generate(target, &mut cmd, "yunta", &mut buf);
    String::from_utf8(buf)
        .map_err(|e| format!("yunta completions: generated non-UTF-8 output: {e}"))
}
