//! Subcommand enums for project, pack, provider, configuration, scheduling,
//! webhook, policy, audit, daemon, token, and bridge operations.

use std::path::PathBuf;

use clap::{Args, Subcommand};

use super::args::{
    ConfigScopeArg, RoleArg, ScheduleCatchupArg, ScheduleOverlapArg, TokenPurposeArg,
};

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
    /// Show a project and what its runs can start from.
    #[command(visible_alias = "get")]
    Show {
        /// Project identifier (defaults to the project of the current directory).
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
        #[arg(required_unless_present = "from", conflicts_with = "from")]
        source: Option<String>,
        /// Alternate origin path for the pack update.
        #[arg(
            long,
            value_name = "SOURCE",
            required_unless_present = "source",
            conflicts_with = "source"
        )]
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
    /// List the models of each provider, with their IDs and effort levels.
    Models {
        /// Ask each CLI for new models first.
        #[arg(long)]
        refresh: bool,
    },
    /// Show what each model costs, and who sets each price.
    Prices {
        /// Download the published prices first.
        #[arg(long)]
        refresh: bool,
    },
    /// Show how much of your plan with each provider is used, and when it starts again.
    Plans {
        /// Ask each CLI first.
        #[arg(long)]
        refresh: bool,
    },
    /// Show provider binary availability and hosts.
    Status,
    /// Show how a provider would launch on this machine and prove each step, spending no
    /// tokens unless `--turn` is given.
    Probe {
        /// Provider id or built-in CLI name.
        provider: String,
        /// Override the run's default `loads:` (`run` or `person`).
        #[arg(long, value_name = "MODE", value_parser = ["run", "person"])]
        loads: Option<String>,
        /// Send one turn, which spends tokens.
        #[arg(long)]
        turn: bool,
    },
}

/// A field in one writable configuration layer.
#[derive(Debug, Clone, Args)]
pub struct ConfigKey {
    /// Dotted setting path, for example `runners.builder.model`.
    pub key: String,
    /// Layer to read or change. Unset fields inherit from the other layers.
    #[arg(long, value_enum, default_value_t = ConfigScopeArg::Project)]
    pub scope: ConfigScopeArg,
    /// Registered project name for the project layer.
    #[arg(long, value_name = "NAME")]
    pub project: Option<String>,
}

/// Subcommands under `yunta config`.
#[derive(Debug, Clone, Subcommand)]
pub enum ConfigAction {
    /// Show resolved effective configuration.
    Show,
    /// Show one local value and its effective value when available.
    Get(ConfigKey),
    /// List permitted values, references and constraints for one key. TSV prints one choice per line.
    Options(ConfigKey),
    /// Set one field while keeping the other entries in this layer.
    Set {
        #[command(flatten)]
        field: ConfigKey,
        /// JSON value or plain text. Quote arrays and objects for your shell.
        value: String,
        /// Treat the value literally even if it parses as JSON.
        #[arg(long)]
        literal: bool,
        /// Preview the field without writing the configuration.
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove one local value so the setting inherits again.
    Unset {
        #[command(flatten)]
        field: ConfigKey,
        /// Preview the reset without writing the configuration.
        #[arg(long)]
        dry_run: bool,
    },
    /// Validate and save a configuration YAML file.
    Save {
        /// Path to the configuration YAML file.
        file: PathBuf,
        /// Target configuration layer (`project` or `person`).
        #[arg(long, value_enum, default_value_t = ConfigScopeArg::Project)]
        scope: ConfigScopeArg,
        /// Expected SHA-256 revision for compare-and-swap save.
        #[arg(long, value_name = "SHA256", conflicts_with = "force")]
        expected: Option<String>,
        /// Overwrite an existing configuration file via checked save.
        #[arg(short, long)]
        force: bool,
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

/// Options for `yunta daemon start`.
#[cfg(unix)]
#[derive(Debug, Clone, Args)]
pub struct DaemonStartArgs {
    /// Optional HTTP or HTTPS bind address (`host:port`) for remote mode.
    #[arg(long, value_name = "ADDR")]
    pub listen: Option<String>,
    /// Exit cleanly after this continuous idle window (for example `15m`, `2s`, or `0` to disable).
    #[arg(long, value_name = "DURATION", conflicts_with = "listen")]
    pub idle_exit: Option<String>,
    /// PEM certificate chain file enabling TLS 1.3 on the remote listener.
    #[arg(long, value_name = "PATH", requires_all = ["listen", "tls_key"])]
    pub tls_cert: Option<PathBuf>,
    /// PEM private key file enabling TLS 1.3 on the remote listener.
    #[arg(long, value_name = "PATH", requires_all = ["listen", "tls_cert"])]
    pub tls_key: Option<PathBuf>,
    /// Optional PEM client CA bundle enabling mutual TLS on the remote listener.
    #[arg(long, value_name = "PATH", requires_all = ["tls_cert", "tls_key"])]
    pub tls_client_ca: Option<PathBuf>,
    /// Enable the included model gateway forwarding to this upstream HTTP or HTTPS base URL.
    #[arg(long, value_name = "URL", requires = "listen")]
    pub gateway_upstream: Option<String>,
    /// Upstream path appended to `--gateway-upstream` (defaults to `/messages`).
    #[arg(long, value_name = "PATH", requires = "gateway_upstream")]
    pub gateway_path: Option<String>,
    /// Environment variable name holding the upstream provider API key injected by the gateway.
    #[arg(long, value_name = "ENV", requires = "gateway_upstream")]
    pub gateway_api_key_env: Option<String>,
    /// HTTP header carrying the upstream provider API key (defaults to `x-api-key`).
    #[arg(long, value_name = "HEADER", requires = "gateway_upstream")]
    pub gateway_header: Option<String>,
    /// External OIDC issuer URL enabling JWKS JWT bearer authentication on `--listen`.
    #[arg(long, value_name = "URL", requires = "listen")]
    pub oidc_issuer: Option<String>,
    /// Expected OIDC JWT `aud` claim (defaults to `--oidc-client-id` or `yunta`).
    #[arg(long, value_name = "AUD", requires = "oidc_issuer")]
    pub oidc_audience: Option<String>,
    /// Public OIDC client identifier advertised by `/.well-known/yunta-oidc`.
    #[arg(long, value_name = "ID", requires = "oidc_issuer")]
    pub oidc_client_id: Option<String>,
    /// JWT claim holding OIDC group memberships (defaults to `groups`).
    #[arg(long, value_name = "CLAIM", requires = "oidc_issuer")]
    pub oidc_groups_claim: Option<String>,
    /// Comma-separated `group=role` entries mapping OIDC groups to Yunta roles.
    #[arg(long, value_name = "MAP", requires = "oidc_issuer")]
    pub oidc_role_map: Option<String>,
    /// PostgreSQL DSN enabling the shared Control Plane store (`YUNTA_POSTGRES_URL` in `--listen` mode).
    #[arg(long, value_name = "DSN")]
    pub postgres_url: Option<String>,
    /// PostgreSQL schema used by the shared Control Plane store (defaults to `public`).
    #[arg(long, value_name = "SCHEMA")]
    pub postgres_schema: Option<String>,
    /// S3-compatible object storage endpoint URL (for example `http://127.0.0.1:9000`).
    #[arg(long, value_name = "URL")]
    pub s3_endpoint: Option<String>,
    /// S3-compatible object storage bucket name for content-addressed blobs and checkpoints.
    #[arg(long, value_name = "BUCKET")]
    pub s3_bucket: Option<String>,
    /// S3 signing region (defaults to `us-east-1`).
    #[arg(long, value_name = "REGION")]
    pub s3_region: Option<String>,
    /// S3 access key ID (prefer `YUNTA_S3_ACCESS_KEY` in production).
    #[arg(long, value_name = "KEY")]
    pub s3_access_key: Option<String>,
    /// S3 secret access key (prefer `YUNTA_S3_SECRET_KEY` in production).
    #[arg(long, value_name = "SECRET")]
    pub s3_secret_key: Option<String>,
    /// Use path-style S3 URLs (`<endpoint>/<bucket>/<key>`) for MinIO and local S3 gateways.
    #[arg(long)]
    pub s3_path_style: bool,
    /// Stable Control Plane instance identifier advertised in `leader_leases`.
    #[arg(long, value_name = "ID")]
    pub leader_id: Option<String>,
    /// Reachable internal URL advertised by the Active Leader and used for local blob URLs.
    #[arg(long, value_name = "URL")]
    pub internal_url: Option<String>,
    /// Seconds without a worker heartbeat before the Active Leader fences and reaps the lease.
    #[arg(long, value_name = "SECS")]
    pub worker_heartbeat_timeout_secs: Option<u64>,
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
    Start(Box<DaemonStartArgs>),
    /// Print or register the launchd or systemd user service definition.
    #[cfg(unix)]
    Install {
        /// Register the user service with the native service manager (`launchd` or `systemd`).
        #[arg(long, conflicts_with = "uninstall")]
        apply: bool,
        /// Remove the registered user service from the native service manager.
        #[arg(long, conflicts_with = "apply")]
        uninstall: bool,
    },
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

/// Bridge targets supported by `yunta bridge`.
#[cfg(unix)]
#[derive(Debug, Clone, Subcommand)]
pub enum BridgeTarget {
    /// Run the GitHub webhook and pull request bridge.
    Github {
        /// Address to listen for GitHub webhooks.
        #[arg(long, default_value = "127.0.0.1:8781", value_name = "ADDR")]
        listen: String,
        /// GitHub webhook HMAC-SHA256 secret (or `YUNTA_GITHUB_WEBHOOK_SECRET`).
        #[arg(long, value_name = "SECRET")]
        webhook_secret: Option<String>,
        /// Target repository `owner/repo` (or `YUNTA_GITHUB_REPO`).
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
        /// GitHub API token for outbound comments (or `GITHUB_TOKEN`).
        #[arg(long, value_name = "TOKEN")]
        github_token: Option<String>,
        /// GitHub API base URL (or `GITHUB_API_URL`).
        #[arg(long, value_name = "URL")]
        github_api_url: Option<String>,
        /// Public event cursor reader name.
        #[arg(long, default_value = "bridge-github", value_name = "NAME")]
        reader: String,
        /// Bot login or numeric account id ignored to prevent loops.
        #[arg(long, default_value = "yunta-bot", value_name = "ACCOUNT")]
        bot_account: String,
        /// Issue label that starts a run.
        #[arg(long, default_value = "ai-ready", value_name = "LABEL")]
        trigger_label: String,
        /// Target Yunta project id.
        #[arg(long, default_value = "default", value_name = "PROJECT")]
        project: String,
        /// Default workflow invoked on ingested issues.
        #[arg(long, default_value = "yunta/bugfix-repro", value_name = "WORKFLOW")]
        workflow: String,
        /// Public Yunta Web base URL for bookmarkable decision links (or `YUNTA_PUBLIC_URL`).
        #[arg(long, value_name = "URL")]
        public_url: Option<String>,
        /// Polling interval in milliseconds for `events.since`.
        #[arg(long, default_value_t = 2_000, value_name = "MS")]
        poll_interval_ms: u64,
    },
    /// Run the Jira bidirectional sync bridge.
    Jira {
        /// Address to listen for Jira webhooks.
        #[arg(long, default_value = "127.0.0.1:8782", value_name = "ADDR")]
        listen: String,
        /// Jira webhook HMAC/JWT verification secret (or `YUNTA_JIRA_WEBHOOK_SECRET`).
        #[arg(long, value_name = "SECRET")]
        webhook_secret: Option<String>,
        /// Jira REST API base URL for outbound comments and transitions (or `YUNTA_JIRA_URL`).
        #[arg(long, value_name = "URL")]
        jira_url: Option<String>,
        /// Jira account email for Basic Auth (or `YUNTA_JIRA_EMAIL`).
        #[arg(long, value_name = "EMAIL")]
        jira_email: Option<String>,
        /// Jira API token for outbound REST calls (or `YUNTA_JIRA_API_TOKEN`).
        #[arg(long, value_name = "TOKEN")]
        jira_api_token: Option<String>,
        /// Jira site identifier used in deduplication fingerprints.
        #[arg(long, default_value = "jira", value_name = "SITE")]
        site_id: String,
        /// Expected Atlassian Connect JWT `iss` claim.
        #[arg(long, value_name = "ISSUER")]
        jwt_issuer: Option<String>,
        /// Expected Atlassian Connect JWT `aud` claim.
        #[arg(long, value_name = "AUDIENCE")]
        jwt_audience: Option<String>,
        /// Public event cursor reader name.
        #[arg(long, default_value = "bridge-jira", value_name = "NAME")]
        reader: String,
        /// Bot Jira account id ignored to prevent loops.
        #[arg(long, default_value = "yunta-bot", value_name = "ACCOUNT")]
        bot_account: String,
        /// Issue label that starts a run.
        #[arg(long, default_value = "ai-ready", value_name = "LABEL")]
        trigger_label: String,
        /// Optional Jira status column name that starts a run.
        #[arg(long, value_name = "STATUS")]
        trigger_status: Option<String>,
        /// Allowed Jira organization group names required for internal content trust.
        #[arg(long, value_name = "GROUP")]
        allowed_org_group: Vec<String>,
        /// Target Yunta project id.
        #[arg(long, default_value = "default", value_name = "PROJECT")]
        project: String,
        /// Default workflow invoked on ingested issues.
        #[arg(long, default_value = "yunta/bugfix-repro", value_name = "WORKFLOW")]
        workflow: String,
        /// Jira transition id applied when a pull request opens.
        #[arg(long, value_name = "ID")]
        transition_in_review: Option<String>,
        /// Jira transition id applied when a run finishes or merges.
        #[arg(long, value_name = "ID")]
        transition_done: Option<String>,
        /// Jira transition id applied when a decision waits on a person.
        #[arg(long, value_name = "ID")]
        transition_needs_human: Option<String>,
        /// Public Yunta Web base URL for bookmarkable decision links (or `YUNTA_PUBLIC_URL`).
        #[arg(long, value_name = "URL")]
        public_url: Option<String>,
        /// Polling interval in milliseconds for `events.since`.
        #[arg(long, default_value_t = 2_000, value_name = "MS")]
        poll_interval_ms: u64,
    },
    /// Run the Slack events and thread bridge.
    Slack {
        /// Address to listen for Slack webhook events.
        #[arg(long, default_value = "127.0.0.1:8783", value_name = "ADDR")]
        listen: String,
        /// Slack signing secret (or `YUNTA_SLACK_SIGNING_SECRET`).
        #[arg(long, value_name = "SECRET")]
        signing_secret: Option<String>,
        /// Slack bot token for `chat.postMessage` (or `YUNTA_SLACK_BOT_TOKEN`).
        #[arg(long, value_name = "TOKEN")]
        bot_token: Option<String>,
        /// Default Slack channel id for outbound run notifications (or `YUNTA_SLACK_CHANNEL`).
        #[arg(long, value_name = "CHANNEL")]
        channel: Option<String>,
        /// Slack Web API base URL (or `YUNTA_SLACK_API_URL`).
        #[arg(long, value_name = "URL")]
        slack_api_url: Option<String>,
        /// Public event cursor reader name.
        #[arg(long, default_value = "bridge-slack", value_name = "NAME")]
        reader: String,
        /// Bot Slack user id ignored to prevent loops.
        #[arg(long, default_value = "yunta-bot", value_name = "USER")]
        bot_user: String,
        /// Authorized Slack user ids permitted to invoke bridge actions.
        #[arg(long, value_name = "USER_ID")]
        allowed_user: Vec<String>,
        /// Target Yunta project id.
        #[arg(long, default_value = "default", value_name = "PROJECT")]
        project: String,
        /// Default workflow invoked on `/yunta run`.
        #[arg(long, default_value = "yunta/bugfix-repro", value_name = "WORKFLOW")]
        workflow: String,
        /// Public Yunta Web base URL for bookmarkable decision links (or `YUNTA_PUBLIC_URL`).
        #[arg(long, value_name = "URL")]
        public_url: Option<String>,
        /// Polling interval in milliseconds for `events.since`.
        #[arg(long, default_value_t = 2_000, value_name = "MS")]
        poll_interval_ms: u64,
    },
}
