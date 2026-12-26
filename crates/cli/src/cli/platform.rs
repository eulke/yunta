//! Subcommand enums for workspace naming, ingestion, federated knowledge,
//! continuous learning, health metrics, merge queue, initiatives, adoption, and deployments.

use std::path::PathBuf;

use clap::Subcommand;

use super::args::DeploymentOutcomeArg;

/// Subcommands under `yunta workspace`.
#[derive(Debug, Clone, Subcommand)]
pub enum WorkspaceAction {
    /// Show visible workspaces and registered projects.
    List,
    /// Report whether the server enforces workspace grants.
    Enabled,
    /// List installed workflows available to this principal in a workspace.
    Workflows {
        /// Workspace identifier.
        workspace: String,
    },
    /// Create or update a workspace from a JSON file with its current revision.
    Save { file: PathBuf },
    /// Remove a workspace at its current revision.
    Remove {
        id: String,
        #[arg(long)]
        revision: u64,
    },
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
        #[arg(long, default_value = "yunta/fix", value_name = "WORKFLOW")]
        workflow: String,
        /// Simulated run id.
        #[arg(long, default_value = "01ARZ3NDEKTSV4RRFFQ69G5FAV", value_name = "RUN")]
        run: String,
        /// Existing active branch names to test collision handling.
        #[arg(long = "existing", value_name = "BRANCH")]
        existing: Vec<String>,
    },
}

/// Commands for durable requests and handoffs.
#[derive(Debug, Clone, Subcommand)]
pub enum WorkAction {
    /// Show requests visible to this principal.
    List {
        #[arg(long)]
        workspace: Option<String>,
        /// Filter to one work item, run ID, or initiative ID and include full history and runs.
        #[arg(long)]
        target: Option<String>,
    },
    /// Inspect one work item, run ID, or initiative ID with its chronological history, related runs, and grant explanation.
    #[command(visible_alias = "get")]
    Show {
        /// Work item ID, run ID, or initiative ID.
        target: String,
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Resolve a request without starting a run.
    Submit {
        workspace: String,
        request: String,
        #[arg(long, required_unless_present = "operation")]
        workflow: Option<String>,
        #[arg(long, requires = "workflow")]
        project: Option<String>,
        /// Ask the owner of a published operation to act first.
        #[arg(long)]
        operation: Option<String>,
        /// Pass a declared `KEY=VALUE` input to a published operation (repeatable).
        #[arg(long = "input", value_name = "KEY=VALUE")]
        inputs: Vec<String>,
        /// Use the same key to retry the same submission.
        #[arg(long)]
        key: String,
    },
    /// Select a project, confirm a run or respond to a handoff.
    Respond {
        id: String,
        #[arg(value_parser=["select","start","accept","decline"])]
        action: String,
        #[arg(long, required_if_eq("action", "select"))]
        project: Option<String>,
    },
    /// Diagnose a request read-only and suggest authorized projects and workflows.
    Diagnose {
        /// Workspace identifier.
        workspace: String,
        /// Natural-language request or incident description.
        request: String,
        /// Optional project constraint (must be authorized in the workspace).
        #[arg(long)]
        project: Option<String>,
        /// Optional workflow name constraint.
        #[arg(long)]
        workflow: Option<String>,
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
    Sources {
        #[arg(long)]
        project: Option<String>,
    },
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
        #[arg(long)]
        project: Option<String>,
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
        /// Optional consumer workspace used to resolve published operations.
        #[arg(long)]
        workspace: Option<String>,
        /// Path to the `InitiativeSpec` JSON file.
        spec: PathBuf,
    },
    /// Validate an initiative DAG JSON spec file.
    Check {
        /// Optional consumer workspace used to resolve published operations.
        #[arg(long)]
        workspace: Option<String>,
        /// Path to the `InitiativeSpec` JSON file.
        spec: PathBuf,
    },
    /// Start a defined initiative, or try the failed stages of one again.
    Start {
        /// Scope all stages to this workspace.
        #[arg(long)]
        workspace: Option<String>,
        /// Continue an existing work item into this initiative while preserving its identity.
        #[arg(long = "work-item", value_name = "WORK_ID")]
        work_item: Option<String>,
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
    /// Resume a paused initiative, or try the failed stages of one again.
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
