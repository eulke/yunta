//! Argument structs for workflow creation and checks, run execution, decisions, and event streams.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use yunta_domain::id::RunRef;
use yunta_domain::model::ModelPick;
use yunta_domain::outside_plan::OutsidePlan;

use super::args::{
    parse_key_value, AskArg, CheckProfileArg, ConfigScopeArg, KeyValue, WorkflowShape,
};

/// Arguments for `yunta new`.
#[derive(Debug, Clone, Args)]
pub struct NewArgs {
    /// Workflow name without `.yaml` extension.
    pub workflow: String,
    /// Skeleton shape to generate.
    #[arg(long, value_enum, default_value_t = WorkflowShape::OneNode)]
    pub shape: WorkflowShape,
    /// Check and save a run's `workflow` output, such as a draft from `yunta/workflow-builder`.
    #[arg(long, value_name = "RUN_ID", conflicts_with_all = ["shape", "force"])]
    pub from_run: Option<RunRef>,
    /// Overwrite an existing workflow via checked save.
    #[arg(short, long)]
    pub force: bool,
    /// Save in the personal layer (`~/.yunta/workflows`).
    #[arg(short, long, conflicts_with = "project")]
    pub global: bool,
    /// Save in another registered project.
    #[arg(long, value_name = "NAME")]
    pub project: Option<String>,
}

/// Arguments for `yunta check`.
#[derive(Debug, Clone, Args)]
pub struct CheckArgs {
    /// Workflow name or path to a workflow YAML file.
    #[arg(required_unless_present = "config", conflicts_with = "config")]
    pub workflow: Option<String>,
    /// Check configuration YAML files instead of a workflow (defaults to person and project layers).
    #[arg(long, value_name = "PATH", num_args = 0..=1)]
    pub config: Option<Option<PathBuf>>,
    /// Configuration scope used with `--config` (`project` or `person`).
    #[arg(long, value_enum, requires = "config", conflicts_with = "workflow")]
    pub scope: Option<ConfigScopeArg>,
    /// Static verification profile (`standard` or `untrusted-safe`).
    #[arg(long, value_enum, conflicts_with = "config")]
    pub profile: Option<CheckProfileArg>,
}

/// Arguments for local practice.
#[cfg(unix)]
#[derive(Debug, Clone, Args)]
pub struct PracticeArgs {
    /// New Git directory to create (defaults to a new temporary path).
    #[arg(long, value_name = "PATH")]
    pub directory: Option<PathBuf>,
    /// Preview the files and stop before writing or starting a daemon.
    #[arg(long, conflicts_with = "yes")]
    pub dry_run: bool,
    /// Create and run the example without a prompt. Required in scripts.
    #[arg(long, short)]
    pub yes: bool,
    /// Practice recovery with a missing receipt.txt and one automatic retry.
    #[arg(long)]
    pub failure: bool,
}

/// Arguments for `yunta run`.
#[derive(Debug, Default, Clone, Args)]
pub struct RunArgs {
    /// Select a product workspace for the target project.
    #[arg(long, requires = "project")]
    pub workspace: Option<String>,
    /// Run in this registered project.
    #[arg(long)]
    pub project: Option<String>,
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
    /// Follow a stopped run with a correction, or a finished one with the next request. Takes its
    /// project and workspace. Without --base, starts from the change a finished run delivered
    /// until the project has it, and from the project's base otherwise.
    #[arg(long, value_name = "RUN_ID")]
    pub follows: Option<String>,
    /// Include uncommitted working tree changes.
    #[arg(long)]
    pub with_changes: bool,
    /// Use a configured agent profile for one step (`PATH=PROFILE`) or inherited steps
    /// (`default=PROFILE`). Repeat for more steps. See --preflight for paths.
    #[arg(long = "agent-profile", value_name = "PATH=PROFILE", value_parser = parse_key_value)]
    pub agent_profiles: Vec<KeyValue>,
    /// Pick the model of this run: `opus:high` for every step, `fix=codex/gpt-6.3-astra` for one.
    /// `@builder=opus` picks it for a role, `review@reviewer=opus` for a role in a step.
    /// Repeat for more. See `yunta provider models`.
    #[arg(long = "model", value_name = "[WHERE=][PROVIDER/]MODEL[:EFFORT]")]
    pub models: Vec<ModelPick>,
    /// Stop this run when it has cost this much, as `25`, `0.50` or `'$25'`: without the quotes
    /// the shell reads `$25` as a variable. `none` lifts the limit the configuration sets.
    #[arg(long, value_name = "AMOUNT")]
    pub max_cost: Option<String>,
    /// Stop this run when it has used this many tokens, as `40M` or `600,000`. `none` lifts the
    /// limit the configuration sets. With both, the first one reached stops it.
    #[arg(long, value_name = "AMOUNT")]
    pub max_tokens: Option<String>,
    /// Check the exact launch request, target, and blockers without starting a run.
    #[arg(long, conflicts_with = "detach")]
    pub preflight: bool,
    /// Start the run and return immediately.
    #[arg(short, long)]
    pub detach: bool,
    /// Idempotency key for deduplicating retries.
    #[arg(long, value_name = "KEY")]
    pub idempotency_key: Option<String>,
}

/// Subcommands under `yunta workflow`.
#[derive(Debug, Clone, Subcommand)]
pub enum WorkflowAction {
    /// Show what the last runs of a workflow and the sessions of its steps used.
    Usage {
        /// Workflow name or `publisher/workflow` ref.
        workflow: String,
        /// Read from another registered project.
        #[arg(long, value_name = "NAME")]
        project: Option<String>,
    },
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
    /// What you say with the chosen option. An option that sends work back takes it to the agent,
    /// and one that raises a limit takes it as the amount: `$7`, `10M`.
    #[arg(short, long, value_name = "TEXT", requires = "option")]
    pub text: Option<String>,
    /// JSON file containing structured question answers.
    #[arg(long, value_name = "FILE", requires = "option")]
    pub answers: Option<PathBuf>,
    /// With `retry`, the model the failed step goes on with: `codex/gpt-6.3-astra` or `opus:high`.
    #[arg(
        long,
        value_name = "[WHERE=][PROVIDER/]MODEL[:EFFORT]",
        requires = "option"
    )]
    pub model: Option<ModelPick>,
    /// With the yes to a plan, what a step does when it needs something outside it, only for this
    /// plan: `go_on`, `'{ ask_in: [migrations/**], ask_after_files: 4 }'`, `ask` or `never`.
    #[arg(long, value_name = "VALUE", requires = "option")]
    pub outside_plan: Option<OutsidePlan>,
    /// Attach a note to a plan part (`[lines@]part text`). With an option it goes in the answer.
    #[arg(
        short = 'n',
        long = "note",
        num_args = 2,
        value_names = ["PART", "TEXT"],
        action = clap::ArgAction::Append
    )]
    pub notes: Vec<String>,
    /// Record that a review place (`overview`, `step:<id>`, `file:<path>`, `findings`) was opened.
    #[arg(long = "mark-opened", value_name = "PLACE")]
    pub mark_opened: Option<String>,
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
