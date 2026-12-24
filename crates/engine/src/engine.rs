//! Core event-sourced workflow engine managing runs, decisions, notes, tasks,
//! confined execution, forge sync, workflows, and packs.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use yunta_domain::check::{check_recorded_workflow, check_workflow, CheckProfile, CheckedWorkflow};
use yunta_domain::config::{
    parse_config, resolve_layers, Config, ConfigLayer, ConfigScope, HostConfig, KnownCli,
    LoadsPolicy, RunConfig, RunnerConfig,
};
use yunta_domain::document::Receipt;
use yunta_domain::event::{
    Actor, CapKind, DecisionKind, DecisionOption, DecisionResolutionHow, Event, EventBody,
    RunStatus, StopReason,
};
use yunta_domain::fold::{fold, ActiveCallFrame, RunState};
use yunta_domain::grant::GrantProposal;
use yunta_domain::id::{
    DecisionId, Digest, GateId, LeaseId, NodeId, NodePath, OptionId, OutputName, ProviderId, RunId,
    RunRef, RunRefMatch, RunnerName, Seq, SessionId, Timestamp, WorkflowName,
};
use yunta_domain::ingestion::{
    effective_adoption_level, AdoptionLevel, ContentTrust, UntrustedMode,
    DEFAULT_INCIDENT_COOLDOWN_MS,
};
use yunta_domain::launch::{
    InvalidConfigLayer, LaunchIssue, ProviderIssue, SanitizedConfigLayerError, SecretIssue,
};
use yunta_domain::learning::{
    cluster_learning_signals, LearningProposal, LearningProposalStatus, LearningSignal,
    DEFAULT_LEARNING_MIN_CLUSTER_RUNS, DEFAULT_LEARNING_MIN_INCIDENCE_PCT,
    DEFAULT_LEARNING_REJECT_COOLDOWN_MS,
};
use yunta_domain::metrics::MetricsSummaryView;
use yunta_domain::naming::{resolve_workspace_names, ResolvedWorkspaceNames};
use yunta_domain::policy::OrgPolicy;
use yunta_domain::rag::RagReplayKey;
use yunta_domain::scheduler::{next, next_for_call, prefix_step, project_call_state, Step};
use yunta_domain::workflow::{parse_workflow, NodeKind, PromptSource, Workflow};
use yunta_exec::command::run_confined_command;
use yunta_forge::port::{ForgeFactory, ForgePort, StaticForgeFactory};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AdoptionPromoteParams, AdoptionStatusParams, AdoptionStatusView, BoxRunResult,
    DecisionNoteParams, DecisionResolveParams, DecisionSubmission, IngestionSubmitParams,
    IngestionSubmitResult, KnowledgeGetParams, KnowledgeGetResult, KnowledgeResolveParams,
    KnowledgeResolveResult, KnowledgeSearchParams, KnowledgeSearchResult, KnowledgeSyncParams,
    KnowledgeSyncResult, LearningDismissParams, LearningProposalsResult, LearningSignalsParams,
    LearningSignalsResult, LearningTriggerParams, LearningTriggerResult, MetricsExportResult,
    MetricsFlakyResult, PreflightMode, RunDeleteParams, RunDeleteResult, RunGrantParams,
    RunGrantResult, RunPruneParams, RunPruneResult, RunRequest, RunResumeParams, RunStartParams,
    RunVoiceParams, SessionMessageParams, WorkspacePreviewParams,
};
use yunta_protocol::thread::RunPlan;
use yunta_protocol::views::{
    DecisionView, GrantProposalView, LaunchIssueView, ModelDiscoverySource, Page, PreflightIssue,
    PreflightIssueKind, PreflightReport, ProjectInitView, ProjectView, ProviderGatewayStatusView,
    ProviderModelCatalogView, ProviderStatusView, RemediationAction, RunOutline, RunView,
    RunnerChangeView, StatsView, VerifyReport, VoiceMessage, WorkflowInputView,
};
use yunta_providers::declaration::ProviderDeclaration;
use yunta_providers::discovery::{
    binary_fingerprint, passive_catalog, DiscoverySource, ModelDiscoveryCache,
};
use yunta_sandbox::compose::{
    ComposeBackend, ComposeEnvManager, ProvisionedEnvironment, TeardownReport,
};
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::host_paths::HostPaths;
use yunta_sandbox::process::ProcessMark;
use yunta_store::backend::{BlobBackend, ControlStore};
use yunta_store::blobs::LocalBlobStore;
use yunta_store::sqlite::{IncidentCheck, PreparedIngestItem, RunStatusCounts, SqliteStore};
use yunta_store::traits::{BlobStore, EventStore, ObjectRefOwner, StoreError};
use yunta_workspace::git::WorkspaceError;
use yunta_workspace::lease::TreeLease;
use yunta_workspace::manager::WorktreeManager;

use crate::exec_loop::witness::LoginChange;
use crate::exec_loop::{
    default_provider_factory, next_temp_nonce, EngineRuntimeHandle, LiveSessionHandle,
    ProviderFactory, RunEventSink, VoiceSink, DEFAULT_CMD_TIMEOUT_SECS, MAX_STORED_OUTPUT_BYTES,
};
use crate::knowledge::KnowledgeRegistry;
use crate::launch_check::LoopbackGateway;
use crate::merge_queue::QueueJudgment;
use crate::packs::PackManager;
use crate::projection::{
    compute_stats, decision_diff_files, load_questions_document_for_decision,
    project_decision_view, project_run_plan, project_run_view, verify_run_receipt,
};
use crate::rag::{RagBroker, RagQueryContext, RagQueryResult};
use crate::recent::Recent;
use crate::workflows::{sha256_hex, WorkflowStore};

/// A complete check set and the validated configuration used to resolve it.
struct QueueChecks {
    pending_proofs: Vec<(yunta_exec::judge::CheckSpec, Vec<String>)>,
    proofs: crate::tools::validate::ProofFiles,
    target_commit: String,
    cfg: Config,
    specs: Vec<yunta_exec::judge::CheckSpec>,
    gone_checks: Vec<(String, String, String)>,
}

/// Injected clock closure so tests run deterministically with zero wall-clock sleeps.
pub type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

/// Optional composition-root renderer producing the pull request body Markdown from a canonical
/// [`Receipt`] and run event log without introducing presentation crate dependencies in `yunta-engine`.
pub type ReceiptBodyRenderer =
    Arc<dyn Fn(&Receipt, &Digest, &str, &[Event]) -> String + Send + Sync>;

/// Optional gateway session hook minting a short-lived run token and gateway endpoint for a
/// session whose launch the built-in gateway serves. Returns
/// `(gateway_base_url, auth_header_name, jwt_token)` when enabled.
pub type GatewayTokenHook = Arc<
    dyn Fn(&RunId, &SessionId, &str, &str, u64, i64) -> Option<(String, String, String)>
        + Send
        + Sync,
>;

/// Side-effect-free hook reporting the built-in `yunta-server` gateway when it is enabled: its
/// base URL and the model API its upstream speaks, from which each launch decides whether the
/// gateway serves its CLI. Mints no token.
pub type BuiltinGatewayInfoHook =
    Arc<dyn Fn() -> Option<yunta_providers::launch::BuiltinGateway> + Send + Sync>;

/// Optional hook returning extra live daemon secrets (such as gateway provider API keys,
/// webhook signing secrets, and active service tokens) to include in engine redactors.
pub type ExtraSecretsHook = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

/// Resolves the configured git remote URL for `project_root` via [`yunta_workspace::git::HermeticGit`]
/// searching `path_var` for `git`, cleaning up its temporary scratch directory before returning.
pub fn resolve_git_remote_url(project_root: &Path, remote: &str, path_var: &str) -> Option<String> {
    let scratch = std::env::temp_dir().join(format!(
        "yunta-git-remote-{}-{}",
        std::process::id(),
        next_temp_nonce()
    ));
    let git = yunta_workspace::git::HermeticGit::new(scratch.clone(), path_var).ok()?;
    let res = git
        .run(project_root, &["remote", "get-url", "--", remote])
        .ok();
    // best-effort: clean up temporary hermetic git scratch directory.
    let _ = std::fs::remove_dir_all(&scratch);
    let url = res?;
    let trimmed = url.stdout.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn empty_append() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Internal,
        Some("store"),
        "atomic event append returned no event",
    )
}

/// Verifies that the SQLite database file at `path` passes `PRAGMA integrity_check`.
pub fn verify_sqlite_database_file(path: &Path) -> Result<(), ProtocolError> {
    yunta_store::server_state::verify_sqlite_database_file(path)
        .map_err(|err| ProtocolError::invalid("corrupt_database", err.to_string()))
}

/// Shared project advisory for preflight and migration previews.
#[must_use]
pub fn starter_pin_warning(runners: &str) -> String {
    let families = KnownCli::ALL
        .iter()
        .flat_map(|cli| cli.profile().families().iter().copied())
        .collect::<Vec<_>>()
        .join(", ");
    format!("Fixed pins in .yunta/config.yaml match a starter template: {runners}. Keep intentional pins. Model aliases {families} follow the latest in each family. Review with yunta migrate. To switch all matching project pins to auto (provider default), run yunta migrate --apply --id config.project.auto_models or use Settings > Apply migration.")
}

/// Load outcome for one configuration layer (`machine`, `person`, or `project`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigLayerLoadState {
    Absent,
    Loaded {
        revision: String,
        starter_pins: Vec<String>,
    },
    Invalid {
        path: PathBuf,
        rule: String,
        message: String,
        fix: Option<String>,
        line: Option<usize>,
        column: Option<usize>,
        length: Option<usize>,
    },
}

/// Explicit per-layer configuration load report alongside the merged effective [`Config`].
#[derive(Debug, Clone)]
pub struct LoadedConfigReport {
    pub machine: ConfigLayerLoadState,
    pub organization: ConfigLayerLoadState,
    pub person: ConfigLayerLoadState,
    pub project: ConfigLayerLoadState,
    pub effective: Arc<Config>,
    pub revision: Option<u64>,
    /// Exact raw bytes read from `.yunta/config.yaml` (empty when absent or skipped on an unsafe
    /// implicit root), captured once without TOCTOU for `RunCreated.project_config_blob`.
    pub project_raw_bytes: Arc<[u8]>,
}

/// The configuration a start freezes, with the organization policy that clamped it.
struct StartConfig {
    report: LoadedConfigReport,
    config: Config,
    policy: Option<OrgPolicy>,
    policy_generation: u64,
}

/// What the configuration says now that differs from what a run froze, for one failure
/// decision. Computed each time it is read and never stored: the person usually edits the file
/// after the node fails.
pub(crate) struct LiveDrift {
    /// The runner definitions `rebind` applies, each with the name the run knows it by.
    pub(crate) change: BTreeMap<RunnerName, RunnerConfig>,
    /// Why `rebind` applies nothing now: no change, or a change the checks refuse.
    pub(crate) refusal: Option<ProtocolError>,
    /// Keys of the frozen configuration, and `workflow`, that a start now freezes differently.
    pub(crate) frozen: Vec<String>,
    /// The layer whose file defines the changed runners now, when one layer does.
    pub(crate) defined_in: Option<ConfigScope>,
}

/// What the organization's ceiling leaves for a grant of one cap to one run. Read when a cap
/// decision is shown and again when it resolves, never stored: a grant or a new policy changes
/// it.
struct OrgGrantRoom {
    /// The organization's ceiling, in the cap's base unit.
    ceiling: u64,
    /// The most a grant may add before the run's cap passes `ceiling`.
    room: u64,
}

/// Pre-validated configuration bundle carried from RPC dispatch into work-item ingestion
/// so the frozen project `.yunta/config.yaml` bytes are persisted without re-reading disk.
#[derive(Clone)]
pub struct PreloadedStartConfig {
    pub config: Arc<Config>,
    pub revision: Option<u64>,
    pub project_raw_bytes: Arc<[u8]>,
}

fn raw_bytes_for_project_read(read: &ConfigLayerRawRead) -> Arc<[u8]> {
    match read {
        ConfigLayerRawRead::Bytes(bytes) => Arc::from(bytes.as_slice()),
        ConfigLayerRawRead::Absent | ConfigLayerRawRead::IoError(_) => Arc::from(&[][..]),
    }
}

#[cfg(unix)]
pub(crate) fn restrict_probe_dirs_owner_only(dirs: &[PathBuf]) {
    use std::os::unix::fs::PermissionsExt as _;
    for dir in dirs {
        // best-effort: ignore chmod error on filesystems without Unix mode bits.
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
}

/// Reads the live trusted layers that are not the project's, in precedence order: machine,
/// organization, and person when `person_root` is given. Fails with the first one that does not
/// parse, so nothing resolves from part of a configuration.
/// Not [`load_trusted_layers`]: that one serves status screens and skips a broken layer.
pub(crate) fn read_trusted_host_layers(
    data_dir: &Path,
    person_root: Option<&Path>,
) -> Result<Vec<yunta_domain::config::ConfigLayer>, Box<InvalidConfigLayer>> {
    let mut spec = vec![
        (
            PathBuf::from("/etc/yunta/config.yaml"),
            ConfigScope::Machine,
        ),
        (resolve_org_config_path(data_dir), ConfigScope::Organization),
    ];
    if let Some(person_root) = person_root {
        spec.push((person_root.join("config.yaml"), ConfigScope::Person));
    }
    let mut layers = Vec::new();
    for (path, scope) in spec {
        let raw = read_config_layer_raw(&path);
        let (state, layer) = parse_config_layer_raw(&raw, path, scope);
        if let Some(invalid) = invalid_layer(scope, &state) {
            return Err(invalid);
        }
        layers.extend(layer);
    }
    Ok(layers)
}

/// Where the project layer of a host config comes from.
#[derive(Clone, Copy)]
pub(crate) enum HostProjectLayer<'a> {
    /// No project layer: the trusted layers alone, as for a run that started without a project
    /// file or a probe that leaves the project out.
    Absent,
    /// The project file a run started with (`RunCreated.project_config_blob`): a run never
    /// reads the live project file again.
    RunStart(&'a Digest),
    /// The project file on disk now, for a launch that belongs to no run.
    Live,
}

/// The layer `state` describes, as each reader may see it, when it does not parse. Boxed: both
/// readers' copies of the diagnostic outweigh every other error a launch carries.
fn invalid_layer(
    scope: ConfigScope,
    state: &ConfigLayerLoadState,
) -> Option<Box<InvalidConfigLayer>> {
    Some(Box::new(InvalidConfigLayer {
        local: sanitize_config_layer_error(scope, state, false)?,
        remote: sanitize_config_layer_error(scope, state, true)?,
    }))
}

/// Why a launch's host config does not resolve.
#[derive(Debug, Clone)]
pub(crate) enum HostConfigError {
    /// A layer does not parse. A person repairs it, and the launch can then start. `remote` is
    /// the reader the refusal of a request is written for.
    Layer {
        layer: Box<InvalidConfigLayer>,
        remote: bool,
    },
    /// The project file the run started with cannot be read: no repair brings it back.
    Engine(ProtocolError),
}

impl From<HostConfigError> for ProtocolError {
    fn from(err: HostConfigError) -> Self {
        match err {
            HostConfigError::Layer { layer, remote } => {
                crate::refusal::launch_refusal(layer, remote)
            }
            HostConfigError::Engine(err) => err,
        }
    }
}

impl LoadedConfigReport {
    /// Returns every layer that failed to parse in precedence order (`machine`, `organization`, `person`, `project`).
    #[must_use]
    pub fn invalid_layers(&self) -> Vec<(ConfigScope, &ConfigLayerLoadState)> {
        let mut out = Vec::new();
        for (scope, state) in [
            (ConfigScope::Machine, &self.machine),
            (ConfigScope::Organization, &self.organization),
            (ConfigScope::Person, &self.person),
            (ConfigScope::Project, &self.project),
        ] {
            if matches!(state, ConfigLayerLoadState::Invalid { .. }) {
                out.push((scope, state));
            }
        }
        out
    }

    /// Returns `true` when `.yunta/config.yaml` exists on disk or at least one runner is configured
    /// across effective layers.
    #[must_use]
    pub fn is_project_initialized(&self) -> bool {
        !matches!(self.project, ConfigLayerLoadState::Absent)
            || !self.effective.run.runners.is_empty()
    }
}

/// Redacts host filesystem paths and server-side (`machine`/`person`) details when `is_remote` is `true`.
#[must_use]
pub fn sanitize_config_layer_error(
    scope: ConfigScope,
    state: &ConfigLayerLoadState,
    is_remote: bool,
) -> Option<SanitizedConfigLayerError> {
    let ConfigLayerLoadState::Invalid {
        path,
        rule,
        message,
        fix,
        line,
        column,
        length,
    } = state
    else {
        return None;
    };
    let scope_name = match scope {
        ConfigScope::Machine => "machine",
        ConfigScope::Organization => "organization",
        ConfigScope::Person => "person",
        ConfigScope::Project => "project",
        ConfigScope::RunFlags => "run_flags",
    };
    if !is_remote {
        return Some(SanitizedConfigLayerError {
            scope: scope_name.to_string(),
            path: path.display().to_string(),
            rule: rule.clone(),
            message: message.clone(),
            fix: fix.clone(),
            line: *line,
            column: *column,
            length: *length,
        });
    }
    match scope {
        ConfigScope::Project => {
            let abs = path.display().to_string();
            let redacted_msg = if abs.is_empty() {
                message.clone()
            } else {
                message.replace(&abs, ".yunta/config.yaml")
            };
            let redacted_fix = fix.as_ref().map(|f| {
                if abs.is_empty() {
                    f.clone()
                } else {
                    f.replace(&abs, ".yunta/config.yaml")
                }
            });
            Some(SanitizedConfigLayerError {
                scope: "project".to_string(),
                path: ".yunta/config.yaml".to_string(),
                rule: rule.clone(),
                message: redacted_msg,
                fix: redacted_fix,
                line: *line,
                column: *column,
                length: *length,
            })
        }
        ConfigScope::Machine
        | ConfigScope::Organization
        | ConfigScope::Person
        | ConfigScope::RunFlags => Some(SanitizedConfigLayerError {
            scope: "server".to_string(),
            path: "<redacted>".to_string(),
            rule: "config_invalid".to_string(),
            message: "server configuration layer is invalid; contact a server administrator"
                .to_string(),
            fix: Some(
                "contact a server administrator to repair the server configuration".to_string(),
            ),
            line: None,
            column: None,
            length: None,
        }),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfigLayerRawRead {
    Absent,
    Bytes(Vec<u8>),
    IoError(String),
}

fn read_config_layer_raw(path: &Path) -> ConfigLayerRawRead {
    match std::fs::read(path) {
        Ok(bytes) => ConfigLayerRawRead::Bytes(bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => ConfigLayerRawRead::Absent,
        Err(err) => ConfigLayerRawRead::IoError(err.to_string()),
    }
}

fn read_project_config_layer_raw(project_root: &Path) -> ConfigLayerRawRead {
    if !project_root.exists() {
        return ConfigLayerRawRead::Absent;
    }
    match crate::workflows::ensure_no_symlink_escape_under(project_root, &[".yunta", "config.yaml"])
    {
        Ok(safe_path) => read_config_layer_raw(&safe_path),
        Err(err) => ConfigLayerRawRead::IoError(err.fix),
    }
}

fn parse_config_layer_raw(
    raw_read: &ConfigLayerRawRead,
    path: PathBuf,
    scope: ConfigScope,
) -> (ConfigLayerLoadState, Option<ConfigLayer>) {
    let bytes = match raw_read {
        ConfigLayerRawRead::Absent => return (ConfigLayerLoadState::Absent, None),
        ConfigLayerRawRead::IoError(err) => {
            return (
                ConfigLayerLoadState::Invalid {
                    path,
                    rule: "io".to_string(),
                    message: format!("cannot read configuration file: {err}"),
                    fix: Some(
                        "check file permissions and ensure the path is a readable YAML file"
                            .to_string(),
                    ),
                    line: None,
                    column: None,
                    length: None,
                },
                None,
            );
        }
        ConfigLayerRawRead::Bytes(bytes) => bytes,
    };
    let revision = sha256_hex(bytes);
    let raw = match std::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(err) => {
            return (
                ConfigLayerLoadState::Invalid {
                    path,
                    rule: "config_utf8".to_string(),
                    message: format!("configuration file is not valid UTF-8: {err}"),
                    fix: Some("save the configuration file as valid UTF-8 YAML".to_string()),
                    line: None,
                    column: None,
                    length: None,
                },
                None,
            );
        }
    };
    match parse_config(raw, scope) {
        Ok(layer) => {
            let starter_pins = layer
                .config
                .run
                .runners
                .iter()
                .filter_map(|(name, runner)| {
                    runner
                        .model
                        .as_deref()
                        .filter(|model| yunta_domain::edit::starter_inherited_pin(model))
                        .map(|model| format!("{name} ({model})"))
                })
                .collect();
            (
                ConfigLayerLoadState::Loaded {
                    revision,
                    starter_pins,
                },
                Some(layer),
            )
        }
        Err(err) => {
            let (line, column, length) = err.span.to_caret(raw);
            (
                ConfigLayerLoadState::Invalid {
                    path,
                    rule: err.rule.to_string(),
                    message: err.message,
                    fix: err.fix,
                    line: (line > 0).then_some(line),
                    column: (column > 0).then_some(column),
                    length: (length > 0).then_some(length),
                },
                None,
            )
        }
    }
}

/// Loads and merges the machine (`/etc/yunta/config.yaml`), person
/// (`<person_root>/config.yaml`), and project (`<project_root>/.yunta/config.yaml`)
/// configuration layers in precedence order; a project at `home` has no project layer.
///
/// Tolerant for daemon startup: invalid layers are logged as warnings so clients can connect
/// and repair configuration.
pub fn load_effective_config(project_root: &Path, person_root: &Path, home: &Path) -> Config {
    load_effective_config_with_machine_path(
        Path::new("/etc/yunta/config.yaml"),
        project_root,
        person_root,
        home,
    )
}

fn load_explicit_project_base_for(
    project_root: &Path,
    person_root: &Path,
    home: &Path,
) -> Option<String> {
    let mut specs = vec![
        (
            PathBuf::from("/etc/yunta/config.yaml"),
            ConfigScope::Machine,
        ),
        (person_root.join("config.yaml"), ConfigScope::Person),
    ];
    if !crate::workflows::is_unsafe_implicit_init_root(project_root, person_root, home) {
        specs.push((
            project_root.join(".yunta/config.yaml"),
            ConfigScope::Project,
        ));
    }
    let mut explicit = None;
    for (path, scope) in specs {
        let raw = if scope == ConfigScope::Project {
            read_project_config_layer_raw(project_root)
        } else {
            read_config_layer_raw(&path)
        };
        let (_, parsed) = parse_config_layer_raw(&raw, path, scope);
        if let Some(layer) = parsed {
            if layer.explicit_project_base {
                let trimmed = layer.config.run.project_base.trim();
                if !trimmed.is_empty() {
                    explicit = Some(trimmed.to_string());
                }
            }
        }
    }
    explicit
}

fn resolve_default_base_branch_blocking(
    explicit_node_base: Option<&str>,
    project_root: &Path,
    person_root: &Path,
    home: &Path,
    forge: &Arc<dyn ForgePort>,
    workspace: &WorktreeManager,
) -> String {
    if let Some(node_base) = explicit_node_base.map(str::trim).filter(|s| !s.is_empty()) {
        return node_base.to_string();
    }
    if let Some(cfg_base) = load_explicit_project_base_for(project_root, person_root, home) {
        return cfg_base;
    }
    if let Some(forge_default) = forge
        .default_branch()
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return forge_default;
    }
    let cfg = load_effective_config(project_root, person_root, home);
    if let Some(remote_head) = workspace
        .git()
        .default_remote_branch(project_root, &cfg.run.forge.remote)
    {
        return remote_head;
    }
    if cfg.run.project_base.trim().is_empty() {
        "main".to_string()
    } else {
        cfg.run.project_base
    }
}

/// Returns `true` when `project_root/.yunta` resolves to the same directory as `person_root`
/// (for example when `project_root` is `$HOME`), preventing the personal configuration file from
/// being re-parsed as a project layer or overwritten by project-scope writes.
#[must_use]
pub fn project_yunta_collides_with_person(project_root: &Path, person_root: &Path) -> bool {
    let proj_yunta = project_root.join(".yunta");
    let canon_proj_yunta = std::fs::canonicalize(&proj_yunta).unwrap_or_else(|_| {
        std::fs::canonicalize(project_root)
            .map(|p| p.join(".yunta"))
            .unwrap_or(proj_yunta)
    });
    let canon_person = std::fs::canonicalize(person_root).unwrap_or_else(|_| {
        person_root
            .parent()
            .and_then(|parent| std::fs::canonicalize(parent).ok())
            .and_then(|parent| person_root.file_name().map(|name| parent.join(name)))
            .unwrap_or_else(|| person_root.to_path_buf())
    });
    canon_proj_yunta == canon_person
}

fn load_config_layers(
    spec: &[(PathBuf, ConfigScope)],
    project_root: Option<&Path>,
    log_context: &str,
) -> Config {
    let mut layers = Vec::new();
    for (path, scope) in spec {
        let raw_read = if *scope == ConfigScope::Project {
            if let Some(root) = project_root {
                read_project_config_layer_raw(root)
            } else {
                read_config_layer_raw(path)
            }
        } else {
            read_config_layer_raw(path)
        };
        let (state, parsed) = parse_config_layer_raw(&raw_read, path.clone(), *scope);
        match state {
            ConfigLayerLoadState::Loaded { .. } => {
                if let Some(layer) = parsed {
                    layers.push(layer);
                }
            }
            ConfigLayerLoadState::Invalid {
                path,
                rule,
                message,
                ..
            } => {
                tracing::warn!(
                    path = %path.display(),
                    rule = %rule,
                    "ignoring invalid configuration layer {log_context}: {message}"
                );
            }
            ConfigLayerLoadState::Absent => {}
        }
    }
    if layers.is_empty() {
        Config::default()
    } else {
        resolve_layers(&layers)
    }
}

/// Loads and merges ONLY the trusted machine (`/etc/yunta/config.yaml`) and person
/// (`<person_root>/config.yaml`) configuration layers, excluding project `.yunta/config.yaml`.
///
/// Used when resolving host-trusted credentials such as `forge.token` so an untrusted
/// repository cannot trigger host secret resolution or steal forge authentication.
pub fn load_trusted_machine_person_config(machine_path: &Path, person_root: &Path) -> Config {
    load_config_layers(
        &[
            (machine_path.to_path_buf(), ConfigScope::Machine),
            (person_root.join("config.yaml"), ConfigScope::Person),
        ],
        None,
        "in trusted scope",
    )
}

/// Loads and merges the trusted layers that are not the project's: machine, organization, and
/// person when `person_root` is given. Not [`load_trusted_machine_person_config`]: that one
/// skips the organization layer.
pub fn load_trusted_layers(
    machine_path: &Path,
    data_dir: &Path,
    person_root: Option<&Path>,
) -> Config {
    let mut spec = vec![
        (machine_path.to_path_buf(), ConfigScope::Machine),
        (resolve_org_config_path(data_dir), ConfigScope::Organization),
    ];
    if let Some(person_root) = person_root {
        spec.push((person_root.join("config.yaml"), ConfigScope::Person));
    }
    load_config_layers(&spec, None, "in trusted scope")
}

/// Loads and merges an explicit machine config path with person and project layers,
/// logging a warning when any layer fails to parse so daemon startup stays tolerant.
pub fn load_effective_config_with_machine_path(
    machine_path: &Path,
    project_root: &Path,
    person_root: &Path,
    home: &Path,
) -> Config {
    let mut spec = vec![
        (machine_path.to_path_buf(), ConfigScope::Machine),
        (person_root.join("config.yaml"), ConfigScope::Person),
    ];
    if !crate::workflows::is_unsafe_implicit_init_root(project_root, person_root, home) {
        spec.push((
            project_root.join(".yunta/config.yaml"),
            ConfigScope::Project,
        ));
    }
    load_config_layers(&spec, Some(project_root), "during daemon startup")
}

/// Pre-resolved ingestion routing decision passed from a dispatcher into
/// [`Engine::ingest_work_item_with_resolved_route`] so routing rules evaluate once on the
/// originating engine and target engines never re-route or drop resolved input bindings.
#[derive(Debug, Clone)]
pub struct ResolvedIngestionRoute {
    /// Resolved target project identifier recorded in `RunCreated.spend_project`.
    pub project_id: String,
    /// Resolved workflow name to validate and execute.
    pub workflow: String,
    /// Resolved workflow input bindings, kept distinct between routing-rule expressions
    /// and already-rendered literal values.
    pub inputs: yunta_domain::ingestion::IngestionInputBindings,
}

/// Resolved per-stage input maps produced when an initiative stage unlocks downstream stages.
pub type StageInputMap = BTreeMap<String, BTreeMap<String, String>>;

/// Terminal outcome and metadata recorded when completing one initiative stage.
#[derive(Debug, Clone)]
pub struct StageCompletion {
    pub status: yunta_domain::initiative::InitiativeStageStatus,
    pub expected_attempt: Option<u32>,
    pub pr_url: Option<String>,
    pub head_sha: Option<String>,
    pub merge_sha: Option<String>,
    pub outputs: BTreeMap<String, String>,
    pub operation_status: Option<yunta_domain::workspaces::WorkStatus>,
    pub failure_reason: Option<String>,
}

impl StageCompletion {
    /// Creates a stage completion payload with `status` and empty optional metadata.
    #[must_use]
    pub fn new(status: yunta_domain::initiative::InitiativeStageStatus) -> Self {
        Self {
            status,
            expected_attempt: None,
            pr_url: None,
            head_sha: None,
            merge_sha: None,
            outputs: BTreeMap::new(),
            operation_status: None,
            failure_reason: None,
        }
    }
}

/// Static published-operation contract definition validated against an owner workflow
/// without requiring caller-supplied invocation values.
#[derive(Debug, Clone, Copy)]
pub struct OperationContractDefinition<'a> {
    pub operation_name: &'a str,
    pub workflow: &'a str,
    pub allowed_inputs: &'a [String],
    pub declared_outputs: &'a [String],
    pub allow_person: bool,
}

/// Declared published-operation contract and supplied inputs validated against an owner workflow.
#[derive(Debug, Clone, Copy)]
pub struct OperationContractCheck<'a> {
    pub operation_name: &'a str,
    pub workflow: &'a str,
    pub allowed_inputs: &'a [String],
    pub declared_outputs: &'a [String],
    pub supplied: &'a BTreeMap<String, String>,
    pub allow_person: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OperationContractInputMode {
    Concrete,
    StaticPlan,
}

/// Maximum blob size accepted for engine-stored documents and notes (4 MiB).
const DEFAULT_MAX_OBJECT_BYTES: u64 = MAX_STORED_OUTPUT_BYTES;

/// Room for the plans and answers of a few hundred runs, which every list of runs reads (8 MiB).
const RECENT_BLOB_BYTES: usize = 8 * 1024 * 1024;

/// Default confined command timeout in seconds for `command` nodes and `box.run`.
const COMMAND_NODE_TIMEOUT_SECS: u64 = DEFAULT_CMD_TIMEOUT_SECS;

/// Number of trailing events folded before persisting a fresh `run_snapshots` row
/// so replay and failover stay bounded without writing on every single event.
const RUN_SNAPSHOT_INTERVAL: usize = 16;

/// Bounded FIFO concurrency for blocking SQLite/FS ingestion work so bursts coalesce
/// into a handful of group-commit transactions without stampeding Tokio's blocking pool.
/// Maximum concurrent blocking preparation tasks for `ingestion.submit` bursts so a 50-webhook
/// burst prepares in 1–2 waves and coalesces cleanly into large group-commit batches without
/// exhausting Tokio's blocking pool.
const INGEST_BLOCKING_PERMITS: usize = 32;

/// Maximum number of `(project_id, pack_ref)` adoption entries retained in memory per [`Engine`].
const MAX_ADOPTION_CACHE_ENTRIES: usize = 256;

/// Maximum number of content-validated checked workflow + blob digest entries cached in memory.
const MAX_CHECKED_WF_CACHE_ENTRIES: usize = 64;

/// Safety grace window in seconds preserving recently written unreferenced blobs during
/// [`Engine::gc`], run deletion, and pruning so concurrent puts cannot race `object_refs`.
const INFLIGHT_BLOB_GC_GRACE_SECS: u64 = 60;

/// Milliseconds in one 24-hour day for organization retention ceilings.
const RETENTION_DAY_MS: i64 = 24 * 60 * 60 * 1_000;

/// Reserved prefix for engine-internal idempotency keys (such as merge-repair child runs)
/// so user-supplied `RunRequest.idempotency_key` values cannot collide with or pre-seed them.
/// Prefix reserving internal run idempotency keys (merge-repair and scheduled firings)
/// so external `run.start` callers cannot hijack or collide with internal admissions.
pub const INTERNAL_IDEMPOTENCY_PREFIX: &str = "__yunta_internal:";

/// Refuses a request that names what only internal runs may: the merge-repair input or an
/// idempotency key under [`INTERNAL_IDEMPOTENCY_PREFIX`]. A caller's start is refused by it
/// before its idempotency key is looked up, so a request never gets an internal run back.
fn refuse_reserved_names(req: &RunRequest) -> Result<(), ProtocolError> {
    if req.inputs.contains_key("merge-repair-item-id")
        || req.inputs.contains_key("merge_repair_item_id")
    {
        return Err(ProtocolError::invalid(
            "reserved_input",
            "input `merge-repair-item-id` is reserved for internal merge-queue repair runs",
        ));
    }
    if req
        .idempotency_key
        .as_deref()
        .is_some_and(|k| k.starts_with(INTERNAL_IDEMPOTENCY_PREFIX))
    {
        return Err(ProtocolError::invalid(
            "reserved_idempotency_key",
            format!(
                "idempotency keys starting with `{INTERNAL_IDEMPOTENCY_PREFIX}` are reserved for internal runs"
            ),
        ));
    }
    Ok(())
}

/// Lease duration in milliseconds for serializing concurrent merge queue reconcile ticks across pods.
const MERGE_QUEUE_RECONCILE_LOCK_MS: i64 = 60_000;

/// Milliseconds per second used when deriving `GateNode.expires` deadlines.
const MS_PER_SECOND: i64 = 1_000;

/// Four attempts absorb racing checkpoints while bounding a contended worker transition.
const MAX_WORKER_TRANSITION_RETRIES: usize = 4;

/// Thirty seconds tolerates six missed heartbeats at the default worker cadence.
pub const DEFAULT_WORKER_HEARTBEAT_TIMEOUT_MS: i64 = 30_000;

fn effective_object_size_limit(cfg: &RunConfig) -> u64 {
    if cfg.limits.object_size.0 == 0 {
        DEFAULT_MAX_OBJECT_BYTES
    } else {
        cfg.limits.object_size.0
    }
}

fn effective_checkpoint_limit(cfg: &Config) -> u64 {
    if cfg.run.limits.checkpoint_size.0 == 0 {
        yunta_domain::cluster::MAX_CHECKPOINT_BYTES
    } else {
        cfg.run.limits.checkpoint_size.0
    }
}

fn resolve_org_config_path(data_dir: &Path) -> PathBuf {
    if let Ok(raw) = std::env::var("YUNTA_ORG_CONFIG") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let data_candidate = data_dir.join("org-config.yaml");
    if data_candidate.exists() {
        return data_candidate;
    }
    PathBuf::from("/etc/yunta/org-config.yaml")
}

fn apply_run_request_overrides(
    wf: &mut Workflow,
    effective_gates: &mut BTreeMap<yunta_domain::id::GateId, OptionId>,
    req: &RunRequest,
    cfg: &Config,
) -> Result<(), ProtocolError> {
    // Check explicit answers on new requests only. Replaying frozen workflows
    // must preserve the gate choices that the run originally accepted.
    for (name, answer) in &req.gates {
        let gate = NodeId::parse(name.as_str()).ok()
            .and_then(|id| wf.nodes.get(&id))
            .and_then(|node| match &node.kind {
                NodeKind::Gate(gate) => Some(gate),
                _ => None,
            })
            .ok_or_else(|| ProtocolError::invalid("unknown_gate",
                format!("Workflow {} has no gate {name}. Remove that answer or select the workflow that defines it.", req.workflow)))?;
        if !gate.options.iter().any(|option| option.id == *answer) {
            return Err(ProtocolError::invalid(
                "unknown_gate_option",
                format!(
                    "Gate {name} in {} has no option {answer}. Check the workflow before starting.",
                    req.workflow
                ),
            ));
        }
    }
    // Stored overrides replay the choices accepted when the run started.
    for key in req
        .runners
        .keys()
        .filter(|k| !matches!(k.as_str(), "*" | "default"))
    {
        let Ok(nid) = NodeId::parse(key.trim()) else {
            continue;
        };
        if wf
            .nodes
            .get(&nid)
            .is_some_and(|node| matches!(&node.kind, NodeKind::Agent(a) if a.runners.len() > 1))
        {
            return Err(ProtocolError::invalid(
                "review_roles_required",
                format!(
                    "Node {nid} requires multiple reviewers. A single runner cannot replace them."
                ),
            ));
        }
    }
    apply_run_request_overrides_raw(wf, effective_gates, req.ask_always, &req.runners, &cfg.run)
}

fn apply_ask_always_and_approver_gates(
    wf: &mut Workflow,
    effective_gates: &mut BTreeMap<GateId, OptionId>,
    ask_always: bool,
) {
    if ask_always {
        wf.defaults.ask = Some(yunta_domain::config::AskPolicy::Always);
        for node in wf.nodes.values_mut() {
            match &mut node.kind {
                NodeKind::Gate(g) if g.external.is_none() => {
                    g.ask = Some(yunta_domain::config::AskPolicy::Always);
                }
                NodeKind::Agent(a) => {
                    a.ask = Some(yunta_domain::config::AskPolicy::Always);
                }
                _ => {}
            }
        }
        effective_gates.clear();
    }
    for (nid, node) in &wf.nodes {
        if let NodeKind::Gate(g) = &node.kind {
            if !g.approvers.is_empty() {
                if let Ok(gid) = GateId::parse(nid.as_str()) {
                    effective_gates.remove(&gid);
                }
            }
        }
    }
}

fn validate_hierarchical_runner_overrides(
    root_wf: &Workflow,
    runners: &BTreeMap<String, RunnerName>,
    workflows: &WorkflowStore,
    allow_person: bool,
    max_call_depth: u32,
) -> Result<(), ProtocolError> {
    for node_key in runners.keys() {
        let trimmed = node_key.trim();
        if trimmed == "*" || trimmed == "default" || !trimmed.contains('/') {
            continue;
        }
        let path = NodePath::parse(trimmed).map_err(|e| {
            ProtocolError::invalid(
                "unknown_node",
                format!("invalid node path `{node_key}` in `--runner` override: {e}"),
            )
        })?;
        let segments: Vec<&str> = path.as_str().split('/').collect();
        let call_hops = segments.len().saturating_sub(1);
        if call_hops > max_call_depth as usize {
            return Err(ProtocolError::invalid(
                "call_depth_exceeded",
                format!(
                    "`--runner` override `{node_key}` traverses {call_hops} `call` hops, exceeding `limits.call_depth` ({max_call_depth})"
                ),
            ));
        }
        let mut cur_wf = root_wf.clone();
        for (idx, seg) in segments.iter().enumerate() {
            let nid = NodeId::parse(seg).map_err(|e| {
                ProtocolError::invalid(
                    "unknown_node",
                    format!(
                        "invalid node segment `{seg}` in `--runner` override `{node_key}`: {e}"
                    ),
                )
            })?;
            let Some(node) = cur_wf.nodes.get(&nid) else {
                return Err(ProtocolError::invalid(
                    "unknown_node",
                    format!("node `{node_key}` in `--runner` override does not exist in workflow"),
                ));
            };
            if idx + 1 < segments.len() {
                let next_depth = u32::try_from(idx + 1).unwrap_or(u32::MAX);
                if next_depth > max_call_depth {
                    return Err(ProtocolError::invalid(
                        "call_depth_exceeded",
                        format!(
                            "workflow `call` depth {next_depth} exceeds `limits.call_depth` ({max_call_depth})"
                        ),
                    ));
                }
                let NodeKind::Call(c) = &node.kind else {
                    return Err(ProtocolError::invalid(
                        "invalid_runner_override",
                        format!(
                            "segment `{seg}` in `--runner` override `{node_key}` is not a `call` node"
                        ),
                    ));
                };
                let (_, sub_wf) = workflows
                    .get_scoped(c.workflow.as_str(), None, allow_person)
                    .map_err(|_| {
                        ProtocolError::invalid(
                            "unknown_node",
                            format!(
                                "called workflow `{}` in `--runner` override `{node_key}` was not found",
                                c.workflow
                            ),
                        )
                    })?;
                cur_wf = sub_wf;
            } else if matches!(&node.kind, NodeKind::Agent(a) if a.runners.len() > 1) {
                return Err(ProtocolError::invalid("review_roles_required", format!(
                    "Node {node_key} requires multiple reviewers. A single runner cannot replace them."
                )));
            } else if !matches!(node.kind, NodeKind::Agent(_) | NodeKind::Tasks(_)) {
                return Err(ProtocolError::invalid(
                    "invalid_runner_override",
                    format!(
                        "node `{node_key}` does not run a provider session and cannot take a runner override"
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn apply_run_request_overrides_raw(
    wf: &mut Workflow,
    effective_gates: &mut BTreeMap<GateId, OptionId>,
    ask_always: bool,
    runners: &BTreeMap<String, RunnerName>,
    cfg: &RunConfig,
) -> Result<(), ProtocolError> {
    apply_ask_always_and_approver_gates(wf, effective_gates, ask_always);
    for (node_key, runner_name) in runners {
        if !cfg.runners.contains_key(runner_name) {
            return Err(ProtocolError::invalid(
                "unknown_runner",
                format!(
                    "runner override `{runner_name}` is not declared under `runners:` in config"
                ),
            ));
        }
        let trimmed = node_key.trim();
        if trimmed == "*" || trimmed == "default" {
            wf.defaults.runner = Some(runner_name.clone());
            continue;
        }
        if trimmed.contains('/') {
            let path = NodePath::parse(trimmed).map_err(|e| {
                ProtocolError::invalid(
                    "unknown_node",
                    format!("invalid node path `{node_key}` in `--runner` override: {e}"),
                )
            })?;
            let first = path.as_str().split('/').next().unwrap_or_default();
            let first_ok = NodeId::parse(first)
                .ok()
                .and_then(|nid| wf.nodes.get(&nid))
                .is_some_and(|n| matches!(n.kind, NodeKind::Call(_)));
            if !first_ok {
                return Err(ProtocolError::invalid(
                    "unknown_node",
                    format!(
                        "hierarchical `--runner` override `{node_key}` must start with a `call` node in this workflow"
                    ),
                ));
            }
            continue;
        }
        let nid = NodeId::parse(trimmed).map_err(|e| {
            ProtocolError::invalid(
                "unknown_node",
                format!("invalid node id `{node_key}` in `--runner` override: {e}"),
            )
        })?;
        let Some(node) = wf.nodes.get_mut(&nid) else {
            return Err(ProtocolError::invalid(
                "unknown_node",
                format!("node `{nid}` in `--runner` override does not exist in workflow"),
            ));
        };
        match &mut node.kind {
            NodeKind::Agent(a) => {
                a.runner = Some(runner_name.clone());
                a.runners.clear();
            }
            NodeKind::Tasks(t) => {
                t.runner = Some(runner_name.clone());
            }
            _ => {
                return Err(ProtocolError::invalid(
                    "invalid_runner_override",
                    format!("node `{nid}` does not run a provider session and cannot take a runner override"),
                ));
            }
        }
    }
    Ok(())
}

fn apply_call_overrides_raw(
    wf: &mut Workflow,
    given_gates: &mut BTreeMap<GateId, OptionId>,
    call_path: &NodePath,
    ask_always: bool,
    runner_overrides: &BTreeMap<String, RunnerName>,
    cfg: &RunConfig,
) -> Result<(), ProtocolError> {
    apply_ask_always_and_approver_gates(wf, given_gates, ask_always);
    let prefix = format!("{}/", call_path.as_str());
    for (node_key, runner_name) in runner_overrides {
        if !cfg.runners.contains_key(runner_name) {
            return Err(ProtocolError::invalid(
                "unknown_runner",
                format!(
                    "runner override `{runner_name}` is not declared under `runners:` in config"
                ),
            ));
        }
        let trimmed = node_key.trim();
        if trimmed == "*" || trimmed == "default" {
            wf.defaults.runner = Some(runner_name.clone());
            continue;
        }
        let Some(child_key) = trimmed.strip_prefix(&prefix) else {
            continue;
        };
        if child_key.contains('/') {
            continue;
        }
        let Ok(nid) = NodeId::parse(child_key) else {
            continue;
        };
        let Some(node) = wf.nodes.get_mut(&nid) else {
            continue;
        };
        match &mut node.kind {
            NodeKind::Agent(a) => {
                a.runner = Some(runner_name.clone());
                a.runners.clear();
            }
            NodeKind::Tasks(t) => {
                t.runner = Some(runner_name.clone());
            }
            _ => {}
        }
    }
    Ok(())
}

enum InputValidationFaultKind {
    /// Required input missing or blank text (only emitted in `PreflightMode::Launch`).
    MissingRequired { is_request: bool },
    /// Caller-supplied input value failed type, enum, or document validation.
    InvalidSupplied { expected: &'static str },
    /// Workflow YAML `default` failed validation (or an explicit required text default is blank).
    InvalidDefault { expected: &'static str },
}

struct InputValidationFault {
    key: String,
    kind: InputValidationFaultKind,
}

fn evaluate_workflow_inputs(
    wf: &Workflow,
    raw_inputs: &BTreeMap<String, String>,
    request_opt: Option<&str>,
    mode: PreflightMode,
) -> (BTreeMap<String, String>, Vec<InputValidationFault>) {
    let mut resolved = raw_inputs.clone();
    let mut faults = Vec::new();
    if let Some(req_text) = request_opt {
        let should_apply = match mode {
            PreflightMode::Launch => true,
            PreflightMode::Readiness => !req_text.trim().is_empty(),
        };
        if should_apply {
            resolved.insert("request".to_string(), req_text.to_string());
            for (name, decl) in &wf.inputs {
                if decl.request == Some(true)
                    && resolved
                        .get(name.as_str())
                        .is_none_or(|v| v.trim().is_empty())
                {
                    resolved.insert(name.as_str().to_string(), req_text.to_string());
                }
            }
        }
    }
    for (name, decl) in &wf.inputs {
        let key = name.as_str();
        let is_request = key == "request" || decl.request == Some(true);
        match resolved.get(key).cloned() {
            Some(val) => {
                if decl.required
                    && val.trim().is_empty()
                    && matches!(decl.kind, yunta_domain::workflow::InputType::Text)
                {
                    if matches!(mode, PreflightMode::Launch) {
                        faults.push(InputValidationFault {
                            key: key.to_string(),
                            kind: InputValidationFaultKind::MissingRequired { is_request },
                        });
                    }
                    continue;
                }
                match yunta_domain::scheduler::input_value(decl, &val) {
                    Ok(yunta_domain::expr::ExprValue::Bool(b)) => {
                        resolved.insert(key.to_string(), b.to_string());
                    }
                    Ok(yunta_domain::expr::ExprValue::Int(i)) => {
                        resolved.insert(key.to_string(), i.to_string());
                    }
                    Ok(_) => {}
                    Err(expected) => {
                        faults.push(InputValidationFault {
                            key: key.to_string(),
                            kind: InputValidationFaultKind::InvalidSupplied { expected },
                        });
                    }
                }
            }
            None => {
                if let Some(def) = &decl.default {
                    if decl.required
                        && def.trim().is_empty()
                        && matches!(decl.kind, yunta_domain::workflow::InputType::Text)
                    {
                        faults.push(InputValidationFault {
                            key: key.to_string(),
                            kind: InputValidationFaultKind::InvalidDefault {
                                expected: "non-empty text",
                            },
                        });
                        continue;
                    }
                    match yunta_domain::scheduler::input_value(decl, def) {
                        Ok(yunta_domain::expr::ExprValue::Bool(b)) => {
                            resolved.insert(key.to_string(), b.to_string());
                        }
                        Ok(yunta_domain::expr::ExprValue::Int(i)) => {
                            resolved.insert(key.to_string(), i.to_string());
                        }
                        Ok(_) => {
                            resolved.insert(key.to_string(), def.clone());
                        }
                        Err(expected) => {
                            faults.push(InputValidationFault {
                                key: key.to_string(),
                                kind: InputValidationFaultKind::InvalidDefault { expected },
                            });
                        }
                    }
                } else if decl.required && matches!(mode, PreflightMode::Launch) {
                    faults.push(InputValidationFault {
                        key: key.to_string(),
                        kind: InputValidationFaultKind::MissingRequired { is_request },
                    });
                }
            }
        }
    }
    (resolved, faults)
}

fn validate_and_resolve_workflow_inputs(
    wf: &Workflow,
    raw_inputs: &BTreeMap<String, String>,
    request_opt: Option<&str>,
) -> Result<BTreeMap<String, String>, ProtocolError> {
    let (resolved, faults) =
        evaluate_workflow_inputs(wf, raw_inputs, request_opt, PreflightMode::Launch);
    if let Some(fault) = faults.into_iter().next() {
        let key = fault.key;
        return Err(match fault.kind {
            InputValidationFaultKind::MissingRequired { .. } => ProtocolError::invalid(
                "missing_required_input",
                format!("workflow requires input `{key}`"),
            ),
            InputValidationFaultKind::InvalidSupplied { expected }
            | InputValidationFaultKind::InvalidDefault { expected } => {
                ProtocolError::invalid("invalid_input", format!("input `{key}` expects {expected}"))
            }
        });
    }
    Ok(resolved)
}

fn compute_gate_expires_at(
    checked: &CheckedWorkflow,
    node: &NodePath,
    now: Timestamp,
) -> Option<Timestamp> {
    let wf_node = checked.workflow.nodes.get(&node.leaf())?;
    let NodeKind::Gate(gate) = &wf_node.kind else {
        return None;
    };
    let dur = gate.expires?;
    let delta_ms = i64::try_from(dur.0)
        .unwrap_or(i64::MAX)
        .saturating_mul(MS_PER_SECOND);
    Some(Timestamp::from_millis(
        now.as_millis().saturating_add(delta_ms),
    ))
}

fn actor_matches_gate_approvers(
    approvers: &[String],
    actor_id: &str,
    actor_groups: &[String],
) -> bool {
    if approvers.is_empty() {
        return true;
    }
    let actor_norm = actor_id.trim();
    for entry in approvers {
        let rule = entry.trim();
        if rule.is_empty() {
            continue;
        }
        if rule == "*" || rule == actor_norm {
            return true;
        }
        let group_target = rule
            .strip_prefix("group:")
            .or_else(|| rule.strip_prefix("team:"))
            .unwrap_or(rule);
        if actor_groups.iter().any(|g| {
            let gn = g.trim();
            gn == rule || gn == group_target
        }) {
            return true;
        }
    }
    false
}

fn gate_approvers_for_node(wf: &Workflow, node: &NodePath) -> Vec<String> {
    wf.nodes
        .get(&node.leaf())
        .and_then(|wf_node| match &wf_node.kind {
            NodeKind::Gate(g) => Some(g.approvers.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

fn expr_value_to_json(val: &yunta_domain::expr::ExprValue) -> Option<serde_json::Value> {
    use yunta_domain::expr::ExprValue;
    match val {
        ExprValue::Text(s) => Some(serde_json::json!(s)),
        ExprValue::Int(i) | ExprValue::DocumentCount(i) => Some(serde_json::json!(i)),
        ExprValue::Bool(b) => Some(serde_json::json!(b)),
        ExprValue::Paths(items) | ExprValue::ListText(items) => Some(serde_json::json!(items)),
        ExprValue::Absent => None,
    }
}

/// Callback invoked by the engine to record per-turn weighted tokens (`delta > 0`) and/or
/// verify daily/monthly organization spend ceilings (`delta == 0`) for a project, with optional resolved model.
pub type SpendHook =
    Arc<dyn Fn(&str, u64, Option<&str>) -> Result<(), ProtocolError> + Send + Sync>;

/// Summary of stale worktrees and unreferenced blobs reclaimed (or dry-run matched) by [`Engine::gc`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcReport {
    pub removed_trees: Vec<PathBuf>,
    pub removed_blobs: Vec<Digest>,
}

/// Byte-exact content-validated cache entry for the 4 configuration layers.
struct CachedConfig {
    revision: u64,
    machine: ConfigLayerRawRead,
    organization: ConfigLayerRawRead,
    person: ConfigLayerRawRead,
    project: ConfigLayerRawRead,
    machine_state: ConfigLayerLoadState,
    organization_state: ConfigLayerLoadState,
    person_state: ConfigLayerLoadState,
    project_state: ConfigLayerLoadState,
    skills_dir_sig: Vec<(PathBuf, Option<(u64, u32)>)>,
    rag_sig: BTreeSet<yunta_domain::id::SourceId>,
    config: Arc<Config>,
    project_raw_bytes: Arc<[u8]>,
}

type CheckedWfCacheKey = (PathBuf, String, u64, Option<u8>);

#[derive(Default)]
struct CheckedWfCache {
    epoch: u64,
    entries: BTreeMap<CheckedWfCacheKey, (CheckedWorkflow, Digest)>,
}

impl CheckedWfCache {
    fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.entries.clear();
    }
}

/// Returns true when workflow checking depends on external files (`call` targets or
/// `prompt: { file: ... }` references) whose disk state is outside `(wf_path, wf_rev, cfg_rev)`.
fn workflow_has_external_check_refs(wf: &Workflow) -> bool {
    wf.nodes.values().any(|node| match &node.kind {
        NodeKind::Call(_) => true,
        NodeKind::Agent(a) => matches!(a.prompt.as_ref(), Some((_, PromptSource::File(_)))),
        NodeKind::Tasks(t) => matches!(t.prompt.as_ref(), Some((_, PromptSource::File(_)))),
        NodeKind::Command(_) | NodeKind::Gate(_) | NodeKind::PullRequest(_) => false,
    })
}

#[derive(Default)]
struct IngestGroupQueue {
    flushing: bool,
    pending: Vec<PendingIngestItem>,
}

type IngestCommitResult = Result<(IncidentCheck, Vec<Event>), ProtocolError>;

struct PendingIngestItem {
    prepared: PreparedIngestItem,
    expected_policy_gen: Option<u64>,
    done: tokio::sync::oneshot::Sender<IngestCommitResult>,
}

struct IngestFlushingResetGuard {
    queue: Arc<Mutex<IngestGroupQueue>>,
    armed: bool,
}

impl IngestFlushingResetGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for IngestFlushingResetGuard {
    fn drop(&mut self) {
        if self.armed {
            if let Ok(mut q) = self.queue.lock() {
                q.flushing = false;
                q.pending.clear();
            }
        }
    }
}

struct BlobPinGuard {
    pins: Arc<Mutex<BTreeMap<Digest, usize>>>,
    digest: Digest,
}

impl Drop for BlobPinGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.pins.lock() {
            if let Some(count) = guard.get_mut(&self.digest) {
                if *count <= 1 {
                    guard.remove(&self.digest);
                } else {
                    *count -= 1;
                }
            }
        }
    }
}

struct PreparedIngestion {
    candidate_run_id: RunId,
    prepared: PreparedIngestItem,
    needs_drive: bool,
    gated_untrusted: bool,
    effective_level: AdoptionLevel,
    request_text: Option<String>,
    checked: CheckedWorkflow,
    policy_gen: u64,
    cacheable_policy: bool,
    wf_path: PathBuf,
    _blob_pins: Vec<BlobPinGuard>,
}

/// Ownership classification returned by a multi-project prune resolver for one run.
pub enum PruneRunOwner {
    /// Run belongs to the caller's default engine repository.
    DefaultRepo,
    /// Run belongs to a distinct live project engine repository.
    ProjectRepo(Arc<Engine>),
    /// Run's owning repository has been removed or unregistered: reclaim DB, blob, and
    /// residual worktree state without inspecting or deleting local git branches in the default repo.
    OrphanedStoreOnly,
}

/// One async lock per key, held while one actor works on that key and dropped from the map
/// once nobody holds or waits for it.
type KeyedTurns<K> = Arc<Mutex<BTreeMap<K, std::sync::Weak<tokio::sync::Mutex<()>>>>>;

/// Who drives each run: one drive at a time folds and advances a run's log.
type RunDrivers = KeyedTurns<RunId>;

/// Disjoint serialization keys for concurrent run admissions so a caller-supplied idempotency
/// key never aliases a pre-reserved [`RunId`].
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum StartTurnKey {
    Idempotency(String, String),
    Reserved(RunId),
}

/// Who starts under each idempotency key or reserved run id: one start at a time checks and
/// writes its run.
type StartTurns = KeyedTurns<StartTurnKey>;

/// The lock of `key` in `turns`, made when no one holds or waits for one.
fn turn_for<K: Ord + Clone>(turns: &KeyedTurns<K>, key: &K) -> Arc<tokio::sync::Mutex<()>> {
    let mut turns = turns.lock().unwrap_or_else(|e| e.into_inner());
    turns.retain(|_, lock| lock.strong_count() > 0);
    let slot = turns.entry(key.clone()).or_default();
    slot.upgrade().unwrap_or_else(|| {
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        *slot = Arc::downgrade(&lock);
        lock
    })
}

type ActiveLeaseMap = Arc<Mutex<BTreeMap<(RunId, LeaseId), (TreeLease, bool)>>>;

enum RunOrigin {
    Requested {
        reserved: Option<RunId>,
        corrects: Option<RunId>,
    },
    MergeRepair(String),
}

struct PendingWorkerSignals {
    worker_id: String,
    epoch: u64,
    signals: Vec<yunta_domain::cluster::WorkerControlSignal>,
}

/// Event-sourced Yunta execution engine backing the local daemon and tests.
pub struct Engine {
    project_root: PathBuf,
    person_root: PathBuf,
    data_dir: PathBuf,
    store: Arc<ControlStore>,
    run_counts: Arc<RunStatusCounts>,
    blobs: Arc<BlobBackend>,
    in_flight_blobs: Arc<Mutex<BTreeMap<Digest, usize>>>,
    gc_backup_lock: Arc<Mutex<()>>,
    active_policy: Arc<Mutex<Option<OrgPolicy>>>,
    policy_generation: Arc<std::sync::atomic::AtomicU64>,
    config_cache: Mutex<(Option<CachedConfig>, Option<CachedConfig>)>,
    checked_wf_cache: Mutex<CheckedWfCache>,
    pub(crate) repository_cache: Mutex<Option<crate::target::CachedRepository>>,
    adoption_levels: Arc<Mutex<BTreeMap<(String, String), u8>>>,
    ingest_permits: Arc<tokio::sync::Semaphore>,
    ingest_queue: Arc<Mutex<IngestGroupQueue>>,
    spend_hook: Arc<Mutex<Option<SpendHook>>>,
    workspace: WorktreeManager,
    workflows: WorkflowStore,
    packs: PackManager,
    knowledge: Arc<KnowledgeRegistry>,
    rag: Arc<RagBroker>,
    compose_envs: ComposeEnvManager,
    denied_loopback_ports: Arc<Mutex<Vec<u16>>>,
    k8s_envs: crate::cluster::K8sEnvManager,
    run_environments:
        Arc<Mutex<BTreeMap<(RunId, yunta_domain::id::EnvName), ProvisionedEnvironment>>>,
    merge_queue_config: Arc<Mutex<Option<yunta_domain::merge_queue::MergeQueueConfig>>>,
    forge: Arc<dyn ForgePort>,
    forge_factory: Arc<Mutex<Arc<dyn ForgeFactory>>>,
    clock: Clock,
    id_counter: Arc<Mutex<u128>>,
    idempotency: Arc<Mutex<BTreeMap<(String, String), RunId>>>,
    start_turns: StartTurns,
    requests: Arc<Mutex<BTreeMap<RunId, String>>>,
    run_workflows: Arc<Mutex<BTreeMap<RunId, (u64, CheckedWorkflow)>>>,
    run_workflow_paths: Arc<Mutex<BTreeMap<RunId, PathBuf>>>,
    run_call_workflow_paths: Arc<Mutex<BTreeMap<(RunId, NodePath), PathBuf>>>,
    run_worktrees: Arc<Mutex<BTreeMap<RunId, (PathBuf, String)>>>,
    active_leases: ActiveLeaseMap,
    live_sessions: Arc<Mutex<BTreeMap<SessionId, LiveSessionHandle>>>,
    provider_factory: Arc<Mutex<ProviderFactory>>,
    custom_provider_factory: Arc<std::sync::atomic::AtomicBool>,
    model_discovery_cache: Arc<ModelDiscoveryCache>,
    codex_discovery_lock: Arc<tokio::sync::Mutex<()>>,
    run_drivers: RunDrivers,
    pub(crate) budgets: Arc<crate::exec_loop::budget::Budgets>,
    host_paths: HostPaths,
    voice_sink: Arc<Mutex<Option<VoiceSink>>>,
    run_event_sink: Arc<Mutex<Option<RunEventSink>>>,
    receipt_renderer: Arc<Mutex<Option<ReceiptBodyRenderer>>>,
    gateway_token_hook: Arc<Mutex<Option<GatewayTokenHook>>>,
    builtin_gateway_info_hook: Arc<Mutex<Option<BuiltinGatewayInfoHook>>>,
    cached_resolved_secrets: Arc<Mutex<VecDeque<String>>>,
    extra_redaction_secrets: Arc<Mutex<Option<ExtraSecretsHook>>>,
    pub(crate) quota_notices: Arc<crate::execution::QuotaNotices>,
    run_prs: Arc<Mutex<BTreeMap<RunId, u64>>>,
    run_pushed_shas: Arc<Mutex<BTreeMap<(RunId, String), String>>>,
    worker_control_signals: Arc<Mutex<BTreeMap<RunId, PendingWorkerSignals>>>,
    worker_lease_ttl_ms: Arc<std::sync::atomic::AtomicI64>,
    external_sandbox: bool,
    remote_mode: Arc<std::sync::atomic::AtomicBool>,
    shutting_down: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) recent_diffs: Arc<crate::changes::RecentDiffs>,
    recent_blobs: Arc<Recent<Digest, Vec<u8>>>,
}

enum SteeringTarget {
    Local(SessionId, LiveSessionHandle),
    Worker(SessionId, yunta_domain::cluster::WorkerLeaseRecord),
}

pub(crate) struct RecordedCall {
    pub(crate) frame: Option<ActiveCallFrame>,
    pub(crate) completed: bool,
}
/// Preserve the final state of each call, including its resolved gates,
/// until its parent starts a replacement invocation.
pub(crate) fn recorded_calls(events: &[Event]) -> (RunState, BTreeMap<NodePath, RecordedCall>) {
    let mut records: BTreeMap<NodePath, RecordedCall> = BTreeMap::new();
    let mut replay_state = RunState::default();
    for ev in events {
        if let EventBody::NodeFinished { node, .. } = &ev.body {
            if let Some(live_frame) = replay_state.active_calls.get(node).cloned() {
                if let Some(rec) = records.get_mut(node) {
                    rec.frame = Some(live_frame);
                    rec.completed = true;
                }
            }
        }
        replay_state = yunta_domain::fold::fold(replay_state, ev);
        match &ev.body {
            EventBody::CallEntered { node: cp, .. } => {
                records.retain(|p, _| p.strip_prefix(cp).is_none());
                let live_frame = replay_state.active_calls.get(cp).cloned();
                records.insert(
                    cp.clone(),
                    RecordedCall {
                        frame: live_frame,
                        completed: false,
                    },
                );
            }
            EventBody::NodeFailed { node, .. } => {
                for (p, rec) in &mut records {
                    if p == node || p.strip_prefix(node).is_some() {
                        rec.completed = false;
                    }
                }
            }
            _ => {}
        }
    }
    // Synchronize live `ActiveCallFrame`s (including resolved gates) for still-active
    // enclosing calls so nested child PR delivery evaluates walk membership accurately.
    for (cp, live_frame) in &replay_state.active_calls {
        if let Some(rec) = records.get_mut(cp) {
            rec.frame = Some(live_frame.clone());
        }
    }

    (replay_state, records)
}

impl Engine {
    /// Opens or initializes an [`Engine`] on `project_root` storing SQLite,
    /// local blobs, and worktrees inside `data_dir`, running as the account `host_paths` names.
    pub fn open(
        project_root: PathBuf,
        person_root: PathBuf,
        data_dir: PathBuf,
        forge: Arc<dyn ForgePort>,
        clock: Clock,
        external_sandbox: bool,
        host_paths: HostPaths,
    ) -> Result<Self, ProtocolError> {
        std::fs::create_dir_all(&data_dir).map_err(io_err)?;
        let db_path = data_dir.join("yunta.db");
        let store = ControlStore::Sqlite(SqliteStore::open(&db_path).map_err(store_err)?);
        let blobs =
            BlobBackend::Local(LocalBlobStore::open(data_dir.join("objects")).map_err(store_err)?);
        Self::open_with_backends(
            project_root,
            person_root,
            data_dir,
            store,
            blobs,
            forge,
            clock,
            external_sandbox,
            host_paths,
        )
    }

    /// Opens or initializes an [`Engine`] backed by explicit [`ControlStore`] (SQLite or
    /// PostgreSQL) and [`BlobBackend`] (local filesystem or S3-compatible) instances.
    ///
    /// `host_paths` is the account the daemon runs as, read once by the binary's entry point:
    /// every launch, discovery, check and git command the engine starts uses its home and
    /// `PATH`, and nothing in the engine looks either up.
    #[allow(clippy::too_many_arguments)]
    pub fn open_with_backends(
        project_root: PathBuf,
        person_root: PathBuf,
        data_dir: PathBuf,
        store: ControlStore,
        blobs: BlobBackend,
        forge: Arc<dyn ForgePort>,
        clock: Clock,
        external_sandbox: bool,
        host_paths: HostPaths,
    ) -> Result<Self, ProtocolError> {
        std::fs::create_dir_all(&data_dir).map_err(io_err)?;
        let run_counts = store.run_counts();
        let blobs = Arc::new(blobs);
        let workspace = WorktreeManager::new(
            project_root.clone(),
            data_dir.join("worktrees"),
            &host_paths.path_var,
        )
        .map_err(ws_err)?;
        let workflows = WorkflowStore::new(project_root.clone(), person_root.clone());
        let packs = PackManager::new(project_root.clone(), person_root.clone());
        let knowledge = Arc::new(KnowledgeRegistry::new(
            project_root.clone(),
            data_dir.join("knowledge-mirrors"),
        ));
        let rag = Arc::new(RagBroker::new());
        let compose_envs = ComposeEnvManager::new(
            ComposeBackend::InMemory,
            data_dir.clone(),
            yunta_domain::config::DEFAULT_PARALLEL_ENVIRONMENTS,
        );
        compose_envs.set_bind_host_tcp(cfg!(not(target_os = "linux")) || external_sandbox);
        let k8s_envs =
            crate::cluster::K8sEnvManager::new(yunta_domain::config::DEFAULT_PARALLEL_ENVIRONMENTS);

        /// Monotonic stride multiplied by persisted event count on daemon startup so
        /// post-restart ULIDs stay strictly disjoint from pre-restart IDs even within the same millisecond.
        const ID_COUNTER_RESTART_STRIDE: u128 = 64;
        let id_seed = u128::from(store.max_event_rowid().map_err(store_err)?)
            .saturating_add(1)
            .saturating_mul(ID_COUNTER_RESTART_STRIDE);

        let default_forge_factory: Arc<dyn ForgeFactory> =
            Arc::new(StaticForgeFactory::new(Arc::clone(&forge)));

        Ok(Self {
            project_root,
            person_root,
            data_dir,
            store: Arc::new(store),
            run_counts,
            blobs,
            in_flight_blobs: Arc::new(Mutex::new(BTreeMap::new())),
            gc_backup_lock: Arc::new(Mutex::new(())),
            active_policy: Arc::new(Mutex::new(None)),
            policy_generation: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            config_cache: Mutex::new((None, None)),
            checked_wf_cache: Mutex::new(CheckedWfCache::default()),
            repository_cache: Mutex::new(None),
            adoption_levels: Arc::new(Mutex::new(BTreeMap::new())),
            ingest_permits: Arc::new(tokio::sync::Semaphore::new(INGEST_BLOCKING_PERMITS)),
            ingest_queue: Arc::new(Mutex::new(IngestGroupQueue::default())),
            spend_hook: Arc::new(Mutex::new(None)),
            workspace,
            workflows,
            packs,
            knowledge,
            rag,
            compose_envs,
            denied_loopback_ports: Arc::new(Mutex::new(Vec::new())),
            k8s_envs,
            run_environments: Arc::new(Mutex::new(BTreeMap::new())),
            merge_queue_config: Arc::new(Mutex::new(None)),
            forge,
            forge_factory: Arc::new(Mutex::new(default_forge_factory)),
            clock,
            id_counter: Arc::new(Mutex::new(id_seed)),
            idempotency: Arc::new(Mutex::new(BTreeMap::new())),
            start_turns: Arc::default(),
            requests: Arc::new(Mutex::new(BTreeMap::new())),
            run_workflows: Arc::new(Mutex::new(BTreeMap::new())),
            run_workflow_paths: Arc::new(Mutex::new(BTreeMap::new())),
            run_call_workflow_paths: Arc::new(Mutex::new(BTreeMap::new())),
            run_worktrees: Arc::new(Mutex::new(BTreeMap::new())),
            active_leases: Arc::new(Mutex::new(BTreeMap::new())),
            live_sessions: Arc::new(Mutex::new(BTreeMap::new())),
            provider_factory: Arc::new(Mutex::new(default_provider_factory())),
            custom_provider_factory: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            model_discovery_cache: Arc::new(ModelDiscoveryCache::new()),
            codex_discovery_lock: Arc::new(tokio::sync::Mutex::new(())),
            run_drivers: Arc::default(),
            budgets: Arc::default(),
            host_paths,
            voice_sink: Arc::new(Mutex::new(None)),
            run_event_sink: Arc::new(Mutex::new(None)),
            receipt_renderer: Arc::new(Mutex::new(None)),
            gateway_token_hook: Arc::new(Mutex::new(None)),
            builtin_gateway_info_hook: Arc::new(Mutex::new(None)),
            cached_resolved_secrets: Arc::new(Mutex::new(VecDeque::new())),
            extra_redaction_secrets: Arc::new(Mutex::new(None)),
            quota_notices: Arc::default(),
            run_prs: Arc::new(Mutex::new(BTreeMap::new())),
            run_pushed_shas: Arc::new(Mutex::new(BTreeMap::new())),
            worker_control_signals: Arc::new(Mutex::new(BTreeMap::new())),
            worker_lease_ttl_ms: Arc::new(std::sync::atomic::AtomicI64::new(
                DEFAULT_WORKER_HEARTBEAT_TIMEOUT_MS,
            )),
            external_sandbox,
            remote_mode: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            recent_diffs: Arc::new(crate::changes::recent_diffs()),
            recent_blobs: Arc::new(Recent::within(RECENT_BLOB_BYTES)),
        })
    }

    /// Installs a per-project [`ForgeFactory`] invoked by [`Self::for_project_root`] so each
    /// repository builds its own [`ForgePort`] from that repository's origin and trusted token scopes.
    pub fn set_forge_factory(&self, factory: Arc<dyn ForgeFactory>) {
        if let Ok(mut guard) = self.forge_factory.lock() {
            *guard = factory;
        }
    }

    /// Constructs a peer [`Engine`] bound to another project repository while building a
    /// project-scoped [`ForgePort`] via the configured [`ForgeFactory`] and sharing this
    /// engine's control store, blob store, run-indexed runtime state maps, clock, policy,
    /// ID counter, provider factory, and event sinks.
    pub fn for_project_root(&self, project_root: PathBuf) -> Result<Self, ProtocolError> {
        if crate::workflows::is_unsafe_implicit_init_root(
            &project_root,
            &self.person_root,
            &self.host_paths.home,
        ) {
            return Err(ProtocolError::refused(
                "unsafe_project_root",
                format!(
                    "refusing to bind project engine at `{}` because it is `/` or collides with your home or personal configuration directory",
                    project_root.display(),
                ),
            ));
        }
        let workspace = WorktreeManager::new(
            project_root.clone(),
            self.data_dir.join("worktrees"),
            &self.host_paths.path_var,
        )
        .map_err(ws_err)?;
        let workflows = WorkflowStore::new(project_root.clone(), self.person_root.clone());
        let packs = PackManager::new(project_root.clone(), self.person_root.clone());
        let knowledge = Arc::new(KnowledgeRegistry::new(
            project_root.clone(),
            self.data_dir.join("knowledge-mirrors"),
        ));
        let forge_factory = self.forge_factory.lock().map_err(|_| lock_err())?.clone();
        let forge = forge_factory.build_for_project(&project_root);
        Ok(Self {
            project_root,
            person_root: self.person_root.clone(),
            data_dir: self.data_dir.clone(),
            store: Arc::clone(&self.store),
            run_counts: Arc::clone(&self.run_counts),
            blobs: Arc::clone(&self.blobs),
            in_flight_blobs: Arc::clone(&self.in_flight_blobs),
            gc_backup_lock: Arc::clone(&self.gc_backup_lock),
            active_policy: Arc::clone(&self.active_policy),
            policy_generation: Arc::clone(&self.policy_generation),
            config_cache: Mutex::new((None, None)),
            checked_wf_cache: Mutex::new(CheckedWfCache::default()),
            repository_cache: Mutex::new(None),
            adoption_levels: Arc::clone(&self.adoption_levels),
            ingest_permits: Arc::clone(&self.ingest_permits),
            ingest_queue: Arc::clone(&self.ingest_queue),
            spend_hook: Arc::clone(&self.spend_hook),
            workspace,
            workflows,
            packs,
            knowledge,
            rag: Arc::clone(&self.rag),
            compose_envs: self.compose_envs.clone(),
            denied_loopback_ports: Arc::clone(&self.denied_loopback_ports),
            k8s_envs: self.k8s_envs.clone(),
            run_environments: Arc::clone(&self.run_environments),
            merge_queue_config: Arc::clone(&self.merge_queue_config),
            forge,
            forge_factory: Arc::clone(&self.forge_factory),
            clock: Arc::clone(&self.clock),
            id_counter: Arc::clone(&self.id_counter),
            idempotency: Arc::clone(&self.idempotency),
            start_turns: Arc::clone(&self.start_turns),
            requests: Arc::clone(&self.requests),
            run_workflows: Arc::clone(&self.run_workflows),
            run_workflow_paths: Arc::clone(&self.run_workflow_paths),
            run_call_workflow_paths: Arc::clone(&self.run_call_workflow_paths),
            run_worktrees: Arc::clone(&self.run_worktrees),
            active_leases: Arc::clone(&self.active_leases),
            live_sessions: Arc::clone(&self.live_sessions),
            provider_factory: Arc::clone(&self.provider_factory),
            custom_provider_factory: Arc::clone(&self.custom_provider_factory),
            model_discovery_cache: Arc::clone(&self.model_discovery_cache),
            codex_discovery_lock: Arc::clone(&self.codex_discovery_lock),
            run_drivers: Arc::clone(&self.run_drivers),
            budgets: Arc::clone(&self.budgets),
            host_paths: self.host_paths.clone(),
            voice_sink: Arc::clone(&self.voice_sink),
            run_event_sink: Arc::clone(&self.run_event_sink),
            receipt_renderer: Arc::clone(&self.receipt_renderer),
            gateway_token_hook: Arc::clone(&self.gateway_token_hook),
            builtin_gateway_info_hook: Arc::clone(&self.builtin_gateway_info_hook),
            cached_resolved_secrets: Arc::new(Mutex::new(VecDeque::new())),
            extra_redaction_secrets: Arc::clone(&self.extra_redaction_secrets),
            quota_notices: Arc::clone(&self.quota_notices),
            run_prs: Arc::clone(&self.run_prs),
            run_pushed_shas: Arc::clone(&self.run_pushed_shas),
            worker_control_signals: Arc::clone(&self.worker_control_signals),
            worker_lease_ttl_ms: Arc::clone(&self.worker_lease_ttl_ms),
            external_sandbox: self.external_sandbox,
            remote_mode: Arc::clone(&self.remote_mode),
            shutting_down: Arc::clone(&self.shutting_down),
            recent_diffs: Arc::clone(&self.recent_diffs),
            recent_blobs: Arc::clone(&self.recent_blobs),
        })
    }

    /// Marks this engine (and its shared peer-project engines) as serving a remote listener so
    /// post-restart workflow path rehydration never resolves host `WorkflowPlace::Person` files.
    pub fn set_remote_mode(&self, enabled: bool) {
        self.remote_mode
            .store(enabled, std::sync::atomic::Ordering::Release);
    }

    /// Returns whether this engine is serving a remote listener.
    #[must_use]
    pub fn is_remote_mode(&self) -> bool {
        self.remote_mode.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Replaces the provider runtime factory (defaults to real [`yunta_providers::driver_for_kind`]).
    ///
    /// Intended for tests that exercise RPC/UI/gate contracts without invoking external CLIs.
    pub fn set_provider_factory(&self, factory: ProviderFactory) {
        if let Ok(mut guard) = self.provider_factory.lock() {
            *guard = factory;
        }
        self.custom_provider_factory
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// The account the daemon runs as: the home and `PATH` of every launch, discovery, probe
    /// and check this engine starts.
    #[must_use]
    pub fn host_paths(&self) -> &HostPaths {
        &self.host_paths
    }

    /// Registers a live voice sink receiving ephemeral voice and tool-activity frames.
    pub fn set_voice_sink(&self, sink: VoiceSink) {
        if let Ok(mut guard) = self.voice_sink.lock() {
            *guard = Some(sink);
        }
    }

    /// Registers a live run-event sink invoked after each durable event commit.
    pub fn set_run_event_sink(&self, sink: RunEventSink) {
        if let Ok(mut guard) = self.run_event_sink.lock() {
            *guard = Some(sink);
        }
    }

    /// Registers a spend accounting and ceiling enforcement hook evaluated around each provider turn.
    pub fn set_spend_hook(&self, hook: SpendHook) {
        if let Ok(mut guard) = self.spend_hook.lock() {
            *guard = Some(hook);
        }
    }

    /// Registers a presentation-layer PR receipt Markdown renderer supplied by the composition root.
    pub fn set_receipt_renderer(&self, renderer: ReceiptBodyRenderer) {
        if let Ok(mut guard) = self.receipt_renderer.lock() {
            *guard = Some(renderer);
        }
    }

    /// Renders a PR receipt body through the registered renderer if present.
    pub(crate) fn render_receipt_pr_body(
        &self,
        receipt: &Receipt,
        receipt_digest: &Digest,
        wf_name: &str,
        events: &[Event],
    ) -> Option<String> {
        let renderer = self.receipt_renderer.lock().ok().and_then(|g| g.clone())?;
        Some(renderer(receipt, receipt_digest, wf_name, events))
    }

    /// Registers a model-gateway token hook minting short-lived EdDSA JWT credentials for live sessions.
    pub fn set_gateway_token_hook(&self, hook: GatewayTokenHook) {
        if let Ok(mut guard) = self.gateway_token_hook.lock() {
            *guard = Some(hook);
        }
    }

    pub fn set_builtin_gateway_info_hook(&self, hook: BuiltinGatewayInfoHook) {
        if let Ok(mut guard) = self.builtin_gateway_info_hook.lock() {
            *guard = Some(hook);
        }
    }

    /// The built-in `yunta-server` gateway when it is enabled, which every
    /// [`yunta_providers::launch::ProviderRequest`] this engine builds carries.
    #[must_use]
    pub fn builtin_gateway(&self) -> Option<yunta_providers::launch::BuiltinGateway> {
        let hook = self
            .builtin_gateway_info_hook
            .lock()
            .ok()
            .and_then(|g| g.clone())?;
        hook()
    }

    /// Mints a short-lived gateway credential `(gateway_base_url, auth_header, jwt_token)` when
    /// the included model gateway is active.
    pub(crate) fn mint_gateway_session_token(
        &self,
        run_id: &RunId,
        session_id: &SessionId,
        project_id: &str,
        actor_id: &str,
        max_tokens: u64,
        ttl_ms: i64,
    ) -> Option<(String, String, String)> {
        let hook = self
            .gateway_token_hook
            .lock()
            .ok()
            .and_then(|g| g.clone())?;
        hook(run_id, session_id, project_id, actor_id, max_tokens, ttl_ms)
    }

    /// Resolves the persisted spend-accounting project key for `run_id`, falling back to `fallback`.
    fn resolve_spend_project(&self, run_id: &RunId, fallback: &str) -> String {
        if let Ok(Some(proj)) = self.store.get_run_project(run_id.as_str()) {
            if !proj.trim().is_empty() {
                return proj;
            }
        }
        fallback.to_string()
    }

    /// Checks whether organization spend ceilings currently block starting another turn for `run_id`.
    pub(crate) fn check_turn_spend_ceiling(
        &self,
        run_id: &RunId,
        fallback_project: &str,
    ) -> Result<(), ProtocolError> {
        let hook = self.spend_hook.lock().ok().and_then(|g| g.clone());
        if let Some(f) = hook {
            let project_id = self.resolve_spend_project(run_id, fallback_project);
            f(&project_id, 0, None)?;
        }
        Ok(())
    }

    /// Records realized weighted token usage for one completed provider turn on `run_id`.
    pub(crate) fn record_turn_spend(
        &self,
        run_id: &RunId,
        fallback_project: &str,
        weighted_tokens: u64,
        model: Option<&str>,
    ) {
        if weighted_tokens == 0 {
            return;
        }
        let hook = self.spend_hook.lock().ok().and_then(|g| g.clone());
        if let Some(f) = hook {
            let project_id = self.resolve_spend_project(run_id, fallback_project);
            // best-effort: record completed turn spend against durable UTC daily/monthly totals.
            let _ = f(&project_id, weighted_tokens, model);
        }
    }

    /// Registers a hook returning live daemon-level secrets (gateway API keys, webhook secrets,
    /// minted bearer tokens) so engine redactors mask them alongside config and forge secrets.
    pub fn set_extra_redaction_secrets_hook(&self, hook: ExtraSecretsHook) {
        if let Ok(mut guard) = self.extra_redaction_secrets.lock() {
            *guard = Some(hook);
        }
    }

    /// Remembers already-resolved secret values (including `exec:` sources) for subsequent redaction
    /// without re-invoking external secret helpers, bounded to `MAX_CACHED_RESOLVED_SECRETS` per project.
    pub(crate) fn remember_redaction_secrets(&self, secrets: impl IntoIterator<Item = String>) {
        /// 256 cached resolved secrets bound memory across long-lived sessions while retaining recent exec outputs.
        const MAX_CACHED_RESOLVED_SECRETS: usize = 256;
        if let Ok(mut guard) = self.cached_resolved_secrets.lock() {
            for val in secrets {
                if val.is_empty() || guard.iter().any(|existing| existing == &val) {
                    continue;
                }
                while guard.len() >= MAX_CACHED_RESOLVED_SECRETS {
                    guard.pop_front();
                }
                guard.push_back(val);
            }
        }
    }

    /// Collects literal secrets from this project's active config (`secrets:`, `forge.token`,
    /// `upstream_proxy` password) and cached resolved `exec:` values, without invoking the
    /// daemon's [`ExtraSecretsHook`] (safe for server-side callers that already query
    /// daemon secrets separately).
    #[must_use]
    pub fn collect_config_and_cached_secrets(&self) -> Vec<String> {
        let cfg = self.load_config();
        collect_config_and_cached_secrets_only(
            &cfg,
            &self.host_paths,
            &self.cached_resolved_secrets,
        )
    }

    /// Collects all known literal secrets for this project's active configuration, forge token,
    /// cached `exec:` secrets, and registered daemon/gateway secrets.
    #[must_use]
    pub(crate) fn collect_redaction_secrets(&self) -> Vec<String> {
        let cfg = self.load_config();
        collect_redaction_secrets_for_config(
            &cfg,
            &self.host_paths,
            &self.cached_resolved_secrets,
            &self.extra_redaction_secrets,
        )
    }

    /// Builds a [`yunta_sandbox::env::SecretRedactor`] incorporating configured project/person
    /// secrets, forge token, daemon/gateway secrets, and active organization redaction patterns.
    #[must_use]
    pub fn active_redactor(&self) -> yunta_sandbox::env::SecretRedactor {
        let patterns = self
            .active_policy()
            .map(|p| p.redaction_patterns)
            .unwrap_or_default();
        let secrets = self.collect_redaction_secrets();
        yunta_sandbox::env::SecretRedactor::with_patterns(secrets, &patterns)
    }

    pub(crate) fn emit_run_event(&self, run_id: &RunId) {
        let sink = self.run_event_sink.lock().ok().and_then(|g| g.clone());
        if let Some(f) = sink {
            f(run_id);
        }
    }

    /// Returns the active [`ProviderFactory`].
    pub(crate) fn provider_factory(&self) -> ProviderFactory {
        self.provider_factory
            .lock()
            .map(|g| Arc::clone(&*g))
            .unwrap_or_else(|_| default_provider_factory())
    }

    /// Shows a [`VoiceMessage`] to whoever follows the run live. Keeping it is the turn loop's.
    pub(crate) fn emit_voice(&self, msg: VoiceMessage) {
        let sink = self.voice_sink.lock().ok().and_then(|g| g.clone());
        if let Some(f) = sink {
            f(msg);
        }
    }

    /// Returns a cloneable [`EngineRuntimeHandle`] for synchronous run-tool callbacks.
    pub(crate) fn runtime_handle(&self) -> EngineRuntimeHandle {
        EngineRuntimeHandle {
            project_root: self.project_root.clone(),
            person_root: self.person_root.clone(),
            data_dir: self.data_dir.clone(),
            store: Arc::clone(&self.store),
            blobs: Arc::clone(&self.blobs),
            active_policy: Arc::clone(&self.active_policy),
            cached_resolved_secrets: Arc::clone(&self.cached_resolved_secrets),
            extra_redaction_secrets: Arc::clone(&self.extra_redaction_secrets),
            workspace: self.workspace.clone(),
            clock: Arc::clone(&self.clock),
            id_counter: Arc::clone(&self.id_counter),
            run_event_sink: Arc::clone(&self.run_event_sink),
            run_environments: Arc::clone(&self.run_environments),
            rag: Arc::clone(&self.rag),
            external_sandbox: self.external_sandbox,
            host_paths: self.host_paths.clone(),
            remote_mode: Arc::clone(&self.remote_mode),
            shutting_down: Arc::clone(&self.shutting_down),
        }
    }

    /// What one session of a run said and did, as kept: a page of it, the latest by default.
    pub fn run_voice(&self, params: &RunVoiceParams) -> Result<Page<VoiceMessage>, ProtocolError> {
        crate::voice::page(&self.store, params)
    }

    /// Returns the current clock timestamp.
    pub(crate) fn now(&self) -> Timestamp {
        (self.clock)()
    }

    /// Returns the bound worktree path for `run_id`, rehydrating lazily from the durable
    /// event log across daemon restarts so uncommitted worktrees are preserved.
    pub(crate) fn run_worktree_path(&self, run_id: &RunId) -> Option<PathBuf> {
        if let Some(p) = self
            .run_worktrees
            .lock()
            .ok()
            .and_then(|m| m.get(run_id).map(|(p, _)| p.clone()))
        {
            if p.is_dir() {
                return Some(p);
            }
        }
        let leased_trees = self.store.leased_trees_for_run(run_id).unwrap_or_default();
        let tree_from_log = leased_trees
            .into_iter()
            .map(PathBuf::from)
            .find(|p| p.is_dir());
        let short_candidate = self
            .workspace
            .worktrees_root()
            .join("r")
            .join(crate::exec_loop::short_run_id(run_id));
        let path = tree_from_log.or_else(|| short_candidate.is_dir().then_some(short_candidate))?;
        let branch = self
            .store
            .latest_branch_for_run(run_id)
            .ok()
            .flatten()
            .unwrap_or_default();
        self.register_run_worktree(run_id, path.clone(), branch);
        Some(path)
    }

    /// Returns the bound branch name for `run_id`, rehydrating lazily from `BranchRebound`
    /// / `BranchBound` events across daemon restarts.
    pub(crate) fn run_branch_name(&self, run_id: &RunId) -> Option<String> {
        if let Some(branch) = self
            .run_worktrees
            .lock()
            .ok()
            .and_then(|m| m.get(run_id).map(|(_, b)| b.clone()))
            .filter(|b| !b.is_empty())
        {
            return Some(branch);
        }
        self.store.latest_branch_for_run(run_id).ok().flatten()
    }

    /// Resolves the best available tree for `run_id` (named run worktree, fallback project root).
    pub(crate) fn resolve_tree_for_run(&self, run_id: &RunId) -> PathBuf {
        if let Some(p) = self.run_worktree_path(run_id) {
            if p.is_dir() {
                return p;
            }
        }
        let short_tree = self
            .workspace
            .worktrees_root()
            .join("r")
            .join(crate::exec_loop::short_run_id(run_id));
        if short_tree.is_dir() {
            return short_tree;
        }
        self.project_root.clone()
    }

    /// Registers a prepared run worktree and bound branch name.
    pub(crate) fn register_run_worktree(&self, run_id: &RunId, tree: PathBuf, branch: String) {
        if let Ok(mut m) = self.run_worktrees.lock() {
            m.insert(run_id.clone(), (tree, branch));
        }
    }

    /// Returns a cloned handle to the configured [`ForgePort`] for `spawn_blocking` calls.
    pub fn forge_arc(&self) -> Arc<dyn ForgePort> {
        Arc::clone(&self.forge)
    }

    /// Stores a live RAII [`TreeLease`] guard and whether it is exclusive until `Step::ReleaseTree`.
    pub(crate) fn store_active_lease(
        &self,
        run_id: &RunId,
        lease_id: LeaseId,
        lease: TreeLease,
        writable: bool,
    ) {
        if let Ok(mut m) = self.active_leases.lock() {
            m.insert((run_id.clone(), lease_id), (lease, writable));
        }
    }

    /// Returns whether `run_id` currently holds at least one live in-memory tree lease.
    pub(crate) fn has_active_lease(&self, run_id: &RunId) -> bool {
        self.active_leases
            .lock()
            .map(|m| m.keys().any(|(rid, _)| rid == run_id))
            .unwrap_or(false)
    }

    /// Returns whether `run_id` currently holds at least one `Exclusive` (writable) tree lease.
    pub(crate) fn has_exclusive_lease(&self, run_id: &RunId) -> bool {
        self.active_leases
            .lock()
            .map(|m| {
                m.iter()
                    .any(|((rid, _), (_, writable))| rid == run_id && *writable)
            })
            .unwrap_or(false)
    }

    /// Drops an active [`TreeLease`] guard for `(run_id, lease_id)`.
    pub(crate) fn release_active_lease(&self, run_id: &RunId, lease_id: &LeaseId) {
        if let Ok(mut m) = self.active_leases.lock() {
            m.remove(&(run_id.clone(), lease_id.clone()));
        }
    }

    /// Drops every active in-memory [`TreeLease`] guard held by `run_id` (while leaving the
    /// worktree intact on disk so a stopped run can later be resumed cleanly).
    pub(crate) fn release_all_leases_for_run(&self, run_id: &RunId) {
        if let Ok(mut m) = self.active_leases.lock() {
            m.retain(|(rid, _), _| rid != run_id);
        }
    }

    /// Returns the workflow source file path on disk for `run_id`, rehydrating from
    /// `RunCreated.workflow` across daemon restarts so pack prompts continue loading verbatim.
    pub(crate) fn run_workflow_path(&self, run_id: &RunId) -> Option<PathBuf> {
        if let Some(p) = self
            .run_workflow_paths
            .lock()
            .ok()
            .and_then(|m| m.get(run_id).cloned())
        {
            return Some(p);
        }
        let events = self.events_for_run(run_id).ok()?;
        let wf_name = events.iter().find_map(|ev| match &ev.body {
            EventBody::RunCreated { workflow, .. } => Some(workflow.clone()),
            _ => None,
        })?;
        let (_, path) = self
            .workflows
            .resolve_path_scoped(wf_name.as_str(), None, !self.is_remote_mode())
            .ok()?;
        if let Ok(mut m) = self.run_workflow_paths.lock() {
            m.insert(run_id.clone(), path.clone());
        }
        Some(path)
    }

    /// Returns the on-disk workflow source path for a `kind: call` invocation at `call_path`,
    /// rehydrating from `CallEntered.workflow` across daemon restarts so relative prompt files resolve.
    pub(crate) fn call_workflow_path(
        &self,
        run_id: &RunId,
        call_path: &NodePath,
    ) -> Option<PathBuf> {
        if let Some(p) = self
            .run_call_workflow_paths
            .lock()
            .ok()
            .and_then(|m| m.get(&(run_id.clone(), call_path.clone())).cloned())
        {
            return Some(p);
        }
        let events = self.events_for_run(run_id).ok()?;
        let wf_name = events.iter().rev().find_map(|ev| match &ev.body {
            EventBody::CallEntered { node, workflow, .. } if node == call_path => {
                Some(workflow.clone())
            }
            _ => None,
        })?;
        let (_, path) = self
            .workflows
            .resolve_path_scoped(wf_name.as_str(), None, !self.is_remote_mode())
            .ok()?;
        if let Ok(mut m) = self.run_call_workflow_paths.lock() {
            m.insert((run_id.clone(), call_path.clone()), path.clone());
        }
        Some(path)
    }

    /// Registers an active session's [`LiveSessionHandle`] for safe boundary-ordered steering.
    pub(crate) fn register_live_session(&self, sid: SessionId, handle: LiveSessionHandle) {
        if let Ok(mut m) = self.live_sessions.lock() {
            m.insert(sid, handle);
        }
    }

    /// Unregisters a session once its visit finishes or terminates.
    pub(crate) fn unregister_live_session(&self, sid: &SessionId) {
        if let Ok(mut m) = self.live_sessions.lock() {
            m.remove(sid);
        }
    }

    /// Returns the recorded pull request number for `run_id`, rehydrating lazily from
    /// `EventBody::PullRequestOpened` across daemon restarts.
    pub(crate) fn existing_pr_for_run(&self, run_id: &RunId) -> Option<u64> {
        if let Some(num) = self
            .run_prs
            .lock()
            .ok()
            .and_then(|m| m.get(run_id).copied())
        {
            return Some(num);
        }
        let events = self.events_for_run(run_id).ok()?;
        let number = events.iter().rev().find_map(|ev| match &ev.body {
            EventBody::PullRequestOpened { number, .. } => Some(*number),
            _ => None,
        })?;
        self.record_run_pr(run_id, number);
        Some(number)
    }

    /// Records the pull request number opened for `run_id`.
    pub(crate) fn record_run_pr(&self, run_id: &RunId, number: u64) {
        if let Ok(mut m) = self.run_prs.lock() {
            m.insert(run_id.clone(), number);
        }
    }

    fn pushed_refs_sidecar_path(&self, run_id: &RunId) -> PathBuf {
        self.data_dir
            .join("runs")
            .join(run_id.as_str())
            .join("pushed-refs.json")
    }

    /// Returns the commit SHA Yunta last pushed for `(run_id, branch)`, checking in-memory
    /// cache, the durable `<data_dir>/runs/<run_id>/pushed-refs.json` sidecar (written right
    /// after git push succeeds before any forge call), and finally the event log only when
    /// `branch` still matches the run's bound branch (never returning a SHA from an older
    /// branch after `BranchRebound`).
    pub fn last_pushed_sha_for_run(&self, run_id: &RunId, branch: &str) -> Option<String> {
        if let Some(sha) = self
            .run_pushed_shas
            .lock()
            .ok()
            .and_then(|m| m.get(&(run_id.clone(), branch.to_string())).cloned())
        {
            return Some(sha);
        }
        let sidecar_path = self.pushed_refs_sidecar_path(run_id);
        if let Ok(raw) = std::fs::read_to_string(&sidecar_path) {
            if let Ok(map) = serde_json::from_str::<BTreeMap<String, String>>(&raw) {
                if let Some(sha) = map.get(branch).filter(|s| !s.trim().is_empty()).cloned() {
                    if let Ok(mut m) = self.run_pushed_shas.lock() {
                        m.insert((run_id.clone(), branch.to_string()), sha.clone());
                    }
                    return Some(sha);
                }
            }
        }
        let events = self.events_for_run(run_id).ok()?;
        let bound_branch = events.iter().rev().find_map(|ev| match &ev.body {
            EventBody::BranchRebound { new_branch, .. } => Some(new_branch.as_str()),
            EventBody::BranchBound { branch_name, .. } => Some(branch_name.as_str()),
            _ => None,
        });
        if bound_branch != Some(branch) {
            return None;
        }
        let pr_idx = events
            .iter()
            .rposition(|ev| matches!(ev.body, EventBody::PullRequestOpened { .. }))?;
        if events.get(pr_idx + 1..).is_some_and(|tail| {
            tail.iter()
                .any(|ev| matches!(ev.body, EventBody::BranchRebound { .. }))
        }) {
            return None;
        }
        let sha = events
            .get(..pr_idx)?
            .iter()
            .rev()
            .find_map(|ev| match &ev.body {
                EventBody::DeliveryJudged { commit, .. } if !commit.trim().is_empty() => {
                    Some(commit.clone())
                }
                EventBody::CommitRecorded { sha, .. } if !sha.trim().is_empty() => {
                    Some(sha.clone())
                }
                _ => None,
            })?;
        if let Ok(mut m) = self.run_pushed_shas.lock() {
            m.insert((run_id.clone(), branch.to_string()), sha.clone());
        }
        Some(sha)
    }

    /// Durably records the commit SHA Yunta just pushed for `(run_id, branch)` in memory and
    /// atomically in `<data_dir>/runs/<run_id>/pushed-refs.json` so daemon restarts or forge
    /// failures between git push and `PullRequestOpened` never lose the lease expectation.
    pub fn record_run_pushed_sha(&self, run_id: &RunId, branch: &str, sha: &str) {
        if let Ok(mut m) = self.run_pushed_shas.lock() {
            m.insert((run_id.clone(), branch.to_string()), sha.to_string());
        }
        let sidecar_path = self.pushed_refs_sidecar_path(run_id);
        let Some(parent) = sidecar_path.parent() else {
            return;
        };
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
        let mut map: BTreeMap<String, String> = std::fs::read_to_string(&sidecar_path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        map.insert(branch.to_string(), sha.to_string());
        let Ok(encoded) = serde_json::to_vec(&map) else {
            return;
        };
        if let Ok(mut tmp) = tempfile::Builder::new()
            .prefix(".pushed-refs-")
            .tempfile_in(parent)
        {
            use std::io::Write;
            if tmp.write_all(&encoded).is_ok() {
                // best-effort: atomically persist pushed-refs sidecar for restart lease recovery.
                let _ = tmp.persist(&sidecar_path);
            }
        }
    }

    /// Returns `true` if `sha` is an exact commit authored by this run (`CommitRecorded` or
    /// `DeliveryJudged`, strictly excluding `RunCreated.base_sha`), used to recover safely
    /// from a crash right between git push and sidecar persistence without ever overwriting
    /// reviewer or forge-synced commits.
    #[must_use]
    pub fn is_commit_authored_by_run(&self, run_id: &RunId, sha: &str) -> bool {
        let trimmed = sha.trim();
        if trimmed.is_empty() {
            return false;
        }
        let Ok(events) = self.events_for_run(run_id) else {
            return false;
        };
        let base_sha = events.iter().find_map(|ev| match &ev.body {
            EventBody::RunCreated { base_sha, .. } => Some(base_sha.trim()),
            _ => None,
        });
        if base_sha == Some(trimmed) {
            return false;
        }
        events.iter().any(|ev| match &ev.body {
            EventBody::CommitRecorded { sha: s, .. } => s.trim() == trimmed,
            EventBody::DeliveryJudged { commit, .. } => commit.trim() == trimmed,
            _ => false,
        })
    }

    /// Returns `true` once graceful daemon shutdown has begun on this engine.
    #[must_use]
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Appends `body` as the next sequential event on `run_id` from automated execution loops
    /// (`exec_loop` / `drive_run`), refusing writes once graceful daemon shutdown has begun.
    pub(crate) fn append_next_event(
        &self,
        run_id: &RunId,
        actor: Actor,
        body: EventBody,
    ) -> Result<(), ProtocolError> {
        self.append_next_event_with_handoff(run_id, actor, body, || {})
    }

    /// Appends the failure of `node`'s `visit` for a login account its session replaced, also
    /// once graceful shutdown began: the restarted daemon then finds the node failed and opens
    /// its failure decision instead of resuming work on the swapped login. Every other automated
    /// write stops at the shutdown gate, and only a [`LoginChange`] reaches this one.
    pub(crate) fn append_login_change(
        &self,
        run_id: &RunId,
        node: &NodePath,
        visit: u32,
        change: LoginChange,
    ) -> Result<(), ProtocolError> {
        self.append_next_batch_raw(
            run_id,
            vec![(
                Actor::engine(),
                EventBody::NodeFailed {
                    node: node.clone(),
                    visit,
                    failure: change.into_failure(),
                    retry_at: None,
                },
            )],
        )
        .map(drop)
    }

    /// Commit only on the version that supplied both the owner and the balance.
    /// The caller notifies subscribers after releasing its live accounting lock.
    pub(crate) fn try_append_at_revision(
        &self,
        run: &RunId,
        seq: u64,
        body: EventBody,
    ) -> Result<bool, ProtocolError> {
        if self.is_shutting_down() {
            return Err(ProtocolError::refused(
                "daemon_shutting_down",
                "The daemon is stopping",
            ));
        }
        match self.store.append_checked_batch(
            run,
            seq,
            (self.clock)(),
            vec![(Actor::engine(), body)],
        ) {
            Ok(Some(_)) => Ok(true),
            Ok(None) => Err(ProtocolError::not_found("run", run.as_str())),
            Err(StoreError::SequenceMismatch { .. }) => Ok(false),
            Err(error) => Err(store_err(error)),
        }
    }

    /// Two drivers may compute the same next step. Only the writer holding the
    /// scheduling revision can claim it, including the interval spent judging.
    pub(crate) fn claim_visit(
        &self,
        run: &RunId,
        state: &RunState,
        node: &NodePath,
        visit: u32,
    ) -> Result<bool, ProtocolError> {
        let owned = self.try_append_at_revision(
            run,
            state.last_seq,
            EventBody::NodeStarted {
                node: node.clone(),
                visit,
                base_commit: state.head_commit.clone(),
                reads: Vec::new(),
                owed_by_route: None,
                run_changed_digest: None,
            },
        )?;
        if owned {
            self.emit_run_event(run);
        }
        Ok(owned)
    }

    /// Close a review only if its owner, visit and checkout still match after provider teardown.
    pub(crate) fn commit_review(
        &self,
        run: &RunId,
        node: &NodePath,
        visit: u32,
        candidate: &str,
        owner: Option<&SessionId>,
        batch: Vec<(Actor, EventBody)>,
    ) -> Result<bool, ProtocolError> {
        loop {
            let state = self.fold_run_state(run)?;
            if self.is_shutting_down()
                || !(state.status == RunStatus::Running
                    || owner.is_some() && state.status == RunStatus::Waiting)
                || state.head_commit != candidate
                || !state
                    .nodes
                    .get(node)
                    .is_some_and(|n| n.in_flight && n.visits == visit)
                || owner.is_some_and(|session| state.active_sessions.get(session) != Some(node))
            {
                return Ok(false);
            }
            match self.store.append_checked_batch(
                run,
                state.last_seq,
                (self.clock)(),
                batch.clone(),
            ) {
                Ok(Some(_)) => {
                    self.emit_run_event(run);
                    return Ok(true);
                }
                Ok(None) | Err(StoreError::RunFinalized { .. }) => return Ok(false),
                Err(StoreError::SequenceMismatch { .. }) => continue,
                Err(error) => return Err(store_err(error)),
            }
        }
    }

    /// Transfer any live state to the durable event before subscribers read the run.
    pub(crate) fn append_next_event_with_handoff(
        &self,
        run_id: &RunId,
        actor: Actor,
        body: EventBody,
        handoff: impl FnOnce(),
    ) -> Result<(), ProtocolError> {
        if self.is_shutting_down() {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("daemon_shutting_down"),
                "daemon is shutting down",
            ));
        }
        self.persist_next_batch(run_id, vec![(actor, body)])?
            .pop()
            .ok_or_else(empty_append)?;
        handoff();
        self.emit_run_event(run_id);
        Ok(())
    }

    fn append_next_batch(
        &self,
        run_id: &RunId,
        batch: Vec<(Actor, EventBody)>,
    ) -> Result<Vec<Event>, ProtocolError> {
        if self.is_shutting_down() {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("daemon_shutting_down"),
                "daemon is shutting down",
            ));
        }
        self.append_next_batch_raw(run_id, batch)
    }

    fn is_shutdown_err(&self, err: &ProtocolError) -> bool {
        self.is_shutting_down() || err.rule.as_deref() == Some("daemon_shutting_down")
    }

    fn check_session_reopen(
        &self,
        run_id: &RunId,
        state: &RunState,
        node: &NodePath,
        option: &OptionId,
    ) -> Result<(), ProtocolError> {
        let allowed = match node.parent() {
            Some(call_path) => state.active_calls.get(&call_path).is_some_and(|frame| {
                let child_state = project_call_state(state, &call_path, frame);
                self.checked_workflow_for_call(run_id, state, &call_path, frame)
                    .is_some_and(|plan| {
                        yunta_domain::scheduler::may_request_reopen(
                            &child_state,
                            &plan,
                            &NodePath::from_node(&node.leaf()),
                            option,
                        )
                    })
            }),
            None => self.checked_workflow_for_run(run_id).is_some_and(|plan| {
                yunta_domain::scheduler::may_request_reopen(state, &plan, node, option)
            }),
        };
        if allowed {
            return Ok(());
        }
        Err(ProtocolError::refused(
            "option_not_offered",
            "the current workflow does not offer this reopen choice",
        ))
    }

    /// Appends `items` sequentially inside one atomic SQLite transaction on `run_id` from
    /// automated execution loops, refusing writes once graceful daemon shutdown has begun.
    pub(crate) fn append_next_events(
        &self,
        run_id: &RunId,
        items: Vec<(Actor, EventBody)>,
    ) -> Result<Vec<Event>, ProtocolError> {
        if self.is_shutting_down() {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("daemon_shutting_down"),
                "daemon is shutting down",
            ));
        }
        self.append_next_batch_raw(run_id, items)
    }

    fn append_next_batch_raw(
        &self,
        run_id: &RunId,
        items: Vec<(Actor, EventBody)>,
    ) -> Result<Vec<Event>, ProtocolError> {
        let appended = self.persist_next_batch(run_id, items)?;
        if !appended.is_empty() {
            self.emit_run_event(run_id);
        }
        Ok(appended)
    }

    fn persist_next_batch(
        &self,
        run_id: &RunId,
        items: Vec<(Actor, EventBody)>,
    ) -> Result<Vec<Event>, ProtocolError> {
        self.store
            .append_next_batch(run_id, (self.clock)(), items)
            .map_err(store_err)?
            .ok_or_else(|| ProtocolError::not_found("run", run_id.as_str()))
    }

    /// Allocates a new monotonic [`SessionId`].
    pub(crate) fn next_session_id(&self) -> SessionId {
        let ts = u64::try_from((self.clock)().as_millis())
            .unwrap_or(crate::exec_loop::FALLBACK_EPOCH_MS);
        SessionId::from_parts(ts, self.bump_counter())
    }

    /// Returns whether this engine operates under an external machine-level sandbox.
    pub fn is_external_sandbox(&self) -> bool {
        self.external_sandbox
    }

    /// Flushes the SQLite WAL cleanly prior to daemon shutdown (no-op on PostgreSQL).
    pub fn flush_storage(&self) {
        // best-effort: checkpoint SQLite WAL on graceful daemon shutdown.
        let _ = self.store.checkpoint_wal();
    }

    /// Resolves the target base branch for pull requests: explicit node override -> explicitly
    /// configured `project.base` -> forge `default_branch()` -> git remote `HEAD` -> `"main"`.
    pub fn resolve_default_base_branch(&self, explicit_node_base: Option<&str>) -> String {
        resolve_default_base_branch_blocking(
            explicit_node_base,
            &self.project_root,
            &self.person_root,
            &self.host_paths.home,
            &self.forge,
            &self.workspace,
        )
    }

    /// Async wrapper over [`Self::resolve_default_base_branch`] running config, forge, and git
    /// lookups on Tokio's blocking pool so async RPC and execution handlers never stall worker
    /// threads.
    pub async fn resolve_default_base_branch_async(
        &self,
        explicit_node_base: Option<&str>,
    ) -> String {
        if let Some(node_base) = explicit_node_base.map(str::trim).filter(|s| !s.is_empty()) {
            return node_base.to_string();
        }
        let project_root = self.project_root.clone();
        let person_root = self.person_root.clone();
        let home = self.host_paths.home.clone();
        let forge = Arc::clone(&self.forge);
        let workspace = self.workspace.clone();
        tokio::task::spawn_blocking(move || {
            resolve_default_base_branch_blocking(
                None,
                &project_root,
                &person_root,
                &home,
                &forge,
                &workspace,
            )
        })
        .await
        .unwrap_or_else(|_| "main".to_string())
    }

    /// Builds host-filtered remote Git credentials from trusted Machine/Person config
    /// (`forge.token`) or daemon `GITHUB_TOKEN`/`GH_TOKEN`, plus ambient
    /// `SSH_AUTH_SOCK`/`GIT_SSH_COMMAND`.
    ///
    /// Never reads `forge.kind`, `forge.token`, or trusted token hosts from untrusted
    /// Project `.yunta/config.yaml` or `.git/config`.
    pub fn remote_git_auth(&self) -> yunta_workspace::git::RemoteGitAuth {
        let trusted_cfg = load_trusted_machine_person_config(
            Path::new("/etc/yunta/config.yaml"),
            &self.person_root,
        );

        let token = trusted_cfg
            .run
            .forge
            .token
            .as_ref()
            .and_then(|src| yunta_sandbox::env::resolve_secret_source(src, &self.host_paths).ok())
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("GITHUB_TOKEN")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            })
            .or_else(|| {
                std::env::var("GH_TOKEN")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });

        let mut hosts = Vec::new();
        if trusted_cfg.run.forge.kind.eq_ignore_ascii_case("github") {
            hosts.push("github.com".to_string());
            if let Ok(api_url) = std::env::var("YUNTA_GITHUB_API_URL") {
                if let Ok(parsed) = url::Url::parse(api_url.trim()) {
                    if let Some(host) = parsed.host_str() {
                        hosts.push(host.to_ascii_lowercase());
                    }
                }
            }
        }
        if let Some(ref trusted_repo) = trusted_cfg.run.forge.repo {
            if let Ok(parsed) = url::Url::parse(trusted_repo.trim()) {
                if let Some(host) = parsed.host_str() {
                    hosts.push(host.to_ascii_lowercase());
                }
            }
        }
        let (https_token, token_hosts) = match token {
            Some(tok) if !hosts.is_empty() => (Some(tok), hosts),
            _ => (None, Vec::new()),
        };
        yunta_workspace::git::RemoteGitAuth::from_ambient(https_token, token_hosts)
    }

    /// Gracefully marks the engine as shutting down (freezing in-flight run loops so no
    /// spurious failure events or verdicts are appended during restart), concurrently
    /// interrupts and closes all live provider sessions, tears down active Compose and
    /// Kubernetes environments, stops the background forge worker, and checkpoints WAL.
    pub async fn shutdown_async(&self) {
        /// Per-session interrupt timeout in seconds before proceeding to force-close.
        const SESSION_INTERRUPT_TIMEOUT_SECS: u64 = 2;
        /// Per-session close timeout in seconds during graceful daemon shutdown.
        const SESSION_CLOSE_TIMEOUT_SECS: u64 = 3;

        // Flip shutting_down FIRST so any running exec-loop or session task observing the
        // interrupt/teardown exits quietly without writing NodeFailed or RunStopped events.
        self.shutting_down
            .store(true, std::sync::atomic::Ordering::Release);

        let handles: Vec<LiveSessionHandle> = {
            if let Ok(mut map) = self.live_sessions.lock() {
                let keys: Vec<SessionId> = map.keys().cloned().collect();
                keys.into_iter()
                    .filter_map(|sid| map.remove(&sid))
                    .collect()
            } else {
                Vec::new()
            }
        };
        futures_util::future::join_all(handles.into_iter().map(|handle| async move {
            // best-effort: give the active turn a brief interrupt window before closing the session.
            let _ = tokio::time::timeout(
                Duration::from_secs(SESSION_INTERRUPT_TIMEOUT_SECS),
                handle.control.interrupt(),
            )
            .await;
            // best-effort: close the provider process under a dedicated timeout so a stuck interrupt cannot skip close.
            let _ = tokio::time::timeout(
                Duration::from_secs(SESSION_CLOSE_TIMEOUT_SECS),
                handle.control.close(),
            )
            .await;
        }))
        .await;
        // best-effort: tear down active Compose environments provisioned by this engine.
        let _ = self.compose_envs.release_all_async().await;
        // best-effort: tear down active Kubernetes environments provisioned by this engine.
        let _ = self.k8s_envs.release_all_async().await;
        let forge = Arc::clone(&self.forge);
        // best-effort: join the background forge HTTP worker thread off the Tokio runtime.
        let _ = tokio::task::spawn_blocking(move || forge.shutdown_blocking()).await;
        self.flush_storage();
    }

    /// Returns the project root path.
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// Returns the person layer root directory (`~/.yunta`).
    pub fn person_root(&self) -> &Path {
        &self.person_root
    }

    /// Initializes `.yunta/config.yaml`, `.yunta/workflows/`, and the bundled `starter` pack.
    ///
    /// When `dry_run` is `true`, performs zero disk writes (skips directory creation,
    /// `.yunta/config.yaml`, and starter pack installation) and returns a preview [`ProjectInitView`].
    pub fn init_project(
        &self,
        force: bool,
        dry_run: bool,
    ) -> Result<ProjectInitView, ProtocolError> {
        let mut view = self
            .workflows
            .init_project(force, dry_run, &self.host_paths)?;
        if dry_run {
            view.starter_pack = Some("starter".to_string());
            view.detail = Some(format!(
                "dry run: would initialize {} (provider: {}, test: `{}`)",
                view.project_root, view.primary_provider, view.test_command
            ));
        } else {
            let starter = self.packs.install_bundled_starter(force)?;
            let pack_ref = format!("{}@{}", starter.name, starter.version);
            view.detail = Some(if view.wrote_config {
                format!(
                    "{} (provider: {}, test: `{}`, pack: {pack_ref})",
                    view.project_root, view.primary_provider, view.test_command
                )
            } else {
                format!(
                    "{} (existing config kept, pack: {pack_ref})",
                    view.project_root
                )
            });
            view.starter_pack = Some(pack_ref);
        }
        Ok(view)
    }

    /// Returns the daemon data directory path (holding `yunta.db`, `objects/`, `worktrees/`).
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Returns the forge integration port used for pull requests and draft workflow edits.
    pub fn forge(&self) -> &Arc<dyn ForgePort> {
        &self.forge
    }

    /// Returns the raw project configuration YAML text (empty when no config file exists,
    /// when `.yunta/config.yaml` traverses a symlink, or when `project_root` is `/` or
    /// collides with `person_root`).
    pub fn raw_config_text(&self) -> String {
        if crate::workflows::is_unsafe_implicit_init_root(
            &self.project_root,
            &self.person_root,
            &self.host_paths.home,
        ) {
            return String::new();
        }
        let Ok(safe_path) = crate::workflows::ensure_no_symlink_escape_under(
            &self.project_root,
            &[".yunta", "config.yaml"],
        ) else {
            return String::new();
        };
        std::fs::read_to_string(safe_path).unwrap_or_default()
    }

    /// Returns the shared event store handle for server-managed durable tables.
    pub fn store_arc(&self) -> Arc<ControlStore> {
        Arc::clone(&self.store)
    }

    /// Updates the active in-memory organization policy enforced across config resolution,
    /// preflight, run execution, confinement, and secret redaction.
    pub fn set_active_policy(&self, policy: Option<OrgPolicy>) {
        if let Ok(mut guard) = self.active_policy.lock() {
            *guard = policy;
            self.policy_generation
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        if let Ok(mut cache) = self.checked_wf_cache.lock() {
            cache.invalidate();
        }
        if let Ok(mut run_wfs) = self.run_workflows.lock() {
            run_wfs.clear();
        }
    }

    /// Classifies whether `wf_path` resides inside an installed or repository pack directory,
    /// returning `("<scope>:<pack_name>", pack_content_digest)` for immutable `RunCreated`
    /// provenance recording.
    fn classify_workflow_pack_origin(&self, wf_path: &Path) -> (Option<String>, Option<Digest>) {
        let canon_wf = std::fs::canonicalize(wf_path).unwrap_or_else(|_| wf_path.to_path_buf());
        let candidates = [
            ("project", self.project_root.join(".yunta").join("packs")),
            ("repo", self.project_root.join("packs")),
            ("person", self.person_root.join("packs")),
        ];
        for (scope, root) in candidates {
            let lexically_under_root = wf_path.starts_with(&root);
            let canon_root_opt = std::fs::canonicalize(&root).ok();
            let rel = match canon_root_opt.as_ref() {
                Some(canon_root) => match canon_wf.strip_prefix(canon_root) {
                    Ok(r) => Some((canon_root, r)),
                    Err(_) if lexically_under_root => {
                        // Symlinked pack or workflow escaping its pack root must fail closed
                        // rather than silently suppressing pack provenance.
                        return (Some(format!("{scope}:..symlink-escape..")), None);
                    }
                    Err(_) => None,
                },
                None if lexically_under_root => {
                    return (Some(format!("{scope}:..symlink-escape..")), None);
                }
                None => None,
            };
            let Some((canon_root, rel)) = rel else {
                continue;
            };
            let Some(std::path::Component::Normal(dir_os)) = rel.components().next() else {
                continue;
            };
            let dir_name = dir_os.to_string_lossy().into_owned();
            if dir_name.starts_with('.') {
                continue;
            }
            let pack_dir = canon_root.join(&dir_name);
            let pack_name = self
                .packs
                .list(scope == "person")
                .ok()
                .and_then(|packs| {
                    packs.into_iter().find_map(|p| {
                        let p_canon = std::fs::canonicalize(&p.source)
                            .unwrap_or_else(|_| PathBuf::from(&p.source));
                        (p_canon == pack_dir).then_some(p.name)
                    })
                })
                .unwrap_or(dir_name);
            let digest = self.packs.hash_pack_dir(&pack_dir).ok();
            return (Some(format!("{scope}:{pack_name}")), digest);
        }
        (None, None)
    }

    /// Returns a clone of the currently active organization policy, if installed.
    pub fn active_policy(&self) -> Option<OrgPolicy> {
        self.active_policy.lock().ok().and_then(|g| g.clone())
    }

    /// Atomically snapshots `(active_policy, policy_generation)` while holding the policy lock so
    /// workflow validation and cache insertion always observe a single consistent policy epoch.
    pub fn active_policy_snapshot(&self) -> (Option<OrgPolicy>, u64) {
        if let Ok(guard) = self.active_policy.lock() {
            let gen = self
                .policy_generation
                .load(std::sync::atomic::Ordering::Acquire);
            (guard.clone(), gen)
        } else {
            (
                None,
                self.policy_generation
                    .load(std::sync::atomic::Ordering::Acquire),
            )
        }
    }

    /// Creates a consistent live backup serialized with [`Self::gc`].
    ///
    /// On SQLite, runs `VACUUM INTO` alongside the content-addressed `objects/`
    /// tree, optional `signing.key`, and a SHA-256 `manifest.json`.
    /// On PostgreSQL, delegates directly to `pg_dump --format=custom`.
    pub fn backup(&self, destination: &Path) -> Result<PathBuf, ProtocolError> {
        let _gc_guard = self.gc_backup_lock.lock().map_err(|_| lock_err())?;
        if self.store.is_postgres() {
            self.store.backup(destination).map_err(store_err)?;
            return Ok(destination.to_path_buf());
        }
        crate::backup::create_backup(&self.data_dir, destination, |db_dest| {
            self.store.backup(db_dest).map_err(store_err)
        })
    }

    /// Returns the workflow store handle.
    pub fn workflows(&self) -> &WorkflowStore {
        &self.workflows
    }

    /// Returns the pack manager handle.
    pub fn packs(&self) -> &PackManager {
        &self.packs
    }

    /// Returns the content-addressed blob store.
    pub fn blobs(&self) -> &Arc<BlobBackend> {
        &self.blobs
    }

    /// What an event names by its digest, from memory when it was read lately. `None` when it is
    /// gone.
    pub(crate) fn recent_blob(&self, digest: &Digest) -> Option<Vec<u8>> {
        self.recent_blobs
            .get(digest.clone(), |digest| {
                let bytes = self.blobs.get(digest)?;
                let size = bytes.len();
                Ok::<_, StoreError>((bytes, size))
            })
            .ok()
            .map(|bytes| bytes.as_ref().clone())
    }

    /// Returns the workspace manager owning hermetic Git operations and worktrees.
    pub fn workspace(&self) -> &WorktreeManager {
        &self.workspace
    }

    /// Returns the federated Local and Git knowledge registry.
    pub fn knowledge(&self) -> &Arc<KnowledgeRegistry> {
        &self.knowledge
    }

    /// Returns the Control-Plane federated `kind: rag` broker.
    pub fn rag(&self) -> &Arc<RagBroker> {
        &self.rag
    }

    /// Queries or replays a federated RAG source and records `EventBody::KnowledgeConsulted`
    /// in the run's append-only event log (preserving `result_digest` in `object_refs`).
    pub async fn query_rag_for_run(
        &self,
        source_id: &str,
        query: &str,
        ctx: &RagQueryContext,
        redactor: &SecretRedactor,
    ) -> Result<RagQueryResult, ProtocolError> {
        let (res, op, typed_source) = self
            .rag
            .query(source_id, query, ctx, redactor, &self.blobs)
            .await?;
        // best-effort: pin persisted RAG snippet blob to the run GC root set.
        let _ = self.store.record_object_ref(
            yunta_store::traits::ObjectRefOwner::Run,
            ctx.run_id.as_str(),
            &res.result_digest,
        );
        let item_count = u32::try_from(res.chunks.len()).unwrap_or(u32::MAX);
        // best-effort: append KnowledgeConsulted when the run is open and not shutting down.
        let _ = self.append_next_event(
            &ctx.run_id,
            Actor::engine(),
            EventBody::KnowledgeConsulted {
                node: ctx.node_path.clone(),
                visit: ctx.visit_index,
                step: ctx.step_id.clone(),
                source_id: typed_source,
                op,
                query_digest: res.query_digest.clone(),
                result_digest: res.result_digest.clone(),
                item_count,
                status: res.status,
            },
        );
        Ok(res)
    }

    /// Rehydrates the deterministic RAG replay cache from recorded `KnowledgeConsulted` events
    /// for `run_id`, allowing crash/resume replay with the live RAG server stopped.
    pub fn rehydrate_rag_replay(&self, run_id: &RunId) -> Result<usize, ProtocolError> {
        let events = self.events_for_run(run_id)?;
        let mut seeded = 0usize;
        for ev in events {
            if let EventBody::KnowledgeConsulted {
                node,
                visit,
                source_id,
                query_digest,
                result_digest,
                status,
                ..
            } = ev.body
            {
                let key = RagReplayKey {
                    run_id: run_id.as_str().to_string(),
                    node_path: node.as_str().to_string(),
                    visit_index: visit,
                    source_id: source_id.as_str().to_string(),
                    query_digest: query_digest.as_str().to_string(),
                };
                self.rag.seed_replay_hit(key, result_digest, status)?;
                if status == yunta_domain::event::KnowledgeStatus::Ok {
                    seeded += 1;
                }
            }
        }
        Ok(seeded)
    }

    /// Computes four-quadrant organization metrics respecting `policy.metrics_allowed`,
    /// project `metrics.enabled` opt-out, and `policy.metrics_groups_deny`.
    pub fn metrics_summary(
        &self,
        policy: Option<&OrgPolicy>,
    ) -> Result<MetricsSummaryView, ProtocolError> {
        self.metrics_summary_for_project(policy, None)
    }

    /// Computes four-quadrant metrics optionally scoped to a single tenant `project_filter`.
    pub fn metrics_summary_for_project(
        &self,
        policy: Option<&OrgPolicy>,
        project_filter: Option<&str>,
    ) -> Result<MetricsSummaryView, ProtocolError> {
        self.metrics_summary_for_project_since(policy, project_filter, None)
    }

    /// Computes four-quadrant metrics scoped to `project_filter` and optional `since_ms` lower bound,
    /// enforcing `policy.metrics_retention_max_days` on both storage pruning and query windows.
    pub fn metrics_summary_for_project_since(
        &self,
        policy: Option<&OrgPolicy>,
        project_filter: Option<&str>,
        since_ms: Option<i64>,
    ) -> Result<MetricsSummaryView, ProtocolError> {
        self.metrics_summary_for_project_window(policy, project_filter, since_ms, None)
    }

    /// Includes the start of the period and excludes its end.
    pub fn metrics_summary_for_project_window(
        &self,
        policy: Option<&OrgPolicy>,
        project_filter: Option<&str>,
        since_ms: Option<i64>,
        until_ms: Option<i64>,
    ) -> Result<MetricsSummaryView, ProtocolError> {
        if matches!((since_ms,until_ms), (Some(start),Some(end)) if end <= start) {
            return Err(ProtocolError::invalid(
                "metrics_window",
                "Choose a period that ends after it starts.",
            ));
        }
        if policy.is_some_and(|p| !p.metrics_allowed) {
            return Err(ProtocolError::refused(
                "feature_disabled",
                "organization metrics are disabled by policy",
            ));
        }
        let allow_opt_out = policy.is_none_or(|p| p.metrics_allow_project_opt_out);
        if allow_opt_out && !self.load_config_arc().run.metrics_enabled {
            return Err(ProtocolError::refused(
                "feature_disabled",
                "metrics are disabled by project configuration (`metrics.enabled: false`)",
            ));
        }
        let store = &*self.store;
        let effective_since = if let Some(days) = policy
            .map(|p| p.metrics_retention_max_days)
            .filter(|&d| d > 0)
        {
            let now_ms = (self.clock)().as_millis();
            let cutoff_ms = now_ms.saturating_sub(i64::from(days).saturating_mul(RETENTION_DAY_MS));
            // best-effort: prune metrics records older than organization retention window.
            let _ = store.prune_metrics_before(cutoff_ms);
            Some(since_ms.map_or(cutoff_ms, |s| s.max(cutoff_ms)))
        } else {
            since_ms
        };
        let raw = store
            .compute_metrics_summary_for_project_window(project_filter, effective_since, until_ms)
            .map_err(store_err)?;
        let denied = policy
            .map(|p| p.metrics_groups_deny.as_slice())
            .unwrap_or(&[]);
        Ok(raw.apply_group_denies(denied))
    }

    /// Lists flaky test observations respecting `policy.metrics_allowed`, project
    /// `metrics.enabled` opt-out, and `policy.metrics_groups_deny` (`quality_rework`).
    pub fn metrics_flaky(
        &self,
        policy: Option<&OrgPolicy>,
    ) -> Result<MetricsFlakyResult, ProtocolError> {
        self.metrics_flaky_for_project(policy, None)
    }

    /// Lists flaky test observations optionally scoped to a single tenant `project_filter`.
    pub fn metrics_flaky_for_project(
        &self,
        policy: Option<&OrgPolicy>,
        project_filter: Option<&str>,
    ) -> Result<MetricsFlakyResult, ProtocolError> {
        if policy.is_some_and(|p| !p.metrics_allowed) {
            return Err(ProtocolError::refused(
                "feature_disabled",
                "organization metrics are disabled by policy",
            ));
        }
        let allow_opt_out = policy.is_none_or(|p| p.metrics_allow_project_opt_out);
        if allow_opt_out && !self.load_config_arc().run.metrics_enabled {
            return Err(ProtocolError::refused(
                "feature_disabled",
                "metrics are disabled by project configuration (`metrics.enabled: false`)",
            ));
        }
        if policy.is_some_and(|p| p.metrics_groups_deny.iter().any(|g| g == "quality_rework")) {
            return Err(ProtocolError::refused(
                "metrics_group_denied",
                "quality_rework metrics are denied by organization policy",
            ));
        }
        let store = &*self.store;
        let mut tests = store.list_flaky_tests().map_err(store_err)?;
        if let Some(proj) = project_filter {
            tests.retain(|t| t.project_id == proj);
        }
        Ok(MetricsFlakyResult { tests })
    }

    /// Registers all policy-allowed four-quadrant factory metrics into a `prometheus-client`
    /// OpenMetrics [`prometheus_client::registry::Registry`].
    pub fn register_factory_openmetrics(
        registry: &mut prometheus_client::registry::Registry,
        summary: &MetricsSummaryView,
    ) {
        use prometheus_client::metrics::counter::Counter;
        use prometheus_client::metrics::gauge::Gauge;

        if let Some(ref f) = summary.flow {
            let runs = Counter::<u64>::default();
            runs.inc_by(f.total_runs);
            registry.register("yunta_factory_runs", "Total factory workflow runs", runs);

            let delivered = Gauge::<i64>::default();
            delivered.set(i64::try_from(f.delivered_runs).unwrap_or(i64::MAX));
            registry.register(
                "yunta_factory_runs_delivered",
                "Factory workflow runs completed with delivered changes",
                delivered,
            );

            let median_dur = Gauge::<i64>::default();
            median_dur.set(i64::try_from(f.median_duration_ms).unwrap_or(i64::MAX));
            registry.register(
                "yunta_factory_median_duration_ms",
                "Median workflow run duration in milliseconds",
                median_dur,
            );
        }
        if let Some(ref q) = summary.quality_rework {
            let reroutes = Counter::<u64>::default();
            reroutes.inc_by(q.total_reroutes);
            registry.register(
                "yunta_factory_reroutes",
                "Total workflow reroutes triggered by failures or rejections",
                reroutes,
            );

            let findings = Gauge::<i64>::default();
            findings.set(i64::try_from(q.open_findings).unwrap_or(i64::MAX));
            registry.register(
                "yunta_factory_open_findings",
                "Open findings recorded across runs",
                findings,
            );

            let flaky = Gauge::<i64>::default();
            flaky.set(i64::try_from(q.quarantined_flaky_tests).unwrap_or(i64::MAX));
            registry.register(
                "yunta_factory_flaky_quarantined",
                "Quarantined flaky tests observed across runs",
                flaky,
            );

            let clean_bps = Gauge::<i64>::default();
            clean_bps.set(i64::from(q.clean_delivery_rate_bps));
            registry.register(
                "yunta_factory_clean_delivery_rate_bps",
                "Clean delivery rate in basis points (0..=10000)",
                clean_bps,
            );
        }
        if let Some(ref h) = summary.harness_health {
            let confined = Gauge::<i64>::default();
            confined.set(i64::try_from(h.confined_runs).unwrap_or(i64::MAX));
            registry.register(
                "yunta_factory_confined_runs",
                "Runs executed inside OS confinement",
                confined,
            );

            let untrusted = Gauge::<i64>::default();
            untrusted.set(i64::try_from(h.untrusted_gated_runs).unwrap_or(i64::MAX));
            registry.register(
                "yunta_factory_untrusted_gated_runs",
                "Untrusted external runs gated before any agent session opened",
                untrusted,
            );

            let refusals = Counter::<u64>::default();
            refusals.inc_by(h.policy_refusals);
            registry.register(
                "yunta_factory_policy_refusals",
                "Total policy refusals recorded in the audit log",
                refusals,
            );

            let faults = Counter::<u64>::default();
            faults.inc_by(h.engine_faults);
            registry.register(
                "yunta_factory_engine_faults",
                "Total engine faults recorded across runs",
                faults,
            );
        }
        if let Some(ref e) = summary.economics {
            let tokens = Counter::<u64>::default();
            tokens.inc_by(e.total_weighted_tokens);
            registry.register(
                "yunta_factory_weighted_tokens",
                "Cumulative weighted tokens consumed across factory runs",
                tokens,
            );

            let cache_read = Counter::<u64>::default();
            cache_read.inc_by(e.total_cache_read_tokens);
            registry.register(
                "yunta_factory_cache_read_tokens",
                "Cumulative prompt cache read tokens across factory runs",
                cache_read,
            );

            let avg_tokens = Gauge::<i64>::default();
            avg_tokens.set(i64::try_from(e.avg_weighted_tokens_per_run).unwrap_or(i64::MAX));
            registry.register(
                "yunta_factory_avg_weighted_tokens_per_run",
                "Average weighted tokens consumed per workflow run",
                avg_tokens,
            );

            let cost_cents = Counter::<u64>::default();
            cost_cents.inc_by(e.estimated_cost_cents);
            registry.register(
                "yunta_factory_estimated_cost_cents",
                "Estimated cumulative compute spend in USD cents",
                cost_cents,
            );
        }
    }

    /// Exports valid OpenMetrics exposition text + four-quadrant JSON summary respecting policy.
    pub fn metrics_export(
        &self,
        policy: Option<&OrgPolicy>,
    ) -> Result<MetricsExportResult, ProtocolError> {
        self.metrics_export_for_project(policy, None)
    }

    /// Exports OpenMetrics exposition text + four-quadrant JSON summary optionally scoped to one project.
    pub fn metrics_export_for_project(
        &self,
        policy: Option<&OrgPolicy>,
        project_filter: Option<&str>,
    ) -> Result<MetricsExportResult, ProtocolError> {
        let summary = self.metrics_summary_for_project(policy, project_filter)?;
        let mut registry = prometheus_client::registry::Registry::default();
        Self::register_factory_openmetrics(&mut registry, &summary);
        let mut prom = String::new();
        // best-effort: encoding into an in-memory String cannot fail I/O.
        let _ = prometheus_client::encoding::text::encode(&mut prom, &registry);
        Ok(MetricsExportResult {
            prometheus: prom,
            summary,
        })
    }

    /// Seeds synthetic run summary rows for 10,000-run metrics query benchmarking.
    pub fn seed_benchmark_runs(&self, count: usize) -> Result<(), ProtocolError> {
        let store = &*self.store;
        store.seed_benchmark_runs(count).map_err(store_err)
    }

    /// Records a flaky test observation in `flaky_tests`.
    pub fn record_flaky_test(
        &self,
        project_id: &str,
        test_id: &str,
        quarantined: bool,
    ) -> Result<(), ProtocolError> {
        let store = &*self.store;
        store
            .upsert_flaky_test(project_id, test_id, (self.clock)().as_millis(), quarantined)
            .map_err(store_err)
    }

    /// Appends one learning signal respecting `policy.learning_allowed`, `actor_attribution_ceiling`,
    /// `learning_raw_comments_allowed`, and `learning_retention_max_days`.
    pub fn record_learning_signal(
        &self,
        signal: LearningSignal,
        policy: Option<&OrgPolicy>,
    ) -> Result<u64, ProtocolError> {
        if policy.is_some_and(|p| !p.learning_allowed) {
            return Err(ProtocolError::refused(
                "feature_disabled",
                "learning loop is disabled by organization policy",
            ));
        }
        let signal = crate::learning::apply_learning_policy(signal, policy);
        let store = &*self.store;
        if let Some(days) = policy
            .map(|p| p.learning_retention_max_days)
            .filter(|&d| d > 0)
        {
            let cutoff_ms = (self.clock)()
                .as_millis()
                .saturating_sub(i64::from(days).saturating_mul(RETENTION_DAY_MS));
            // best-effort: prune expired learning signals beyond organization retention window.
            let _ = store.prune_learning_before(cutoff_ms);
        }
        store.record_learning_signal(&signal).map_err(store_err)
    }

    /// Lists persisted learning signals and deterministic statistical clusters.
    pub fn learning_signals(
        &self,
        params: &LearningSignalsParams,
        policy: Option<&OrgPolicy>,
    ) -> Result<LearningSignalsResult, ProtocolError> {
        self.learning_signals_for_project(params, policy, None)
    }

    /// Lists persisted learning signals optionally scoped to a single tenant `project_filter`,
    /// enforcing `policy.actor_attribution_ceiling`, `learning_raw_comments_allowed`, and
    /// `learning_retention_max_days` on read as well as write.
    pub fn learning_signals_for_project(
        &self,
        params: &LearningSignalsParams,
        policy: Option<&OrgPolicy>,
        project_filter: Option<&str>,
    ) -> Result<LearningSignalsResult, ProtocolError> {
        if policy.is_some_and(|p| !p.learning_allowed) {
            return Err(ProtocolError::refused(
                "feature_disabled",
                "learning loop is disabled by organization policy",
            ));
        }
        let store = &*self.store;
        let retention_cutoff_ms = policy
            .map(|p| p.learning_retention_max_days)
            .filter(|&d| d > 0)
            .map(|days| {
                (self.clock)()
                    .as_millis()
                    .saturating_sub(i64::from(days).saturating_mul(RETENTION_DAY_MS))
            });
        if let Some(cutoff) = retention_cutoff_ms {
            // best-effort: prune expired learning signals beyond organization retention window.
            let _ = store.prune_learning_before(cutoff);
        }
        let since_seq = params.since_seq.unwrap_or(0);
        let limit = params.limit.unwrap_or(200);
        let raw_signals = store
            .list_learning_signals_for_project(project_filter, since_seq, limit)
            .map_err(store_err)?;
        let signals: Vec<LearningSignal> = raw_signals
            .into_iter()
            .filter(|s| retention_cutoff_ms.is_none_or(|cutoff| s.at_ms >= cutoff))
            .map(|s| crate::learning::apply_learning_policy(s, policy))
            .collect();
        let clusters = cluster_learning_signals(
            &signals,
            DEFAULT_LEARNING_MIN_CLUSTER_RUNS,
            DEFAULT_LEARNING_MIN_INCIDENCE_PCT,
        );
        Ok(LearningSignalsResult { signals, clusters })
    }

    /// Lists persisted learning proposals.
    pub fn learning_proposals(
        &self,
        policy: Option<&OrgPolicy>,
    ) -> Result<LearningProposalsResult, ProtocolError> {
        if policy.is_some_and(|p| !p.learning_allowed) {
            return Err(ProtocolError::refused(
                "feature_disabled",
                "learning loop is disabled by organization policy",
            ));
        }
        let store = &*self.store;
        let proposals = store.list_learning_proposals().map_err(store_err)?;
        Ok(LearningProposalsResult { proposals })
    }

    /// Dismisses a learning proposal and applies `reject_cooldown` so the same cluster
    /// is not re-proposed before cooldown expires.
    pub fn learning_dismiss(
        &self,
        params: &LearningDismissParams,
        policy: Option<&OrgPolicy>,
    ) -> Result<LearningProposal, ProtocolError> {
        if policy.is_some_and(|p| !p.learning_allowed) {
            return Err(ProtocolError::refused(
                "feature_disabled",
                "learning loop is disabled by organization policy",
            ));
        }
        let now_ms = (self.clock)().as_millis();
        let cooldown = params
            .cooldown_ms
            .unwrap_or(DEFAULT_LEARNING_REJECT_COOLDOWN_MS);
        let store = &*self.store;
        let proposals = store.list_learning_proposals().map_err(store_err)?;
        let Some(mut target) = proposals
            .into_iter()
            .find(|p| p.proposal_id == params.proposal_id)
        else {
            return Err(ProtocolError::not_found(
                "learning_proposal",
                &params.proposal_id,
            ));
        };
        target.status = LearningProposalStatus::Dismissed;
        target.cooldown_until_ms = Some(now_ms.saturating_add(cooldown));
        store.upsert_learning_proposal(&target).map_err(store_err)?;
        Ok(target)
    }

    /// Runs deterministic pre-clustering, validates proposed changes through the strict
    /// anti-weakening guard (`check_learning_proposal_guard`), honors `reject_cooldown` and
    /// daily caps, creates real Git branch commits, and opens Draft-PR-only proposals via `ForgePort`.
    pub fn learning_trigger(
        &self,
        params: &LearningTriggerParams,
        policy: Option<&OrgPolicy>,
    ) -> Result<LearningTriggerResult, ProtocolError> {
        crate::learning::trigger_learning_proposals(self, params, policy)
    }

    /// Returns a reference to the engine's configured [`ForgePort`].
    pub fn forge_port(&self) -> &dyn ForgePort {
        self.forge.as_ref()
    }

    /// Clears the in-memory adoption level cache so peer-pod promotions or rollbacks
    /// are read fresh from [`ControlStore`] on the next lookup.
    pub fn invalidate_adoption_cache(&self) {
        if let Ok(mut guard) = self.adoption_levels.lock() {
            guard.clear();
        }
    }

    fn pin_in_flight_blob(&self, digest: Digest) -> BlobPinGuard {
        if let Ok(mut guard) = self.in_flight_blobs.lock() {
            let entry = guard.entry(digest.clone()).or_insert(0);
            *entry = entry.saturating_add(1);
        }
        BlobPinGuard {
            pins: Arc::clone(&self.in_flight_blobs),
            digest,
        }
    }

    fn is_blob_pinned_in_flight(&self, digest: &Digest) -> bool {
        self.in_flight_blobs
            .lock()
            .is_ok_and(|guard| guard.contains_key(digest))
    }

    /// Resolves the effective base commit SHA, preferring explicit `requested`, then configured
    /// `config.project_base`, and falling back to `HEAD` when the default `"main"` branch name
    /// is absent in the repository.
    fn resolve_effective_base_sha(
        &self,
        requested: Option<&str>,
        cfg: &Config,
    ) -> Result<String, WorkspaceError> {
        let base = requested
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.default_base(cfg));
        self.workspace.resolve_base(Some(base))
    }

    /// The git ref a run starts from when its request names none: the project's base, or `HEAD`
    /// for a project that leaves the base at `main` and has no such ref.
    fn default_base<'c>(&self, cfg: &'c Config) -> &'c str {
        match cfg.run.project_base.trim() {
            "" => "HEAD",
            "main" => match self.workspace.resolve_base(Some("main")) {
                Ok(_) | Err(WorkspaceError::UnbornRepository(_)) => "main",
                Err(_) => "HEAD",
            },
            configured => configured,
        }
    }

    /// What a run of this project can start from, as far as git reads its checkout: a directory
    /// with no repository answers with no branches and nothing uncommitted. `path` is where the
    /// project lives, for a reader who may see it.
    #[must_use]
    pub fn project_view(&self, name: String, path: Option<String>) -> ProjectView {
        let git = self.workspace.git();
        let loaded = self.load_config_report();
        let has_config = !matches!(loaded.project, ConfigLayerLoadState::Absent);
        let config = self.config_with_policy(loaded.effective);
        let checked_out = git.current_branch(&self.project_root).ok().flatten();
        let base = match self.default_base(&config) {
            "HEAD" => checked_out.as_deref().unwrap_or("HEAD"),
            configured => configured,
        }
        .to_owned();
        let uncommitted_files = self
            .can_carry_changes()
            .then(|| git.status_paths(&self.project_root).ok())
            .flatten()
            .map_or(0, |(modified, untracked)| modified.len() + untracked.len());
        ProjectView {
            name,
            path,
            has_config,
            base,
            checked_out,
            branches: self.branches_to_start_from(),
            uncommitted_files: u32::try_from(uncommitted_files).unwrap_or(u32::MAX),
        }
    }

    /// The local branches a person may know: every one but those named after the run that made
    /// them alone. A run whose project names its branches leaves one that says what it holds.
    fn branches_to_start_from(&self) -> Vec<String> {
        let runs = self.store.list_runs().unwrap_or_default();
        let of_runs: BTreeSet<String> = runs
            .iter()
            .map(|run| yunta_domain::naming::default_run_branch(run.run.as_str()))
            .collect();
        let mut branches = self.workspace.local_branches().unwrap_or_default();
        branches.retain(|branch| !of_runs.contains(branch));
        branches
    }

    /// Whether a run can take the changes of this checkout no commit has: only from the root of
    /// its own repository.
    fn can_carry_changes(&self) -> bool {
        self.project_root.join(".git").exists()
    }

    /// Returns the configured forge polling interval (`forge.poll`, minimum 1 second).
    #[must_use]
    pub fn forge_poll_interval(&self) -> Duration {
        Duration::from_secs(self.load_config().run.forge.poll.0.max(1))
    }

    /// Demotes any Level 3 adoption records on `project_id` back to Level 2 (for post-merge
    /// rollbacks or reverts).
    pub(crate) fn demote_project_adoption_to_level_2(
        &self,
        project_id: &str,
        now_ms: i64,
    ) -> Result<usize, ProtocolError> {
        let mut demoted = 0usize;
        let keys: Vec<(String, String)> = self
            .adoption_levels
            .lock()
            .map_err(|_| lock_err())?
            .iter()
            .filter(|((proj, _), lvl)| proj == project_id && **lvl >= 3)
            .map(|(k, _)| k.clone())
            .collect();
        for (proj, pack) in keys {
            self.adoption_levels
                .lock()
                .map_err(|_| lock_err())?
                .insert((proj.clone(), pack.clone()), 2);
            self.store
                .set_adoption_level(&proj, &pack, 2, now_ms)
                .map_err(store_err)?;
            demoted += 1;
        }
        Ok(demoted)
    }

    /// Purges all learning signals tied to `run_id`.
    pub fn learning_purge_run(&self, run_id: &RunId) -> Result<usize, ProtocolError> {
        let store = &*self.store;
        store
            .purge_learning_by_run(run_id.as_str())
            .map_err(store_err)
    }

    /// Purges all learning signals attributed to `actor_id`.
    pub fn learning_purge_actor(&self, actor_id: &str) -> Result<usize, ProtocolError> {
        let store = &*self.store;
        store.purge_learning_by_actor(actor_id).map_err(store_err)
    }

    /// Resolves a workspace branch and worktree naming preview against live local branches
    /// plus any caller-supplied existing names.
    pub fn preview_workspace(
        &self,
        params: &WorkspacePreviewParams,
    ) -> Result<ResolvedWorkspaceNames, ProtocolError> {
        let mut existing_branches: BTreeSet<String> = self
            .workspace
            .local_branches()
            .unwrap_or_default()
            .into_iter()
            .collect();
        existing_branches.extend(params.existing_branches.iter().cloned());
        if let Ok(active) = self.store.active_branches() {
            existing_branches.extend(active.into_iter().map(|(b, _)| b));
        }
        let existing_worktrees: BTreeSet<String> =
            params.existing_worktrees.iter().cloned().collect();
        let mut ctx = params.context.clone();
        if ctx.project_slug.trim().is_empty() {
            let repo_name = self
                .project_root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("project");
            ctx.project_slug = yunta_domain::naming::build_project_slug(
                None,
                repo_name,
                &self.project_root.to_string_lossy(),
            );
        }
        let active_ws = self.load_config().run.workspace;
        let mut effective_cfg = params.config.clone();
        if effective_cfg.vars.is_empty() && !active_ws.vars.is_empty() {
            for (k, v) in &active_ws.vars {
                effective_cfg.vars.insert(
                    k.clone(),
                    yunta_domain::naming::WorkspaceVarSpec {
                        from: None,
                        map: BTreeMap::new(),
                        default: Some(v.clone()),
                        expr: None,
                    },
                );
            }
        }
        if effective_cfg.branch == yunta_domain::naming::BranchNamingConfig::default() {
            effective_cfg.branch.template = active_ws.branch_template;
            effective_cfg.branch.edit_template = Some(active_ws.edit_branch_template);
        }
        if effective_cfg.worktree == yunta_domain::naming::WorktreeNamingConfig::default() {
            effective_cfg.worktree.rel_path = active_ws.worktree_template;
        }
        resolve_workspace_names(
            &effective_cfg,
            &ctx,
            &existing_branches,
            &existing_worktrees,
        )
        .map_err(|e| {
            ProtocolError::new(ErrorCode::Invalid, Some("workspace_naming"), e.to_string())
        })
    }

    /// Binds a resolved branch name to `run_id` by recording `EventBody::BranchBound`.
    pub fn bind_run_branch(
        &self,
        run_id: &RunId,
        branch_name: impl Into<String>,
        remote: impl Into<String>,
    ) -> Result<RunView, ProtocolError> {
        self.append_next(
            run_id,
            Actor::engine(),
            EventBody::BranchBound {
                branch_name: branch_name.into(),
                remote: remote.into(),
            },
        )?;
        self.get_run(run_id)
    }

    /// Records a `EventBody::BranchRebound` event when a run's branch is renamed externally.
    pub fn rebind_run_branch(
        &self,
        run_id: &RunId,
        old_branch: impl Into<String>,
        new_branch: impl Into<String>,
    ) -> Result<RunView, ProtocolError> {
        self.append_next(
            run_id,
            Actor::engine(),
            EventBody::BranchRebound {
                old_branch: old_branch.into(),
                new_branch: new_branch.into(),
            },
        )?;
        self.get_run(run_id)
    }

    /// Syncs mounted Local/Git knowledge mirrors through `yunta-workspace`'s hermetic Git wrapper.
    pub fn sync_knowledge(
        &self,
        params: &KnowledgeSyncParams,
    ) -> Result<KnowledgeSyncResult, ProtocolError> {
        self.knowledge
            .sync_with_auth(self.workspace.git(), params.source_id.as_deref(), || {
                self.remote_git_auth()
            })
    }

    /// Resolves and compiles federated knowledge sources under RBAC and byte-budget rules.
    pub fn resolve_knowledge(
        &self,
        params: &KnowledgeResolveParams,
    ) -> Result<KnowledgeResolveResult, ProtocolError> {
        self.knowledge
            .resolve_with_auth(params, Some(self.workspace.git()), || {
                self.remote_git_auth()
            })
    }

    /// Searches mounted federated knowledge sources with RBAC enforcement.
    pub fn search_knowledge(
        &self,
        params: &KnowledgeSearchParams,
    ) -> Result<KnowledgeSearchResult, ProtocolError> {
        self.knowledge
            .search_with_auth(params, Some(self.workspace.git()), || {
                self.remote_git_auth()
            })
    }

    /// Reads an RBAC-authorized knowledge document slice with 1-based line ranges.
    pub fn get_knowledge(
        &self,
        params: &KnowledgeGetParams,
    ) -> Result<KnowledgeGetResult, ProtocolError> {
        self.knowledge
            .get_with_auth(params, Some(self.workspace.git()), || {
                self.remote_git_auth()
            })
    }

    /// Registers an immutable `(provider, external_account_id) -> oidc_subject` mapping.
    pub fn set_identity_mapping(
        &self,
        provider: &str,
        external_account_id: &str,
        oidc_subject: &str,
    ) -> Result<(), ProtocolError> {
        let store = &*self.store;
        store
            .set_identity_mapping(provider, external_account_id, oidc_subject)
            .map_err(store_err)
    }

    /// Resolves `(provider, external_account_id)` to its verified `oidc_subject`.
    pub fn resolve_identity_mapping(
        &self,
        provider: &str,
        external_account_id: &str,
    ) -> Result<Option<String>, ProtocolError> {
        let store = &*self.store;
        store
            .resolve_identity_mapping(provider, external_account_id)
            .map_err(store_err)
    }

    /// Returns `true` when `webhook_event_id` has already been recorded in `delegated_approvals`.
    pub fn has_delegated_approval(&self, webhook_event_id: &str) -> Result<bool, ProtocolError> {
        let store = &*self.store;
        store
            .has_delegated_approval(webhook_event_id)
            .map_err(store_err)
    }

    /// Records a delegated bridge webhook event ID once, returning `false` on replay.
    pub fn record_delegated_approval_once(
        &self,
        webhook_event_id: &str,
        at_ms: i64,
    ) -> Result<bool, ProtocolError> {
        let store = &*self.store;
        store
            .record_delegated_approval_once(webhook_event_id, at_ms)
            .map_err(store_err)
    }

    /// Reads current and effective adoption level for `(project_id, pack_ref)`.
    pub fn adoption_status(
        &self,
        params: &AdoptionStatusParams,
        policy: Option<&OrgPolicy>,
    ) -> Result<AdoptionStatusView, ProtocolError> {
        let project_id = params
            .project_id
            .clone()
            .unwrap_or_else(|| "default".to_string());
        let pack_ref = params
            .pack_ref
            .clone()
            .unwrap_or_else(|| "project/default".to_string());
        let config_level = self
            .load_config_arc()
            .run
            .adoption_level
            .unwrap_or(yunta_domain::ingestion::MAX_ADOPTION_LEVEL);
        self.adoption_status_with_config_level(project_id, pack_ref, config_level, policy)
    }

    fn adoption_status_with_config_level(
        &self,
        project_id: String,
        pack_ref: String,
        config_level: u8,
        policy: Option<&OrgPolicy>,
    ) -> Result<AdoptionStatusView, ProtocolError> {
        let cache_key = (project_id.clone(), pack_ref.clone());
        let current_u8 = {
            let mut cache = self.adoption_levels.lock().map_err(|_| lock_err())?;
            if let Some(&level) = cache.get(&cache_key) {
                level
            } else {
                let level = {
                    let store = &*self.store;
                    store
                        .get_adoption_level(&project_id, &pack_ref)
                        .map_err(store_err)?
                };
                if cache.len() >= MAX_ADOPTION_CACHE_ENTRIES && !cache.contains_key(&cache_key) {
                    cache.clear();
                }
                cache.insert(cache_key, level);
                level
            }
        };
        let policy_max_u8 = policy.map_or(yunta_domain::ingestion::MAX_ADOPTION_LEVEL, |p| {
            p.adoption_max_level
        });
        let effective = effective_adoption_level(config_level, policy_max_u8, current_u8);
        Ok(AdoptionStatusView {
            project_id,
            pack_ref,
            current_level: AdoptionLevel::from_u8(current_u8),
            policy_max_level: AdoptionLevel::from_u8(policy_max_u8),
            effective_level: effective,
        })
    }

    /// Promotes a project/pack adoption level (enforcing `policy.adoption_max_level`).
    pub fn adoption_promote(
        &self,
        params: &AdoptionPromoteParams,
        policy: Option<&OrgPolicy>,
    ) -> Result<AdoptionStatusView, ProtocolError> {
        let project_id = params
            .project_id
            .clone()
            .unwrap_or_else(|| "default".to_string());
        let policy_max_u8 = policy.map_or(3, |p| p.adoption_max_level);
        if params.target_level > policy_max_u8 {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("adoption_max_level"),
                format!(
                    "target adoption level {} exceeds organization policy ceiling {}",
                    params.target_level, policy_max_u8
                ),
            ));
        }
        if params.target_level >= 3 {
            let store = &*self.store;
            let has_deploy = store
                .has_active_deployment_telemetry(&project_id)
                .map_err(store_err)?;
            let streak = store
                .get_clean_pr_streak(&project_id, &params.pack_ref)
                .map_err(store_err)?;
            if !has_deploy {
                return Err(ProtocolError::refused(
                    "adoption_level3_requires_deployment_status",
                    "Adoption Level 3 requires active `deployment.status` telemetry for the project",
                ));
            }
            if streak < yunta_domain::cluster::LEVEL_3_MIN_CLEAN_PRS {
                return Err(ProtocolError::refused(
                    "adoption_level3_requires_30_clean_prs",
                    format!(
                        "Adoption Level 3 requires at least {} consecutive clean PRs (currently {})",
                        yunta_domain::cluster::LEVEL_3_MIN_CLEAN_PRS,
                        streak
                    ),
                ));
            }
        }
        let now_ms = (self.clock)().as_millis();
        {
            // Keep `adoption_levels -> store` lock order matching `adoption_status` so SQLite write
            // and in-memory cache update commit atomically without lost-update races.
            let mut cache = self.adoption_levels.lock().map_err(|_| lock_err())?;
            {
                let store = &*self.store;
                store
                    .set_adoption_level(&project_id, &params.pack_ref, params.target_level, now_ms)
                    .map_err(store_err)?;
            }
            let key = (project_id.clone(), params.pack_ref.clone());
            if cache.len() >= MAX_ADOPTION_CACHE_ENTRIES && !cache.contains_key(&key) {
                cache.clear();
            }
            cache.insert(key, params.target_level);
        }
        self.adoption_status(
            &AdoptionStatusParams {
                project_id: Some(project_id),
                pack_ref: Some(params.pack_ref.clone()),
            },
            policy,
        )
    }

    /// Ingests one normalized [`yunta_domain::ingestion::WorkItemEnvelope`], enforcing
    /// atomic `incidents` deduplication, `packs.require_signature`, `content_trust`
    /// (`gate_before_any_agent` or `untrusted-safe`), and frozen `effective_level`.
    pub async fn ingest_work_item(
        self: &Arc<Self>,
        params: &IngestionSubmitParams,
        policy: Option<&OrgPolicy>,
        actor: Actor,
    ) -> Result<IngestionSubmitResult, ProtocolError> {
        let (res, _) = self
            .ingest_work_item_with_config(params, policy, actor, None, None)
            .await?;
        Ok(res)
    }

    /// Same as [`Self::ingest_work_item`], reusing an already-loaded raw config snapshot
    /// and optionally folding an allowed protocol audit row into the same atomic database
    /// transaction when no post-commit `drive_run` execution is required.
    ///
    /// Returns `(result, audit_committed_in_tx)`.
    pub async fn ingest_work_item_with_config(
        self: &Arc<Self>,
        params: &IngestionSubmitParams,
        policy: Option<&OrgPolicy>,
        actor: Actor,
        preloaded_config: Option<PreloadedStartConfig>,
        audit_row: Option<(i64, String, String, String)>,
    ) -> Result<(IngestionSubmitResult, bool), ProtocolError> {
        self.ingest_work_item_with_config_scoped(
            params,
            policy,
            actor,
            preloaded_config,
            audit_row,
            true,
        )
        .await
    }

    /// Variant of [`Self::ingest_work_item_with_config`] that excludes host `WorkflowPlace::Person`
    /// workflows and person-installed packs when `allow_person` is `false` (remote servers).
    pub async fn ingest_work_item_with_config_scoped(
        self: &Arc<Self>,
        params: &IngestionSubmitParams,
        policy: Option<&OrgPolicy>,
        actor: Actor,
        preloaded_config: Option<PreloadedStartConfig>,
        audit_row: Option<(i64, String, String, String)>,
        allow_person: bool,
    ) -> Result<(IngestionSubmitResult, bool), ProtocolError> {
        self.ingest_work_item_with_resolved_route(
            params,
            policy,
            actor,
            preloaded_config,
            None,
            audit_row,
            allow_person,
        )
        .await
    }

    /// Variant of [`Self::ingest_work_item_with_config_scoped`] accepting a pre-resolved
    /// [`ResolvedIngestionRoute`] so cross-project dispatches evaluate routing rules once on the
    /// originating engine without dropping resolved inputs or re-routing on the target engine.
    #[allow(clippy::too_many_arguments)]
    pub async fn ingest_work_item_with_resolved_route(
        self: &Arc<Self>,
        params: &IngestionSubmitParams,
        policy: Option<&OrgPolicy>,
        actor: Actor,
        preloaded_config: Option<PreloadedStartConfig>,
        resolved_route: Option<ResolvedIngestionRoute>,
        audit_row: Option<(i64, String, String, String)>,
        allow_person: bool,
    ) -> Result<(IngestionSubmitResult, bool), ProtocolError> {
        let permit = Arc::clone(&self.ingest_permits)
            .acquire_owned()
            .await
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("runtime"), e.to_string()))?;
        let prep = {
            /// Maximum attempts to prepare ingestion when organization policy updates concurrently.
            const MAX_POLICY_PREPARE_ATTEMPTS: usize = 2;
            let mut attempt = 0usize;
            loop {
                attempt += 1;
                let engine = Arc::clone(self);
                let params_owned = params.clone();
                let policy_owned = policy.cloned();
                let actor_for_prep = actor.clone();
                let preloaded_arg = preloaded_config.clone();
                let route_arg = resolved_route.clone();
                let candidate = tokio::task::spawn_blocking(move || {
                    engine.prepare_work_item_blocking(
                        &params_owned,
                        policy_owned.as_ref(),
                        &actor_for_prep,
                        preloaded_arg,
                        route_arg,
                        allow_person,
                    )
                })
                .await
                .map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("runtime"), e.to_string())
                })??;
                let cur_gen = self
                    .policy_generation
                    .load(std::sync::atomic::Ordering::Acquire);
                if candidate.cacheable_policy && cur_gen != candidate.policy_gen {
                    if attempt < MAX_POLICY_PREPARE_ATTEMPTS {
                        continue;
                    }
                    return Err(ProtocolError::conflict(
                        "policy_changed",
                        serde_json::json!({
                            "expected_generation": candidate.policy_gen,
                            "current_generation": cur_gen,
                        }),
                        "organization policy changed concurrently during ingestion; retry submission",
                    ));
                }
                break candidate;
            }
        };
        drop(permit);

        let blob_pins = prep._blob_pins;
        let (prepared, audit_committed) = match (prep.needs_drive, audit_row) {
            (false, Some(row)) => (prep.prepared.with_audit_row(row), true),
            _ => (prep.prepared, false),
        };

        if let Some(req_txt) = prep.request_text.as_ref() {
            if let Ok(mut map) = self.requests.lock() {
                map.insert(prep.candidate_run_id.clone(), req_txt.clone());
            }
        }
        if prep.cacheable_policy
            && self
                .policy_generation
                .load(std::sync::atomic::Ordering::Acquire)
                == prep.policy_gen
        {
            if let Ok(mut map) = self.run_workflows.lock() {
                map.insert(
                    prep.candidate_run_id.clone(),
                    (prep.policy_gen, prep.checked.clone()),
                );
            }
        }
        if let Ok(mut map) = self.run_workflow_paths.lock() {
            map.insert(prep.candidate_run_id.clone(), prep.wf_path.clone());
        }

        let expected_commit_gen = prep.cacheable_policy.then_some(prep.policy_gen);
        let commit_res = self
            .commit_prepared_ingest_group(prepared, expected_commit_gen)
            .await;
        drop(blob_pins);
        let (dedup, _appended_follow_up) = match commit_res {
            Ok(pair) => pair,
            Err(err) => {
                if let Ok(mut map) = self.requests.lock() {
                    map.remove(&prep.candidate_run_id);
                }
                if let Ok(mut map) = self.run_workflows.lock() {
                    map.remove(&prep.candidate_run_id);
                }
                if let Ok(mut map) = self.run_workflow_paths.lock() {
                    map.remove(&prep.candidate_run_id);
                }
                return Err(err);
            }
        };
        if let IncidentCheck::Deduplicated {
            active_run_id,
            occurrence_count,
        } = dedup
        {
            if let Ok(mut map) = self.requests.lock() {
                map.remove(&prep.candidate_run_id);
            }
            if let Ok(mut map) = self.run_workflows.lock() {
                map.remove(&prep.candidate_run_id);
            }
            if let Ok(mut map) = self.run_workflow_paths.lock() {
                map.remove(&prep.candidate_run_id);
            }
            return Ok((
                IngestionSubmitResult {
                    accepted: false,
                    deduplicated: true,
                    occurrence_count,
                    run_id: active_run_id,
                    gated_untrusted: prep.gated_untrusted,
                    effective_level: prep.effective_level,
                },
                audit_committed,
            ));
        }

        self.emit_run_event(&prep.candidate_run_id);

        if prep.needs_drive {
            self.drive_run(&prep.candidate_run_id, actor).await?;
        }

        Ok((
            IngestionSubmitResult {
                accepted: true,
                deduplicated: false,
                occurrence_count: 1,
                run_id: Some(prep.candidate_run_id),
                gated_untrusted: prep.gated_untrusted,
                effective_level: prep.effective_level,
            },
            audit_committed,
        ))
    }

    async fn commit_prepared_ingest_group(
        &self,
        prepared: PreparedIngestItem,
        expected_policy_gen: Option<u64>,
    ) -> Result<(IncidentCheck, Vec<Event>), ProtocolError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let spawn_flusher = {
            let mut q = self.ingest_queue.lock().map_err(|_| lock_err())?;
            q.pending.push(PendingIngestItem {
                prepared,
                expected_policy_gen,
                done: tx,
            });
            if q.flushing {
                false
            } else {
                q.flushing = true;
                true
            }
        };
        if spawn_flusher {
            let store_arc = Arc::clone(&self.store);
            let queue_arc = Arc::clone(&self.ingest_queue);
            let policy_lock_arc = Arc::clone(&self.active_policy);
            let policy_gen_arc = Arc::clone(&self.policy_generation);
            let mut guard = IngestFlushingResetGuard {
                queue: Arc::clone(&queue_arc),
                armed: true,
            };
            tokio::task::spawn_blocking(move || loop {
                let batch = {
                    let Ok(mut q) = queue_arc.lock() else {
                        break;
                    };
                    if q.pending.is_empty() {
                        q.flushing = false;
                        guard.disarm();
                        break;
                    }
                    std::mem::take(&mut q.pending)
                };
                // Fence durable ingestion commit against concurrent `set_active_policy` updates so
                // a stale policy generation can never commit after policy tightens.
                let _policy_guard = match policy_lock_arc.lock() {
                    Ok(g) => g,
                    Err(_) => {
                        for pending in batch {
                            // best-effort: report lock error to waiting caller.
                            let _ = pending.done.send(Err(lock_err()));
                        }
                        continue;
                    }
                };
                let live_gen = policy_gen_arc.load(std::sync::atomic::Ordering::Acquire);
                let mut items = Vec::with_capacity(batch.len());
                let mut waiters = Vec::with_capacity(batch.len());
                for pending in batch {
                    if let Some(exp) = pending.expected_policy_gen {
                        if exp != live_gen {
                            // best-effort: report stale policy generation conflict to waiting caller.
                            let _ = pending.done.send(Err(ProtocolError::conflict(
                                "policy_changed",
                                serde_json::json!({
                                    "expected_generation": exp,
                                    "current_generation": live_gen,
                                }),
                                "organization policy changed concurrently before ingestion commit; retry submission",
                            )));
                            continue;
                        }
                    }
                    items.push(pending.prepared);
                    waiters.push(pending.done);
                }
                if items.is_empty() {
                    continue;
                }
                let batch_res = store_arc.ingest_incident_and_create_run_batch(items);
                match batch_res {
                    Ok(outcomes) => {
                        for (done, outcome) in waiters.into_iter().zip(outcomes) {
                            // best-effort: deliver durable commit outcome to waiting caller.
                            let _ = done.send(outcome.map_err(store_err));
                        }
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        for done in waiters {
                            // best-effort: deliver commit failure to waiting caller.
                            let _ = done.send(Err(ProtocolError::new(
                                ErrorCode::Internal,
                                Some("store"),
                                msg.clone(),
                            )));
                        }
                    }
                }
            });
        }
        rx.await.map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("store"),
                "ingestion group-commit task terminated unexpectedly",
            )
        })?
    }

    /// Resolves `(project_id, workflow, priority, input_map)` for `envelope` against
    /// configured `server.ingestion.routing` rules before falling back to envelope targets.
    pub fn resolve_envelope_with_routes(
        &self,
        env: &yunta_domain::ingestion::WorkItemEnvelope,
    ) -> (
        String,
        String,
        yunta_domain::ingestion::WorkItemPriority,
        BTreeMap<String, String>,
    ) {
        let cfg = self.load_config_arc();
        Self::resolve_envelope_with_config(&cfg, env)
    }

    /// Pure routing helper resolving `(project_id, workflow, priority, input_map)` from an
    /// already-loaded [`Config`] without redundant filesystem reads.
    #[must_use]
    pub fn resolve_envelope_with_config(
        cfg: &Config,
        env: &yunta_domain::ingestion::WorkItemEnvelope,
    ) -> (
        String,
        String,
        yunta_domain::ingestion::WorkItemPriority,
        BTreeMap<String, String>,
    ) {
        if let Some(rule) =
            yunta_domain::ingestion::resolve_ingestion_route(&cfg.run.ingestion_routes, env)
        {
            let project_id = if !rule.project_id.trim().is_empty() {
                rule.project_id.trim().to_string()
            } else if !env.target.project_id.trim().is_empty() {
                env.target.project_id.trim().to_string()
            } else {
                "default".to_string()
            };
            let workflow = if !rule.workflow.trim().is_empty() {
                rule.workflow.trim().to_string()
            } else {
                env.target.workflow.trim().to_string()
            };
            return (project_id, workflow, rule.priority, rule.input_map.clone());
        }
        let project_id = if env.target.project_id.trim().is_empty() {
            "default".to_string()
        } else {
            env.target.project_id.trim().to_string()
        };
        (
            project_id,
            env.target.workflow.trim().to_string(),
            env.target.priority,
            BTreeMap::new(),
        )
    }

    fn enforce_packs_require_signature(
        &self,
        policy: Option<&OrgPolicy>,
    ) -> Result<(), ProtocolError> {
        let Some(org) = policy.filter(|p| p.packs_require_signature) else {
            return Ok(());
        };
        let mut findings = self.packs.audit_with_policy(false, Some(org))?;
        if !self.is_remote_mode() {
            findings.extend(self.packs.audit_with_policy(true, Some(org))?);
        }
        if !findings.is_empty() {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("packs_require_signature"),
                findings.join("; "),
            ));
        }
        Ok(())
    }

    /// Enforces `packs.require_signature` and `packs.publishers.allow` on a resolved workflow
    /// and every transitively called sub-workflow (`NodeKind::Call`) across ALL pack scopes
    /// (`repo:`, `project:`, `person:`), failing closed on unknown scopes or missing historical
    /// pack digests during resume.
    #[allow(clippy::too_many_arguments)]
    fn enforce_workflow_pack_policy(
        &self,
        root_wf_path: Option<&Path>,
        root_wf: &Workflow,
        recorded_pack_origin: Option<&str>,
        recorded_pack_digest: Option<&Digest>,
        is_resume: bool,
        allow_person: bool,
        policy: Option<&OrgPolicy>,
        start_depth: u32,
        max_call_depth: u32,
    ) -> Result<(), ProtocolError> {
        self.enforce_workflow_pack_policy_with_recorded(
            root_wf_path,
            root_wf,
            recorded_pack_origin,
            recorded_pack_digest,
            is_resume,
            allow_person,
            policy,
            &BTreeMap::new(),
            &BTreeMap::new(),
            None,
            start_depth,
            max_call_depth,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn enforce_workflow_pack_policy_with_recorded(
        &self,
        root_wf_path: Option<&Path>,
        root_wf: &Workflow,
        recorded_pack_origin: Option<&str>,
        recorded_pack_digest: Option<&Digest>,
        is_resume: bool,
        allow_person: bool,
        policy: Option<&OrgPolicy>,
        recorded_calls_by_path: &BTreeMap<NodePath, (Workflow, Option<String>, Option<Digest>)>,
        recorded_calls: &BTreeMap<String, (Workflow, Option<String>, Option<Digest>)>,
        root_call_prefix: Option<&NodePath>,
        start_depth: u32,
        max_call_depth: u32,
        walk_children: bool,
    ) -> Result<(), ProtocolError> {
        let Some(org) = policy else {
            return Ok(());
        };
        if !org.packs_require_signature && org.packs_publishers_allow.is_empty() {
            return Ok(());
        }
        let check_origin = |origin: &str,
                            expected_digest: Option<&Digest>,
                            enforce_historical_digest: bool|
         -> Result<(), ProtocolError> {
            let Some((scope, pack_name)) = origin.split_once(':') else {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("packs_publisher_denied"),
                    format!("unrecognized pack origin `{origin}` cannot satisfy pack policy"),
                ));
            };
            if pack_name.is_empty()
                || pack_name.contains('/')
                || pack_name.contains('\\')
                || pack_name == "."
                || pack_name == ".."
            {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("packs_publisher_denied"),
                    format!("invalid pack name in origin `{origin}`"),
                ));
            }
            match scope {
                "repo" => {
                    if org.packs_require_signature {
                        return Err(ProtocolError::new(
                            ErrorCode::Forbidden,
                            Some("packs_require_signature"),
                            format!(
                                "workflow originates from unlocked repository pack `packs/{pack_name}` while `packs.require_signature` is enabled"
                            ),
                        ));
                    }
                    if !org.packs_publishers_allow.is_empty() {
                        let safe_pack_dir = crate::workflows::ensure_no_symlink_escape_under(
                            &self.project_root,
                            &["packs", pack_name],
                        )
                        .map_err(|err| {
                            ProtocolError::new(
                                ErrorCode::Forbidden,
                                Some("packs_publisher_denied"),
                                format!(
                                    "cannot safely inspect repository pack `packs/{pack_name}`: {}",
                                    err.fix
                                ),
                            )
                        })?;
                        if enforce_historical_digest {
                            let Some(rec_digest) = expected_digest else {
                                return Err(ProtocolError::new(
                                    ErrorCode::Forbidden,
                                    Some("packs_publisher_denied"),
                                    format!(
                                        "historical run from repository pack `packs/{pack_name}` lacks recorded pack digest for policy verification"
                                    ),
                                ));
                            };
                            let actual_digest =
                                self.packs.hash_pack_dir(&safe_pack_dir).map_err(|err| {
                                    ProtocolError::new(
                                        ErrorCode::Forbidden,
                                        Some("packs_publisher_denied"),
                                        format!(
                                            "cannot hash repository pack `packs/{pack_name}` to verify historical provenance: {}",
                                            err.fix
                                        ),
                                    )
                                })?;
                            if &actual_digest != rec_digest {
                                return Err(ProtocolError::new(
                                    ErrorCode::Forbidden,
                                    Some("packs_publisher_denied"),
                                    format!(
                                        "repository pack `packs/{pack_name}` contents changed since run start (expected `{}`, found `{}`)",
                                        rec_digest.as_str(),
                                        actual_digest.as_str()
                                    ),
                                ));
                            }
                        }
                        let safe_manifest = crate::workflows::ensure_no_symlink_escape_under(
                            &self.project_root,
                            &["packs", pack_name, "pack.yaml"],
                        )
                        .map_err(|err| {
                            ProtocolError::new(
                                ErrorCode::Forbidden,
                                Some("packs_publisher_denied"),
                                format!(
                                    "cannot safely read pack.yaml for repository pack `packs/{pack_name}`: {}",
                                    err.fix
                                ),
                            )
                        })?;
                        let raw = std::fs::read_to_string(&safe_manifest).map_err(|e| {
                            ProtocolError::new(
                                ErrorCode::Forbidden,
                                Some("packs_publisher_denied"),
                                format!(
                                    "cannot verify publisher for repository pack `packs/{pack_name}`: {e}"
                                ),
                            )
                        })?;
                        yunta_domain::yaml::parse_yaml(&raw).map_err(|e| {
                            ProtocolError::new(
                                ErrorCode::Forbidden,
                                Some("packs_publisher_denied"),
                                format!(
                                    "invalid YAML in repository pack `packs/{pack_name}/pack.yaml`: {e}"
                                ),
                            )
                        })?;
                        let manifest: yunta_domain::document::PackManifest =
                            serde_saphyr::from_str(&raw).map_err(|e| {
                                ProtocolError::new(
                                    ErrorCode::Forbidden,
                                    Some("packs_publisher_denied"),
                                    format!(
                                        "invalid pack.yaml in repository pack `packs/{pack_name}`: {e}"
                                    ),
                                )
                            })?;
                        if manifest.name != pack_name || manifest.pack_ref().is_err() {
                            return Err(ProtocolError::new(
                                ErrorCode::Forbidden,
                                Some("packs_publisher_denied"),
                                format!(
                                    "repository pack `packs/{pack_name}` manifest name or pack reference is invalid"
                                ),
                            ));
                        }
                        if !org
                            .packs_publishers_allow
                            .iter()
                            .any(|allowed| allowed == &manifest.publisher)
                        {
                            return Err(ProtocolError::new(
                                ErrorCode::Forbidden,
                                Some("packs_publisher_denied"),
                                format!(
                                    "repository pack `packs/{pack_name}` publisher `{}` is not permitted by `packs.publishers.allow`",
                                    manifest.publisher
                                ),
                            ));
                        }
                    }
                    Ok(())
                }
                "project" | "person" => {
                    let global = scope == "person";
                    if enforce_historical_digest && expected_digest.is_none() {
                        let rule = if org.packs_require_signature {
                            "packs_require_signature"
                        } else {
                            "packs_publisher_denied"
                        };
                        return Err(ProtocolError::new(
                            ErrorCode::Forbidden,
                            Some(rule),
                            format!(
                                "historical run from {scope} pack `{pack_name}` lacks recorded pack digest for policy verification"
                            ),
                        ));
                    }
                    self.packs
                        .verify_installed_pack_policy(global, pack_name, expected_digest, org)
                }
                _ => Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("packs_publisher_denied"),
                    format!("unknown pack scope `{scope}` in `{origin}` rejected fail-closed"),
                )),
            }
        };

        if let Some(origin) = recorded_pack_origin {
            check_origin(origin, recorded_pack_digest, is_resume)?;
        }
        let check_path = |path: &Path| -> Result<(), ProtocolError> {
            let (origin, _) = self.classify_workflow_pack_origin(path);
            if let Some(ref orig) = origin {
                check_origin(orig, None, false)?;
            }
            Ok(())
        };
        if let Some(path) = root_wf_path {
            // Avoid double-checking when `is_resume` already verified the recorded origin's
            // historical digest (the on-disk pack might have been replaced or removed since).
            if !is_resume || recorded_pack_origin.is_none() {
                check_path(path)?;
            }
        }

        if !walk_children {
            return Ok(());
        }
        let has_recorded_path_state = |path: &NodePath| -> bool {
            recorded_calls_by_path
                .keys()
                .any(|p| p == path || p.strip_prefix(path).is_some())
        };
        let mut wf_queue: std::collections::VecDeque<(
            Option<NodePath>,
            Workflow,
            Vec<String>,
            u32,
        )> = std::collections::VecDeque::from([(
            root_call_prefix.cloned(),
            root_wf.clone(),
            Vec::new(),
            start_depth,
        )]);
        let mut visited: BTreeSet<(Option<NodePath>, String, u32)> = BTreeSet::new();
        while let Some((cur_prefix, cur_wf, stack, cur_depth)) = wf_queue.pop_front() {
            for (nid, node) in &cur_wf.nodes {
                if let NodeKind::Call(c) = &node.kind {
                    let target = c.workflow.as_str().to_string();
                    if stack.contains(&target) {
                        continue;
                    }
                    let next_depth = cur_depth.saturating_add(1);
                    if next_depth > max_call_depth {
                        return Err(ProtocolError::invalid(
                            "call_depth_exceeded",
                            format!(
                                "workflow `call` depth {next_depth} exceeds `limits.call_depth` ({max_call_depth})"
                            ),
                        ));
                    }
                    let child_path = match &cur_prefix {
                        Some(p) => p.join(nid),
                        None => NodePath::from_node(nid),
                    };
                    let state_key = if has_recorded_path_state(&child_path) {
                        (Some(child_path.clone()), target.clone(), next_depth)
                    } else {
                        (None, target.clone(), next_depth)
                    };
                    if visited.insert(state_key) {
                        let verify_recorded =
                            |rec_wf: &Workflow,
                             rec_origin: &Option<String>,
                             rec_digest: &Option<Digest>|
                             -> Result<Workflow, ProtocolError> {
                                if let Some(orig) = rec_origin.as_deref() {
                                    check_origin(orig, rec_digest.as_ref(), is_resume)?;
                                } else if target.contains('/') {
                                    let rule = if org.packs_require_signature {
                                        "packs_require_signature"
                                    } else {
                                        "packs_publisher_denied"
                                    };
                                    return Err(ProtocolError::new(
                                    ErrorCode::Forbidden,
                                    Some(rule),
                                    format!(
                                        "cannot verify pack provenance for historical called pack workflow `{target}` on continuation"
                                    ),
                                ));
                                }
                                Ok(rec_wf.clone())
                            };
                        let sub_wf = if let Some((rec_wf, rec_origin, rec_digest)) =
                            recorded_calls_by_path.get(&child_path)
                        {
                            verify_recorded(rec_wf, rec_origin, rec_digest)?
                        } else if let Ok((_, disk_wf, sub_path)) = self
                            .workflows
                            .get_with_path_scoped(&target, None, allow_person)
                        {
                            check_path(&sub_path)?;
                            disk_wf
                        } else if let Some((rec_wf, rec_origin, rec_digest)) =
                            recorded_calls.get(&target)
                        {
                            verify_recorded(rec_wf, rec_origin, rec_digest)?
                        } else {
                            let (_, sub_wf, sub_path) = self
                                .workflows
                                .get_with_path_scoped(&target, None, allow_person)
                                .map_err(|err| {
                                    ProtocolError::refused(
                                        "policy_unresolved_call",
                                        format!(
                                            "cannot evaluate pack policy for called workflow `{target}`: {}",
                                            err.fix
                                        ),
                                    )
                                })?;
                            check_path(&sub_path)?;
                            sub_wf
                        };
                        let mut next_stack = stack.clone();
                        next_stack.push(target);
                        wf_queue.push_back((Some(child_path), sub_wf, next_stack, next_depth));
                    }
                }
            }
        }
        Ok(())
    }

    fn prepare_work_item_blocking(
        &self,
        params: &IngestionSubmitParams,
        policy: Option<&OrgPolicy>,
        actor: &Actor,
        preloaded_config: Option<PreloadedStartConfig>,
        resolved_route: Option<ResolvedIngestionRoute>,
        allow_person: bool,
    ) -> Result<PreparedIngestion, ProtocolError> {
        let env = &params.envelope;
        // Snapshot the engine's authoritative `(active_policy, policy_generation)` atomically.
        // Only allow caching into `run_workflows` when using that authoritative live snapshot
        // (never when a caller supplied a different out-of-band policy object).
        let (live_policy, policy_gen) = self.active_policy_snapshot();
        let (effective_policy, cacheable_policy) = match (live_policy, policy) {
            (Some(live), _) => (Some(live), true),
            (None, None) => (None, true),
            (None, Some(caller_pol)) => (Some(caller_pol.clone()), false),
        };
        let (raw_cfg_arc, cfg_rev, project_raw_bytes) = match preloaded_config {
            Some(pre) => (pre.config, pre.revision, pre.project_raw_bytes),
            None => {
                let report = self.validate_config_for_start(allow_person, !allow_person)?;
                (report.effective, report.revision, report.project_raw_bytes)
            }
        };
        let (project_id, wf_name_resolved, input_bindings) = match resolved_route {
            Some(r) => (r.project_id, r.workflow, r.inputs),
            None => {
                let (pid, wf, _prio, imap) = Self::resolve_envelope_with_config(&raw_cfg_arc, env);
                let norm = pid.trim();
                if !norm.is_empty()
                    && norm != "default"
                    && self.store.get_project(norm).map_err(store_err)?.is_none()
                {
                    return Err(ProtocolError::not_found("project", norm));
                }
                (
                    pid,
                    wf,
                    yunta_domain::ingestion::IngestionInputBindings::Expressions(imap),
                )
            }
        };
        let wf_name_raw = wf_name_resolved.trim();
        if wf_name_raw.is_empty() {
            return Err(ProtocolError::invalid(
                "missing_workflow",
                "WorkItemEnvelope.target.workflow must not be empty",
            ));
        }

        // Enforce pack signature policy across both project and global packs when enabled.
        self.enforce_packs_require_signature(effective_policy.as_ref())?;

        // Compute frozen effective adoption level for this project/workflow.
        let pack_key = if wf_name_raw.contains('/') {
            wf_name_raw.to_string()
        } else {
            format!("project/{wf_name_raw}")
        };
        let config_level = raw_cfg_arc
            .run
            .adoption_level
            .unwrap_or(yunta_domain::ingestion::MAX_ADOPTION_LEVEL);
        let adoption = self.adoption_status_with_config_level(
            project_id.clone(),
            pack_key,
            config_level,
            effective_policy.as_ref(),
        )?;

        // Resolve workflow source and validate untrusted-input & organization policy rules
        // before allocating an incident slot. Read `active_policy` once so config clamping,
        // policy validation, ask-floor enforcement, and cache eligibility observe one snapshot.
        let (src_view, mut wf, wf_path) =
            self.workflows
                .get_with_path_scoped(wf_name_raw, None, allow_person)?;
        let raw_inputs = env.to_workflow_inputs(&input_bindings);
        let req_text_in = raw_inputs.get("request").cloned();
        let inputs =
            validate_and_resolve_workflow_inputs(&wf, &raw_inputs, req_text_in.as_deref())?;
        let mut cfg = (*raw_cfg_arc).clone();
        if let Some(org) = effective_policy.as_ref() {
            apply_policy_to_config(&mut cfg, org);
        }
        let reachable =
            validate_start_gateways(&wf, &cfg, &self.workflows, allow_person, &BTreeMap::new())
                .map_err(|refusal| gateway_issue_to_protocol_error(refusal.issue))?;
        let mut target = self.run_target(
            &cfg,
            &project_id,
            env.target.workspace.as_deref(),
            env.target.work_item.as_deref(),
            &reachable,
            Some(adoption.effective_level),
        );
        if let Some(org) = effective_policy.as_ref() {
            self.enforce_workflow_pack_policy(
                Some(&wf_path),
                &wf,
                None,
                None,
                false,
                allow_person,
                Some(org),
                0,
                cfg.run.limits.call_depth,
            )?;
            validate_policy_for_run(
                &wf,
                &cfg,
                &self.workflows,
                allow_person,
                self.external_sandbox,
                org,
            )?;
            let mut no_gates = BTreeMap::new();
            enforce_ask_floor(&mut wf, &mut no_gates, org);
        }
        let max_artifact_bytes = cfg.run.limits.artifact_size.0;
        if max_artifact_bytes > 0 {
            for art in &env.payload.artifacts {
                if let Some(size) = self.blobs.size(&art.blob_digest) {
                    if size > max_artifact_bytes {
                        return Err(ProtocolError::refused(
                            "artifact_size_exceeded",
                            format!(
                                "work item artifact `{}` (`{}`) size ({size} bytes) exceeds `limits.artifact_size` ({max_artifact_bytes} bytes)",
                                art.kind, art.blob_digest
                            ),
                        ));
                    }
                }
            }
        }
        {
            let mut no_gates = BTreeMap::new();
            let adoption_ctx = self.workflows.build_check_context_for_workflow(
                &wf,
                Some(wf_name_raw),
                Some(&wf_path),
                CheckProfile::Standard,
                allow_person,
                cfg.run.limits.call_depth,
            );
            enforce_adoption_level_on_workflow(
                &mut wf,
                &mut no_gates,
                &cfg.run,
                adoption.effective_level,
                &adoption_ctx,
            )?;
        }
        let mut gated_untrusted = false;
        if env.content_trust == ContentTrust::ExternalUntrusted {
            let mode = effective_policy
                .as_ref()
                .map_or(UntrustedMode::GateBeforeAnyAgent, |p| p.untrusted_mode);
            match mode {
                UntrustedMode::GateBeforeAnyAgent => {
                    gated_untrusted = true;
                }
                UntrustedMode::UntrustedSafeWorkflow => {
                    if let Some(org) = effective_policy.as_ref() {
                        if !org.untrusted_allowed_workflows.is_empty()
                            && !org
                                .untrusted_allowed_workflows
                                .iter()
                                .any(|w| w == wf_name_raw)
                        {
                            return Err(ProtocolError::new(
                                ErrorCode::Forbidden,
                                Some("untrusted_workflow_denied"),
                                format!(
                                    "workflow `{wf_name_raw}` is not listed in `untrusted_allowed_workflows`"
                                ),
                            ));
                        }
                    }
                    let check = self.workflows.check_source_with_context_scoped(
                        &src_view.source,
                        &cfg,
                        Some(&wf_path),
                        CheckProfile::UntrustedSafe,
                        allow_person,
                    );
                    if !check.ok {
                        let msg = check
                            .diagnostics
                            .iter()
                            .map(|d| format!("[{}] {}", d.rule, d.message))
                            .collect::<Vec<_>>()
                            .join("; ");
                        return Err(ProtocolError::new(
                            ErrorCode::Forbidden,
                            Some("untrusted_safe"),
                            msg,
                        ));
                    }
                }
            }
        }

        // Validate workflow, resolve base SHA, and persist workflow blob before claiming an
        // incident slot so invalid workflows cannot leave phantom incident records.
        let cache_key = if effective_policy.is_none() {
            cfg_rev.map(|rev| {
                (
                    wf_path.clone(),
                    src_view.revision.clone(),
                    rev,
                    Some(adoption.effective_level.as_u8()),
                )
            })
        } else {
            None
        };
        let cacheable = cache_key.is_some() && !workflow_has_external_check_refs(&wf);
        let (cached_checked, cache_epoch) = match self.checked_wf_cache.lock() {
            Ok(guard) => {
                let hit = cache_key
                    .as_ref()
                    .and_then(|key| guard.entries.get(key).cloned());
                (hit, Some(guard.epoch))
            }
            Err(_) => (None, None),
        };
        let wf_blob_limit = DEFAULT_MAX_OBJECT_BYTES.max(effective_object_size_limit(&cfg.run));
        let (checked, wf_digest) = match cached_checked {
            Some((checked, wf_digest)) => {
                if !self.blobs.exists(&wf_digest) {
                    let persisted = self
                        .blobs
                        .put(src_view.source.as_bytes(), wf_blob_limit)
                        .map_err(store_err)?;
                    (checked, persisted)
                } else {
                    (checked, wf_digest)
                }
            }
            None => {
                let check_ctx = self.workflows.build_check_context_for_workflow(
                    &wf,
                    Some(wf_name_raw),
                    Some(&wf_path),
                    CheckProfile::Standard,
                    allow_person,
                    cfg.run.limits.call_depth,
                );
                let mut checked = check_workflow(wf, &cfg, &check_ctx).map_err(|diags| {
                    let msg = diags
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("; ");
                    ProtocolError::invalid("workflow_check", msg)
                })?;
                checked.ignore_given_gates = effective_policy
                    .as_ref()
                    .is_some_and(|p| p.no_self_approval);
                let wf_digest = self
                    .blobs
                    .put(src_view.source.as_bytes(), wf_blob_limit)
                    .map_err(store_err)?;
                if cacheable {
                    if let (Some(key), Some(expected_epoch), Ok(mut cache)) =
                        (cache_key, cache_epoch, self.checked_wf_cache.lock())
                    {
                        if cache.epoch == expected_epoch {
                            cache.entries.retain(|(_, _, r, _), _| *r == key.2);
                            if !cache.entries.contains_key(&key)
                                && cache.entries.len() >= MAX_CHECKED_WF_CACHE_ENTRIES
                            {
                                cache.entries.clear();
                            }
                            cache
                                .entries
                                .insert(key, (checked.clone(), wf_digest.clone()));
                        }
                    }
                }
                (checked, wf_digest)
            }
        };
        let base_sha = self
            .resolve_effective_base_sha(None, &cfg)
            .map_err(ws_err)?;
        let wf_typed = WorkflowName::parse(wf_name_raw)
            .map_err(|e| ProtocolError::invalid("workflow_name", e.to_string()))?;
        let request_text = inputs.get("request").cloned();

        let project_config_digest = self
            .blobs
            .put(&project_raw_bytes, wf_blob_limit)
            .map_err(store_err)?;
        let blob_pins = vec![
            self.pin_in_flight_blob(wf_digest.clone()),
            self.pin_in_flight_blob(project_config_digest.clone()),
        ];

        // Build `RunCreated` and any deterministic pure-event initial step so incident dedup,
        // run creation, `run_starters`, and initial gate opening commit in one SQLite transaction.
        let candidate_run_id = self.next_run_id();
        if target.workspace.is_some() && target.work_item.is_none() {
            let key = format!("ingest:{candidate_run_id}");
            target.work_item = Some(Digest::of_bytes(key.as_bytes()).hex().to_string());
        }
        let now = (self.clock)();
        let now_ms = now.as_millis();
        let cooldown = params.cooldown_ms.unwrap_or(DEFAULT_INCIDENT_COOLDOWN_MS);
        let (workflow_pack, workflow_pack_digest) = self.classify_workflow_pack_origin(&wf_path);
        let created = Event {
            run: candidate_run_id.clone(),
            seq: Seq::FIRST,
            at: now,
            actor: actor.clone(),
            body: EventBody::RunCreated {
                project: target.repository_id.clone(),
                target: Some(Box::new(target)),
                workflow: wf_typed,
                workflow_digest: wf_digest.clone(),
                config: Box::new(cfg.run.redacted_for_wire()),
                base_sha,
                inputs,
                given_gates: BTreeMap::new(),
                work_item_fingerprint: Some(env.fingerprint.clone()),
                effective_level: Some(adoption.effective_level.as_u8()),
                spend_project: Some(project_id.clone()),
                ask_always: false,
                runner_overrides: BTreeMap::new(),
                merge_repair_item_id: None,
                workflow_pack,
                workflow_pack_digest,
                project_config_blob: Some(project_config_digest),
                remote_caller: !allow_person,
            },
        };
        let initial_state = fold(RunState::default(), &created);
        let (follow_up, needs_drive) = if gated_untrusted {
            let dec_id = self.next_decision_id();
            let node = NodePath::parse(yunta_domain::ingestion::UNTRUSTED_ENTRY_NODE_PATH)
                .unwrap_or_else(|_| NodePath::example());
            let menu = vec![
                DecisionOption {
                    id: OptionId::parse("approve-run").unwrap_or_else(|_| OptionId::example()),
                    label: "Approve untrusted work item and run".to_string(),
                    offered: true,
                    withheld_reason: None,
                    to: None,
                },
                DecisionOption {
                    id: OptionId::parse("close").unwrap_or_else(|_| OptionId::example()),
                    label: "Close without running".to_string(),
                    offered: true,
                    withheld_reason: None,
                    to: None,
                },
            ];
            (
                vec![(
                    Actor::engine(),
                    EventBody::DecisionOpened {
                        decision: dec_id,
                        decision_kind: DecisionKind::Gate,
                        node,
                        menu,
                        commit: None,
                        expires_at: None,
                        parked_session: None,
                        discarded_auto: None,
                        allowed_approvers: Some(Vec::new()),
                    },
                )],
                false,
            )
        } else {
            let steps = next(&initial_state, &checked);
            if steps.len() == 1 {
                match steps.into_iter().next() {
                    Some(Step::OpenGate {
                        node,
                        visit,
                        menu,
                        auto_answer,
                        discarded_auto,
                        ..
                    }) if !initial_state.has_changes() => {
                        let expires_at = compute_gate_expires_at(&checked, &node, now);
                        let gate_approvers = gate_approvers_for_node(&checked.workflow, &node);
                        let (batch, waited) = crate::exec_loop::judge::build_open_gate_events(
                            self.next_decision_id(),
                            actor,
                            node,
                            visit,
                            initial_state.head_commit.clone(),
                            None,
                            menu,
                            expires_at,
                            auto_answer,
                            discarded_auto,
                            Some(gate_approvers),
                        );
                        (batch, !waited)
                    }
                    _ => (Vec::new(), true),
                }
            } else {
                (Vec::new(), true)
            }
        };

        let prepared = PreparedIngestItem::prepare(
            env.fingerprint.clone(),
            now_ms,
            cooldown,
            created,
            &follow_up,
            project_id,
        )
        .map_err(store_err)?;

        Ok(PreparedIngestion {
            candidate_run_id,
            prepared,
            needs_drive,
            gated_untrusted,
            effective_level: adoption.effective_level,
            request_text,
            checked,
            policy_gen,
            cacheable_policy,
            wf_path,
            _blob_pins: blob_pins,
        })
    }

    /// Previews one layer over the layers it inherits from. A broken parent leaves
    /// the editable draft available without claiming an effective value.
    pub fn preview_config(
        &self,
        scope: ConfigScope,
        source: &str,
        edits: &[yunta_domain::settings::ConfigEdit],
        allow_person: bool,
    ) -> Result<yunta_domain::settings::ConfigForm, String> {
        let include_person =
            allow_person && !self.is_remote_mode() && scope == ConfigScope::Project;
        let parents = read_trusted_host_layers(
            &self.data_dir,
            include_person.then_some(self.person_root.as_path()),
        );
        let policy = self.active_policy();
        yunta_domain::settings::layered_form(source, scope, edits, parents.ok(), |resolved| {
            if let Some(policy) = &policy {
                apply_policy_to_config(resolved, policy);
                let ceiling = policy.adoption_max_level;
                resolved.run.adoption_level =
                    Some(resolved.run.adoption_level.unwrap_or(ceiling).min(ceiling));
            }
        })
    }

    /// Returns the loaded project config clamped by any active organization policy ceilings.
    pub fn load_config(&self) -> Config {
        (*self.load_config_arc()).clone()
    }

    /// Returns the layered config clamped by any active organization policy ceilings, excluding
    /// host `person` configuration when `allow_person` is `false`.
    pub fn load_config_scoped(&self, allow_person: bool) -> Config {
        (*self.config_with_policy(self.load_config_report_scoped(allow_person).effective)).clone()
    }

    /// Loads ONLY trusted non-project layers (machine, organization, and optionally person when
    /// `allow_person && !self.is_remote_mode()`), clamped by any active organization policy.
    pub fn load_trusted_config_scoped(&self, allow_person: bool) -> Config {
        let include_person = allow_person && !self.is_remote_mode();
        let resolved = Arc::new(load_trusted_layers(
            Path::new("/etc/yunta/config.yaml"),
            &self.data_dir,
            include_person.then_some(self.person_root.as_path()),
        ));
        (*self.config_with_policy(resolved)).clone()
    }

    /// Returns a shared [`Arc<Config>`] clamped by any active organization policy ceilings,
    /// avoiding redundant deep clones on the hot path when no policy override is active.
    pub fn load_config_arc(&self) -> Arc<Config> {
        self.config_with_policy(self.load_config_report().effective)
    }

    fn config_with_policy(&self, cfg_arc: Arc<Config>) -> Arc<Config> {
        if let Some(pol) = self.active_policy() {
            let mut clamped = (*cfg_arc).clone();
            apply_policy_to_config(&mut clamped, &pol);
            Arc::new(clamped)
        } else {
            cfg_arc
        }
    }

    /// Resolves and verifies the authoritative commit SHA (`^{commit}`) for `target_branch`
    /// (fetching from the configured forge remote when one exists, or reading the local branch
    /// ref in remote-less repositories). Never falls back to local `HEAD` or PR heads.
    fn resolve_target_branch_commit(&self, target_branch: &str) -> Result<String, String> {
        if !self.project_root.join(".git").exists() {
            return Err("project root is not a Git repository".to_string());
        }
        yunta_workspace::git::validate_branch_name(target_branch)
            .map_err(|e| format!("invalid target branch `{target_branch}`: {e}"))?;
        let git = self.workspace.git();
        let cfg = self.load_config();
        let remote = &cfg.run.forge.remote;
        if git
            .run(&self.project_root, &["remote", "get-url", "--", remote])
            .is_ok()
        {
            let remote_auth = self.remote_git_auth();
            let tracking_ref = format!("refs/remotes/{remote}/{target_branch}");
            let fetch_refspec = format!("+refs/heads/{target_branch}:{tracking_ref}");
            git.fetch_with_auth(&self.project_root, remote, &fetch_refspec, &remote_auth)
                .map_err(|e| {
                    format!("failed fetching target branch `{target_branch}` from `{remote}`: {e}")
                })?;
            git.rev_parse(&self.project_root, &format!("{tracking_ref}^{{commit}}"))
                .map_err(|e| {
                    format!("failed resolving fetched target branch `{target_branch}` commit: {e}")
                })
        } else {
            let ref_spec = format!("refs/heads/{target_branch}^{{commit}}");
            git.rev_parse(&self.project_root, &ref_spec).map_err(|e| {
                format!("failed resolving local target branch `{target_branch}` commit: {e}")
            })
        }
    }

    /// Loads configuration layers (`machine`, `organization`, optional `person`) merged with the
    /// project `.yunta/config.yaml` read directly from verified commit `target_commit`.
    fn load_config_report_for_target_commit(
        &self,
        allow_person: bool,
        target_commit: &str,
    ) -> LoadedConfigReport {
        let include_person = allow_person && !self.is_remote_mode();
        let machine_path = PathBuf::from("/etc/yunta/config.yaml");
        let org_path = resolve_org_config_path(&self.data_dir);
        let person_path = self.person_root.join("config.yaml");
        let project_path = PathBuf::from(format!("{target_commit}:.yunta/config.yaml"));

        let machine = read_config_layer_raw(&machine_path);
        let organization = read_config_layer_raw(&org_path);
        let person = if include_person {
            read_config_layer_raw(&person_path)
        } else {
            ConfigLayerRawRead::Absent
        };
        let git = self.workspace.git();
        let project = match git.run(&self.project_root, &["ls-tree", "--", target_commit, ".yunta"])
        {
            Ok(out) if out.stdout.trim_start().starts_with("120000 ") => {
                ConfigLayerRawRead::IoError(
                    "`.yunta` at target branch commit must not be a symlink".to_string(),
                )
            }
            Err(e) => ConfigLayerRawRead::IoError(format!(
                "failed inspecting `.yunta` at target branch commit `{target_commit}`: {e}"
            )),
            Ok(_) => match git.run(
                &self.project_root,
                &["ls-tree", "--", target_commit, ".yunta/config.yaml"],
            ) {
                Ok(out) => {
                    let trimmed = out.stdout.trim();
                    if trimmed.is_empty() {
                        ConfigLayerRawRead::Absent
                    } else if trimmed.starts_with("100644 ") || trimmed.starts_with("100755 ") {
                        match git.show_file_at_rev(
                            &self.project_root,
                            target_commit,
                            ".yunta/config.yaml",
                        ) {
                            Ok(raw) => ConfigLayerRawRead::Bytes(raw.into_bytes()),
                            Err(e) => ConfigLayerRawRead::IoError(e.to_string()),
                        }
                    } else {
                        ConfigLayerRawRead::IoError(
                            "`.yunta/config.yaml` at target branch commit must be a regular file"
                                .to_string(),
                        )
                    }
                }
                Err(e) => ConfigLayerRawRead::IoError(format!(
                    "failed inspecting `.yunta/config.yaml` at target branch commit `{target_commit}`: {e}"
                )),
            },
        };

        let (machine_state, machine_cfg) =
            parse_config_layer_raw(&machine, machine_path, ConfigScope::Machine);
        let (organization_state, org_cfg) =
            parse_config_layer_raw(&organization, org_path, ConfigScope::Organization);
        let (person_state, person_cfg) =
            parse_config_layer_raw(&person, person_path, ConfigScope::Person);
        let (project_state, project_cfg) =
            parse_config_layer_raw(&project, project_path, ConfigScope::Project);

        let mut layers = Vec::new();
        for parsed in [machine_cfg, org_cfg, person_cfg, project_cfg]
            .into_iter()
            .flatten()
        {
            layers.push(parsed);
        }
        let effective = if layers.is_empty() {
            Config::default()
        } else {
            resolve_layers(&layers)
        };
        let project_raw_bytes = raw_bytes_for_project_read(&project);
        LoadedConfigReport {
            machine: machine_state,
            organization: organization_state,
            person: person_state,
            project: project_state,
            effective: Arc::new(effective),
            revision: None,
            project_raw_bytes,
        }
    }

    /// Loads all configuration layers (`machine`, `organization`, `person`, `project`) with explicit
    /// per-layer parse diagnostics alongside the merged effective [`Config`].
    pub fn load_config_report(&self) -> LoadedConfigReport {
        self.load_config_report_scoped(!self.is_remote_mode())
    }

    /// Loads all configuration layers, skipping host `person` config when `allow_person` is `false`.
    pub fn load_config_report_scoped(&self, allow_person: bool) -> LoadedConfigReport {
        let include_person = allow_person && !self.is_remote_mode();
        let machine_path = PathBuf::from("/etc/yunta/config.yaml");
        let org_path = resolve_org_config_path(&self.data_dir);
        let person_path = self.person_root.join("config.yaml");
        let project_path = self.project_root.join(".yunta/config.yaml");

        let machine = read_config_layer_raw(&machine_path);
        let organization = read_config_layer_raw(&org_path);
        let person = if include_person {
            read_config_layer_raw(&person_path)
        } else {
            ConfigLayerRawRead::Absent
        };
        let project = if crate::workflows::is_unsafe_implicit_init_root(
            &self.project_root,
            &self.person_root,
            &self.host_paths.home,
        ) {
            ConfigLayerRawRead::Absent
        } else {
            read_project_config_layer_raw(&self.project_root)
        };
        let registered_rag_sources: BTreeSet<yunta_domain::id::SourceId> = self
            .rag
            .sources()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|s| yunta_domain::id::SourceId::parse(&s.source_id).ok())
            .collect();

        let candidate_cached = if let Ok(guard) = self.config_cache.lock() {
            let slot_opt = if include_person {
                guard.1.as_ref()
            } else {
                guard.0.as_ref()
            };
            slot_opt
                .filter(|cached| {
                    cached.machine == machine
                        && cached.organization == organization
                        && cached.person == person
                        && cached.project == project
                        && cached.rag_sig == registered_rag_sources
                })
                .map(|cached| {
                    (
                        cached.config.run.skills_paths.clone(),
                        cached.skills_dir_sig.clone(),
                        LoadedConfigReport {
                            machine: cached.machine_state.clone(),
                            organization: cached.organization_state.clone(),
                            person: cached.person_state.clone(),
                            project: cached.project_state.clone(),
                            effective: Arc::clone(&cached.config),
                            revision: Some(cached.revision),
                            project_raw_bytes: Arc::clone(&cached.project_raw_bytes),
                        },
                    )
                })
        } else {
            None
        };
        if let Some((skills_paths, cached_skills_dir_sig, report)) = candidate_cached {
            let live_skills_dir_sig = crate::exec_loop::prompt::skills_roots_mtime_sig(
                &self.project_root,
                &self.person_root,
                &self.host_paths,
                self.is_remote_mode(),
                include_person,
                &skills_paths,
            );
            if live_skills_dir_sig == cached_skills_dir_sig {
                return report;
            }
        }

        // Parse and resolve outside `config_cache.lock()` so YAML parsing never holds or poisons the mutex.
        let (machine_state, machine_cfg) =
            parse_config_layer_raw(&machine, machine_path, ConfigScope::Machine);
        let (organization_state, org_cfg) =
            parse_config_layer_raw(&organization, org_path, ConfigScope::Organization);
        let (person_state, person_cfg) =
            parse_config_layer_raw(&person, person_path, ConfigScope::Person);
        let (project_state, project_cfg) =
            parse_config_layer_raw(&project, project_path, ConfigScope::Project);

        for state in [
            &machine_state,
            &organization_state,
            &person_state,
            &project_state,
        ] {
            if let ConfigLayerLoadState::Invalid {
                path,
                rule,
                message,
                ..
            } = state
            {
                tracing::warn!(
                    path = %path.display(),
                    rule = %rule,
                    "configuration layer parse error: {message}"
                );
            }
        }

        let mut layers = Vec::new();
        for parsed in [machine_cfg, org_cfg, person_cfg, project_cfg]
            .into_iter()
            .flatten()
        {
            layers.push(parsed);
        }
        let mut effective = if layers.is_empty() {
            Config::default()
        } else {
            resolve_layers(&layers)
        };
        let skills_dir_sig = crate::exec_loop::prompt::skills_roots_mtime_sig(
            &self.project_root,
            &self.person_root,
            &self.host_paths,
            self.is_remote_mode(),
            include_person,
            &effective.run.skills_paths,
        );
        let discovered_skills = crate::exec_loop::prompt::discover_available_skill_names(
            &self.project_root,
            &self.person_root,
            &self.host_paths,
            self.is_remote_mode(),
            include_person,
            &effective.run.skills_paths,
        );
        effective
            .run
            .available_skills
            .extend(discovered_skills.iter().cloned());
        effective
            .run
            .knowledge_rag_sources
            .extend(registered_rag_sources.iter().cloned());
        let resolved = Arc::new(effective);

        let rev = if let Ok(mut guard) = self.config_cache.lock() {
            let slot_opt = if include_person {
                guard.1.as_ref()
            } else {
                guard.0.as_ref()
            };
            if let Some(cached) = slot_opt {
                if cached.machine == machine
                    && cached.organization == organization
                    && cached.person == person
                    && cached.project == project
                    && cached.skills_dir_sig == skills_dir_sig
                    && cached.rag_sig == registered_rag_sources
                {
                    return LoadedConfigReport {
                        machine: cached.machine_state.clone(),
                        organization: cached.organization_state.clone(),
                        person: cached.person_state.clone(),
                        project: cached.project_state.clone(),
                        effective: Arc::clone(&cached.config),
                        revision: Some(cached.revision),
                        project_raw_bytes: Arc::clone(&cached.project_raw_bytes),
                    };
                }
            }
            let max_rev = guard
                .0
                .as_ref()
                .map_or(0, |c| c.revision)
                .max(guard.1.as_ref().map_or(0, |c| c.revision));
            let next_rev = max_rev.saturating_add(1);
            let project_raw_bytes_cached = raw_bytes_for_project_read(&project);
            let entry = Some(CachedConfig {
                revision: next_rev,
                machine,
                organization,
                person,
                project,
                machine_state: machine_state.clone(),
                organization_state: organization_state.clone(),
                person_state: person_state.clone(),
                project_state: project_state.clone(),
                skills_dir_sig,
                rag_sig: registered_rag_sources,
                config: Arc::clone(&resolved),
                project_raw_bytes: Arc::clone(&project_raw_bytes_cached),
            });
            if include_person {
                guard.1 = entry;
            } else {
                guard.0 = entry;
            }
            (Some(next_rev), project_raw_bytes_cached)
        } else {
            (None, raw_bytes_for_project_read(&project))
        };

        LoadedConfigReport {
            machine: machine_state,
            organization: organization_state,
            person: person_state,
            project: project_state,
            effective: resolved,
            revision: rev.0,
            project_raw_bytes: rev.1,
        }
    }

    /// Validates configuration health before starting a run, refusing fail-closed on any
    /// invalid layer (`config_invalid`) or uninitialized repository (`project_not_initialized`).
    pub fn validate_config_for_start(
        &self,
        allow_person: bool,
        is_remote: bool,
    ) -> Result<LoadedConfigReport, ProtocolError> {
        let report = self.load_config_report_scoped(allow_person);
        if let Some((scope, state)) = report.invalid_layers().into_iter().next() {
            if let Some(sanitized) = sanitize_config_layer_error(scope, state, is_remote) {
                let loc = match (sanitized.line, sanitized.column) {
                    (Some(l), Some(c)) => format!(" at {l}:{c}"),
                    (Some(l), None) => format!(" at line {l}"),
                    _ => String::new(),
                };
                return Err(ProtocolError::refused(
                    "config_invalid",
                    format!(
                        "{} config `{}`{loc} is invalid ({}): {}",
                        sanitized.scope, sanitized.path, sanitized.rule, sanitized.message
                    ),
                ));
            }
        }
        if !report.is_project_initialized() {
            return Err(ProtocolError::refused(
                "project_not_initialized",
                "repository has no `.yunta/config.yaml` and no configured runners; run `yunta init` first",
            ));
        }
        if let Some(violation) = report
            .effective
            .host
            .gateway_violations
            .iter()
            .find(|v| v.project_scoped)
        {
            return Err(ProtocolError::refused(
                &violation.rule,
                violation.message.clone(),
            ));
        }
        Ok(report)
    }

    /// Loads the unclamped layered config as a cached [`Arc<Config>`] alongside its revision counter.
    pub fn load_raw_config_with_rev_arc(&self) -> (Arc<Config>, Option<u64>) {
        let report = self.load_config_report();
        (report.effective, report.revision)
    }

    /// Records a concrete resolved model and optional available model list observed passively
    /// from a live confined provider session.
    pub(crate) fn record_observed_provider_models(
        &self,
        config: &HostConfig,
        provider: &yunta_domain::id::ProviderId,
        resolved_model: Option<&str>,
        is_auto: bool,
        available_models: &[String],
    ) {
        self.model_discovery_cache.record_observed(
            provider_key(config, provider),
            resolved_model,
            is_auto,
            available_models,
        );
    }

    /// Discovers provider model catalogs without exposing `yunta-providers` outside `yunta-engine`.
    ///
    /// When `allow_live_probe` is `false` (for example remote non-`Admin` callers), returns
    /// strictly cached or passively observed results and never spawns any subprocess.
    /// When `is_remote` is `true`, raw host-path or sandbox error notes are redacted.
    pub async fn discover_provider_models(
        &self,
        allow_live_probe: bool,
        is_remote: bool,
    ) -> Vec<ProviderModelCatalogView> {
        let host = match self.resolve_host_config(HostProjectLayer::Live, !is_remote) {
            Ok(host) => host,
            Err(err) => return host_config_unresolved_catalogs(&err.into(), is_remote),
        };
        let cfg = Config {
            run: self
                .load_config_report_scoped(!is_remote)
                .effective
                .run
                .clone(),
            host,
        };
        // Discovery asks on nobody's behalf: a remote caller never gets `loads: person`.
        let loads = if is_remote {
            yunta_domain::config::LoadsPolicy::Run
        } else {
            cfg.run.default_loads
        };
        let path_var = self.host_paths.path_var.clone();
        let upstream_proxy_fp =
            cfg.host
                .upstream_proxy
                .as_deref()
                .map_or_else(String::new, |raw| {
                    use sha2::{Digest as _, Sha256};
                    const_hex::encode(Sha256::digest(raw.as_bytes()))
                });

        let ca_bundle = crate::trust::load_ca_bundle(
            &cfg.host,
            &self.host_paths,
            &self.data_dir,
            &[&self.project_root],
        )
        .map_err(|err| crate::refusal::launch_refusal(err, is_remote));
        let ca_fp = ca_bundle.as_ref().map_or_else(
            |_| "invalid".to_string(),
            |bundle| {
                use sha2::{Digest as _, Sha256};
                let mut h = Sha256::new();
                for root in bundle.extra_roots() {
                    h.update(root);
                    h.update([0]);
                }
                const_hex::encode(h.finalize())
            },
        );

        let active_policy = self.active_policy();
        let policy_gen = self
            .policy_generation
            .load(std::sync::atomic::Ordering::Acquire);
        let builtin_gateway = self.builtin_gateway();

        let mut out = Vec::new();
        for binding in provider_bindings(&cfg.host) {
            let provider_id = binding.id;
            let passive = || {
                passive_catalog(
                    binding.cli,
                    self.model_discovery_cache.observed_for(provider_id),
                )
            };
            let codex = yunta_providers::discovery::codex_probe_profile_for_config(
                provider_id,
                binding.cli,
                binding.profile(),
            );
            // Never run a profile override as a live discovery probe.
            let discovered = if let Some(codex) = codex.filter(|_| {
                binding
                    .profile()
                    .is_none_or(|p| p.launch_command().is_empty())
            }) {
                let gw_cache_key = crate::exec_loop::gateway::static_gateway_cache_key(
                    binding.profile(),
                    builtin_gateway.as_ref(),
                );
                let cache_key = format!(
                    "{provider_id}\0{}\0{}\0{policy_gen}\0{gw_cache_key}\0{upstream_proxy_fp}\0{ca_fp}",
                    u8::from(is_remote),
                    u8::from(loads == yunta_domain::config::LoadsPolicy::Person),
                );
                let fp = binary_fingerprint(Path::new(codex.binary), &path_var);
                if let Some(cached) = self.model_discovery_cache.get_live(&cache_key, fp.as_ref()) {
                    cached
                } else if !allow_live_probe {
                    self.model_discovery_cache
                        .get_cached_any(&cache_key)
                        .unwrap_or_else(|| {
                            let mut catalog = passive();
                            if catalog.source == DiscoverySource::Unavailable {
                                catalog.note = Some(
                                    "live Codex discovery is cached on demand by local or admin callers"
                                        .to_string(),
                                );
                            }
                            catalog
                        })
                } else {
                    // Serialize concurrent live Codex probes so cold-cache bursts share one spawn.
                    let _probe_guard = self.codex_discovery_lock.lock().await;
                    let fresh_fp = binary_fingerprint(Path::new(codex.binary), &path_var);
                    if let Some(cached) = self
                        .model_discovery_cache
                        .get_live(&cache_key, fresh_fp.as_ref())
                    {
                        cached
                    } else if fresh_fp.is_none() {
                        let unavailable = yunta_providers::discovery::DiscoveredProviderModels {
                            source: DiscoverySource::Unavailable,
                            default_model: None,
                            models: Vec::new(),
                            note: Some("codex CLI binary not found on PATH".to_string()),
                        };
                        self.model_discovery_cache.insert_live(
                            &cache_key,
                            None,
                            unavailable.clone(),
                        );
                        unavailable
                    } else {
                        let res = self
                            .discover_codex_models(&CodexDiscovery {
                                provider: provider_id,
                                config: &cfg,
                                loads,
                                is_remote,
                                ca_bundle: &ca_bundle,
                                policy: active_policy.as_ref(),
                                builtin_gateway: builtin_gateway.as_ref(),
                            })
                            .await
                            .unwrap_or_else(passive);
                        self.model_discovery_cache
                            .insert_live(&cache_key, fresh_fp, res.clone());
                        res
                    }
                }
            } else {
                passive()
            };
            let note = if is_remote {
                sanitize_remote_discovery_note(discovered.note)
            } else {
                discovered.note
            };
            out.push(ProviderModelCatalogView {
                provider: provider_id.to_string(),
                source: match discovered.source {
                    DiscoverySource::Live => ModelDiscoverySource::Live,
                    DiscoverySource::Observed => ModelDiscoverySource::Observed,
                    DiscoverySource::RollingAliases => ModelDiscoverySource::RollingAliases,
                    DiscoverySource::Unavailable => ModelDiscoverySource::Unavailable,
                },
                supports_auto: binding.cli.is_none_or(|cli| cli.profile().supports_auto),
                default_model: discovered.default_model,
                models: discovered.models,
                note,
            });
        }
        out
    }

    /// One live model discovery of a Codex provider: the launch a session of it would get,
    /// derived read-only, asked for its models in a scratch conversation under `<data_dir>/b/`.
    /// What stops the launch becomes the catalog's note. `None`: the credential is the built-in
    /// gateway's run token, which only a session is minted, so nothing launches and the caller
    /// reports what sessions observed.
    async fn discover_codex_models(
        &self,
        request: &CodexDiscovery<'_>,
    ) -> Option<yunta_providers::discovery::DiscoveredProviderModels> {
        use yunta_providers::launch::{derive_launch, LaunchSite, ProviderRequest, StateAccess};

        static DISCOVERY_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let is_remote = request.is_remote;
        let unavailable = |note: String| yunta_providers::discovery::DiscoveredProviderModels {
            source: DiscoverySource::Unavailable,
            default_model: None,
            models: Vec::new(),
            note: Some(note),
        };
        let Some(backend) = yunta_domain::launch::SandboxBackend::on_host(self.external_sandbox)
        else {
            return Some(unavailable(sandbox_unavailable().fix));
        };
        let ca_bundle = match request.ca_bundle {
            Ok(bundle) => bundle.clone(),
            Err(err) => return Some(unavailable(err.fix.clone())),
        };
        let Ok(provider) = yunta_domain::id::ProviderId::parse(request.provider) else {
            return Some(unavailable(
                crate::refusal::launch_refusal(
                    yunta_domain::launch::ProviderIssue::UnknownProvider {
                        provider: request.provider.to_string(),
                    },
                    is_remote,
                )
                .fix,
            ));
        };
        let denied_loopback_ports = self.all_denied_loopback_ports();
        let provider_request = ProviderRequest {
            provider: &provider,
            config: request.config,
            loads: request.loads,
            state_access: StateAccess::ReadOnly,
            host_paths: &self.host_paths,
            data_dir: &self.data_dir,
            backend,
            remote: is_remote,
            policy: request.policy,
            denied_loopback_ports: &denied_loopback_ports,
            builtin_gateway: request.builtin_gateway,
            ca_bundle: ca_bundle.clone(),
        };
        let resolved = match crate::exec_loop::gateway::resolve_reading_gateway_source(
            &provider_request,
        )
        .await
        {
            Ok(resolved) => resolved,
            Err(issues) => {
                return Some(unavailable(
                    crate::refusal::provider_refusal(issues, is_remote).fix,
                ))
            }
        };
        if resolved.credential == yunta_domain::launch::CredentialSource::RunToken {
            return None;
        }
        let secrets = match crate::exec_loop::confinement::resolve_provider_secrets(
            request.config,
            &self.host_paths,
            &resolved.secrets,
        ) {
            Ok(secrets) => secrets,
            Err(issue) => {
                return Some(unavailable(
                    crate::refusal::launch_refusal(issue, is_remote).fix,
                ))
            }
        };
        self.remember_redaction_secrets(secrets.values().cloned());

        // Short per-discovery directory under `<data_dir>/b/` keeps Unix socket paths well under
        // 96 B. It is the session directory and the conversation's, so the built home lands in
        // it and goes with it.
        let scratch_root = self.data_dir.join("b");
        let scratch = match tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&scratch_root)?;
            tempfile::Builder::new()
                .prefix("d")
                .tempdir_in(&scratch_root)
        })
        .await
        {
            Ok(Ok(scratch)) => scratch,
            Ok(Err(err)) => {
                return Some(unavailable(format!(
                    "cannot create the codex discovery scratch directory: {err}"
                )))
            }
            Err(err) => {
                return Some(unavailable(format!(
                    "codex discovery scratch directory task failed: {err}"
                )))
            }
        };
        let dir = scratch.path();
        let tree = dir.join("t");
        let knowledge = dir.join("k");
        for sub in [&tree, &knowledge] {
            if let Err(err) = tokio::fs::create_dir_all(sub).await {
                return Some(unavailable(format!(
                    "cannot create the codex discovery scratch directory: {err}"
                )));
            }
        }

        let mut network = match crate::exec_loop::confinement::bind_provider_network(
            dir,
            &resolved.network(),
            Some(&yunta_domain::workflow::NetworkSpec::None),
            request.config,
            &[],
            self.external_sandbox,
            request.policy,
        )
        .await
        {
            Ok(network) => network,
            Err(crate::refusal::LaunchFailure::Refused(issue)) => {
                return Some(unavailable(
                    crate::refusal::launch_refusal(issue, is_remote).fix,
                ))
            }
            Err(crate::refusal::LaunchFailure::Engine(err)) => return Some(unavailable(err.fix)),
        };
        let seq = DISCOVERY_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let process_mark = ProcessMark::new(&self.data_dir, &format!("codex-disc-{seq}"));
        let proxy = network.proxy.as_ref().map(|p| p.endpoint().clone());
        let built = crate::exec_loop::confinement::build_session_box(
            &crate::exec_loop::confinement::SessionBoxInput {
                tree: &tree,
                project_root: &self.project_root,
                data_dir: &self.data_dir,
                session_dir: dir,
                knowledge_ro_dir: &knowledge,
                process_mark: &process_mark,
                step_id: Some("model-discovery"),
                writable_tree: false,
                approved_judge_paths: &BTreeSet::new(),
                spec_protected_files: &[],
                config: request.config,
                provider_env: &resolved.env,
                secrets: &secrets,
                proxy: proxy.as_ref(),
                mcp_socket: None,
                external_sandbox: self.external_sandbox,
                helper_binary: crate::exec_loop::confinement::resolve_helper_binary(),
                host_paths: &self.host_paths,
            },
        )
        .map_err(|err| format!("cannot build the codex discovery box: {err}"));
        let built = match built {
            Ok(mut session_box) => ca_bundle
                .stage(dir, &mut session_box)
                .await
                .map(|()| session_box)
                .map_err(|issue| crate::refusal::launch_refusal(issue, is_remote).fix),
            Err(err) => Err(err),
        };
        let launch = built.and_then(|mut session_box| {
            session_box.pinned_loopback = std::mem::take(&mut network.pinned_loopback);
            derive_launch(
                &resolved,
                LaunchSite {
                    confinement: session_box,
                    conversation_dir: dir,
                    run_token: None,
                },
            )
            .map_err(|issue| crate::refusal::launch_refusal(issue, is_remote).fix)
        });
        let discovered = match launch {
            Ok(launch) => {
                let mut redaction_values = self.collect_redaction_secrets();
                redaction_values.extend(secrets.into_values());
                redaction_values.extend(
                    network
                        .proxy
                        .iter()
                        .flat_map(yunta_sandbox::proxy::EgressProxy::redaction_values),
                );
                let redactor = SecretRedactor::with_patterns(
                    redaction_values,
                    request
                        .policy
                        .map_or(&[][..], |p| p.redaction_patterns.as_slice()),
                );
                yunta_providers::discovery::list_codex_models(&launch, &process_mark, &redactor)
                    .await
            }
            Err(note) => unavailable(note),
        };
        network.close().await;
        drop(scratch);
        Some(discovered)
    }

    /// Use the caller's scoped configuration so remote status omits personal runners.
    pub fn provider_statuses_for(&self, config: &Config) -> Vec<ProviderStatusView> {
        self.provider_statuses_for_caller(config, self.is_remote_mode())
    }

    /// Strictly static, non-blocking provider status view safe for `Role::Viewer` callers. What
    /// stops each provider, its hosts and its gateway are the launch value's for a session under
    /// the run's default `loads:`; no gateway URL source runs.
    pub fn provider_statuses_for_caller(
        &self,
        config: &Config,
        is_remote: bool,
    ) -> Vec<ProviderStatusView> {
        let check = crate::launch_check::LaunchCheck::new(self, config, is_remote);
        let loads = config.run.default_loads;
        let mut providers: Vec<_> = provider_bindings(&config.host)
            .map(|binding| {
                let decl = ProviderDeclaration::resolve(binding.id, binding.profile());
                let provider = yunta_domain::id::ProviderId::parse(binding.id).ok();
                let issues = provider
                    .as_ref()
                    .map(|id| check.issues(id, loads))
                    .unwrap_or_default();
                let network = provider.as_ref().map(|id| check.network(id, loads));
                let hosts = match &network {
                    Some(Ok(network)) => network.hosts.clone(),
                    _ => decl.hosts.clone(),
                };
                let gateway = provider_gateway_status(
                    binding.profile().and_then(|p| p.gateway.as_ref()),
                    network.as_ref(),
                    &issues,
                    || {
                        let network = check.resolved_network(provider.as_ref()?, loads)?;
                        Some(network.gateway?.url().origin.clone())
                    },
                    is_remote,
                );
                let program = &decl.binary;
                // Status is viewer-accessible. Keep paths, arguments and environment private.
                ProviderStatusView {
                    id: binding.id.to_string(),
                    available: !issues.iter().any(|issue| {
                        matches!(
                            issue,
                            LaunchIssue::Provider {
                                issue: ProviderIssue::BinaryNotFound { .. }
                            }
                        )
                    }),
                    binary: program
                        .rsplit(['/', '\\'])
                        .next()
                        .unwrap_or_default()
                        .to_string(),
                    hosts: hosts
                        .into_iter()
                        .map(|host| {
                            if host
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || ".-_*:[]".contains(c))
                            {
                                host
                            } else {
                                "invalid host hidden".to_string()
                            }
                        })
                        .collect(),
                    loopback_ipc: decl.loopback_ipc,
                    runner_models: BTreeMap::new(),
                    gateway,
                    issues: issues
                        .iter()
                        .map(|issue| {
                            yunta_protocol::views::LaunchIssueView::for_reader(issue, is_remote)
                        })
                        .collect(),
                }
            })
            .collect();
        for (name, runner) in &config.run.runners {
            let cli = provider_key(&config.host, &runner.provider);
            if let Some(status) = providers.iter_mut().find(|p| p.id == cli) {
                status
                    .runner_models
                    .insert(name.to_string(), runner.model_selection(config));
            }
        }
        providers
    }

    /// Validates `req` without mutating state or starting any session.
    pub fn preflight(&self, req: &RunRequest) -> Result<PreflightReport, ProtocolError> {
        self.preflight_with_mode(req, PreflightMode::Launch)
    }

    /// Validates `req` in an explicit [`PreflightMode`] without mutating state or starting any session.
    pub fn preflight_with_mode(
        &self,
        req: &RunRequest,
        mode: PreflightMode,
    ) -> Result<PreflightReport, ProtocolError> {
        self.preflight_for_caller_with_mode(req, mode, true, false)
    }

    /// Validates `req` without mutating state or starting any session, excluding host
    /// `WorkflowPlace::Person` workflows and person packs when `allow_person` is `false`.
    pub fn preflight_scoped(
        &self,
        req: &RunRequest,
        allow_person: bool,
    ) -> Result<PreflightReport, ProtocolError> {
        self.preflight_for_caller_with_mode(req, PreflightMode::Launch, allow_person, !allow_person)
    }

    /// Validates `req` in [`PreflightMode::Launch`] with explicit remote-redaction context.
    pub fn preflight_for_caller(
        &self,
        req: &RunRequest,
        allow_person: bool,
        is_remote: bool,
    ) -> Result<PreflightReport, ProtocolError> {
        self.preflight_for_caller_with_mode(req, PreflightMode::Launch, allow_person, is_remote)
    }

    /// Validates `req` in `mode` with explicit remote-redaction context: one [`PreflightIssue`]
    /// per blocker and the declared [`WorkflowInputView`]s.
    pub fn preflight_for_caller_with_mode(
        &self,
        req: &RunRequest,
        mode: PreflightMode,
        allow_person: bool,
        is_remote: bool,
    ) -> Result<PreflightReport, ProtocolError> {
        self.preflight_report(req, mode, allow_person, is_remote, None)
            .map(|(report, _)| report)
    }

    /// [`Self::preflight_for_caller_with_mode`] for a start in the spend project `project_key`,
    /// then the gateway step: each declared loopback gateway a session of the run would dial is
    /// dialed, and a gateway URL a host source prints is read and checked, as a launch reads and
    /// checks it. What it finds is an issue of the start, and blocks the choices it would stop
    /// too. Skipped while the configuration itself does not load, which the report says already.
    pub async fn preflight_dialing_gateways(
        &self,
        req: &RunRequest,
        mode: PreflightMode,
        allow_person: bool,
        is_remote: bool,
        project_key: Option<&str>,
    ) -> Result<CheckedPreflight, ProtocolError> {
        let (mut report, launches) =
            self.preflight_report(req, mode, allow_person, is_remote, project_key)?;
        let Some(launches) = launches else {
            return Ok(CheckedPreflight {
                report,
                config: None,
            });
        };
        let check = crate::launch_check::LaunchCheck::new(self, &launches.config, is_remote);
        let mut stopped = Vec::new();
        for (provider, loads) in &launches.launches {
            let found = check.unreachable_gateway(provider, *loads).await;
            stopped.extend(found.transpose().map(|found| (provider, found)));
        }
        let issues_of =
            |id: &ProviderId, found: &Result<LoopbackGateway, Vec<ProviderIssue>>| match found {
                Ok(gateway) => vec![gateway_unavailable_issue(id, &gateway.origin, is_remote)],
                Err(issues) => (issues.iter().cloned().map(LaunchIssue::from))
                    .map(|issue| launch_preflight_issue(id, &issue, is_remote))
                    .collect(),
            };
        for (provider, found) in &stopped {
            for issue in issues_of(provider, found) {
                if !report.issues.contains(&issue) {
                    report.issues.push(issue);
                }
            }
        }
        if !stopped.is_empty() {
            let cfg = &launches.config;
            // One local gateway can serve several providers, so a choice is stopped by the
            // addresses it dials. One whose URL is not read here is stopped with its profile.
            let silent: BTreeSet<_> = (stopped.iter())
                .filter_map(|(_, found)| found.as_ref().ok())
                .flat_map(|gateway| &gateway.targets)
                .collect();
            let is_silent =
                |own: &LoopbackGateway| own.targets.iter().all(|at| silent.contains(at));
            let stop = |id: &ProviderId, loads: LoadsPolicy| {
                let own = check.loopback_gateway(id, loads).filter(is_silent);
                let found = own.map(Ok).or_else(|| {
                    let mut stopped = stopped.iter();
                    let same = stopped.find(|(provider, _)| same_profile(cfg, id, provider));
                    same.map(|(_, found)| found.clone())
                })?;
                let issue = issues_of(id, &found).into_iter().next()?;
                Some(LaunchIssueView {
                    code: issue.kind.rule().to_owned(),
                    message: issue.message,
                    fix: issue.fix,
                })
            };
            crate::execution::block_choices(&mut report.execution, cfg, stop);
        }
        Ok(CheckedPreflight {
            report,
            config: Some(launches.layered),
        })
    }

    /// The preflight report for a start in the spend project `project_key` (`None` for the
    /// default one) and the sessions it checked, under the configuration it checked them with:
    /// `None` while a configuration layer does not load or the project is not initialized,
    /// which the report says.
    fn preflight_report(
        &self,
        req: &RunRequest,
        mode: PreflightMode,
        allow_person: bool,
        is_remote: bool,
        project_key: Option<&str>,
    ) -> Result<(PreflightReport, Option<PreflightLaunches>), ProtocolError> {
        let mut warnings = Vec::new();
        let mut issues = Vec::new();
        let mut declared_inputs = Vec::new();
        let mut reported: Vec<LaunchIssue> = Vec::new();

        let cfg_report = self.load_config_report_scoped(allow_person);
        let project_initialized = cfg_report.is_project_initialized();
        let config_loads = project_initialized && cfg_report.invalid_layers().is_empty();
        if let ConfigLayerLoadState::Loaded { starter_pins, .. } = &cfg_report.project {
            if !starter_pins.is_empty() {
                warnings.push(starter_pin_warning(&starter_pins.join(", ")));
            }
        }

        for (scope, state) in cfg_report.invalid_layers() {
            if let Some(sanitized) = sanitize_config_layer_error(scope, state, is_remote) {
                let msg = format!(
                    "{} config `{}` is invalid: {}",
                    sanitized.scope, sanitized.path, sanitized.message
                );
                let fix = sanitized.fix.unwrap_or_else(|| {
                    if sanitized.scope == "server" {
                        "contact a server administrator to repair the server configuration"
                            .to_string()
                    } else {
                        format!(
                            "fix `{}` (`{}`) or run `yunta check --config`",
                            sanitized.path, sanitized.rule
                        )
                    }
                });
                let remediation = (!is_remote || sanitized.scope == "project").then(|| {
                    RemediationAction::EditConfig {
                        scope: sanitized.scope.clone(),
                    }
                });
                issues.push(PreflightIssue {
                    kind: PreflightIssueKind::ConfigInvalid {
                        scope: sanitized.scope,
                        path: sanitized.path,
                        line: sanitized.line,
                        column: sanitized.column,
                    },
                    message: msg,
                    fix,
                    remediation,
                });
            }
        }

        if !project_initialized {
            let msg = "repository is not initialized (missing `.yunta/config.yaml` and no configured runners)".to_string();
            let fix = "run `yunta init` to configure runners and commands for this repository"
                .to_string();
            issues.push(PreflightIssue {
                kind: PreflightIssueKind::ProjectNotInitialized,
                message: msg,
                fix,
                remediation: Some(RemediationAction::InitProject),
            });
        }

        let active_policy = self.active_policy();
        let cfg = if let Some(pol) = active_policy.as_ref() {
            let mut clamped = (*cfg_report.effective).clone();
            apply_policy_to_config(&mut clamped, pol);
            clamped
        } else {
            (*cfg_report.effective).clone()
        };

        let mut target = None;
        if let Err(reserved) = refuse_reserved_names(req) {
            issues.push(PreflightIssue {
                kind: PreflightIssueKind::OverrideInvalid {
                    rule: reserved.rule.unwrap_or_default(),
                },
                message: reserved.fix,
                fix: "leave that input or idempotency key out of the request".to_string(),
                remediation: None,
            });
        }

        // A project file that rebinds a trusted gateway refuses every start, one whose run
        // starts no session included, in the words each launch is refused with.
        for violation in cfg
            .host
            .gateway_violations
            .iter()
            .filter(|v| v.project_scoped)
        {
            let issue = LaunchIssue::from(ProviderIssue::ProjectBypassesGateway {
                provider: violation.provider.to_string(),
            });
            if !reported.contains(&issue) {
                issues.push(launch_preflight_issue(
                    &violation.provider,
                    &issue,
                    is_remote,
                ));
                reported.push(issue);
            }
        }

        let mut outline = RunOutline::default();
        let mut execution = yunta_protocol::views::ExecutionPlan::default();
        let mut launches: Vec<(
            yunta_domain::id::ProviderId,
            yunta_domain::config::LoadsPolicy,
        )> = Vec::new();
        // A run records its workflow by a workflow name, which a name the store finds may not
        // be: `Ship` finds `ship.yaml` on a file system that ignores case.
        let lookup = WorkflowName::parse(&req.workflow).map(|_| {
            self.workflows
                .get_with_path_scoped(&req.workflow, None, allow_person)
        });
        match lookup {
            Err(not_a_name) => {
                issues.push(PreflightIssue {
                    kind: PreflightIssueKind::WorkflowNotFound {
                        workflow: req.workflow.clone(),
                    },
                    message: format!("`{}` is not a workflow name: {not_a_name}", req.workflow),
                    fix: "name the workflow in lowercase kebab-case, as `ship` or `publisher/ship`, as its file is named"
                        .to_string(),
                    remediation: Some(RemediationAction::InspectWorkflow {
                        workflow: req.workflow.clone(),
                    }),
                });
            }
            Ok(Ok((_src_view, mut wf, wf_path))) => {
                declared_inputs = WorkflowInputView::declared(&wf);
                let own_runners = crate::execution::step_runners(&wf, &cfg);
                // Asked at every gate, a run has nothing to settle early. A person who turns that
                // off reads in the outline what they could settle then.
                let asked_when_needed = req.ask_always.then(|| {
                    let request = RunRequest {
                        ask_always: false,
                        ..req.clone()
                    };
                    (request, wf.clone())
                });

                let mut preflight_gates = req.gates.clone();
                let overrides_apply =
                    apply_run_request_overrides(&mut wf, &mut preflight_gates, req, &cfg).and_then(
                        |()| {
                            validate_hierarchical_runner_overrides(
                                &wf,
                                &req.runners,
                                &self.workflows,
                                allow_person,
                                cfg.run.limits.call_depth,
                            )
                        },
                    );
                if let Err(err) = &overrides_apply {
                    let rule = err
                        .rule
                        .clone()
                        .unwrap_or_else(|| "invalid_override".to_string());
                    issues.push(PreflightIssue {
                        kind: PreflightIssueKind::OverrideInvalid { rule },
                        message: err.fix.clone(),
                        fix: "check the workflow gates, options, overrides and configured runners"
                            .to_string(),
                        remediation: Some(RemediationAction::InspectWorkflow {
                            workflow: req.workflow.clone(),
                        }),
                    });
                }
                let (resolved_inputs, input_faults) =
                    evaluate_workflow_inputs(&wf, &req.inputs, req.request.as_deref(), mode);
                for fault in input_faults {
                    let key = fault.key;
                    match fault.kind {
                        InputValidationFaultKind::InvalidDefault { expected } => {
                            issues.push(PreflightIssue {
                                kind: PreflightIssueKind::WorkflowInvalid {
                                    rule: "invalid_input".to_string(),
                                },
                                message: format!(
                                    "workflow default for input `{key}` expects {expected}"
                                ),
                                fix: format!(
                                    "fix the default value for input `{key}` in the workflow YAML"
                                ),
                                remediation: Some(RemediationAction::InspectWorkflow {
                                    workflow: req.workflow.clone(),
                                }),
                            });
                        }
                        InputValidationFaultKind::InvalidSupplied { expected } => {
                            issues.push(PreflightIssue {
                                message: format!("input `{key}` expects {expected}"),
                                fix: format!("provide a valid value for input `{key}`"),
                                kind: PreflightIssueKind::InputInvalid {
                                    input: key,
                                    expected: expected.to_string(),
                                },
                                remediation: None,
                            });
                        }
                        InputValidationFaultKind::MissingRequired { is_request } => {
                            let fix = if is_request {
                                format!(
                                    "provide a request or supply input `{key}` before starting the run"
                                )
                            } else {
                                format!("supply input `{key}` before starting the run")
                            };
                            issues.push(PreflightIssue {
                                message: format!("workflow requires input `{key}`"),
                                fix,
                                kind: PreflightIssueKind::InputMissing { input: key },
                                remediation: None,
                            });
                        }
                    }
                }

                // The workflow as the start runs it, checked here once. Its plan says which
                // nodes the request's inputs rule out for the whole run, and what refuses it is
                // reported after the issues below.
                let spend_project = project_key
                    .or(req.project.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("default");
                let level = self.adoption_level_in_force(
                    &req.workflow,
                    Some(spend_project),
                    &cfg,
                    active_policy.as_ref(),
                )?;
                let as_started = self.workflow_as_started(
                    wf.clone(),
                    &mut preflight_gates,
                    req,
                    &wf_path,
                    &cfg,
                    active_policy.as_ref(),
                    level,
                    allow_person,
                );
                if let Ok(plan) = &as_started {
                    let mut request = RunState {
                        workflow: WorkflowName::parse(&req.workflow).ok(),
                        inputs: resolved_inputs.clone(),
                        given_gates: preflight_gates,
                        config: cfg.run.clone(),
                        ask_always: req.ask_always,
                        spend_project: Some(spend_project.to_string()),
                        ..RunState::default()
                    };
                    let project_base = load_explicit_project_base_for(
                        &self.project_root,
                        &self.person_root,
                        &self.host_paths.home,
                    );
                    outline =
                        yunta_domain::outline::outline(&request, plan, project_base.as_deref());
                    if let Some((req, mut wf)) = asked_when_needed {
                        let mut gates = req.gates.clone();
                        let plan = apply_run_request_overrides(&mut wf, &mut gates, &req, &cfg)
                            .ok()
                            .and_then(|()| {
                                self.workflow_as_started(
                                    wf,
                                    &mut gates,
                                    &req,
                                    &wf_path,
                                    &cfg,
                                    active_policy.as_ref(),
                                    level,
                                    allow_person,
                                )
                                .ok()
                            });
                        request.ask_always = false;
                        outline.decisions = plan.map_or_else(Vec::new, |plan| {
                            yunta_domain::outline::early_decisions(&request, &plan)
                        });
                    }
                }
                let ruled_out = as_started.as_ref().map_or_else(
                    |_| BTreeSet::new(),
                    |plan| yunta_domain::scheduler::nodes_inputs_rule_out(plan, &resolved_inputs),
                );

                // Walk root and all transitively called sub-workflows bounded by `limits.call_depth`,
                // applying hierarchical runner overrides where present and deduplicating identical
                // `(target, depth)` states when no path-specific override targets the subtree.
                // The root is walked without the nodes `left_out` names, which call nothing.
                let reachable = |left_out: &BTreeSet<NodeId>| {
                    let mut reached = crate::execution::ReachedWorkflows::default();
                    let mut root = wf.clone();
                    root.nodes.retain(|id, _| !left_out.contains(id));
                    let has_path_override = |path: &NodePath| -> bool {
                        let prefix = format!("{}/", path.as_str());
                        req.runners.keys().any(|k| {
                            let t = k.trim();
                            t != "*"
                                && t != "default"
                                && (t == path.as_str() || t.starts_with(&prefix))
                        })
                    };
                    let mut q = VecDeque::from([(
                        None::<NodePath>,
                        root,
                        own_runners.clone(),
                        vec![req.workflow.clone()],
                        0_u32,
                    )]);
                    let mut seen_states =
                        BTreeMap::from([((None, req.workflow.clone(), 0), 0usize)]);
                    while let Some((cur_prefix, cur, cur_runners, stack, cur_depth)) = q.pop_front()
                    {
                        let mut children = Vec::new();
                        for (nid, node) in &cur.nodes {
                            if let NodeKind::Call(c) = &node.kind {
                                let target = c.workflow.as_str().to_string();
                                if stack.contains(&target) {
                                    continue;
                                }
                                let next_depth = cur_depth.saturating_add(1);
                                if next_depth > cfg.run.limits.call_depth {
                                    continue;
                                }
                                let child_path = match &cur_prefix {
                                    Some(p) => p.join(nid),
                                    None => NodePath::from_node(nid),
                                };
                                let state_key = if has_path_override(&child_path) {
                                    (Some(child_path.clone()), target.clone(), next_depth)
                                } else {
                                    (None, target.clone(), next_depth)
                                };
                                if let Some(&index) = seen_states.get(&state_key) {
                                    children.push((nid.clone(), index));
                                } else if let Ok((_, mut sub_wf)) =
                                    self.workflows.get_scoped(&target, None, allow_person)
                                {
                                    let index = seen_states.len();
                                    seen_states.insert(state_key, index);
                                    children.push((nid.clone(), index));
                                    let sub_runners = crate::execution::step_runners(&sub_wf, &cfg);
                                    let mut dummy_gates = BTreeMap::new();
                                    // best-effort: apply valid hierarchical overrides so preflight checks effective runners.
                                    let _ = apply_call_overrides_raw(
                                        &mut sub_wf,
                                        &mut dummy_gates,
                                        &child_path,
                                        req.ask_always,
                                        &req.runners,
                                        &cfg.run,
                                    );
                                    let mut next_stack = stack.clone();
                                    next_stack.push(target);
                                    q.push_back((
                                        Some(child_path),
                                        sub_wf,
                                        sub_runners,
                                        next_stack,
                                        next_depth,
                                    ));
                                }
                            }
                        }
                        reached.calls.push(children);
                        reached.workflows.push(cur);
                        reached.own_runners.push(cur_runners);
                    }
                    reached
                };
                let reachable_graph = reachable(&BTreeSet::new());
                let reachable_wfs = &reachable_graph.workflows;
                target = Some(self.run_target(
                    &cfg,
                    spend_project,
                    req.workspace.as_deref(),
                    req.work_item.as_deref(),
                    reachable_wfs,
                    level,
                ));
                // What the request can launch: a node its inputs rule out starts no session and
                // no command, so the launch report asks nothing of this machine for it.
                let filtered = (!ruled_out.is_empty()).then(|| reachable(&ruled_out));
                let launchable = filtered.as_ref().unwrap_or(&reachable_graph);
                let launchable_wfs = &launchable.workflows;
                let check = crate::launch_check::LaunchCheck::new(self, &cfg, is_remote);
                execution = crate::execution::plan(
                    self,
                    launchable,
                    &cfg,
                    active_policy.as_ref(),
                    &check,
                    is_remote,
                );
                let workflow_uses_providers = reachable_wfs.iter().any(|w| {
                    w.nodes
                        .values()
                        .any(|n| matches!(n.kind, NodeKind::Agent(_) | NodeKind::Tasks(_)))
                });

                if workflow_uses_providers
                    && cfg.run.limits.strict_token_budget
                    && (cfg.run.limits.weighted_tokens_per_run > 0
                        || cfg.run.limits.weighted_tokens_per_session > 0
                        || wf.nodes.values().any(|n| match &n.kind {
                            NodeKind::Agent(a) => a.max_weighted_tokens.is_some_and(|v| v > 0),
                            NodeKind::Tasks(t) => t.max_weighted_tokens.is_some_and(|v| v > 0),
                            _ => false,
                        }))
                {
                    // Every session of the run fails with these words, so none may start.
                    issues.push(PreflightIssue {
                        kind: PreflightIssueKind::ConfigInvalid {
                            scope: "effective".to_string(),
                            path: "limits.strict_token_budget".to_string(),
                            line: None,
                            column: None,
                        },
                        message:
                            "Strict weighted token limits require an enforceable provider ceiling"
                                .to_string(),
                        fix: "turn off `limits.strict_token_budget` or remove every weighted token limit; no provider enforces a hard token ceiling"
                            .to_string(),
                        remediation: None,
                    });
                }
                // What stops each session the run would start, from the launch value a session
                // builds: the same issues a launch started anyway is refused with, the trust
                // store's among them. `--runner` overrides are applied to the workflows already.
                launches = crate::launch_check::workflow_launches(launchable_wfs, &cfg);
                for (provider, loads) in &launches {
                    for issue in check.issues(provider, *loads) {
                        if reported.contains(&issue) {
                            continue;
                        }
                        issues.push(launch_preflight_issue(provider, &issue, is_remote));
                        reported.push(issue);
                    }
                }
                // A run that starts no session still runs commands whose network trusts the
                // same CA bundle, and each launch the workflows name resolves its secrets.
                let host_key_issues =
                    check
                        .trust_store_issue()
                        .into_iter()
                        .chain(check.secret_issues(crate::launch_check::workflow_secrets(
                            launchable_wfs,
                            &cfg,
                        )));
                for issue in host_key_issues {
                    if reported.contains(&issue) {
                        continue;
                    }
                    issues.extend(host_key_preflight_issue(&issue, is_remote));
                    reported.push(issue);
                }
                if let Some(pol) = active_policy.as_ref() {
                    let pol_res = self
                        .enforce_packs_require_signature(Some(pol))
                        .and_then(|()| {
                            self.enforce_workflow_pack_policy(
                                Some(&wf_path),
                                &wf,
                                None,
                                None,
                                false,
                                allow_person,
                                Some(pol),
                                0,
                                cfg.run.limits.call_depth,
                            )
                        })
                        .and_then(|()| {
                            validate_policy_for_run_with_recorded(
                                &wf,
                                &cfg,
                                &self.workflows,
                                allow_person,
                                self.external_sandbox,
                                pol,
                                &BTreeMap::new(),
                                &BTreeMap::new(),
                                &req.runners,
                                None,
                                CeilingCheck::Refuse,
                            )
                        });
                    if let Err(err) = pol_res {
                        let rule = err.rule.unwrap_or_else(|| "policy".to_string());
                        // A launch the policy refuses is reported above as the policy's refusal
                        // in the launch issue's own words.
                        let already_reported = issues.iter().any(|issue| {
                            matches!(&issue.kind, PreflightIssueKind::PolicyDenied { rule: said } if said == &rule)
                        });
                        if !already_reported {
                            issues.push(PreflightIssue {
                                kind: PreflightIssueKind::PolicyDenied { rule },
                                message: err.fix,
                                fix: POLICY_REFUSAL_FIX.to_string(),
                                remediation: None,
                            });
                        }
                    }
                }

                // Collect missing runners and commands across the root and all reachable
                // sub-workflows so preflight matches what `check_workflow` and execution require.
                let mut missing_runners: BTreeSet<String> = BTreeSet::new();
                let mut missing_commands: BTreeSet<String> = BTreeSet::new();
                for cur_wf in reachable_wfs {
                    for node in cur_wf.nodes.values() {
                        match &node.kind {
                            NodeKind::Agent(a) => {
                                if !a.runners.is_empty() {
                                    for r in &a.runners {
                                        if !cfg.run.runners.contains_key(r) {
                                            missing_runners.insert(r.to_string());
                                        }
                                    }
                                } else if let Some(rn) =
                                    a.runner.as_ref().or(cur_wf.defaults.runner.as_ref())
                                {
                                    if !cfg.run.runners.contains_key(rn) {
                                        missing_runners.insert(rn.to_string());
                                    }
                                }
                                for crit in &a.criteria {
                                    if let yunta_domain::workflow::NodeCriterion::Run {
                                        run, ..
                                    } = crit
                                    {
                                        if !cfg.run.commands.contains_key(run) {
                                            missing_commands.insert(run.to_string());
                                        }
                                    }
                                }
                            }
                            NodeKind::Tasks(t) => {
                                if let Some(rn) =
                                    t.runner.as_ref().or(cur_wf.defaults.runner.as_ref())
                                {
                                    if !cfg.run.runners.contains_key(rn) {
                                        missing_runners.insert(rn.to_string());
                                    }
                                }
                            }
                            NodeKind::Command(c) => {
                                if let Some((_, cmd_name)) = &c.run {
                                    if !cfg.run.commands.contains_key(cmd_name)
                                        && c.if_missing != yunta_domain::workflow::IfMissing::Skip
                                    {
                                        missing_commands.insert(cmd_name.to_string());
                                    }
                                }
                            }
                            NodeKind::Gate(_) | NodeKind::Call(_) | NodeKind::PullRequest(_) => {}
                        }
                    }
                }
                if !missing_runners.is_empty() {
                    let list: Vec<String> = missing_runners.into_iter().collect();
                    let noun = if list.len() == 1 { "runner" } else { "runners" };
                    let msg = format!(
                        "workflow `{}` requires undeclared {noun}: {}",
                        req.workflow,
                        list.join(", ")
                    );
                    let fix = if project_initialized {
                        "add the missing runners under `runners:` in `.yunta/config.yaml`"
                            .to_string()
                    } else {
                        "run `yunta init` to generate starter runners in `.yunta/config.yaml`"
                            .to_string()
                    };
                    let remediation = Some(if project_initialized {
                        RemediationAction::EditConfig {
                            scope: "project".to_string(),
                        }
                    } else {
                        RemediationAction::InitProject
                    });
                    issues.push(PreflightIssue {
                        kind: PreflightIssueKind::MissingRunners { runners: list },
                        message: msg,
                        fix,
                        remediation,
                    });
                }
                if !missing_commands.is_empty() {
                    let list: Vec<String> = missing_commands.into_iter().collect();
                    let noun = if list.len() == 1 {
                        "command"
                    } else {
                        "commands"
                    };
                    let msg = format!(
                        "workflow `{}` requires undeclared {noun}: {}",
                        req.workflow,
                        list.join(", ")
                    );
                    let fix = if project_initialized {
                        "add the missing commands under `commands:` in `.yunta/config.yaml`"
                            .to_string()
                    } else {
                        "run `yunta init` to generate starter commands in `.yunta/config.yaml`"
                            .to_string()
                    };
                    let remediation = Some(if project_initialized {
                        RemediationAction::EditConfig {
                            scope: "project".to_string(),
                        }
                    } else {
                        RemediationAction::InitProject
                    });
                    issues.push(PreflightIssue {
                        kind: PreflightIssueKind::MissingCommands { commands: list },
                        message: msg,
                        fix,
                        remediation,
                    });
                }
                // The start's gateway check, which a start makes once the request's overrides
                // apply. Of what it refuses, the issues above say a provider a session may
                // start, in the launch's own code, and a runner a node names that nothing
                // declares. What is left is said here under the check's rule: as the request's
                // when the runners the nodes use pass the check and one only its overrides name
                // does not, as `*` may on a workflow whose nodes each name their runner, and as
                // the configuration's otherwise, a runner that only a node the inputs rule out
                // names included.
                if overrides_apply.is_ok() {
                    if let Err(StartGatewayRefusal {
                        issue: refusal,
                        the_requests,
                    }) = validate_start_gateways(
                        &wf,
                        &cfg,
                        &self.workflows,
                        allow_person,
                        &req.runners,
                    ) {
                        let said = issues.iter().any(|issue| match &issue.kind {
                            PreflightIssueKind::Provider { provider, .. } => {
                                same_provider(&cfg, provider, &refusal.provider)
                            }
                            PreflightIssueKind::MissingRunners { runners } => {
                                refusal.runner.as_ref().is_some_and(|refused| {
                                    runners.iter().any(|missing| missing == refused.as_str())
                                })
                            }
                            _ => false,
                        });
                        if !said {
                            let rule = refusal.rule.to_string();
                            issues.push(PreflightIssue {
                                kind: if the_requests {
                                    PreflightIssueKind::OverrideInvalid { rule }
                                } else {
                                    PreflightIssueKind::Provider {
                                        provider: refusal.provider,
                                        issue: rule,
                                        binary: None,
                                    }
                                },
                                message: refusal.message,
                                fix: refusal.fix,
                                remediation: Some(RemediationAction::CheckProviders),
                            });
                        }
                    }
                }

                match as_started {
                    Ok(_) => {}
                    Err(WorkflowRefusal::Adoption(refusal)) => {
                        issues.push(refusal.preflight_issue(&req.workflow));
                    }
                    Err(WorkflowRefusal::Check(diags)) => {
                        for d in diags {
                            let rule = d.rule.as_str().to_string();
                            // Avoid duplicating MissingRunners / MissingCommands issues and the
                            // launch's own words for a secret no trusted layer declares, all
                            // emitted above, while preserving cross-layer runner effort diagnostics.
                            let already_classified = rule == "known-names"
                                && (d.message.starts_with("unknown runner `")
                                    || d.message.starts_with("unknown command `")
                                    || d.message.starts_with("unknown secret `")
                                    || d.message.contains("unknown runner `")
                                    || d.message.contains("unknown command `"));
                            if !already_classified {
                                issues.push(PreflightIssue {
                                    kind: PreflightIssueKind::WorkflowInvalid { rule },
                                    message: d.message,
                                    fix: d.fix,
                                    remediation: Some(RemediationAction::InspectWorkflow {
                                        workflow: req.workflow.clone(),
                                    }),
                                });
                            }
                        }
                    }
                }
            }
            Ok(Err(err)) if err.code == ErrorCode::NotFound => {
                let msg = format!("workflow `{}` not found", req.workflow);
                let fix = "run `yunta workflow list` to inspect available workflows".to_string();
                issues.push(PreflightIssue {
                    kind: PreflightIssueKind::WorkflowNotFound {
                        workflow: req.workflow.clone(),
                    },
                    message: msg,
                    fix,
                    remediation: Some(RemediationAction::InspectWorkflow {
                        workflow: req.workflow.clone(),
                    }),
                });
            }
            Ok(Err(err)) => {
                let msg = format!("workflow `{}` is invalid: {}", req.workflow, err.fix);
                let fix =
                    "fix the workflow YAML and verify with `yunta workflow check`".to_string();
                issues.push(PreflightIssue {
                    kind: PreflightIssueKind::WorkflowInvalid {
                        rule: err.rule.unwrap_or_else(|| "workflow_invalid".to_string()),
                    },
                    message: msg,
                    fix,
                    remediation: Some(RemediationAction::InspectWorkflow {
                        workflow: req.workflow.clone(),
                    }),
                });
            }
        }

        let base_sha = match self.resolve_effective_base_sha(req.base.as_deref(), &cfg) {
            Ok(sha) => Some(sha),
            Err(err) => {
                let (message, fix) = match err {
                    WorkspaceError::UnknownRevision(_) => (
                        err.to_string(),
                        "start from a branch, tag or commit that exists (on the command line, `--base <ref>`)",
                    ),
                    _ => (
                        format!("cannot resolve base ref: {err}"),
                        "pass an existing git ref via `--base <ref>` or create an initial commit",
                    ),
                };
                issues.push(PreflightIssue {
                    kind: PreflightIssueKind::BaseRefInvalid,
                    message,
                    fix: fix.to_string(),
                    remediation: None,
                });
                None
            }
        };

        let active_running = self.count_active_running_runs()?;
        if active_running >= usize::try_from(cfg.run.limits.parallel_runs).unwrap_or(usize::MAX) {
            let msg = format!(
                "parallel_runs cap reached ({active_running} active running runs; waiting runs do not count)"
            );
            let fix = "wait for an active run to pause or finish, or raise `limits.parallel_runs`"
                .to_string();
            issues.push(PreflightIssue {
                kind: PreflightIssueKind::ParallelRunsCap {
                    active: active_running,
                    limit: cfg.run.limits.parallel_runs,
                },
                message: msg,
                fix,
                remediation: None,
            });
        }

        let report = PreflightReport {
            outline,
            execution,
            mode,
            target,
            workflow: req.workflow.clone(),
            base_sha,
            warnings,
            issues,
            project_initialized,
            inputs: declared_inputs,
        };
        let checked = config_loads.then_some(PreflightLaunches {
            layered: cfg_report.effective,
            config: cfg,
            launches,
        });
        Ok((report, checked))
    }

    /// Starts a new run (idempotent on `req.idempotency_key`) and advances it until
    /// it completes or pauses on a human/external decision.
    pub async fn start_run(
        &self,
        req: &RunRequest,
        actor: Actor,
    ) -> Result<RunView, ProtocolError> {
        self.start_run_for_project(req, None, actor).await
    }

    /// Starts a new run bound to an explicit spend-accounting `project_key` (defaulting to `"default"`),
    /// persisting starter/project metadata before the first turn executes.
    pub async fn start_run_for_project(
        &self,
        req: &RunRequest,
        project_key: Option<&str>,
        actor: Actor,
    ) -> Result<RunView, ProtocolError> {
        self.start_run_for_project_scoped(req, project_key, actor, true)
            .await
    }

    /// Allocates a fresh monotonic [`RunId`] for durable pre-reservation (for example
    /// exactly-once schedule firing admission).
    pub fn allocate_run_id(&self) -> RunId {
        self.next_run_id()
    }

    /// Starts a scheduled run with a durably pre-reserved [`RunId`] and internal idempotency key,
    /// returning the existing run if another leader or pre-crash attempt already committed it.
    pub async fn start_scheduled_run_with_reserved_id(
        &self,
        req: &RunRequest,
        project_key: Option<&str>,
        actor: Actor,
        allow_person: bool,
        reserved_run_id: RunId,
    ) -> Result<RunView, ProtocolError> {
        self.start_run_internal(
            req,
            project_key,
            actor,
            allow_person,
            RunOrigin::Requested {
                reserved: Some(reserved_run_id),
                corrects: None,
            },
        )
        .await
    }

    /// Variant of [`Self::start_run_for_project`] that excludes host `WorkflowPlace::Person`
    /// workflows and person-installed packs when `allow_person` is `false` (remote servers).
    pub async fn start_run_for_project_scoped(
        &self,
        req: &RunRequest,
        project_key: Option<&str>,
        actor: Actor,
        allow_person: bool,
    ) -> Result<RunView, ProtocolError> {
        self.start_admitted_run(req, project_key, actor, allow_person, None)
            .await
    }

    /// A workspace admission reserves one run ID across retries while keeping the
    /// same validation and policy boundary as an ordinary user launch.
    pub async fn start_admitted_run(
        &self,
        req: &RunRequest,
        project_key: Option<&str>,
        actor: Actor,
        allow_person: bool,
        reserved: Option<RunId>,
    ) -> Result<RunView, ProtocolError> {
        refuse_reserved_names(req)?;
        self.start_run_internal(
            req,
            project_key,
            actor,
            allow_person,
            RunOrigin::Requested {
                reserved,
                corrects: None,
            },
        )
        .await
    }

    /// Admits the run `params` asks for as [`Self::start_run_for_project_scoped`] does, and drives
    /// nothing: a start a caller requests, which `launch_report` refuses when it fails. The
    /// report is asked only once no run holds the request's idempotency key or reserved run id,
    /// so a retried start gets its run back whatever the report would say now.
    pub async fn admit_run_for_project_scoped(
        &self,
        params: &RunStartParams,
        project_key: Option<&str>,
        actor: Actor,
        allow_person: bool,
        reserved: Option<RunId>,
        launch_report: impl Future<Output = Result<(), ProtocolError>>,
    ) -> Result<Admission, ProtocolError> {
        refuse_reserved_names(&params.run)?;
        self.admit_run(
            &params.run,
            project_key,
            actor,
            allow_person,
            RunOrigin::Requested {
                reserved,
                corrects: params.corrects.clone(),
            },
            launch_report,
        )
        .await
    }

    /// Where an idempotency key names one run: the spend project and the canonical project root.
    async fn idempotency_scope(&self, project_key: Option<&str>) -> String {
        let canon_project_root = tokio::fs::canonicalize(&self.project_root)
            .await
            .unwrap_or_else(|_| self.project_root.clone());
        format!(
            "{}\0{}",
            project_key
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("default"),
            canon_project_root.display()
        )
    }

    /// The adoption level a start of `workflow` in the spend project `project_key` runs under,
    /// when the configuration `cfg` or the organization's `policy` limits it: the level the run
    /// freezes. `None` when nothing limits it. The start and the launch preflight both ask it.
    fn adoption_level_in_force(
        &self,
        workflow: &str,
        project_key: Option<&str>,
        cfg: &Config,
        policy: Option<&OrgPolicy>,
    ) -> Result<Option<AdoptionLevel>, ProtocolError> {
        let limited = cfg.run.adoption_level.is_some()
            || policy.is_some_and(|p| {
                p.adoption_max_level < yunta_domain::ingestion::MAX_ADOPTION_LEVEL
            });
        if !limited {
            return Ok(None);
        }
        let project = project_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("default");
        let pack = if workflow.contains('/') {
            workflow.to_string()
        } else {
            format!("project/{workflow}")
        };
        let config_level = cfg
            .run
            .adoption_level
            .unwrap_or(yunta_domain::ingestion::MAX_ADOPTION_LEVEL);
        let status = self.adoption_status_with_config_level(
            project.to_string(),
            pack,
            config_level,
            policy,
        )?;
        Ok(Some(status.effective_level))
    }

    /// `wf` as a start of `req` runs it: the organization `policy`'s ask floor and the adoption
    /// `level` in force applied to it and to its given `gates`, then checked under `cfg` with
    /// `req`'s runner overrides. The start and the launch preflight both call it, so the report
    /// checks the workflow the start would run.
    #[allow(clippy::too_many_arguments)]
    fn workflow_as_started(
        &self,
        mut wf: Workflow,
        gates: &mut BTreeMap<GateId, OptionId>,
        req: &RunRequest,
        wf_path: &Path,
        cfg: &Config,
        policy: Option<&OrgPolicy>,
        level: Option<AdoptionLevel>,
        allow_person: bool,
    ) -> Result<CheckedWorkflow, WorkflowRefusal> {
        if let Some(policy) = policy {
            enforce_ask_floor(&mut wf, gates, policy);
        }
        let mut check_ctx = self.workflows.build_check_context_for_workflow(
            &wf,
            Some(&req.workflow),
            Some(wf_path),
            CheckProfile::Standard,
            allow_person,
            cfg.run.limits.call_depth,
        );
        check_ctx.runner_overrides = req.runners.clone();
        if let Some(level) = level {
            enforce_adoption_level_on_workflow(&mut wf, gates, &cfg.run, level, &check_ctx)
                .map_err(WorkflowRefusal::Adoption)?;
        }
        let mut plan = check_workflow(wf, cfg, &check_ctx).map_err(WorkflowRefusal::Check)?;
        plan.ignore_given_gates = policy.is_some_and(|policy| policy.no_self_approval);
        Ok(plan)
    }

    /// Starts the run `req` asks for and drives it until it finishes, stops or waits for a
    /// decision; a run its idempotency key or reserved id already started is returned as it is,
    /// for the start that wrote it drives it.
    async fn start_run_internal(
        &self,
        req: &RunRequest,
        project_key: Option<&str>,
        actor: Actor,
        allow_person: bool,
        origin: RunOrigin,
    ) -> Result<RunView, ProtocolError> {
        let admission = self
            .admit_run(
                req,
                project_key,
                actor.clone(),
                allow_person,
                origin,
                std::future::ready(Ok(())),
            )
            .await?;
        match admission {
            Admission::Created(run_id) => {
                self.drive_run(&run_id, actor).await?;
                self.get_run(&run_id)
            }
            Admission::AlreadyStarted(run) => Ok(*run),
        }
    }

    /// Writes the run `req` asks for after the checks this start makes itself, and drives
    /// nothing.
    ///
    /// One start of an idempotency key or reserved run id at a time looks for the run, checks
    /// and writes, so a second start of the same key or reserved id, however close behind, gets
    /// back the run the first wrote. A run the key or `reserved_run_id` already started is
    /// returned before anything is checked again: a check could refuse it now that the run
    /// itself holds a place, such as one of `limits.parallel_runs`.
    ///
    /// A start a caller requests is refused first by `launch_report`, the launch preflight
    /// report the server builds. The checks here stay for the starts no request makes
    /// (schedules, work-item ingestion, merge-queue repair), which no report refuses: what these
    /// checks let through, such as a provider that cannot launch, the run's first session says
    /// in a decision.
    async fn admit_run(
        &self,
        req: &RunRequest,
        project_key: Option<&str>,
        actor: Actor,
        allow_person: bool,
        origin: RunOrigin,
        launch_report: impl Future<Output = Result<(), ProtocolError>>,
    ) -> Result<Admission, ProtocolError> {
        let (merge_repair_item_id, reserved_run_id, corrects) = match origin {
            RunOrigin::Requested { reserved, corrects } => (None, reserved, corrects),
            RunOrigin::MergeRepair(item) => (Some(item), None, None),
        };
        let spend_project = project_key
            .or(req.project.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("default");
        let key = match &req.idempotency_key {
            Some(key) => Some((
                self.idempotency_scope(Some(spend_project)).await,
                key.clone(),
            )),
            None => None,
        };
        // Acquire idempotency before reserved in canonical order when both are present.
        let key_turn = key.as_ref().map(|(scope, idempotency_key)| {
            turn_for(
                &self.start_turns,
                &StartTurnKey::Idempotency(scope.clone(), idempotency_key.clone()),
            )
        });
        let _key_turn = match &key_turn {
            Some(turn) => Some(turn.lock().await),
            None => None,
        };
        let reserved_turn = reserved_run_id
            .as_ref()
            .map(|rid| turn_for(&self.start_turns, &StartTurnKey::Reserved(rid.clone())));
        let _reserved_turn = match &reserved_turn {
            Some(turn) => Some(turn.lock().await),
            None => None,
        };
        if let Some(ref rid) = reserved_run_id {
            if let Ok(existing) = self.get_run(rid) {
                return Ok(Admission::AlreadyStarted(Box::new(existing)));
            }
        }
        let keyed = key.as_ref().and_then(|key| {
            self.idempotency
                .lock()
                .ok()
                .and_then(|map| map.get(key).cloned())
        });
        if let Some(existing) = keyed {
            let existing = self.get_run(&existing)?;
            if existing.corrects != corrects {
                return Err(ProtocolError::invalid(
                    "correction_source",
                    "This request key belongs to a different run. Use a fresh key.",
                ));
            }
            return Ok(Admission::AlreadyStarted(Box::new(existing)));
        }
        let correction_target = if let Some(original) = &corrects {
            let previous = self.get_run(original)?;
            if previous.project.as_deref() != Some(spend_project) {
                return Err(ProtocolError::not_found("run", original.as_str()));
            }
            if previous.status != RunStatus::Stopped || previous.workflow != req.workflow {
                return Err(ProtocolError::invalid(
                    "correction_source",
                    "Choose a stopped run of this workflow.",
                ));
            }
            if let Some(workspace) = previous.target.as_ref().and_then(|t| t.workspace.as_ref()) {
                if req.workspace.as_ref() != Some(workspace) {
                    return Err(ProtocolError::invalid(
                        "correction_source",
                        "Select the workspace of the stopped run.",
                    ));
                }
            }
            previous.target
        } else {
            None
        };
        launch_report.await?;

        let StartConfig {
            report: cfg_report,
            config: cfg,
            policy: active_pol,
            policy_generation: policy_gen,
        } = self.config_a_start_freezes(allow_person, !allow_person)?;

        let (src_view, mut wf, wf_path) =
            self.workflows
                .get_with_path_scoped(&req.workflow, None, allow_person)?;
        let mut effective_gates = req.gates.clone();
        apply_run_request_overrides(&mut wf, &mut effective_gates, req, &cfg)?;
        validate_hierarchical_runner_overrides(
            &wf,
            &req.runners,
            &self.workflows,
            allow_person,
            cfg.run.limits.call_depth,
        )?;
        let inputs =
            validate_and_resolve_workflow_inputs(&wf, &req.inputs, req.request.as_deref())?;
        let reachable =
            validate_start_gateways(&wf, &cfg, &self.workflows, allow_person, &req.runners)
                .map_err(|refusal| gateway_issue_to_protocol_error(refusal.issue))?;
        if let Some(pol) = active_pol.as_ref() {
            self.enforce_packs_require_signature(Some(pol))?;
            self.enforce_workflow_pack_policy(
                Some(&wf_path),
                &wf,
                None,
                None,
                false,
                allow_person,
                Some(pol),
                0,
                cfg.run.limits.call_depth,
            )?;
            validate_policy_for_run_with_recorded(
                &wf,
                &cfg,
                &self.workflows,
                allow_person,
                self.external_sandbox,
                pol,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &req.runners,
                None,
                CeilingCheck::Refuse,
            )?;
        }
        let level = self.adoption_level_in_force(
            &req.workflow,
            Some(spend_project),
            &cfg,
            active_pol.as_ref(),
        )?;
        let target = self.run_target(
            &cfg,
            spend_project,
            req.workspace.as_deref(),
            req.work_item.as_deref(),
            &reachable,
            level,
        );
        if correction_target.is_some_and(|previous| previous.repository_id != target.repository_id)
        {
            return Err(ProtocolError::invalid(
                "correction_source",
                "This project now points to a different repository. Start a separate run.",
            ));
        }
        let checked = self.workflow_as_started(
            wf,
            &mut effective_gates,
            req,
            &wf_path,
            &cfg,
            active_pol.as_ref(),
            level,
            allow_person,
        )?;
        let frozen_effective_level = level.map(AdoptionLevel::as_u8);

        let base_raw = match self.resolve_effective_base_sha(req.base.as_deref(), &cfg) {
            Ok(sha) => sha,
            Err(err @ WorkspaceError::UnbornRepository(_)) => return Err(ws_err(err)),
            Err(_) => "0000000000000000000000000000000000000000".to_string(),
        };

        let run_id = reserved_run_id
            .clone()
            .unwrap_or_else(|| self.next_run_id());
        let effective_base = if req.with_changes && self.can_carry_changes() {
            let (snap_tree, eff) = self
                .workspace
                .prepare_run_tree(run_id.as_str(), &base_raw, true)
                .map_err(ws_err)?;
            // best-effort: clean up temporary snapshot worktree after capturing base commit.
            let _ = self.workspace.remove_tree(&snap_tree);
            eff
        } else {
            base_raw
        };

        let wf_blob_limit = DEFAULT_MAX_OBJECT_BYTES.max(effective_object_size_limit(&cfg.run));
        let wf_digest = self
            .blobs
            .put(src_view.source.as_bytes(), wf_blob_limit)
            .map_err(store_err)?;
        let _wf_blob_pin = self.pin_in_flight_blob(wf_digest.clone());
        let project_config_digest = self
            .blobs
            .put(&cfg_report.project_raw_bytes, wf_blob_limit)
            .map_err(store_err)?;
        let _proj_blob_pin = self.pin_in_flight_blob(project_config_digest.clone());

        let wf_name = WorkflowName::parse(&req.workflow)
            .map_err(|e| ProtocolError::invalid("workflow_name", e.to_string()))?;

        let (workflow_pack, workflow_pack_digest) = self.classify_workflow_pack_origin(&wf_path);
        let created = Event {
            run: run_id.clone(),
            seq: Seq::FIRST,
            at: (self.clock)(),
            actor,
            body: EventBody::RunCreated {
                project: target.repository_id.clone(),
                target: Some(Box::new(target)),
                workflow: wf_name,
                workflow_digest: wf_digest.clone(),
                config: Box::new(cfg.run.redacted_for_wire()),
                base_sha: effective_base,
                inputs,
                given_gates: effective_gates,
                work_item_fingerprint: None,
                effective_level: frozen_effective_level,
                spend_project: Some(spend_project.to_string()),
                ask_always: req.ask_always,
                runner_overrides: req.runners.clone(),
                merge_repair_item_id,
                workflow_pack,
                workflow_pack_digest,
                project_config_blob: Some(project_config_digest),
                remote_caller: !allow_person,
            },
        };
        if let Some(r) = &req.request {
            if let Ok(mut map) = self.requests.lock() {
                map.insert(run_id.clone(), r.clone());
            }
        }
        if self
            .policy_generation
            .load(std::sync::atomic::Ordering::Acquire)
            == policy_gen
        {
            if let Ok(mut map) = self.run_workflows.lock() {
                map.insert(run_id.clone(), (policy_gen, checked));
            }
        }
        if let Ok(mut map) = self.run_workflow_paths.lock() {
            map.insert(run_id.clone(), wf_path);
        }
        let append_res = {
            let _policy_guard = self.active_policy.lock().map_err(|_| lock_err())?;
            let live_gen = self
                .policy_generation
                .load(std::sync::atomic::Ordering::Acquire);
            if live_gen != policy_gen {
                Err(ProtocolError::conflict(
                    "policy_changed",
                    serde_json::json!({
                        "expected_generation": policy_gen,
                        "current_generation": live_gen,
                    }),
                    "organization policy changed concurrently before run creation; retry",
                ))
            } else {
                let mut batch = vec![(created.actor.clone(), created.body)];
                if let Some(original) = corrects {
                    batch.push((created.actor, EventBody::RunCorrectionLinked { original }));
                }
                self.store
                    .append_admitted_batch(&run_id, created.at, batch, cfg.run.limits.parallel_runs)
                    .map(|_| ())
                    .map_err(store_err)
            }
        };
        if append_res.is_ok() {
            self.emit_run_event(&created.run);
        }
        if let Err(err) = append_res {
            if let Ok(mut map) = self.requests.lock() {
                map.remove(&run_id);
            }
            if let Ok(mut map) = self.run_workflows.lock() {
                map.remove(&run_id);
            }
            if let Ok(mut map) = self.run_workflow_paths.lock() {
                map.remove(&run_id);
            }
            if reserved_run_id.is_some() && err.code == ErrorCode::Conflict {
                if let Ok(existing) = self.get_run(&run_id) {
                    return Ok(Admission::AlreadyStarted(Box::new(existing)));
                }
            }
            return Err(err);
        }

        if let Some(key) = key {
            if let Ok(mut map) = self.idempotency.lock() {
                map.insert(key, run_id.clone());
            }
        }
        Ok(Admission::Created(run_id))
    }

    /// Folds the authoritative [`RunState`] for `run_id` incrementally from the latest
    /// persisted `run_snapshots` row plus any trailing events, updating the snapshot at
    /// interval milestones and on terminal status transitions.
    pub fn fold_run_state(&self, run_id: &RunId) -> Result<RunState, ProtocolError> {
        let store = &*self.store;
        let mut state = match store.load_run_snapshot(run_id) {
            Ok(Some(snap)) => snap,
            Ok(None) => RunState::default(),
            Err(yunta_store::traits::StoreError::Serde(err)) => {
                tracing::warn!(
                    run_id = %run_id,
                    error = %err,
                    "ignoring unparseable run snapshot in fold_run_state; replaying full event log"
                );
                RunState::default()
            }
            Err(err) => return Err(store_err(err)),
        };
        let tail = store
            .events_for_run_after(run_id, state.last_seq)
            .map_err(store_err)?;
        let tail_len = tail.len();
        for ev in &tail {
            state = fold(state, ev);
        }
        let is_terminal = matches!(
            state.status,
            RunStatus::Finished | RunStatus::Closed | RunStatus::Stopped
        );
        if tail_len >= RUN_SNAPSHOT_INTERVAL || (tail_len > 0 && is_terminal) {
            // best-effort: persist snapshot to accelerate subsequent replay and failover.
            let _ = store.save_run_snapshot(run_id, &state);
        }
        Ok(state)
    }

    // Commit the answer with the visit and route, so no driver sees a half-applied choice.
    fn gate_completion(
        state: &RunState,
        open: &yunta_domain::fold::OpenDecision,
        option: &OptionId,
        rule: &str,
    ) -> Vec<(Actor, EventBody)> {
        let visit = state.nodes.get(&open.node).map_or(1, |n| n.visits.max(1));
        let mut batch = vec![(
            Actor::engine(),
            EventBody::NodeFinished {
                node: open.node.clone(),
                visit,
                outputs: BTreeMap::new(),
            },
        )];
        if let Some(route) = Self::decision_route(state, open, option, rule) {
            batch.push(route);
        }
        batch
    }

    fn decision_route(
        state: &RunState,
        open: &yunta_domain::fold::OpenDecision,
        option: &OptionId,
        rule: &str,
    ) -> Option<(Actor, EventBody)> {
        let target = open.menu.iter().find(|o| o.id == *option)?.to.as_ref()?;
        let round = state
            .nodes
            .get(target)
            .map_or(1, |n| n.route_rounds.saturating_add(1));
        Some((
            Actor::engine(),
            EventBody::NodeRouted {
                from: open.node.clone(),
                to: target.clone(),
                round,
                rule: format!("{rule}:{option}"),
            },
        ))
    }

    fn decision_admission(&self, state: &RunState, batch: &[(Actor, EventBody)]) -> Option<u32> {
        (state.status == RunStatus::Waiting && state.open_decisions.len() == 1 &&
        batch.iter().any(|(_,body)| matches!(body,EventBody::DecisionResolved{decision,..} if state.open_decisions.contains_key(decision)))
        && !batch.iter().any(|(_,body)|matches!(body,EventBody::DecisionOpened{..} | EventBody::RunClosed)))
            .then(||self.load_config().run.limits.parallel_runs)
    }

    fn commit_automatic_decision(
        &self,
        run: &RunId,
        state: &RunState,
        batch: Vec<(Actor, EventBody)>,
    ) -> Result<bool, ProtocolError> {
        let admission = self.decision_admission(state, &batch);
        match self.store.append_decision_batch(
            run,
            state.last_seq,
            (self.clock)(),
            batch,
            None,
            admission,
            None,
        ) {
            Ok(Some(_)) => {
                self.emit_run_event(run);
                Ok(true)
            }
            Ok(None)
            | Err(
                StoreError::SequenceMismatch { .. }
                | StoreError::RunFinalized { .. }
                | StoreError::ParallelRuns,
            ) => Ok(false),
            Err(err) => Err(store_err(err)),
        }
    }

    fn commit_expiry(
        &self,
        run: &RunId,
        state: &RunState,
        open: &yunta_domain::fold::OpenDecision,
        option: Option<&OptionId>,
    ) -> Result<bool, ProtocolError> {
        let mut batch = Vec::new();
        if !open.expiry_spent {
            batch.push((
                Actor::engine(),
                EventBody::DeadlineReached {
                    source_seq: open.opened_at_seq,
                    deadline_kind: yunta_domain::event::DeadlineKind::DecisionExpiry,
                },
            ));
        }
        if let Some(option) = option {
            self.validate_run_continuation_policy(run, state)?;
            batch.push((
                Actor::engine(),
                EventBody::DecisionResolved {
                    decision: open.decision.clone(),
                    option: option.clone(),
                    text: None,
                    checked_revision: None,
                    how: DecisionResolutionHow::Expiry,
                },
            ));
            batch.extend(Self::gate_completion(state, open, option, "gate_expiry"));
        }
        if batch.is_empty() {
            return Ok(false);
        }
        self.commit_automatic_decision(run, state, batch)
    }

    /// Drives a run forward through deterministic scheduler steps until it finishes,
    /// stops, or waits for a decision.
    pub async fn drive_run(&self, run_id: &RunId, actor: Actor) -> Result<(), ProtocolError> {
        // A reply can arrive before the previous task batch releases its worktrees.
        // Queue its drive, then fold the latest log under exclusive ownership of this run.
        let driver = turn_for(&self.run_drivers, run_id);
        let _guard = driver.lock().await;
        match Box::pin(self.drive_run_inner(run_id, actor)).await {
            Ok(()) => Ok(()),
            Err(err)
                if self.is_shutting_down()
                    || err.rule.as_deref() == Some("daemon_shutting_down") =>
            {
                Ok(())
            }
            Err(err) => {
                // Clients may already have a durable acknowledgment. Preserve a
                // recoverable stop under the driver lock even after they disconnect.
                self.stop_failed_drive(run_id, &err)?;
                Err(err)
            }
        }
    }

    fn stop_failed_drive(
        &self,
        run_id: &RunId,
        error: &ProtocolError,
    ) -> Result<(), ProtocolError> {
        for _ in 0..MAX_WORKER_TRANSITION_RETRIES {
            let events = self.events_for_run(run_id)?;
            if events.is_empty()
                || events.iter().fold(RunState::default(), fold).status != RunStatus::Running
            {
                return Ok(());
            }
            let fault_id = error.rule.clone().unwrap_or_else(|| "run_execution".into());
            if self.try_stop_and_fence(
                run_id,
                Actor::engine(),
                StopReason::EngineFault { fault_id },
                &events,
                Vec::new(),
                None,
            )? {
                self.release_all_leases_for_run(run_id);
                return Ok(());
            }
        }
        Err(ProtocolError::new(
            ErrorCode::Conflict,
            Some("concurrent_run_event"),
            "The run changed while recording an execution fault",
        ))
    }

    async fn drive_run_inner(&self, run_id: &RunId, actor: Actor) -> Result<(), ProtocolError> {
        if self.is_shutting_down() {
            return Ok(());
        }
        let (initial_pol, mut checked_gen) = self.active_policy_snapshot();
        if let Some(ref org) = initial_pol {
            let initial_state = self.fold_run_state(run_id)?;
            if initial_state.status == RunStatus::Running {
                self.validate_run_continuation_or_fault(run_id, &initial_state, org)?;
            }
        }
        let Some(mut checked) = self.checked_workflow_for_run(run_id) else {
            if self.is_shutting_down() {
                return Ok(());
            }
            let cur_state = self.fold_run_state(run_id)?;
            if cur_state.status == RunStatus::Running {
                crate::exec_loop::judge::emit_run_stopped(
                    self,
                    run_id,
                    StopReason::EngineFault {
                        fault_id: "workflow_rehydration".into(),
                    },
                )?;
                return Err(ProtocolError::new(
                    ErrorCode::Internal,
                    Some("workflow_rehydration"),
                    format!("cannot rehydrate root workflow for run `{run_id}`"),
                ));
            }
            return Ok(());
        };
        // Rehydrate any prior `KnowledgeConsulted` RAG hits so resumed runs replay cleanly
        // best-effort: rehydrate RAG replay cache so resumed runs stay deterministic offline.
        let _ = self.rehydrate_rag_replay(run_id);

        let initial_visits_cap = self
            .fold_run_state(run_id)
            .map(|s| {
                // A grant of visits at any node adds a visit the driver must reach.
                let granted = s
                    .grants
                    .iter()
                    .filter(|(scope, _)| scope.cap == CapKind::Visits)
                    .fold(0u64, |sum, (_, amount)| sum.saturating_add(*amount));
                s.config
                    .limits
                    .visits
                    .saturating_add(u32::try_from(granted).unwrap_or(u32::MAX))
            })
            .unwrap_or(256);
        let max_driver_iters = usize::try_from(initial_visits_cap)
            .unwrap_or(256)
            .saturating_mul(8)
            .max(256);
        let mut finished = false;
        let mut settled = false;
        for _ in 0..max_driver_iters {
            if self.is_shutting_down() {
                return Ok(());
            }
            let (live_pol, current_gen) = self.active_policy_snapshot();
            if current_gen != checked_gen {
                if let Some(ref org) = live_pol {
                    let live_state = self.fold_run_state(run_id)?;
                    if live_state.status == RunStatus::Running {
                        self.validate_run_continuation_or_fault(run_id, &live_state, org)?;
                    }
                }
                let Some(refreshed) = self.checked_workflow_for_run(run_id) else {
                    if self.is_shutting_down() {
                        return Ok(());
                    }
                    let cur_state = self.fold_run_state(run_id)?;
                    if cur_state.status == RunStatus::Running {
                        crate::exec_loop::judge::emit_run_stopped(
                            self,
                            run_id,
                            StopReason::EngineFault {
                                fault_id: "workflow_rehydration".into(),
                            },
                        )?;
                        return Err(ProtocolError::new(
                            ErrorCode::Internal,
                            Some("workflow_rehydration"),
                            format!("cannot rehydrate root workflow for run `{run_id}` after policy update"),
                        ));
                    }
                    return Ok(());
                };
                checked = refreshed;
                checked_gen = current_gen;
            }
            let mut state = self.fold_run_state(run_id)?;
            if state.status != RunStatus::Running {
                settled = true;
                break;
            }

            let active_call = state
                .active_calls
                .iter()
                .max_by_key(|(_, f)| f.call_depth)
                .map(|(p, f)| (p.clone(), f.clone()));
            let (active_call_frame, active_call_depth, mut active_state, active_checked, steps) =
                if let Some((call_path, frame)) = active_call {
                    let Some(child_checked) =
                        self.checked_workflow_for_call(run_id, &state, &call_path, &frame)
                    else {
                        crate::exec_loop::judge::emit_run_stopped(
                            self,
                            run_id,
                            StopReason::EngineFault {
                                fault_id: "call_rehydration".into(),
                            },
                        )?;
                        return Err(ProtocolError::new(
                            ErrorCode::Internal,
                            Some("call_rehydration"),
                            format!(
                                "cannot rehydrate called workflow `{}` at `{call_path}`",
                                frame.workflow
                            ),
                        ));
                    };
                    let child_state = project_call_state(&state, &call_path, &frame);
                    let child_steps: Vec<Step> = next_for_call(&child_state, &child_checked)
                        .into_iter()
                        .map(|s| prefix_step(&call_path, frame.visit, s))
                        .collect();
                    let depth = frame.call_depth;
                    (
                        Some((call_path, frame)),
                        depth,
                        child_state,
                        child_checked,
                        child_steps,
                    )
                } else {
                    let root_steps = next(&state, &checked);
                    (None, 0, state.clone(), checked.clone(), root_steps)
                };
            if steps.is_empty() {
                settled = true;
                break;
            }

            let mut waited = false;
            let mut break_to_outer = false;
            for (index, step) in steps.into_iter().enumerate() {
                if self.is_shutting_down() {
                    return Ok(());
                }
                let step_gen = self
                    .policy_generation
                    .load(std::sync::atomic::Ordering::Acquire);
                if step_gen != checked_gen {
                    // Restart the outer loop without advancing `checked_gen` so the single
                    // authoritative outer-loop policy validator runs before any remaining step.
                    break;
                } else if index > 0 {
                    // A completed visit can fail, change routing or park the run even
                    // when its executor returns success. Only execute still-ready work.
                    state = self.fold_run_state(run_id)?;
                    if state.status != RunStatus::Running {
                        break;
                    }
                    let still_ready = match &active_call_frame {
                        Some((call_path, frame)) => {
                            if state.active_calls.get(call_path) != Some(frame) {
                                false
                            } else {
                                active_state = project_call_state(&state, call_path, frame);
                                next_for_call(&active_state, &active_checked)
                                    .into_iter()
                                    .map(|s| prefix_step(call_path, frame.visit, s))
                                    .any(|s| s == step)
                            }
                        }
                        None => {
                            if !state.active_calls.is_empty() {
                                false
                            } else {
                                active_state = state.clone();
                                next(&state, &checked).contains(&step)
                            }
                        }
                    };
                    if !still_ready {
                        break;
                    }
                }
                match step {
                    Step::LeaseTree { node, writable, .. } => {
                        crate::exec_loop::judge::execute_lease_tree(
                            self,
                            run_id,
                            &active_state,
                            &node,
                            writable,
                        )?;
                    }
                    Step::ReleaseTree { .. } => {
                        crate::exec_loop::judge::execute_release_tree(self, run_id, &state)?;
                    }
                    Step::RunCommand { step, node, visit } => {
                        crate::exec_loop::judge::execute_run_command(
                            self,
                            run_id,
                            &active_state,
                            &active_checked,
                            &step,
                            node,
                            visit,
                        )
                        .await?;
                    }
                    Step::RunCall { node, visit, .. } => {
                        match self
                            .execute_run_call(
                                run_id,
                                &state,
                                &active_state,
                                &active_checked,
                                active_call_depth,
                                node,
                                visit,
                            )
                            .await
                        {
                            Ok(()) => {
                                // Refresh the root checked workflow so any newly recorded child
                                // workflow interface (including adoption-level approval rules)
                                // takes effect immediately without requiring a daemon restart.
                                if let Ok(mut map) = self.run_workflows.lock() {
                                    map.remove(run_id);
                                }
                                let Some(refreshed) = self.checked_workflow_for_run(run_id) else {
                                    crate::exec_loop::judge::emit_run_stopped(
                                        self,
                                        run_id,
                                        StopReason::EngineFault {
                                            fault_id: "workflow_rehydration".into(),
                                        },
                                    )?;
                                    return Err(ProtocolError::new(
                                        ErrorCode::Internal,
                                        Some("workflow_rehydration"),
                                        "cannot rehydrate root workflow after call entry",
                                    ));
                                };
                                checked = refreshed;
                                break_to_outer = true;
                            }
                            Err(err) => {
                                if self.is_shutdown_err(&err) {
                                    return Ok(());
                                }
                                if self.fold_run_state(run_id)?.status == RunStatus::Running {
                                    let fault_id = err
                                        .rule
                                        .clone()
                                        .unwrap_or_else(|| "call_execution".to_string());
                                    crate::exec_loop::judge::emit_run_stopped(
                                        self,
                                        run_id,
                                        StopReason::EngineFault { fault_id },
                                    )?;
                                }
                                return Err(err);
                            }
                        }
                    }
                    Step::RunAgent { node, visit, .. } => {
                        let events = self.events_for_run(run_id)?;
                        match Box::pin(crate::exec_loop::session::execute_run_agent(
                            self,
                            run_id,
                            &active_state,
                            &events,
                            &active_checked,
                            node,
                            visit,
                        ))
                        .await
                        {
                            Ok(paused) => waited = paused,
                            Err(err) => {
                                if self.is_shutdown_err(&err) {
                                    return Ok(());
                                }
                                if self.fold_run_state(run_id)?.status == RunStatus::Running {
                                    let fault_id = err
                                        .rule
                                        .clone()
                                        .unwrap_or_else(|| "agent_execution".to_string());
                                    crate::exec_loop::judge::emit_run_stopped(
                                        self,
                                        run_id,
                                        StopReason::EngineFault { fault_id },
                                    )?;
                                }
                                return Err(err);
                            }
                        }
                    }
                    Step::RunTasks { node, visit, .. } => {
                        let events = self.events_for_run(run_id)?;
                        match Box::pin(crate::exec_loop::tasks::execute_run_tasks(
                            self,
                            run_id,
                            &active_state,
                            &events,
                            &active_checked,
                            node,
                            visit,
                        ))
                        .await
                        {
                            Ok(paused) => waited = paused,
                            Err(err) => {
                                if self.is_shutdown_err(&err) {
                                    return Ok(());
                                }
                                if self.fold_run_state(run_id)?.status == RunStatus::Running {
                                    let fault_id = err
                                        .rule
                                        .clone()
                                        .unwrap_or_else(|| "task_execution".to_string());
                                    crate::exec_loop::judge::emit_run_stopped(
                                        self,
                                        run_id,
                                        StopReason::EngineFault { fault_id },
                                    )?;
                                }
                                return Err(err);
                            }
                        }
                    }
                    Step::OpenGate {
                        node,
                        visit,
                        menu,
                        auto_answer,
                        discarded_auto,
                        ..
                    } => {
                        let expires_at =
                            compute_gate_expires_at(&active_checked, &node, (self.clock)());
                        let gate_approvers =
                            gate_approvers_for_node(&active_checked.workflow, &node);
                        if crate::exec_loop::judge::execute_open_gate(
                            self,
                            crate::exec_loop::judge::OpenGateRequest {
                                run_id,
                                state: &active_state,
                                actor: &actor,
                                node,
                                visit,
                                menu,
                                expires_at,
                                auto_answer,
                                discarded_auto,
                                allowed_approvers: Some(gate_approvers),
                            },
                        )? {
                            waited = true;
                        }
                    }
                    Step::ResolveExpiredDecision {
                        decision, option, ..
                    } => {
                        if let Some(open) = state.open_decisions.get(&decision) {
                            if !self.commit_expiry(run_id, &state, open, Some(&option))? {
                                return Ok(());
                            }
                        }
                    }
                    Step::ReopenGate {
                        gate,
                        from: _,
                        to,
                        menu,
                        auto_by_fit,
                        ..
                    } => {
                        let dec_id = self.next_decision_id();
                        let np = match &active_call_frame {
                            Some((call_path, _)) => NodeId::parse(gate.as_str())
                                .map(|gid| call_path.join(&gid))
                                .unwrap_or_else(|_| NodePath::example()),
                            None => NodePath::parse(gate.as_str())
                                .unwrap_or_else(|_| NodePath::example()),
                        };
                        let gate_approvers = gate_approvers_for_node(&active_checked.workflow, &np);
                        let mut batch = vec![(
                            Actor::engine(),
                            EventBody::DecisionOpened {
                                decision: dec_id.clone(),
                                decision_kind: DecisionKind::Reopen,
                                node: np,
                                menu,
                                commit: Some(state.head_commit.clone()),
                                expires_at: None,
                                parked_session: None,
                                discarded_auto: None,
                                allowed_approvers: Some(gate_approvers),
                            },
                        )];
                        if auto_by_fit {
                            batch.push((
                                Actor::engine(),
                                EventBody::DecisionResolved {
                                    decision: dec_id,
                                    option: to,
                                    text: None,
                                    checked_revision: None,
                                    how: DecisionResolutionHow::Fit,
                                },
                            ));
                        } else {
                            waited = true;
                        }
                        if !self.commit_automatic_decision(run_id, &state, batch)? {
                            return Ok(());
                        }
                    }
                    Step::RouteFailure {
                        from,
                        to,
                        round,
                        rule,
                        ..
                    } => {
                        self.append_next_event(
                            run_id,
                            Actor::engine(),
                            EventBody::NodeRouted {
                                from,
                                to,
                                round,
                                rule,
                            },
                        )?;
                    }
                    Step::OpenFailureDecision {
                        node,
                        failure,
                        menu,
                        ..
                    } => {
                        let dec_id = self.next_decision_id();
                        let decision_kind =
                            if matches!(failure, yunta_domain::event::Failure::Cap { .. }) {
                                DecisionKind::Cap
                            } else {
                                DecisionKind::Failure
                            };
                        if matches!(
                            failure,
                            yunta_domain::event::Failure::Cap {
                                cap: CapKind::Visits,
                                ..
                            }
                        ) {
                            let visit = state.nodes.get(&node).map_or(1, |n| n.visits.max(1));
                            self.append_next_event(
                                run_id,
                                Actor::engine(),
                                EventBody::NodeFailed {
                                    node: node.clone(),
                                    visit,
                                    failure,
                                    retry_at: None,
                                },
                            )?;
                        }
                        self.append_next_event(
                            run_id,
                            Actor::engine(),
                            EventBody::DecisionOpened {
                                decision: dec_id,
                                decision_kind,
                                node,
                                menu,
                                commit: Some(state.head_commit.clone()),
                                expires_at: None,
                                parked_session: None,
                                discarded_auto: None,
                                allowed_approvers: None,
                            },
                        )?;
                        waited = true;
                    }
                    Step::DeliveryJudge {
                        step,
                        commit,
                        delivery_point,
                    } => {
                        let events = self.events_for_run(run_id)?;
                        // Enforce all enclosing workflows' invariants before any child `pull_request`
                        // (normal or standby), failing closed if an enclosing frame cannot rehydrate.
                        // Child `shows: [changes]` gates and `sub/end` judge only the child's own
                        // invariants and never satisfy `delivered_pr_judged_commits` or root judgment.
                        let mut extra_invariant_plans: Vec<(String, Workflow)> = Vec::new();
                        let mut includes_enclosing_invariants = active_call_frame.is_none();
                        if let Some((ref call_path, _)) = active_call_frame {
                            let is_child_pr = delivery_point
                                .rsplit_once('/')
                                .and_then(|(_, leaf)| NodeId::parse(leaf).ok())
                                .and_then(|nid| active_checked.workflow.nodes.get(&nid))
                                .is_some_and(|n| matches!(n.kind, NodeKind::PullRequest(_)));
                            if is_child_pr {
                                includes_enclosing_invariants = true;
                                extra_invariant_plans
                                    .push((String::new(), checked.workflow.clone()));
                                let mut outer: Vec<(&NodePath, &ActiveCallFrame)> = state
                                    .active_calls
                                    .iter()
                                    .filter(|(p, _)| call_path.strip_prefix(p).is_some())
                                    .collect();
                                outer.sort_by_key(|(_, f)| f.call_depth);
                                for (op, of) in outer {
                                    let Some(oc) =
                                        self.checked_workflow_for_call(run_id, &state, op, of)
                                    else {
                                        crate::exec_loop::judge::emit_run_stopped(
                                            self,
                                            run_id,
                                            StopReason::EngineFault {
                                                fault_id: "call_rehydration".into(),
                                            },
                                        )?;
                                        return Err(ProtocolError::new(
                                            ErrorCode::Internal,
                                            Some("call_rehydration"),
                                            format!(
                                                "cannot rehydrate enclosing workflow `{}` at `{op}` for delivery judgment",
                                                of.workflow
                                            ),
                                        ));
                                    };
                                    extra_invariant_plans
                                        .push((op.as_str().to_string(), oc.workflow));
                                }
                            }
                        }
                        // On root delivery/publication or child PR publication, also enforce
                        // invariants from every completed, non-evicted, active-walk (or standby)
                        // sub-workflow across all nesting depths (matching merge-queue rejudgment).
                        if includes_enclosing_invariants {
                            match crate::exec_loop::tasks::completed_invariants(
                                self, &state, &events, &checked,
                            ) {
                                Ok(invariants) => extra_invariant_plans.extend(invariants),
                                Err(error) => {
                                    crate::exec_loop::judge::emit_run_stopped(
                                        self,
                                        run_id,
                                        StopReason::EngineFault {
                                            fault_id: "call_rehydration".into(),
                                        },
                                    )?;
                                    return Err(ProtocolError::new(
                                        ErrorCode::Internal,
                                        Some("call_rehydration"),
                                        error,
                                    ));
                                }
                            }
                        }
                        if crate::exec_loop::judge::execute_delivery_judge(
                            self,
                            crate::exec_loop::judge::DeliveryJudgeRequest {
                                run_id,
                                state: &active_state,
                                events: &events,
                                checked: &active_checked,
                                call_path: active_call_frame.as_ref().map(|(p, _)| p),
                                extra_invariant_plans: &extra_invariant_plans,
                                includes_enclosing_invariants,
                                step,
                                commit,
                                delivery_point,
                            },
                        )
                        .await?
                        {
                            waited = true;
                        }
                    }
                    Step::OpenPullRequest { node, visit, .. } => {
                        crate::exec_loop::judge::execute_open_pull_request(
                            self,
                            run_id,
                            &state,
                            &active_state,
                            &active_checked,
                            node,
                            visit,
                        )
                        .await?;
                    }
                    Step::Finish { outcome, .. } => {
                        if let Some((ref call_path, ref frame)) = active_call_frame {
                            if let Err(err) = self.finish_active_call(
                                run_id,
                                call_path,
                                frame,
                                &active_state,
                                &active_checked,
                            ) {
                                if self.is_shutdown_err(&err) {
                                    return Ok(());
                                }
                                if self.fold_run_state(run_id)?.status == RunStatus::Running {
                                    let fault_id = err
                                        .rule
                                        .clone()
                                        .unwrap_or_else(|| "call_completion".to_string());
                                    crate::exec_loop::judge::emit_run_stopped(
                                        self,
                                        run_id,
                                        StopReason::EngineFault { fault_id },
                                    )?;
                                }
                                return Err(err);
                            }
                            if let Ok(mut map) = self.run_workflows.lock() {
                                map.remove(run_id);
                            }
                            let Some(refreshed) = self.checked_workflow_for_run(run_id) else {
                                crate::exec_loop::judge::emit_run_stopped(
                                    self,
                                    run_id,
                                    StopReason::EngineFault {
                                        fault_id: "workflow_rehydration".into(),
                                    },
                                )?;
                                return Err(ProtocolError::new(
                                    ErrorCode::Internal,
                                    Some("workflow_rehydration"),
                                    "cannot rehydrate root workflow after call completion",
                                ));
                            };
                            checked = refreshed;
                            break_to_outer = true;
                        } else {
                            crate::exec_loop::judge::execute_finish_run(
                                self, run_id, &state, outcome,
                            )?;
                            finished = true;
                            waited = true;
                        }
                    }
                    Step::ProvisionEnv {
                        step,
                        node,
                        env_name,
                    } => {
                        let tree = self.resolve_tree_for_run(run_id);
                        let provisioned = match self.run_launch_config(&state) {
                            Ok(launch_config) => {
                                crate::environments::execute_provision_env(
                                    self,
                                    run_id,
                                    &launch_config,
                                    &env_name,
                                    &tree,
                                    &step,
                                )
                                .await
                            }
                            Err(err) => Err(err.into()),
                        };
                        match provisioned {
                            Ok(_) => {}
                            // The environment serves the node about to start: a seed whose
                            // launch is refused fails that node's visit, and its failure route
                            // or decision follows.
                            Err(crate::refusal::LaunchFailure::Refused(issue)) => {
                                let visit = state.nodes.get(&node).map_or(1, |n| n.visits + 1);
                                self.append_next_event(
                                    run_id,
                                    Actor::engine(),
                                    EventBody::NodeFailed {
                                        node,
                                        visit,
                                        failure: yunta_domain::event::Failure::LaunchRefused {
                                            issues: vec![issue],
                                        },
                                        retry_at: None,
                                    },
                                )?;
                            }
                            Err(crate::refusal::LaunchFailure::Engine(err)) => return Err(err),
                        }
                    }
                    Step::ReleaseEnv { env_name, .. } => {
                        crate::environments::execute_release_env(
                            self,
                            run_id,
                            &env_name,
                            "run_completed",
                        )
                        .await?;
                    }
                    Step::CheckpointToBlob { .. } => {}
                }
                if waited || break_to_outer {
                    break;
                }
            }
            if waited {
                settled = true;
                break;
            }
        }
        if !settled
            && !finished
            && !self.is_shutting_down()
            && self.fold_run_state(run_id)?.status == RunStatus::Running
        {
            crate::exec_loop::judge::emit_run_stopped(
                self,
                run_id,
                StopReason::EngineFault {
                    fault_id: "driver_iteration_limit".into(),
                },
            )?;
            return Err(ProtocolError::new(
                ErrorCode::Internal,
                Some("driver_iteration_limit"),
                format!(
                    "run `{run_id}` exceeded driver iteration ceiling ({max_driver_iters}) without settling"
                ),
            ));
        }
        if finished {
            // best-effort: persist the terminal folded RunState snapshot after finishing.
            let _ = self.fold_run_state(run_id);
        }
        Ok(())
    }

    /// Runs an arbitrary diagnostic command inside the project's OS sandbox (`box.run`).
    pub async fn box_run(&self, command: &[String]) -> Result<BoxRunResult, ProtocolError> {
        self.box_run_with_provider(command, None, !self.is_remote_mode(), self.is_remote_mode())
            .await
    }

    /// Runs a diagnostic command inside the project's OS sandbox, optionally applying a
    /// provider's network gateway confinement and CA bundle without injecting any secrets or
    /// host credential directories.
    pub async fn box_run_with_provider(
        &self,
        command: &[String],
        provider: Option<&str>,
        allow_person: bool,
        is_remote: bool,
    ) -> Result<BoxRunResult, ProtocolError> {
        let Some(shell_cmd) = (!command.is_empty()).then(|| command.join(" ")) else {
            return Err(ProtocolError::invalid(
                "empty_command",
                "pass a command after `--`",
            ));
        };
        let cfg = Config {
            run: self.load_config_scoped(allow_person).run,
            host: self.resolve_host_config(HostProjectLayer::Live, allow_person)?,
        };
        if let Some(violation) = cfg
            .host
            .gateway_violations
            .iter()
            .find(|v| v.project_scoped)
        {
            return Err(ProtocolError::refused(
                &violation.rule,
                violation.message.clone(),
            ));
        }
        let cmd_policy = yunta_domain::shell::CompiledCommandPolicy::compile(
            &cfg.run.permissions.commands_allow,
            &cfg.run.permissions.commands_deny,
        )
        .map_err(|e| ProtocolError::invalid("command_policy", e))?;
        if let yunta_domain::shell::CommandPolicyVerdict::Deny(reason) =
            cmd_policy.evaluate(&shell_cmd)
        {
            return Err(ProtocolError::refused("command_policy_denied", reason));
        }
        let active_policy = self.active_policy();
        if let Some(ref org) = active_policy {
            if org.sandbox_external_forbid && self.external_sandbox {
                return Err(ProtocolError::new(
                    ErrorCode::Refused,
                    Some("policy_sandbox_external"),
                    "organization policy forbids running on a machine declaring `sandbox: external`",
                ));
            }
            for req_guard in &org.guards_required {
                let in_guards = cfg
                    .run
                    .guards
                    .iter()
                    .any(|g| g.as_str() == req_guard.as_str());
                let in_cmds = cfg
                    .run
                    .commands
                    .keys()
                    .any(|k| k.as_str() == req_guard.as_str());
                if !in_guards || !in_cmds {
                    return Err(ProtocolError::new(
                        ErrorCode::Refused,
                        Some("policy_guards_required"),
                        format!(
                            "organization policy requires guard `{req_guard}` to be declared in `guards:` and `commands:`"
                        ),
                    ));
                }
            }
        }

        let Some(backend) = yunta_domain::launch::SandboxBackend::on_host(self.external_sandbox)
        else {
            return Err(sandbox_unavailable());
        };

        // Short per-invocation directory under `<data_dir>/b/` keeps Unix socket paths well under 96 B.
        let box_root = self.data_dir.join("b");
        tokio::fs::create_dir_all(&box_root).await.map_err(io_err)?;
        let box_temp = tempfile::Builder::new()
            .prefix("r")
            .tempdir_in(&box_root)
            .map_err(io_err)?;
        let sess_dir = box_temp.path().to_path_buf();
        let ca_bundle = crate::trust::load_ca_bundle(
            &cfg.host,
            &self.host_paths,
            &self.data_dir,
            &[&self.project_root],
        )
        .map_err(|err| crate::refusal::launch_refusal(err, is_remote))?;

        let mut denied_loopback_ports = self.all_denied_loopback_ports();
        let mut network: Option<crate::exec_loop::confinement::ProviderNetwork> = None;
        let mut base_url: Option<(String, String)> = None;
        if let Some(raw_provider) = provider.map(str::trim).filter(|s| !s.is_empty()) {
            let pid = yunta_domain::id::ProviderId::parse(raw_provider).map_err(|_| {
                crate::refusal::launch_refusal(
                    yunta_domain::launch::ProviderIssue::UnknownProvider {
                        provider: raw_provider.to_string(),
                    },
                    is_remote,
                )
            })?;
            // The command runs no CLI, so only the provider's network can refuse it: the
            // provider, its gateway and the policy over them, never its binary or login.
            let builtin_gateway = self.builtin_gateway();
            let request = yunta_providers::launch::ProviderRequest {
                provider: &pid,
                config: &cfg,
                loads: yunta_domain::config::LoadsPolicy::Run,
                state_access: yunta_providers::launch::StateAccess::ReadOnly,
                host_paths: &self.host_paths,
                data_dir: &self.data_dir,
                backend,
                remote: is_remote,
                policy: active_policy.as_ref(),
                denied_loopback_ports: &denied_loopback_ports,
                builtin_gateway: builtin_gateway.as_ref(),
                ca_bundle: ca_bundle.clone(),
            };
            let resolved =
                crate::exec_loop::gateway::resolve_network_reading_gateway_source(&request)
                    .await
                    .map_err(|issues| crate::refusal::provider_refusal(issues, is_remote))?;
            let bound = crate::exec_loop::confinement::bind_provider_network(
                &sess_dir,
                &resolved,
                Some(&yunta_domain::workflow::NetworkSpec::None),
                &cfg,
                &[],
                self.external_sandbox,
                active_policy.as_ref(),
            )
            .await
            .map_err(|failure| match failure {
                crate::refusal::LaunchFailure::Refused(issue) => {
                    crate::refusal::launch_refusal(issue, is_remote)
                }
                crate::refusal::LaunchFailure::Engine(err) => err,
            })?;
            denied_loopback_ports.clone_from(&resolved.denied_loopback_ports);
            base_url = resolved.command_base_url();
            network = Some(bound);
        }

        static BOX_RUN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let box_seq = BOX_RUN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let process_mark = ProcessMark::new(&self.data_dir, &format!("box-run-{box_seq}"));

        let proxy_ep = network
            .as_ref()
            .and_then(|n| n.proxy.as_ref())
            .map(|p| p.endpoint().clone());
        let built = crate::exec_loop::confinement::build_command_confinement(
            &crate::exec_loop::confinement::CommandConfinementInput {
                tree: &self.project_root,
                project_root: &self.project_root,
                data_dir: &self.data_dir,
                session_dir: &sess_dir,
                process_mark: &process_mark,
                step_id: Some("box-run"),
                writable_tree: true,
                config: &cfg,
                secrets: &BTreeMap::new(),
                proxy: proxy_ep.as_ref(),
                external_sandbox: self.external_sandbox,
                helper_binary: crate::exec_loop::confinement::resolve_helper_binary(),
                host_paths: &self.host_paths,
            },
        )
        .map_err(io_err);
        let built = match built {
            Ok(mut c) => ca_bundle
                .stage(&sess_dir, &mut c)
                .await
                .map(|()| c)
                .map_err(|err| crate::refusal::launch_refusal(err, is_remote)),
            Err(err) => Err(err),
        };
        let mut conf = match built {
            Ok(c) => c,
            Err(err) => {
                if let Some(network) = network {
                    network.close().await;
                }
                return Err(err);
            }
        };
        conf.denied_loopback_ports = denied_loopback_ports;
        if let Some(network) = network.as_mut() {
            conf.pinned_loopback = std::mem::take(&mut network.pinned_loopback);
        }
        if let Some((variable, url)) = base_url {
            conf.env.insert(variable, url);
        }

        let mut redaction_vals = self.collect_redaction_secrets();
        redaction_vals.extend(
            network
                .iter()
                .filter_map(|n| n.proxy.as_ref())
                .flat_map(yunta_sandbox::proxy::EgressProxy::redaction_values),
        );
        let redaction_patterns = active_policy
            .as_ref()
            .map_or(&[][..], |p| p.redaction_patterns.as_slice());
        let redactor =
            yunta_sandbox::env::SecretRedactor::with_patterns(redaction_vals, redaction_patterns);
        let run_res = run_confined_command(
            &conf,
            &shell_cmd,
            &process_mark,
            Duration::from_secs(COMMAND_NODE_TIMEOUT_SECS),
            crate::exec_loop::effective_inline_limit(&cfg.run),
            &redactor,
        )
        .await;
        if let Some(network) = network {
            network.close().await;
        }
        let out = run_res
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("box_run"), e.to_string()))?;
        Ok(BoxRunResult {
            exit_code: out.exit_code,
            stdout: out.stdout,
            stderr: out.stderr,
            backend: backend.as_str().to_string(),
        })
    }

    /// Leaves or retracts a person's note on an open non-external `gate` decision.
    pub fn note_decision(
        &self,
        params: &DecisionNoteParams,
        actor: Actor,
    ) -> Result<DecisionView, ProtocolError> {
        self.note_decision_batch(std::slice::from_ref(params), actor)
    }

    /// Validates all preconditions for a batch of gate notes without mutating state or blobs,
    /// used before consuming single-use delegated bridge replay keys.
    pub fn validate_note_decision_batch(
        &self,
        notes: &[DecisionNoteParams],
    ) -> Result<(), ProtocolError> {
        let Some(first) = notes.first() else {
            return Err(ProtocolError::invalid(
                "empty_note_batch",
                "at least one note is required",
            ));
        };
        for note in notes.iter().skip(1) {
            if note.run_id != first.run_id || note.decision_id != first.decision_id {
                return Err(ProtocolError::invalid(
                    "mixed_note_batch",
                    "all notes in an atomic batch must target the same run and decision",
                ));
            }
        }
        let events = self.events_for_run(&first.run_id)?;
        let mut state = RunState::default();
        let mut ever_opened = false;
        for ev in &events {
            if matches!(
                &ev.body,
                EventBody::DecisionOpened { decision, .. } if decision == &first.decision_id
            ) {
                ever_opened = true;
            }
            state = fold(state, ev);
        }
        if !ever_opened {
            return Err(ProtocolError::not_found(
                "decision",
                first.decision_id.as_str(),
            ));
        }
        if state.status.is_final() {
            return Err(ProtocolError::refused(
                "run_closed",
                "cannot leave a note on a finished or closed run",
            ));
        }
        let Some(open_dec) = state.open_decisions.get(&first.decision_id) else {
            return Err(ProtocolError::refused(
                "decision_not_open",
                "notes are accepted only on open gate decisions",
            ));
        };
        if open_dec.kind != DecisionKind::Gate {
            return Err(ProtocolError::refused(
                "not_a_gate",
                "notes are accepted only on `gate` decisions",
            ));
        }
        let wf = self.workflow_for_node_path(&first.run_id, &events, &open_dec.node);
        if open_dec.node.parent().is_some() && wf.is_none() {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("missing_call_workflow"),
                format!(
                    "cannot validate notes on child gate `{}` because its recorded sub-workflow definition is unavailable",
                    open_dec.node
                ),
            ));
        }
        let mut shown_count: usize = 0;
        if let Some(w) = &wf {
            if let Some(n) = w.nodes.get(&open_dec.node.leaf()) {
                if let NodeKind::Gate(g) = &n.kind {
                    if g.external.is_some() {
                        return Err(ProtocolError::refused(
                            "external_gate_no_notes",
                            "external gates do not accept notes; comment on the pull request instead",
                        ));
                    }
                    shown_count = g.shows.len();
                }
            }
        }
        let (current_view, slot_ctx) = crate::projection::project_decision_view_with_slots(
            &first.run_id,
            &first.decision_id,
            &events,
            wf.as_ref(),
            self.blobs.as_ref(),
        )?;
        let diff_files = decision_diff_files(&first.decision_id, &events, self.blobs.as_ref());
        let finding_ids: Vec<&str> = current_view
            .findings
            .iter()
            .map(|f| f.id.as_str())
            .collect();
        for params in notes {
            let (part_plan, part_proofs, part_task_proofs) = crate::projection::resolve_part_docs(
                &params.part,
                current_view.plan.as_ref(),
                &current_view.proof_files,
                &slot_ctx.default_task_proof_files,
                &slot_ctx.shown_slots,
            );
            crate::notes::validate_part_exists_with_task_proofs(
                &params.part,
                part_plan,
                part_proofs,
                Some(part_task_proofs),
                &diff_files,
                Some(&finding_ids),
                Some(shown_count),
            )?;
            let _extracted = crate::notes::extract_passage_with_task_proofs(
                &params.part,
                params.passage,
                part_plan,
                part_proofs,
                Some(part_task_proofs),
                &diff_files,
            )?;
        }
        Ok(())
    }

    /// Validates and commits a batch of notes on one open non-external `gate` decision
    /// atomically: if any note fails passage/anchor validation, zero notes are appended.
    pub fn note_decision_batch(
        &self,
        notes: &[DecisionNoteParams],
        actor: Actor,
    ) -> Result<DecisionView, ProtocolError> {
        let Some(first) = notes.first() else {
            return Err(ProtocolError::invalid(
                "empty_note_batch",
                "at least one note is required",
            ));
        };
        for note in notes.iter().skip(1) {
            if note.run_id != first.run_id || note.decision_id != first.decision_id {
                return Err(ProtocolError::invalid(
                    "mixed_note_batch",
                    "all notes in an atomic batch must target the same run and decision",
                ));
            }
        }

        /// Maximum compare-and-swap retry attempts for concurrent note batches on an open gate.
        const MAX_NOTE_BATCH_CAS_ATTEMPTS: usize = 3;

        for _attempt in 0..MAX_NOTE_BATCH_CAS_ATTEMPTS {
            let events = self.events_for_run(&first.run_id)?;
            let expected_last_seq = events.last().map_or(0, |e| e.seq.get());
            let mut state = RunState::default();
            let mut ever_opened = false;
            for ev in &events {
                if matches!(
                    &ev.body,
                    EventBody::DecisionOpened { decision, .. } if decision == &first.decision_id
                ) {
                    ever_opened = true;
                }
                state = fold(state, ev);
            }
            if !ever_opened {
                return Err(ProtocolError::not_found(
                    "decision",
                    first.decision_id.as_str(),
                ));
            }
            if state.status.is_final() {
                return Err(ProtocolError::refused(
                    "run_closed",
                    "cannot leave a note on a finished or closed run",
                ));
            }
            let Some(open_dec) = state.open_decisions.get(&first.decision_id) else {
                return Err(ProtocolError::refused(
                    "decision_not_open",
                    "notes are accepted only on open gate decisions",
                ));
            };
            if open_dec.kind != DecisionKind::Gate {
                return Err(ProtocolError::refused(
                    "not_a_gate",
                    "notes are accepted only on `gate` decisions",
                ));
            }
            let wf = self.workflow_for_node_path(&first.run_id, &events, &open_dec.node);
            if open_dec.node.parent().is_some() && wf.is_none() {
                return Err(ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("missing_call_workflow"),
                    format!(
                        "cannot leave notes on child gate `{}` because its recorded sub-workflow definition is unavailable",
                        open_dec.node
                    ),
                ));
            }
            let mut shown_count: usize = 0;
            if let Some(w) = &wf {
                if let Some(n) = w.nodes.get(&open_dec.node.leaf()) {
                    if let NodeKind::Gate(g) = &n.kind {
                        if g.external.is_some() {
                            return Err(ProtocolError::refused(
                                "external_gate_no_notes",
                                "external gates do not accept notes; comment on the pull request instead",
                            ));
                        }
                        shown_count = g.shows.len();
                    }
                }
            }

            let (current_view, slot_ctx) = crate::projection::project_decision_view_with_slots(
                &first.run_id,
                &first.decision_id,
                &events,
                wf.as_ref(),
                self.blobs.as_ref(),
            )?;
            let diff_files = decision_diff_files(&first.decision_id, &events, self.blobs.as_ref());
            let finding_ids: Vec<&str> = current_view
                .findings
                .iter()
                .map(|f| f.id.as_str())
                .collect();

            // Validate every note in the batch before persisting any blob or event.
            for params in notes {
                let (part_plan, part_proofs, part_task_proofs) =
                    crate::projection::resolve_part_docs(
                        &params.part,
                        current_view.plan.as_ref(),
                        &current_view.proof_files,
                        &slot_ctx.default_task_proof_files,
                        &slot_ctx.shown_slots,
                    );
                crate::notes::validate_part_exists_with_task_proofs(
                    &params.part,
                    part_plan,
                    part_proofs,
                    Some(part_task_proofs),
                    &diff_files,
                    Some(&finding_ids),
                    Some(shown_count),
                )?;
                let _extracted = crate::notes::extract_passage_with_task_proofs(
                    &params.part,
                    params.passage,
                    part_plan,
                    part_proofs,
                    Some(part_task_proofs),
                    &diff_files,
                )?;
            }

            let obj_limit = effective_object_size_limit(&state.config);
            let mut items = Vec::with_capacity(notes.len());
            for params in notes {
                let text_digest = if params.text.trim().is_empty() {
                    None
                } else {
                    let d = self
                        .blobs
                        .put(params.text.as_bytes(), obj_limit)
                        .map_err(store_err)?;
                    Some(d)
                };
                items.push((
                    actor.clone(),
                    EventBody::DecisionNoted {
                        decision: params.decision_id.clone(),
                        part: params.part.clone(),
                        passage: params.passage,
                        text: text_digest,
                    },
                ));
            }

            match self.store.append_checked_batch(
                &first.run_id,
                expected_last_seq,
                (self.clock)(),
                items,
            ) {
                Ok(Some(_)) => {
                    self.emit_run_event(&first.run_id);
                    return self.get_decision(&first.run_id, &first.decision_id);
                }
                Ok(None) => return Err(ProtocolError::not_found("run", first.run_id.as_str())),
                Err(StoreError::SequenceMismatch { .. }) => {
                    // Concurrent event landed (possibly resolving the gate); re-validate on fresh state.
                    continue;
                }
                Err(StoreError::RunFinalized { .. }) => {
                    return Err(ProtocolError::refused(
                        "run_closed",
                        "cannot leave a note on a finished or closed run",
                    ));
                }
                Err(err) => return Err(store_err(err)),
            }
        }

        Err(ProtocolError::conflict(
            "concurrent_review_update",
            serde_json::json!({ "decision_id": first.decision_id.as_str() }),
            "concurrent updates changed the review while saving notes; retry",
        ))
    }

    /// Resolves a decision idempotently and resumes the run.
    pub async fn resolve_decision(
        &self,
        params: &DecisionResolveParams,
        actor: Actor,
    ) -> Result<RunView, ProtocolError> {
        self.resolve_decision_checked(params, params.expected_revision, actor)
            .await
    }

    /// Pre-checks gate approver authorization for an open `Gate` or `Reopen` decision without
    /// mutating state (used before committing delegated bridge replay tokens).
    pub fn check_decision_gate_approvers(
        &self,
        run_id: &RunId,
        decision_id: &DecisionId,
        actor_id: &str,
        actor_groups: &[String],
    ) -> Result<(), ProtocolError> {
        let state = self.fold_run_state(run_id)?;
        let Some(open_dec) = state.open_decisions.get(decision_id) else {
            return Ok(());
        };
        self.verify_open_decision_gate_approvers(run_id, open_dec, actor_id, actor_groups)
    }

    fn verify_open_decision_gate_approvers(
        &self,
        run_id: &RunId,
        open_dec: &yunta_domain::fold::OpenDecision,
        actor_id: &str,
        actor_groups: &[String],
    ) -> Result<(), ProtocolError> {
        if !matches!(open_dec.kind, DecisionKind::Gate | DecisionKind::Reopen) {
            return Ok(());
        }
        let approvers: Vec<String> = if let Some(ref persisted) = open_dec.allowed_approvers {
            persisted.clone()
        } else {
            let events = self.events_for_run(run_id)?;
            let Some(wf) = self.workflow_for_node_path(run_id, &events, &open_dec.node) else {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("gate_approver_metadata_unavailable"),
                    format!(
                        "cannot verify approvers for gate `{}` because workflow definition is unavailable",
                        open_dec.node
                    ),
                ));
            };
            match wf.nodes.get(&open_dec.node.leaf()).map(|n| &n.kind) {
                Some(NodeKind::Gate(gate)) => gate.approvers.clone(),
                _ if open_dec.node.as_str()
                    == yunta_domain::ingestion::UNTRUSTED_ENTRY_NODE_PATH =>
                {
                    Vec::new()
                }
                _ => {
                    return Err(ProtocolError::new(
                        ErrorCode::Forbidden,
                        Some("gate_approver_metadata_unavailable"),
                        format!(
                            "cannot verify approvers for gate `{}` because node is missing from workflow",
                            open_dec.node
                        ),
                    ));
                }
            }
        };
        if !actor_matches_gate_approvers(&approvers, actor_id, actor_groups) {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("gate_approver_denied"),
                format!(
                    "actor `{actor_id}` is not an authorized approver for gate `{}` (allowed: {})",
                    open_dec.node,
                    approvers.join(", ")
                ),
            ));
        }
        Ok(())
    }

    /// Resolves a decision with an optional atomic `expected_revision` compare-and-swap
    /// fence enforced directly at the event-store sequence check.
    pub async fn resolve_decision_checked(
        &self,
        params: &DecisionResolveParams,
        expected_revision: Option<u64>,
        actor: Actor,
    ) -> Result<RunView, ProtocolError> {
        self.resolve_decision_checked_with_groups(params, expected_revision, actor, &[])
            .await
    }

    fn already_resolved(
        &self,
        actor: &Actor,
        params: &DecisionResolveParams,
        expected_revision: Option<u64>,
        events: &[Event],
    ) -> Result<bool, ProtocolError> {
        let mut opened_kind: Option<DecisionKind> = None;
        for ev in events {
            match &ev.body {
                EventBody::DecisionOpened {
                    decision,
                    decision_kind,
                    ..
                } if decision == &params.decision_id => {
                    opened_kind = Some(*decision_kind);
                }
                EventBody::DecisionResolved {
                    decision,
                    option,
                    text: existing_text,
                    checked_revision,
                    ..
                } if decision == &params.decision_id => {
                    let same_answer = if option != &params.option {
                        false
                    } else if opened_kind == Some(DecisionKind::Questions) {
                        let candidate_answers = if let Some(qdoc) =
                            load_questions_document_for_decision(
                                self.blobs.as_ref(),
                                events,
                                &params.decision_id,
                            ) {
                            resolve_question_answers(&qdoc, &params.answers).ok()
                        } else {
                            Some(params.answers.clone())
                        };
                        match candidate_answers {
                            Some(answers) => {
                                let candidate_digest = format_resolved_decision_payload(
                                    &answers,
                                    params.text.as_deref(),
                                )
                                .filter(|p| !p.is_empty())
                                .map(|p| Digest::of_bytes(p.as_bytes()));
                                candidate_digest == *existing_text
                            }
                            None => false,
                        }
                    } else {
                        params.answers.is_empty()
                            && format_resolved_decision_payload(
                                &BTreeMap::new(),
                                params.text.as_deref(),
                            )
                            .filter(|p| !p.is_empty())
                            .map(|p| Digest::of_bytes(p.as_bytes()))
                                == *existing_text
                    };
                    // Unversioned equivalent answers are idempotent across authorized callers.
                    let same_answer = same_answer
                        && (expected_revision.is_none()
                            || (actor.kind == ev.actor.kind
                                && actor.id == ev.actor.id
                                && actor.relayed_by == ev.actor.relayed_by));
                    if let Some(expected_rev) = expected_revision {
                        let current_rev = events.last().map_or(0, |e| e.seq.get());
                        if *checked_revision != Some(expected_rev) {
                            return Err(ProtocolError::conflict(
                                "stale_review_revision",
                                serde_json::json!({
                                    "expected_revision": expected_rev,
                                    "current_revision": current_rev,
                                    "resolved_by": ev.actor.id,
                                    "option": option,
                                }),
                                format!(
                                    "decision `{}` was already resolved at revision {current_rev} (expected {expected_rev}); reload before confirming",
                                    params.decision_id
                                ),
                            ));
                        }
                    }
                    if same_answer {
                        return Ok(true);
                    }
                    return Err(ProtocolError::conflict(
                        "decision_already_resolved",
                        serde_json::json!({ "resolved_by": ev.actor.id, "option": option }),
                        format!(
                            "decision `{}` was already answered with `{option}` by `{}`",
                            params.decision_id, ev.actor.id
                        ),
                    ));
                }
                _ => {}
            }
        }

        Ok(false)
    }

    /// Resolves a decision enforcing `GateNode.approvers` against `actor` and `actor_groups`,
    /// an optional atomic `expected_revision` CAS fence, and merge-repair re-approval wiring.
    pub async fn resolve_decision_checked_with_groups(
        &self,
        params: &DecisionResolveParams,
        expected_revision: Option<u64>,
        actor: Actor,
        actor_groups: &[String],
    ) -> Result<RunView, ProtocolError> {
        let mut request = DecisionSubmission::scoped(params.clone());
        request.answer.expected_revision = expected_revision;
        if self.commit_decision(&request, actor.clone(), actor_groups, None, false)? {
            self.drive_run(&params.run_id, actor).await?;
        }
        self.get_run(&params.run_id)
    }

    /// Records the answer and its effects together. Only the winning writer may
    /// continue execution. Stops and equivalent replays need no continuation. A refusal names
    /// no path of the daemon's machine to a `remote` caller.
    pub fn commit_decision(
        &self,
        request: &DecisionSubmission,
        actor: Actor,
        actor_groups: &[String],
        relay_key: Option<String>,
        remote: bool,
    ) -> Result<bool, ProtocolError> {
        let params = &request.answer;
        let expected_revision = params.expected_revision;
        let events = self.events_for_run(&params.run_id)?;
        if self.already_resolved(&actor, params, expected_revision, &events)? {
            return Ok(false);
        }
        let mut state = RunState::default();
        for ev in &events {
            state = fold(state, ev);
        }
        if let Some(expected_rev) = expected_revision {
            if state.last_seq != expected_rev {
                return Err(ProtocolError::conflict(
                    "stale_review_revision",
                    serde_json::json!({
                        "expected_revision": expected_rev,
                        "current_revision": state.last_seq,
                    }),
                    format!(
                        "review changed from revision {expected_rev} to {}; reload and confirm again",
                        state.last_seq
                    ),
                ));
            }
        }
        let open_dec = state
            .open_decisions
            .get(&params.decision_id)
            .ok_or_else(|| ProtocolError::not_found("decision", params.decision_id.as_str()))?
            .clone();

        self.verify_open_decision_gate_approvers(
            &params.run_id,
            &open_dec,
            &actor.id,
            actor_groups,
        )?;

        if !open_dec.menu.is_empty() {
            let found = open_dec.menu.iter().find(|o| o.id == params.option);
            match found {
                None => {
                    return Err(ProtocolError::invalid(
                        "unknown_option",
                        format!("option `{}` is not on this decision menu", params.option),
                    ));
                }
                Some(opt) if !opt.offered => {
                    return Err(ProtocolError::refused(
                        "option_not_offered",
                        opt.withheld_reason
                            .clone()
                            .unwrap_or_else(|| "option is not offered".to_string()),
                    ));
                }
                Some(_) => {}
            }
        }

        if open_dec.kind == DecisionKind::Contest
            && !request.supports_criterion_scopes
            && matches!(params.option.as_str(), "approve" | "approve_base")
            && open_dec
                .menu
                .iter()
                .any(|option| option.offered && option.id.as_str() == "approve_base")
        {
            return Err(ProtocolError::refused(
                "criterion_scopes_required",
                "Use a client that distinguishes waiving the base proof from waiving all checks for this criterion",
            ));
        }
        if open_dec.kind == DecisionKind::Reopen
            && open_dec.parked_session.is_some()
            && params.option.as_str() != "keep"
        {
            self.check_session_reopen(&params.run_id, &state, &open_dec.node, &params.option)?;
        }
        if open_dec.kind != DecisionKind::Questions && !params.answers.is_empty() {
            return Err(ProtocolError::invalid(
                "unexpected_answers",
                "Only a question accepts structured answers",
            ));
        }
        let resolved_answers = if open_dec.kind == DecisionKind::Questions {
            if let Some(qdoc) = load_questions_document_for_decision(
                self.blobs.as_ref(),
                &events,
                &params.decision_id,
            ) {
                resolve_question_answers(&qdoc, &params.answers)?
            } else {
                params.answers.clone()
            }
        } else {
            BTreeMap::new()
        };

        let resolved_payload =
            format_resolved_decision_payload(&resolved_answers, params.text.as_deref());
        let obj_limit = effective_object_size_limit(&state.config);
        let text_digest = match resolved_payload {
            Some(payload) if !payload.is_empty() => Some(
                self.blobs
                    .put(payload.as_bytes(), obj_limit)
                    .map_err(store_err)?,
            ),
            _ => None,
        };

        let cap_grant_spec = if open_dec.kind == DecisionKind::Cap
            && params.option.as_str() == "grant"
        {
            let offered = self.offered_grant(&params.run_id, &state, &events, &open_dec.node)?;
            let notation = offered.cap.notation();
            let amount = match params.text.as_deref().map(str::trim) {
                None | Some("") => offered.amount,
                Some(raw) => notation.parse(raw).map_err(|refusal| {
                    ProtocolError::invalid(
                        "grant_amount",
                        format!(
                            "{refusal}, or none to grant the proposed {}",
                            notation.reading(offered.amount)
                        ),
                    )
                })?,
            };
            self.check_grant_in(
                &params.run_id,
                &state,
                &events,
                offered.cap,
                amount,
                offered.node.as_ref(),
            )?;
            Some((offered.cap, amount, offered.node))
        } else {
            None
        };
        // `rebind` applies what the configuration says now, computed again here: the person may
        // have edited the file since the decision was shown.
        let rebound: Vec<EventBody> = if open_dec.kind == DecisionKind::Failure
            && params.option.as_str() == "rebind"
        {
            let drift = self.live_drift(&params.run_id, &state, &events, &open_dec.node, remote);
            if let Some(refusal) = drift.refusal {
                return Err(refusal);
            }
            drift
                .change
                .into_iter()
                .map(|(runner, config)| EventBody::RunnerRebound { runner, config })
                .collect()
        } else {
            Vec::new()
        };

        let interruption = state.worker_interruptions.get(&params.decision_id);
        let will_stop_run = matches!(open_dec.kind, DecisionKind::Failure | DecisionKind::Cap)
            && params.option.as_str() == "stop";
        let will_close_untrusted_entry = params.option.as_str() == "close"
            && Self::events_have_synthetic_untrusted_entry_decision(&events, &params.decision_id);
        if !will_stop_run && !will_close_untrusted_entry {
            // An answer is checked against the run as that answer leaves it: the runners a
            // `rebind` puts in place are the ones the run goes on with.
            let rebound_state;
            let answered = if rebound.is_empty() {
                &state
            } else {
                let at = (self.clock)();
                let after = events.last().map_or(Seq::FIRST, |last| last.seq.next());
                rebound_state = rebound.iter().fold(state.clone(), |state, body| {
                    fold(
                        state,
                        &Event {
                            run: params.run_id.clone(),
                            seq: after,
                            at,
                            actor: actor.clone(),
                            body: body.clone(),
                        },
                    )
                });
                &rebound_state
            };
            self.validate_run_continuation_policy(&params.run_id, answered)?;
        }

        let resolved_body = EventBody::DecisionResolved {
            decision: params.decision_id.clone(),
            option: params.option.clone(),
            text: text_digest,
            checked_revision: Some(state.last_seq),
            how: DecisionResolutionHow::Person,
        };
        // The last answer unblocks scheduling. Make its grant or waiver visible
        // in the same transaction so another driver cannot observe half a reply.
        let mut batch = vec![(actor.clone(), resolved_body)];
        match open_dec.kind {
            DecisionKind::Gate => {
                if will_close_untrusted_entry {
                    batch.push((actor.clone(), EventBody::RunClosed));
                } else {
                    let chosen_opt = open_dec.menu.iter().find(|o| o.id == params.option);
                    let chosen_routes_back = chosen_opt.is_some_and(|o| o.to.is_some());

                    // When a gate showing `findings` resolves to an option without `to`,
                    // settle every currently open finding cleanly in the event log.
                    if !chosen_routes_back && !state.open_findings.is_empty() {
                        let shows_findings = self
                            .workflow_for_node_path(&params.run_id, &events, &open_dec.node)
                            .and_then(|wf| wf.nodes.get(&open_dec.node.leaf()).cloned())
                            .is_some_and(|wf_node| match wf_node.kind {
                                yunta_domain::workflow::NodeKind::Gate(g) => g
                                    .shows
                                    .iter()
                                    .any(|r| r.kind == yunta_domain::workflow::ReadKind::Findings),
                                _ => false,
                            });
                        if shows_findings {
                            for fid in state.open_findings.keys() {
                                batch.push((
                                    actor.clone(),
                                    EventBody::FindingSettled {
                                        id: fid.clone(),
                                        how: format!("gate:{}:{}", open_dec.node, params.option),
                                    },
                                ));
                            }
                        }
                    }

                    batch.extend(Self::gate_completion(
                        &state,
                        &open_dec,
                        &params.option,
                        "gate",
                    ));
                }
            }
            DecisionKind::Scope => {
                let sess = open_dec
                    .parked_session
                    .clone()
                    .unwrap_or_else(SessionId::example);
                batch.push((
                    actor.clone(),
                    EventBody::ScopeDecided {
                        decision: Some(params.decision_id.clone()),
                        session: sess,
                        granted: params.option.as_str() == "approve",
                        by: actor.id.clone(),
                    },
                ));
            }
            DecisionKind::Contest => {
                let open_idx = events
                    .iter()
                    .rposition(|ev| {
                        matches!(
                            &ev.body,
                            EventBody::DecisionOpened { decision, .. }
                                if decision == &params.decision_id
                        )
                    })
                    .unwrap_or(events.len());
                let requests = events.get(..open_idx).unwrap_or_default();
                let contested_crit = requests
                    .iter()
                    .rev()
                    .find_map(|ev| match &ev.body {
                        EventBody::CriterionContested {
                            node,
                            criterion,
                            decision: Some(id),
                            ..
                        } if node == &open_dec.node && id == &params.decision_id => {
                            Some(criterion.clone())
                        }
                        _ => None,
                    })
                    .or_else(|| {
                        // A request without an ID can only own its immediately following decision.
                        match &requests.last()?.body {
                            EventBody::CriterionContested {
                                node,
                                criterion,
                                decision: None,
                                ..
                            } if node == &open_dec.node => Some(criterion.clone()),
                            _ => None,
                        }
                    });
                if params.option.as_str() != "deny"
                    && (contested_crit.is_none()
                        || events.iter().skip(open_idx).any(|ev| {
                            matches!(
                                ev.body,
                                EventBody::DocumentAccepted {
                                    doc_kind: yunta_domain::document::DocumentKind::Tasks
                                        | yunta_domain::document::DocumentKind::Spec,
                                    ..
                                }
                            )
                        }))
                {
                    return Err(ProtocolError::refused("stale_criterion", "The proof or plan changed. Review the current criterion before granting an exception."));
                }
                batch.push((
                    actor.clone(),
                    EventBody::ContestResolved {
                        decision: params.decision_id.clone(),
                        accepted_criterion: matches!(
                            params.option.as_str(),
                            "approve" | "approve_base"
                        )
                        .then_some(contested_crit)
                        .flatten(),
                    },
                ));
            }
            _ => {}
        }
        if let Some(binding) = interruption.filter(|_| will_stop_run) {
            // Stop postpones the choice. Keep a fresh question bound to the
            // same effect so resume can neither run it silently nor strand it.
            let step = yunta_domain::cluster::worker_step_history(&events);
            let digest = step.interruption.and_then(|(_, digest)| digest).cloned();
            batch.extend(self.worker_interruption_decision(
                open_dec.node.clone(),
                binding.lease_epoch.0,
                binding.checkpoint_digest.clone(),
                digest,
            ));
        }
        if will_stop_run {
            let reason = if open_dec.kind == DecisionKind::Cap {
                let cap = events
                    .iter()
                    .rev()
                    .find_map(|ev| match &ev.body {
                        EventBody::NodeFailed {
                            node,
                            failure: yunta_domain::event::Failure::Cap { cap, .. },
                            ..
                        } if node == &open_dec.node => Some(*cap),
                        _ => None,
                    })
                    .unwrap_or(CapKind::Tokens);
                StopReason::Cap { cap }
            } else {
                StopReason::Person
            };
            if !state.active_leases.is_empty() {
                let tree = self
                    .run_worktree_path(&params.run_id)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| format!("run-{}", params.run_id));
                for lease_id in &state.active_leases {
                    batch.push((
                        Actor::engine(),
                        EventBody::TreeReleased {
                            lease_id: lease_id.clone(),
                            tree: tree.clone(),
                        },
                    ));
                }
            }
            if self.try_stop_and_fence(
                &params.run_id,
                actor.clone(),
                reason,
                &events,
                batch,
                relay_key,
            )? {
                self.release_all_leases_for_run(&params.run_id);
            } else if !self.already_resolved(
                &actor,
                params,
                expected_revision,
                &self.events_for_run(&params.run_id)?,
            )? {
                return Err(ProtocolError::new(
                    ErrorCode::Conflict,
                    Some("stale_review_revision"),
                    "review changed concurrently before stop",
                ));
            }
            return Ok(false);
        }
        if let Some((cap, amount, node)) = cap_grant_spec {
            batch.push((
                actor.clone(),
                EventBody::GrantRecorded { cap, amount, node },
            ));
        }
        batch.extend(rebound.into_iter().map(|body| (actor.clone(), body)));
        if open_dec.kind == DecisionKind::Failure
            || (open_dec.kind == DecisionKind::Reopen && params.option.as_str() != "keep")
        {
            let rule = if open_dec.kind == DecisionKind::Failure {
                "failure"
            } else {
                "reopen"
            };
            if let Some(route) = Self::decision_route(&state, &open_dec, &params.option, rule) {
                batch.push(route);
            }
        }
        {
            let expected_rev = state.last_seq;
            let at = (self.clock)();
            let enqueue = if let Some(binding) = interruption.filter(|_| {
                open_dec.kind == DecisionKind::Failure && params.option.as_str() == "retry"
            }) {
                let row = self
                    .store
                    .get_worker_lease_row(params.run_id.as_str())
                    .map_err(store_err)?
                    .filter(|row| row.lease_epoch == binding.lease_epoch.0)
                    .ok_or_else(|| {
                        ProtocolError::refused(
                            "stale_lease",
                            "worker retry no longer matches the interrupted lease",
                        )
                    })?;
                let spec = row
                    .work_spec_json
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()
                    .map_err(|_| {
                        ProtocolError::refused(
                            "invalid_work_spec",
                            "the interrupted work specification is unreadable",
                        )
                    })?;
                let step = yunta_domain::cluster::worker_step_history(&events);
                if step
                    .interruption
                    .is_none_or(|(id, _)| id != &params.decision_id)
                    || !step.permits_spec(spec.as_ref())
                {
                    return Err(ProtocolError::refused(
                        "invalid_work_spec",
                        "retry does not match the interrupted work",
                    ));
                }
                Some(self.worker_recovery_row(&row, at.as_millis())?)
            } else {
                None
            };
            let admission = self.decision_admission(&state, &batch);
            let appended = self.store.append_decision_batch(
                &params.run_id,
                expected_rev,
                at,
                batch,
                enqueue,
                admission,
                relay_key,
            );
            match appended {
                Ok(Some(_)) => self.emit_run_event(&params.run_id),
                Ok(None) => return Err(ProtocolError::not_found("run", params.run_id.as_str())),
                Err(StoreError::SequenceMismatch { .. } | StoreError::RunFinalized { .. })
                    if self.already_resolved(
                        &actor,
                        params,
                        expected_revision,
                        &self.events_for_run(&params.run_id)?,
                    )? =>
                {
                    return Ok(false);
                }
                Err(StoreError::SequenceMismatch { expected, .. }) => {
                    let current = expected.saturating_sub(1);
                    return Err(ProtocolError::conflict(
                        "stale_review_revision",
                        serde_json::json!({
                            "expected_revision": expected_rev,
                            "current_revision": current,
                        }),
                        format!(
                            "review changed concurrently from revision {expected_rev} to {current}; reload and confirm again"
                        ),
                    ));
                }
                Err(err) => return Err(store_err(err)),
            }
        }

        if open_dec.kind == DecisionKind::Gate
            && open_dec.node.as_str() == "approve-repair"
            && params.option.as_str() == "approve"
        {
            if let Some(item_id) = state.merge_repair_item_id.as_deref() {
                let run_project_id = self
                    .store
                    .get_run_project(params.run_id.as_str())
                    .ok()
                    .flatten()
                    .or_else(|| state.spend_project.clone())
                    .unwrap_or_else(|| "default".to_string());
                if let Ok(Some(item)) = self.store.get_merge_queue_item(item_id) {
                    let authentic_repair = item.project_id == run_project_id
                        && item.repair_run_id.as_deref() == Some(params.run_id.as_str())
                        && item.state == yunta_domain::merge_queue::MergeQueueItemState::Repairing
                        && !state.head_commit.is_empty()
                        && state.head_commit != state.base_sha;
                    if authentic_repair {
                        // best-effort: record fresh human approval for the engine-bound repair commit.
                        let _ = self.merge_queue_record_human_approval(
                            item_id,
                            &state.head_commit,
                            &actor.id,
                        );
                    }
                }
            }
        }
        Ok(!will_close_untrusted_entry)
    }

    /// Returns `true` only when `decision_id` is the synthetic pre-agent entry gate
    /// opened directly after `RunCreated` at sequence 2 for an untrusted ingested work item.
    pub fn is_synthetic_untrusted_entry_decision(
        &self,
        run_id: &RunId,
        decision_id: &DecisionId,
    ) -> Result<bool, ProtocolError> {
        let events = self.events_for_run(run_id)?;
        Ok(Self::events_have_synthetic_untrusted_entry_decision(
            &events,
            decision_id,
        ))
    }

    fn events_have_synthetic_untrusted_entry_decision(
        events: &[Event],
        decision_id: &DecisionId,
    ) -> bool {
        let [first, second, ..] = events else {
            return false;
        };
        let is_ingested_run = matches!(
            &first.body,
            EventBody::RunCreated {
                work_item_fingerprint: Some(_),
                ..
            }
        );
        if !is_ingested_run || first.seq.get() != 1 || second.seq.get() != 2 {
            return false;
        }
        let EventBody::DecisionOpened {
            decision,
            decision_kind: DecisionKind::Gate,
            node,
            menu,
            commit: None,
            ..
        } = &second.body
        else {
            return false;
        };
        let [first_opt, second_opt] = menu.as_slice() else {
            return false;
        };
        decision == decision_id
            && second.actor == Actor::engine()
            && node.as_str() == yunta_domain::ingestion::UNTRUSTED_ENTRY_NODE_PATH
            && first_opt.id.as_str() == "approve-run"
            && first_opt.to.is_none()
            && second_opt.id.as_str() == "close"
            && second_opt.to.is_none()
    }

    /// What the answer to `decision` applied to `run`, as screens read it: each runner `rebind`
    /// applied beside the definition the run had, and the sentence of the grant `grant`
    /// recorded. Read from the log, so an answer sent again reads what the first one applied.
    pub fn decision_applied(
        &self,
        run: &RunId,
        decision: &DecisionId,
    ) -> Result<(Vec<RunnerChangeView>, Option<String>), ProtocolError> {
        let applied = yunta_domain::resolution::applied(&self.events_for_run(run)?, decision);
        let rebound = applied
            .rebound
            .iter()
            .map(|change| runner_change_view(&change.runner, change.from.as_ref(), &change.to))
            .collect();
        let granted = applied.grant.map(|grant| {
            yunta_domain::grant::granted(grant.scope.cap, grant.amount, grant.scope.node.as_ref())
        });
        Ok((rebound, granted))
    }

    /// Queries the forge for the run's PR and resolves any matching open `external` gate.
    pub async fn sync_run(&self, run_id: &RunId, actor: Actor) -> Result<RunView, ProtocolError> {
        let pr_num = self.existing_pr_for_run(run_id);
        if let Some(num) = pr_num {
            let forge = Arc::clone(&self.forge);
            let fetched = tokio::task::spawn_blocking(move || forge.get_pull_request(num))
                .await
                .map_err(|e| {
                    ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some("forge_sync_failed"),
                        format!("forge sync task failed for PR #{num}: {e}"),
                    )
                })?
                .map_err(|e| {
                    ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some("forge_sync_failed"),
                        format!("failed to query forge PR #{num}: {e}"),
                    )
                })?;
            {
                let pr = fetched;
                if let Some(opt_name) = pr.state.gate_option_name() {
                    let events = self.events_for_run(run_id)?;
                    let mut state = RunState::default();
                    for ev in &events {
                        state = fold(state, ev);
                    }
                    let matching_gate = state.open_decisions.values().find_map(|d| {
                        if d.kind != DecisionKind::Gate {
                            return None;
                        }
                        let is_external = self
                            .workflow_for_node_path(run_id, &events, &d.node)
                            .and_then(|w| w.nodes.get(&d.node.leaf()).cloned())
                            .is_some_and(
                                |n| matches!(&n.kind, NodeKind::Gate(g) if g.external.is_some()),
                            );
                        if !is_external {
                            return None;
                        }
                        let chosen = d
                            .menu
                            .iter()
                            .find(|o| o.offered && o.id.as_str() == opt_name)?;
                        Some((d, &chosen.id))
                    });
                    if let Some((dec, option)) = matching_gate {
                        self.validate_run_continuation_policy(run_id, &state)?;
                        let mut batch = vec![
                            (
                                Actor::engine(),
                                EventBody::PullRequestChanged {
                                    number: num,
                                    state: opt_name.to_string(),
                                    receipt: None,
                                    reviewer: None,
                                },
                            ),
                            (
                                Actor::engine(),
                                EventBody::DecisionResolved {
                                    decision: dec.decision.clone(),
                                    option: option.clone(),
                                    text: None,
                                    checked_revision: None,
                                    how: DecisionResolutionHow::Forge,
                                },
                            ),
                        ];
                        batch.extend(Self::gate_completion(&state, dec, option, "gate"));
                        if self.commit_automatic_decision(run_id, &state, batch)? {
                            self.drive_run(run_id, actor).await?;
                        }
                    }
                }
            }
        }
        self.get_run(run_id)
    }

    /// Resolves a user-facing [`RunRef`] (full 26-character ULID or 4–25 character trailing
    /// suffix) to a unique [`RunId`], failing closed with `ambiguous_run_id` listing every
    /// matching full ULID whenever more than one run matches.
    pub fn resolve_run_ref(&self, run_ref: &RunRef) -> Result<RunId, ProtocolError> {
        self.resolve_run_ref_filtered(run_ref, |_| true)
    }

    /// Resolves a user-facing [`RunRef`] restricted to runs approved by `allow_run`,
    /// preventing cross-tenant suffix enumeration or foreign `RunId` disclosure in
    /// `ambiguous_run_id` errors.
    pub fn resolve_run_ref_filtered<F>(
        &self,
        run_ref: &RunRef,
        allow_run: F,
    ) -> Result<RunId, ProtocolError>
    where
        F: Fn(&RunId) -> bool,
    {
        if let Some(full) = run_ref.as_full_run_id() {
            return Ok(full);
        }
        let candidates: Vec<RunId> = self
            .store
            .find_run_ids_by_suffix(run_ref)
            .map_err(store_err)?
            .into_iter()
            .filter(|id| allow_run(id))
            .collect();
        match run_ref.resolve_unique(candidates) {
            RunRefMatch::Unique(id) => Ok(id),
            RunRefMatch::NotFound => Err(ProtocolError::not_found("run", run_ref.as_str())),
            RunRefMatch::Ambiguous(matches) => {
                let ids: Vec<String> = matches.iter().map(|id| id.as_str().to_string()).collect();
                Err(ProtocolError::invalid(
                    "ambiguous_run_id",
                    format!(
                        "run reference `{run_ref}` matches {} runs ({}); specify a longer unique suffix or full run ID",
                        ids.len(),
                        ids.join(", ")
                    ),
                )
                .with_data(serde_json::json!({
                    "run_ref": run_ref.as_str(),
                    "matches": ids,
                })))
            }
        }
    }

    async fn terminate_live_sessions_for_run(&self, run_id: &RunId, state: &RunState) {
        let handles: Vec<LiveSessionHandle> = {
            let Ok(mut map) = self.live_sessions.lock() else {
                return;
            };
            let keys: Vec<SessionId> = map
                .iter()
                .filter(|(sid, h)| &h.run_id == run_id || state.active_sessions.contains_key(*sid))
                .map(|(sid, _)| sid.clone())
                .collect();
            keys.into_iter()
                .filter_map(|sid| map.remove(&sid))
                .collect()
        };
        for handle in handles {
            // best-effort: interrupt any in-flight provider turn before closing the session.
            let _ = handle.control.interrupt().await;
            // best-effort: shut down the provider process and release its handle.
            let _ = handle.control.close().await;
        }
    }

    async fn release_all_environments_for_run(
        &self,
        run_id: &RunId,
        reason: &str,
        record_events: bool,
    ) {
        for (env_name, prov) in self.take_all_run_environments(run_id) {
            // best-effort: release active Compose ephemeral environments.
            let _ = self.compose_envs.release(&prov.stack_id);
            if record_events {
                // best-effort: append environment_released audit event when run log is open.
                let _ = self.append_next(
                    run_id,
                    Actor::engine(),
                    EventBody::EnvironmentReleased {
                        env_name,
                        reason: reason.to_string(),
                    },
                );
            }
        }
        for env_name_raw in self.k8s_envs.release_all_for_run(run_id.as_str()).await {
            if record_events {
                if let Ok(env_name) = yunta_domain::id::EnvName::parse(&env_name_raw) {
                    // best-effort: append environment_released audit event for K8s env.
                    let _ = self.append_next(
                        run_id,
                        Actor::engine(),
                        EventBody::EnvironmentReleased {
                            env_name,
                            reason: reason.to_string(),
                        },
                    );
                }
            }
        }
    }

    fn collect_run_worktrees(&self, run_id: &RunId) -> Vec<PathBuf> {
        let wt_root = self.workspace.worktrees_root();
        let mut raw_paths = BTreeSet::new();
        if let Ok(map) = self.run_worktrees.lock() {
            if let Some((path, _)) = map.get(run_id) {
                raw_paths.insert(path.clone());
            }
        }
        if let Ok(leased) = self.store.leased_trees_for_run(run_id) {
            for raw in leased {
                raw_paths.insert(PathBuf::from(raw));
            }
        }
        if let Ok(active) = self.store.active_worktrees_for_run(run_id) {
            for rel in active {
                let p = PathBuf::from(&rel);
                if p.is_absolute() {
                    raw_paths.insert(p);
                } else {
                    raw_paths.insert(wt_root.join(rel));
                }
            }
        }
        raw_paths.insert(
            wt_root
                .join("r")
                .join(crate::exec_loop::short_run_id(run_id)),
        );
        raw_paths.insert(wt_root.join(format!("run-{run_id}")));
        // Include suspended tasks from every plan (both document-bound and input-bound child calls),
        // even after routing back to planning. Derive exact paths from the log instead of sweeping.
        if let Ok(events) = self.events_for_run(run_id) {
            let mut global_plan_seq = 0u64;
            let mut doc_plan_seqs_by_scope: BTreeMap<Option<NodePath>, BTreeSet<u64>> =
                BTreeMap::new();
            let mut call_seqs_by_scope: BTreeMap<NodePath, BTreeSet<u64>> = BTreeMap::new();
            for event in events {
                let seq = event.seq.get();
                match event.body {
                    EventBody::CallEntered { node, .. } => {
                        let parent_scope = node.parent();
                        call_seqs_by_scope.entry(node).or_default().insert(seq);
                        doc_plan_seqs_by_scope
                            .entry(parent_scope)
                            .or_default()
                            .insert(seq);
                    }
                    EventBody::DocumentAccepted {
                        node,
                        doc_kind:
                            yunta_domain::document::DocumentKind::Tasks
                            | yunta_domain::document::DocumentKind::Spec,
                        ..
                    } => {
                        global_plan_seq = seq;
                        doc_plan_seqs_by_scope
                            .entry(node.parent())
                            .or_default()
                            .insert(seq);
                    }
                    EventBody::TaskStarted {
                        node,
                        task,
                        isolated: true,
                        binding_seq,
                        ..
                    } => {
                        let scope = node.parent();
                        let mut plan_seqs = BTreeSet::new();
                        plan_seqs.insert(global_plan_seq);
                        if let Some(bs) = binding_seq {
                            plan_seqs.insert(bs);
                        }
                        if let Some(seqs) = doc_plan_seqs_by_scope.get(&scope) {
                            plan_seqs.extend(seqs.iter().copied());
                        }
                        if let Some(cp) = &scope {
                            if let Some(seqs) = call_seqs_by_scope.get(cp) {
                                plan_seqs.extend(seqs.iter().copied());
                            }
                        }
                        for pseq in plan_seqs {
                            let label =
                                crate::exec_loop::tasks::task_tree_label(pseq, &node, &task);
                            raw_paths
                                .insert(self.workspace.task_tree_path(run_id.as_str(), &label));
                        }
                    }
                    _ => {}
                }
            }
        }
        raw_paths
            .into_iter()
            .filter_map(|p| self.workspace.confine_existing_run_tree(&p))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn remove_run_runtime_dirs(&self, run_id: &RunId) {
        let legacy_dir = self.data_dir.join("runs").join(run_id.as_str());
        if legacy_dir.exists() {
            // best-effort: remove ephemeral run session sockets and read-only mounts.
            let _ = std::fs::remove_dir_all(&legacy_dir);
        }
        let short_dir = self
            .data_dir
            .join("r")
            .join(crate::exec_loop::short_run_id(run_id));
        if !short_dir.exists() {
            return;
        }
        // best-effort: remove ephemeral run session sockets, read-only mounts and conversations.
        let _ = std::fs::remove_dir_all(&short_dir);
    }

    fn kept_branches_excluding(
        &self,
        summaries: &[yunta_store::traits::RunSummary],
        excluded: &BTreeSet<&RunId>,
    ) -> BTreeSet<String> {
        let mut kept = BTreeSet::new();
        for s in summaries {
            if excluded.contains(&s.run) || s.status == RunStatus::Closed {
                continue;
            }
            if let Some(branch) = self.run_branch_name(&s.run) {
                kept.insert(branch);
            }
        }
        kept
    }

    fn evict_run_in_memory_state(&self, run_id: &RunId) {
        self.release_all_leases_for_run(run_id);
        if let Ok(mut m) = self.requests.lock() {
            m.remove(run_id);
        }
        if let Ok(mut m) = self.run_workflows.lock() {
            m.remove(run_id);
        }
        if let Ok(mut m) = self.run_workflow_paths.lock() {
            m.remove(run_id);
        }
        if let Ok(mut m) = self.run_call_workflow_paths.lock() {
            m.retain(|(rid, _), _| rid != run_id);
        }
        if let Ok(mut m) = self.run_worktrees.lock() {
            m.remove(run_id);
        }
        if let Ok(mut m) = self.run_prs.lock() {
            m.remove(run_id);
        }
        if let Ok(mut m) = self.worker_control_signals.lock() {
            m.remove(run_id);
        }
        if let Ok(mut m) = self.idempotency.lock() {
            m.retain(|_, v| v != run_id);
        }
        if let Ok(mut cache) = self.checked_wf_cache.lock() {
            cache.invalidate();
        }
    }

    fn load_existing_run_state(&self, run_id: &RunId) -> Result<RunState, ProtocolError> {
        let state = self.fold_run_state(run_id)?;
        if state.last_seq == 0 {
            return Err(ProtocolError::not_found("run", run_id.as_str()));
        }
        Ok(state)
    }

    /// Validates that `run_id` exists and is not already in a final state before consuming
    /// a delegated bridge replay key for `run.stop` or `run.close`.
    pub fn validate_stop_or_close_run(
        &self,
        run_id: &RunId,
        action: &str,
    ) -> Result<(), ProtocolError> {
        let state = self.load_existing_run_state(run_id)?;
        if state.status.is_final() {
            return Err(ProtocolError::refused(
                "run_already_final",
                format!(
                    "run `{run_id}` is already `{}` and cannot be {action}",
                    state.status.as_str()
                ),
            ));
        }
        Ok(())
    }

    fn validate_run_continuation_policy(
        &self,
        run_id: &RunId,
        state: &RunState,
    ) -> Result<(), ProtocolError> {
        let Some(org) = self.active_policy() else {
            return Ok(());
        };
        self.validate_run_continuation_policy_with_org(run_id, state, &org)
    }

    /// Validates continuation policy against `org` and, when a `Running` run fails due to
    /// unrecoverable recorded evidence loss, durably transitions it to `Stopped(EngineFault)`
    /// so interrupted-run recovery and policy reloads never strand a run in `Running`.
    fn validate_run_continuation_or_fault(
        &self,
        run_id: &RunId,
        state: &RunState,
        org: &OrgPolicy,
    ) -> Result<(), ProtocolError> {
        if let Err(err) = self.validate_run_continuation_policy_with_org(run_id, state, org) {
            if state.status == RunStatus::Running
                && !self.is_shutdown_err(&err)
                && matches!(
                    err.rule.as_deref(),
                    Some(
                        "object_not_found"
                            | "digest_mismatch"
                            | "utf8"
                            | "workflow_parse"
                            | "evidence_error"
                    )
                )
            {
                let fault_id = err
                    .rule
                    .clone()
                    .unwrap_or_else(|| "continuation_evidence".to_string());
                // best-effort: transition unrecoverable running run out of Running.
                let _ = crate::exec_loop::judge::emit_run_stopped(
                    self,
                    run_id,
                    StopReason::EngineFault { fault_id },
                );
            }
            return Err(err);
        }
        Ok(())
    }

    fn validate_run_continuation_policy_with_org(
        &self,
        run_id: &RunId,
        state: &RunState,
        org: &OrgPolicy,
    ) -> Result<(), ProtocolError> {
        self.enforce_packs_require_signature(Some(org))?;
        let allow_person = !self.is_remote_mode();
        let launch_config = self.run_launch_config(state)?;
        let events = self.events_for_run(run_id)?;
        let (recorded_pack_origin, recorded_pack_digest) = events
            .iter()
            .find_map(|ev| match &ev.body {
                EventBody::RunCreated {
                    workflow_pack,
                    workflow_pack_digest,
                    ..
                } => Some((workflow_pack.clone(), workflow_pack_digest.clone())),
                _ => None,
            })
            .unwrap_or((None, None));
        let mut recorded_call_packs: BTreeMap<String, (Workflow, Option<String>, Option<Digest>)> =
            BTreeMap::new();
        let mut recorded_call_packs_by_path: BTreeMap<
            NodePath,
            (Workflow, Option<String>, Option<Digest>),
        > = BTreeMap::new();
        let mut recorded_call_wfs: BTreeMap<String, Workflow> = BTreeMap::new();
        let mut recorded_call_wfs_by_path: BTreeMap<NodePath, Workflow> = BTreeMap::new();
        type RecordedProvenanceEntry = (
            WorkflowName,
            Digest,
            Workflow,
            Option<String>,
            Option<Digest>,
            u32,
        );
        type ProvenanceKey = (String, Digest, Option<String>, Option<Digest>, u32);
        let mut recorded_provenance: Vec<RecordedProvenanceEntry> = Vec::new();
        let mut seen_provenance: BTreeSet<ProvenanceKey> = BTreeSet::new();
        for ev in &events {
            if let EventBody::CallEntered {
                node: call_node,
                workflow: sub_name,
                workflow_digest: sub_digest,
                workflow_pack,
                workflow_pack_digest,
                call_depth,
                ..
            } = &ev.body
            {
                let bytes = self.blobs.get(sub_digest).map_err(store_err)?;
                let src = String::from_utf8(bytes).map_err(|e| {
                    ProtocolError::invalid(
                        "utf8",
                        format!("recorded sub-workflow `{sub_name}` is not valid UTF-8: {e}"),
                    )
                })?;
                let sub_wf = parse_workflow(&src).map_err(|e| {
                    ProtocolError::invalid(
                        "workflow_parse",
                        format!("recorded sub-workflow `{sub_name}` failed to parse: {e}"),
                    )
                })?;
                let prov_key = (
                    sub_name.as_str().to_string(),
                    sub_digest.clone(),
                    workflow_pack.clone(),
                    workflow_pack_digest.clone(),
                    *call_depth,
                );
                if seen_provenance.insert(prov_key) {
                    recorded_provenance.push((
                        sub_name.clone(),
                        sub_digest.clone(),
                        sub_wf.clone(),
                        workflow_pack.clone(),
                        workflow_pack_digest.clone(),
                        *call_depth,
                    ));
                }
                recorded_call_packs.insert(
                    sub_name.as_str().to_string(),
                    (
                        sub_wf.clone(),
                        workflow_pack.clone(),
                        workflow_pack_digest.clone(),
                    ),
                );
                recorded_call_packs_by_path
                    .retain(|p, _| p != call_node && p.strip_prefix(call_node).is_none());
                recorded_call_packs_by_path.insert(
                    call_node.clone(),
                    (
                        sub_wf.clone(),
                        workflow_pack.clone(),
                        workflow_pack_digest.clone(),
                    ),
                );
                recorded_call_wfs_by_path
                    .retain(|p, _| p != call_node && p.strip_prefix(call_node).is_none());
                recorded_call_wfs_by_path.insert(call_node.clone(), sub_wf.clone());
                recorded_call_wfs.insert(sub_name.as_str().to_string(), sub_wf);
            }
        }
        let wf_path = self.run_workflow_path(run_id).or_else(|| {
            state.workflow.as_ref().and_then(|wf_name| {
                self.workflows
                    .get_with_path_scoped(wf_name.as_str(), None, allow_person)
                    .ok()
                    .map(|(_, _, p)| p)
            })
        });
        let wf = if let Some((root_name, root_digest)) =
            events.iter().find_map(|ev| match &ev.body {
                EventBody::RunCreated {
                    workflow,
                    workflow_digest,
                    ..
                } => Some((workflow, workflow_digest)),
                _ => None,
            }) {
            let bytes = self.blobs.get(root_digest).map_err(store_err)?;
            let src = String::from_utf8(bytes).map_err(|e| {
                ProtocolError::invalid(
                    "utf8",
                    format!("recorded root workflow `{root_name}` is not valid UTF-8: {e}"),
                )
            })?;
            let mut parsed = parse_workflow(&src).map_err(|e| {
                ProtocolError::invalid(
                    "workflow_parse",
                    format!("recorded root workflow `{root_name}` failed to parse: {e}"),
                )
            })?;
            let mut dummy_gates = BTreeMap::new();
            apply_run_request_overrides_raw(
                &mut parsed,
                &mut dummy_gates,
                state.ask_always,
                &state.runner_overrides,
                &state.config,
            )?;
            parsed
        } else {
            return Err(ProtocolError::new(
                ErrorCode::Internal,
                Some("evidence_error"),
                format!("run `{run_id}` is missing its recorded `run_created` event"),
            ));
        };
        if recorded_pack_origin.is_none()
            && wf_path.is_none()
            && state
                .workflow
                .as_ref()
                .is_some_and(|w| w.as_str().contains('/'))
        {
            let rule = if org.packs_require_signature {
                "packs_require_signature"
            } else {
                "packs_publisher_denied"
            };
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some(rule),
                format!(
                    "cannot verify pack provenance for historical pack workflow `{}` on continuation",
                    state.workflow.as_ref().map_or("", |w| w.as_str())
                ),
            ));
        }
        self.enforce_workflow_pack_policy_with_recorded(
            wf_path.as_deref(),
            &wf,
            recorded_pack_origin.as_deref(),
            recorded_pack_digest.as_ref(),
            true,
            allow_person,
            Some(org),
            &recorded_call_packs_by_path,
            &recorded_call_packs,
            None,
            0,
            state.config.limits.call_depth,
            true,
        )?;
        // Verify every distinct historical `CallEntered` provenance tuple independently so a
        // later invocation of the same workflow name can never overwrite an earlier pack check.
        // Pass `walk_children = false` here so historical/evicted entries verify their own pack
        // provenance without conflating children from other invocation paths; surviving calls are
        // traversed path-accurately from root and active frames above/below.
        for (sub_name, _, sub_wf, workflow_pack, workflow_pack_digest, sub_depth) in
            &recorded_provenance
        {
            if workflow_pack.is_none() && sub_name.as_str().contains('/') {
                let rule = if org.packs_require_signature {
                    "packs_require_signature"
                } else {
                    "packs_publisher_denied"
                };
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some(rule),
                    format!(
                        "cannot verify pack provenance for historical called pack workflow `{sub_name}` on continuation"
                    ),
                ));
            }
            self.enforce_workflow_pack_policy_with_recorded(
                None,
                sub_wf,
                workflow_pack.as_deref(),
                workflow_pack_digest.as_ref(),
                true,
                allow_person,
                Some(org),
                &recorded_call_packs_by_path,
                &recorded_call_packs,
                None,
                *sub_depth,
                state.config.limits.call_depth,
                false,
            )?;
        }
        validate_policy_for_run_with_recorded(
            &wf,
            &launch_config,
            &self.workflows,
            allow_person,
            self.external_sandbox,
            org,
            &recorded_call_wfs_by_path,
            &recorded_call_wfs,
            &state.runner_overrides,
            None,
            CeilingCheck::AtLaunch,
        )?;
        for (call_path, frame) in &state.active_calls {
            let bytes = self.blobs.get(&frame.workflow_digest).map_err(store_err)?;
            let src = String::from_utf8(bytes).map_err(|e| {
                ProtocolError::invalid(
                    "utf8",
                    format!(
                        "recorded sub-workflow `{}` is not valid UTF-8: {e}",
                        frame.workflow
                    ),
                )
            })?;
            let mut sub_wf = parse_workflow(&src).map_err(|e| {
                ProtocolError::invalid(
                    "workflow_parse",
                    format!(
                        "recorded sub-workflow `{}` failed to parse: {e}",
                        frame.workflow
                    ),
                )
            })?;
            let mut dummy_gates = BTreeMap::new();
            apply_call_overrides_raw(
                &mut sub_wf,
                &mut dummy_gates,
                call_path,
                state.ask_always,
                &state.runner_overrides,
                &state.config,
            )?;
            if frame.workflow_pack.is_none() && frame.workflow.as_str().contains('/') {
                let rule = if org.packs_require_signature {
                    "packs_require_signature"
                } else {
                    "packs_publisher_denied"
                };
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some(rule),
                    format!(
                        "cannot verify pack provenance for historical called pack workflow `{}` on continuation",
                        frame.workflow
                    ),
                ));
            }
            self.enforce_workflow_pack_policy_with_recorded(
                None,
                &sub_wf,
                frame.workflow_pack.as_deref(),
                frame.workflow_pack_digest.as_ref(),
                true,
                allow_person,
                Some(org),
                &recorded_call_packs_by_path,
                &recorded_call_packs,
                Some(call_path),
                frame.call_depth,
                state.config.limits.call_depth,
                true,
            )?;
            validate_policy_for_run_with_recorded(
                &sub_wf,
                &launch_config,
                &self.workflows,
                allow_person,
                self.external_sandbox,
                org,
                &recorded_call_wfs_by_path,
                &recorded_call_wfs,
                &state.runner_overrides,
                Some(call_path),
                CeilingCheck::AtLaunch,
            )?;
        }
        Ok(())
    }

    /// Resolves the host config a launch runs with: the live trusted layers over `project`,
    /// clamped by the active organization policy the same way a run's start is. The person
    /// layer applies only when `allow_person` holds and the daemon is not remote.
    ///
    /// Fails with the layer's diagnostic and its fix when a trusted layer or the project layer
    /// does not resolve, so the launch stops instead of running with part of a host config.
    /// Not `load_config_scoped`: that one serves status screens, reads the live project file and
    /// skips a broken layer.
    pub(crate) fn resolve_host_config(
        &self,
        project: HostProjectLayer<'_>,
        allow_person: bool,
    ) -> Result<HostConfig, HostConfigError> {
        let is_remote = !allow_person || self.is_remote_mode();
        let mut layers = read_trusted_host_layers(
            &self.data_dir,
            (!is_remote).then_some(self.person_root.as_path()),
        )
        .map_err(|layer| HostConfigError::Layer {
            layer,
            remote: is_remote,
        })?;
        let project_raw = match project {
            HostProjectLayer::Absent => ConfigLayerRawRead::Absent,
            HostProjectLayer::RunStart(digest) => {
                let bytes = self.blobs.get(digest).map_err(|err| {
                    HostConfigError::Engine(ProtocolError::refused(
                        "run_project_config_missing",
                        format!(
                            "the project config this run started with (`{}`) cannot be read: {err}; start a new run",
                            digest.as_str()
                        ),
                    ))
                })?;
                if bytes.is_empty() {
                    ConfigLayerRawRead::Absent
                } else {
                    ConfigLayerRawRead::Bytes(bytes)
                }
            }
            HostProjectLayer::Live => {
                if crate::workflows::is_unsafe_implicit_init_root(
                    &self.project_root,
                    &self.person_root,
                    &self.host_paths.home,
                ) {
                    ConfigLayerRawRead::Absent
                } else {
                    read_project_config_layer_raw(&self.project_root)
                }
            }
        };
        let (project_state, project_layer) = parse_config_layer_raw(
            &project_raw,
            self.project_root.join(".yunta/config.yaml"),
            ConfigScope::Project,
        );
        if let Some(layer) = invalid_layer(ConfigScope::Project, &project_state) {
            return Err(HostConfigError::Layer {
                layer,
                remote: is_remote,
            });
        }
        layers.extend(project_layer);
        let mut resolved = resolve_layers(&layers);
        if let Some(org) = self.active_policy() {
            apply_policy_to_config(&mut resolved, &org);
        }
        Ok(resolved.host)
    }

    /// Resolves the host config of a run's next launch from the project file it started with,
    /// under the caller scope it started with: a run a remote caller started never reads the
    /// person layer. Replay and the fold never call this.
    pub(crate) fn run_host_config(&self, state: &RunState) -> Result<HostConfig, HostConfigError> {
        let project = state
            .project_config_blob
            .as_ref()
            .map_or(HostProjectLayer::Absent, HostProjectLayer::RunStart);
        self.resolve_host_config(project, !state.remote_caller)
    }

    /// The whole config a run's next launch reads: its frozen run config and its live host
    /// config.
    pub(crate) fn run_launch_config(&self, state: &RunState) -> Result<Config, HostConfigError> {
        Ok(Config {
            run: state.config.clone(),
            host: self.run_host_config(state)?,
        })
    }

    /// The configuration a start of this project freezes now under `allow_person`: the layers
    /// validated as a start validates them, clamped by the organization policy in force. A
    /// start and a `rebind` both read it, so a rebind applies what a new run would get. A
    /// refusal names no path of the daemon's machine to a `remote_reader`.
    fn config_a_start_freezes(
        &self,
        allow_person: bool,
        remote_reader: bool,
    ) -> Result<StartConfig, ProtocolError> {
        let report = self.validate_config_for_start(allow_person, remote_reader)?;
        let (policy, policy_generation) = self.active_policy_snapshot();
        let mut config = (*report.effective).clone();
        if let Some(policy) = policy.as_ref() {
            apply_policy_to_config(&mut config, policy);
        }
        Ok(StartConfig {
            report,
            config,
            policy,
            policy_generation,
        })
    }

    /// What the configuration says now that differs from what the run of `state` froze, for
    /// the failure decision of `node`. Which layers it reads is the run's: the scope the run
    /// started with. What a refusal may say is its reader's: a `remote_reader` reads no path of
    /// the daemon's machine. The view of the decision and `rebind` both call it, so what a
    /// person sees is what `rebind` applies.
    pub(crate) fn live_drift(
        &self,
        run_id: &RunId,
        state: &RunState,
        events: &[Event],
        node: &NodePath,
        remote_reader: bool,
    ) -> LiveDrift {
        let allow_person = !state.remote_caller;
        let now = match self.config_a_start_freezes(allow_person, remote_reader) {
            Ok(now) => now,
            Err(refusal) => {
                return LiveDrift {
                    change: BTreeMap::new(),
                    refusal: Some(refusal),
                    frozen: Vec::new(),
                    defined_in: None,
                }
            }
        };
        let roots = self
            .workflow_for_node_path(run_id, events, node)
            .and_then(|workflow| {
                workflow
                    .nodes
                    .get(&node.leaf())
                    .map(|n| n.session_runners(&workflow.defaults))
            })
            .unwrap_or_default();
        let mut frozen = yunta_domain::drift::frozen_keys(&state.config, &now.config.run);
        if self.workflow_changed(state, allow_person) {
            frozen.push("workflow".to_string());
            frozen.sort();
        }
        let (change, refusal) =
            match yunta_domain::drift::runner_change(&state.config, &now.config.run, &roots) {
                Ok(change) => {
                    let refusal = self.check_runner_change(state, &now.config, &change).err();
                    (change, refusal)
                }
                Err(none) => {
                    let rule = match none {
                        yunta_domain::drift::NoRunnerChange::Unchanged => "rebind_unchanged",
                        yunta_domain::drift::NoRunnerChange::Undefined { .. } => {
                            "rebind_undefined_runner"
                        }
                    };
                    (
                        BTreeMap::new(),
                        Some(ProtocolError::refused(rule, none.to_string())),
                    )
                }
            };
        let defined_in = change
            .keys()
            .next()
            .and_then(|runner| self.layer_defining_runner(runner, &now.report, allow_person));
        LiveDrift {
            change,
            refusal,
            frozen,
            defined_in,
        }
    }

    /// Whether the workflow a start of this run's workflow would freeze now differs from the one
    /// the run froze. A workflow that no longer loads counts as changed.
    fn workflow_changed(&self, state: &RunState, allow_person: bool) -> bool {
        let Some(name) = state.workflow.as_ref() else {
            return false;
        };
        let now = self
            .workflows
            .get_with_path_scoped(name.as_str(), None, allow_person)
            .ok()
            .map(|(source, _, _)| Digest::of_bytes(source.source.as_bytes()));
        now.as_ref() != state.workflow_digest.as_ref()
    }

    /// The checks a runner a start or a resume names must pass, applied to the run's launch
    /// configuration with `change` in place: the providers resolve under the run's host
    /// configuration, the gateways hold, and the organization policy allows each definition.
    /// The gateway check resolves every provider the changed runners and their fallbacks name
    /// and refuses any that does not resolve; the check before it only words the one case a
    /// person meets after editing the project file: a provider the file declares now that the
    /// run's start did not know.
    fn check_runner_change(
        &self,
        state: &RunState,
        now: &Config,
        change: &BTreeMap<RunnerName, RunnerConfig>,
    ) -> Result<(), ProtocolError> {
        let mut run = state.config.clone();
        run.runners.extend(
            change
                .iter()
                .map(|(name, config)| (name.clone(), config.clone())),
        );
        let candidate = Config {
            run,
            host: self.run_host_config(state)?,
        };
        for config in change.values() {
            let unknown_to_run = matches!(
                candidate.host.resolve_provider_config(&config.provider),
                Err(yunta_domain::config::ProviderLookupError::UnknownProvider(
                    _
                ))
            );
            if unknown_to_run && now.host.resolve_provider_config(&config.provider).is_ok() {
                return Err(ProtocolError::refused(
                    "rebind_provider_not_frozen",
                    format!(
                        "provider `{}` is declared only in the project's `.yunta/config.yaml` as it is now, not in the file this run started with or in a trusted layer; a live run launches only the providers its start knew, so start a new run to use it",
                        config.provider
                    ),
                ));
            }
        }
        let names: BTreeSet<RunnerName> = change.keys().cloned().collect();
        yunta_domain::config::validate_effective_config_gateways(&candidate, Some(&names))
            .map_err(gateway_issue_to_protocol_error)?;
        if let Some(policy) = self.active_policy() {
            for runner in change.keys() {
                validate_runner_override_against_policy(
                    runner.as_str(),
                    &candidate,
                    &policy,
                    self.is_remote_mode(),
                )?;
            }
        }
        Ok(())
    }

    /// The layer whose file defines `runner` now, when the project file or the person's file
    /// does; the project file wins, as it wins the merge.
    fn layer_defining_runner(
        &self,
        runner: &RunnerName,
        report: &LoadedConfigReport,
        allow_person: bool,
    ) -> Option<ConfigScope> {
        let defines = |raw: &ConfigLayerRawRead, path: PathBuf, scope: ConfigScope| {
            parse_config_layer_raw(raw, path, scope)
                .1
                .is_some_and(|layer| layer.config.run.runners.contains_key(runner))
        };
        let project = ConfigLayerRawRead::Bytes(report.project_raw_bytes.to_vec());
        if defines(
            &project,
            self.project_root.join(".yunta/config.yaml"),
            ConfigScope::Project,
        ) {
            return Some(ConfigScope::Project);
        }
        let person_path = self.person_root.join("config.yaml");
        (allow_person
            && !self.is_remote_mode()
            && defines(
                &read_config_layer_raw(&person_path),
                person_path,
                ConfigScope::Person,
            ))
        .then_some(ConfigScope::Person)
    }

    /// Validates policy, pack signatures, runner override, and token cap ceilings before
    /// consuming a delegated bridge replay key for `run.resume`.
    pub fn validate_resume_run(&self, params: &RunResumeParams) -> Result<(), ProtocolError> {
        let state = self.load_existing_run_state(&params.run_id)?;
        let launch_config = self.run_launch_config(&state)?;
        validate_runner_override_gateways(&launch_config, params.runner_override.as_ref())?;
        if let Some(org) = self.active_policy() {
            self.validate_run_continuation_policy_with_org(&params.run_id, &state, &org)?;
            if let Some(ref ovr) = params.runner_override {
                validate_runner_override_against_policy(
                    ovr.as_str(),
                    &launch_config,
                    &org,
                    self.is_remote_mode(),
                )?;
            }
        }
        if let Some(amount) = params.grant_tokens {
            self.check_grant(&params.run_id, CapKind::Tokens, amount, None)?;
        }
        Ok(())
    }

    /// Validates the grant's amount, its scope, the run and node it names, and the organization
    /// ceiling before consuming a delegated bridge replay key for `run.grant`.
    pub fn validate_grant_run(&self, params: &RunGrantParams) -> Result<(), ProtocolError> {
        self.checked_grant_amount(params).map(|_| ())
    }

    /// The amount `params` grants in the cap's base unit, read from the text a person wrote in
    /// the cap's notation, once the grant passes `check_grant`.
    fn checked_grant_amount(&self, params: &RunGrantParams) -> Result<u64, ProtocolError> {
        let amount = params
            .cap
            .notation()
            .parse(&params.amount)
            .map_err(|refusal| ProtocolError::invalid("grant_amount", refusal.to_string()))?;
        self.check_grant(&params.run_id, params.cap, amount, params.node.as_ref())?;
        Ok(amount)
    }

    /// Whether `amount` of `cap`, in its base unit, may be granted to `node` of `run_id`, or to
    /// the whole run when `node` is absent: the scope suits the cap, the node is the run's, the
    /// run holds a limit of the cap there for the grant to raise, and the amount fits the room
    /// the organization's ceiling leaves. `run.grant`, `run.resume` and a cap decision's `grant`
    /// all apply this one rule.
    fn check_grant(
        &self,
        run_id: &RunId,
        cap: CapKind,
        amount: u64,
        node: Option<&NodePath>,
    ) -> Result<(), ProtocolError> {
        let events = self.events_for_run(run_id)?;
        if events.is_empty() {
            return Err(ProtocolError::not_found("run", run_id.as_str()));
        }
        let state = events.iter().fold(RunState::default(), fold);
        self.check_grant_in(run_id, &state, &events, cap, amount, node)
    }

    /// [`Self::check_grant`] over the run's `events` and the `state` they fold to, for a caller
    /// that holds them already.
    fn check_grant_in(
        &self,
        run_id: &RunId,
        state: &RunState,
        events: &[Event],
        cap: CapKind,
        amount: u64,
        node: Option<&NodePath>,
    ) -> Result<(), ProtocolError> {
        if let Some(node) = node {
            if cap.belongs_to_run() {
                return Err(ProtocolError::refused(
                    "grant_scope",
                    format!(
                        "`{cap}` is the run's budget and no node's; grant `session_tokens` to `{node}` to raise what its sessions may spend, or grant `{cap}` with no node"
                    ),
                ));
            }
        }
        let workflow = match node {
            Some(node) => Some(
                self.workflow_for_node_path(run_id, events, node)
                    .filter(|workflow| workflow.nodes.contains_key(&node.leaf()))
                    .ok_or_else(|| {
                        ProtocolError::invalid(
                            "unknown_node",
                            format!(
                                "run `{run_id}` has no node `{node}`; name a node of its workflow"
                            ),
                        )
                    })?,
            ),
            None => self.workflow_for_run(run_id),
        };
        let raised = workflow.iter().flat_map(|workflow| {
            workflow
                .nodes
                .iter()
                .filter(|(id, _)| node.is_none_or(|node| **id == node.leaf()))
                .map(|(_, def)| def)
        });
        if !cap.limited(&state.config.limits, raised) {
            let at = node.map(|node| format!(" at `{node}`")).unwrap_or_default();
            return Err(ProtocolError::refused(
                "grant_no_limit",
                format!(
                    "run `{run_id}` has no `{cap}` limit{at}, so a grant has nothing to raise; a grant adds to a limit and never sets one"
                ),
            ));
        }
        if let Some(org) = self.org_grant_room(state, cap) {
            if amount > org.room {
                return Err(ProtocolError::refused(
                    "policy_max_tokens_per_run",
                    format!(
                        "token grant would raise run cap to {}, exceeding organization ceiling {}",
                        yunta_domain::grant::grouped(
                            state.effective_token_cap().saturating_add(amount)
                        ),
                        yunta_domain::grant::grouped(org.ceiling)
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Checks the destination before
    /// consuming a delegated bridge replay key for `session.steer` or `session.interrupt`.
    pub fn validate_steer_session(
        &self,
        params: &SessionMessageParams,
    ) -> Result<(), ProtocolError> {
        self.steering_target(params, &self.load_existing_run_state(&params.run_id)?)
            .map(|_| ())
    }

    fn steering_target(
        &self,
        params: &SessionMessageParams,
        state: &RunState,
    ) -> Result<SteeringTarget, ProtocolError> {
        if state.status.is_final() {
            return Err(ProtocolError::refused(
                "run_already_final",
                format!(
                    "run `{}` is already `{}` and cannot accept session messages",
                    params.run_id,
                    state.status.as_str()
                ),
            ));
        }
        let unavailable = || {
            ProtocolError::refused(
            "session_unavailable",
            "This session is no longer accepting messages. Keep your draft and select a live session.",
        )
        };
        let lease = self
            .store
            .get_worker_lease(params.run_id.as_str())
            .map_err(store_err)?;
        let worker = lease.map(|lease| {
            (
                yunta_domain::cluster::worker_session_id(&params.run_id, lease.lease_epoch),
                lease,
            )
        });
        let mut active = state
            .active_sessions
            .keys()
            .filter(|id| {
                !state.parked_sessions.contains_key(*id)
                    && !worker.as_ref().is_some_and(|(target, _)| target == *id)
            })
            .chain(worker.iter().map(|(id, _)| id));
        let session = match params.session_id.as_ref() {
            Some(id) => id,
            None => {
                let first = active.next().ok_or_else(unavailable)?;
                if active.next().is_some() {
                    return Err(ProtocolError::refused(
                        "session_required",
                        "Several sessions are active. Select the session to address.",
                    ));
                }
                first
            }
        }
        .clone();
        if state.parked_sessions.contains_key(&session) {
            return Err(unavailable());
        }
        if let Some((id, lease)) = worker {
            if id == session {
                return Ok(SteeringTarget::Worker(session, lease));
            }
        }
        if !state.active_sessions.contains_key(&session) {
            return Err(unavailable());
        }
        let handle = self
            .live_sessions
            .lock()
            .map_err(|_| unavailable())?
            .get(&session)
            .filter(|h| h.run_id == params.run_id)
            .cloned()
            .ok_or_else(unavailable)?;
        Ok(SteeringTarget::Local(session, handle))
    }

    pub(crate) fn stop_and_fence_workers(
        &self,
        run_id: &RunId,
        actor: Actor,
        reason: StopReason,
    ) -> Result<(), ProtocolError> {
        for _ in 0..MAX_WORKER_TRANSITION_RETRIES {
            let events = self.events_for_run(run_id)?;
            if self.try_stop_and_fence(
                run_id,
                actor.clone(),
                reason.clone(),
                &events,
                Vec::new(),
                None,
            )? {
                return Ok(());
            }
        }
        Err(ProtocolError::new(
            ErrorCode::Conflict,
            Some("concurrent_run_event"),
            "worker changed while stopping the run, retry",
        ))
    }

    fn try_stop_and_fence(
        &self,
        run_id: &RunId,
        actor: Actor,
        reason: StopReason,
        events: &[Event],
        mut batch: Vec<(Actor, EventBody)>,
        relay_key: Option<String>,
    ) -> Result<bool, ProtocolError> {
        use yunta_store::traits::{AtomicLeaseTransition, WorkerStopFence};
        let lease = self
            .store
            .get_worker_lease_with_meta(run_id.as_str())
            .map_err(store_err)?;
        if let Some(active) = &lease {
            let step = yunta_domain::cluster::worker_step_history(events);
            let (spec, review) =
                self.classify_worker_interruption(active, step.unsettled_checkpoint())?;
            if review {
                batch.extend(self.build_interrupted_non_repeatable_events(
                    spec.as_ref(),
                    active.lease_epoch,
                    step.checkpoint.cloned(),
                )?);
            }
        }
        let fence = WorkerStopFence {
            relay_key,
            lease_epoch: lease.map(|l| l.lease_epoch),
            last_seq: events.last().map_or(0, |ev| ev.seq.get()),
            events: batch,
        };
        match self.store.stop_run_and_fence_workers_atomic(
            run_id,
            (self.clock)(),
            actor,
            reason,
            fence,
        ) {
            Ok(AtomicLeaseTransition::Applied) => {
                self.emit_run_event(run_id);
                Ok(true)
            }
            Ok(AtomicLeaseTransition::NotMatched) => {
                Err(ProtocolError::not_found("run", run_id.as_str()))
            }
            Ok(AtomicLeaseTransition::SequenceChanged) => Ok(false),
            Err(StoreError::RunFinalized { .. }) => Err(ProtocolError::refused(
                "run_already_final",
                format!("run `{run_id}` is already finalized and cannot be stopped"),
            )),
            Err(err) => Err(store_err(err)),
        }
    }

    /// Stops an active run cleanly (terminating live sessions, releasing worker leases
    /// and ephemeral environments, while keeping the worktree, local branch, and Handover
    /// Digest intact for later resumption). Refuses runs already in a final state.
    pub async fn stop_run(&self, run_id: &RunId, actor: Actor) -> Result<RunView, ProtocolError> {
        let state = self.load_existing_run_state(run_id)?;
        if state.status.is_final() {
            return Err(ProtocolError::refused(
                "run_already_final",
                format!(
                    "run `{run_id}` is already `{}` and cannot be stopped",
                    state.status.as_str()
                ),
            ));
        }
        self.stop_and_fence_workers(run_id, actor, StopReason::Person)?;
        self.release_all_environments_for_run(run_id, "run_stopped", true)
            .await;
        self.terminate_live_sessions_for_run(run_id, &state).await;
        self.release_all_leases_for_run(run_id);
        self.get_run(run_id)
    }

    /// Applies due gate expiries using the engine clock.
    pub async fn tick_expired_decisions(&self) -> Result<usize, ProtocolError> {
        self.tick_expired_decisions_at((self.clock)().as_millis(), None)
            .await
    }

    /// Scans open decisions whose `expires_at <= now_ms` (optionally restricted to `run_filter`),
    /// appends `DeadlineReached`, and drives each affected run through its `on_expiry` action.
    pub async fn tick_expired_decisions_at(
        &self,
        now_ms: i64,
        run_filter: Option<&BTreeSet<RunId>>,
    ) -> Result<usize, ProtocolError> {
        let open_rows = self.store.list_open_decisions().map_err(store_err)?;
        let mut processed = 0usize;
        let mut touched_runs: BTreeSet<RunId> = BTreeSet::new();
        for row in open_rows {
            if let Some(filter) = run_filter {
                if !filter.contains(&row.run) {
                    continue;
                }
            }
            let Some(exp) = row.expires_at else {
                continue;
            };
            if exp.as_millis() > now_ms {
                continue;
            }
            let Ok(state) = self.fold_run_state(&row.run) else {
                continue;
            };
            let Some(open) = state.open_decisions.get(&row.decision) else {
                continue;
            };
            if !matches!(state.status, RunStatus::Waiting | RunStatus::Running)
                || state.has_unknown_event
                || !(state.expired_decisions.contains(&open.decision)
                    || state.deadlines.contains_key(&open.opened_at_seq))
            {
                continue;
            }
            let plan = match open.node.parent() {
                Some(call_path) => state.active_calls.get(&call_path).and_then(|frame| {
                    self.checked_workflow_for_call(&row.run, &state, &call_path, frame)
                }),
                None => self.checked_workflow_for_run(&row.run),
            };
            let Some(plan) = plan else {
                continue;
            };
            let option = yunta_domain::scheduler::expiry_option(open, &plan);
            match self.commit_expiry(&row.run, &state, open, option) {
                Ok(true) => {
                    if option.is_some() {
                        touched_runs.insert(row.run);
                    }
                    processed = processed.saturating_add(1);
                }
                Ok(false) => {}
                Err(err) => tracing::warn!(run=%row.run,error=%err,"cannot apply gate expiry"),
            }
        }
        for run_id in touched_runs {
            if let Err(err) = self.drive_run(&run_id, Actor::engine()).await {
                tracing::warn!(run=%run_id,error=%err,"cannot advance run after gate expiry");
            }
        }
        Ok(processed)
    }

    /// Resumes a stopped run, optionally granting tokens or overriding the runner.
    pub async fn resume_run(
        &self,
        params: &RunResumeParams,
        actor: Actor,
    ) -> Result<RunView, ProtocolError> {
        let cfg = self.load_config();
        let active_org = self.active_policy();
        let state = self.load_existing_run_state(&params.run_id)?;
        let launch_config = self.run_launch_config(&state)?;
        validate_runner_override_gateways(&launch_config, params.runner_override.as_ref())?;
        if let Some(ref org) = active_org {
            self.validate_run_continuation_policy_with_org(&params.run_id, &state, org)?;
            if let Some(ref ovr) = params.runner_override {
                validate_runner_override_against_policy(
                    ovr.as_str(),
                    &launch_config,
                    org,
                    self.is_remote_mode(),
                )?;
            }
        }
        let mut batch = Vec::new();
        if let Some(amount) = params.grant_tokens {
            self.check_grant(&params.run_id, CapKind::Tokens, amount, None)?;
            batch.push((
                actor.clone(),
                EventBody::GrantRecorded {
                    cap: CapKind::Tokens,
                    amount,
                    node: None,
                },
            ));
        }
        batch.push((
            actor.clone(),
            EventBody::RunResumed {
                runner_override: params.runner_override.clone(),
            },
        ));
        self.store
            .append_admitted_batch(
                &params.run_id,
                (self.clock)(),
                batch,
                cfg.run.limits.parallel_runs,
            )
            .map_err(store_err)?
            .ok_or_else(|| ProtocolError::not_found("run", params.run_id.as_str()))?;
        self.emit_run_event(&params.run_id);
        // best-effort: rehydrate recorded RAG snippets for deterministic resume replay.
        let _ = self.rehydrate_rag_replay(&params.run_id);
        self.drive_run(&params.run_id, actor).await?;
        self.get_run(&params.run_id)
    }

    /// Grants more of a cap to a live or stopped run, for one node or for the whole run.
    pub fn grant_run(
        &self,
        params: &RunGrantParams,
        actor: Actor,
    ) -> Result<RunGrantResult, ProtocolError> {
        let amount = self.checked_grant_amount(params)?;
        self.append_next(
            &params.run_id,
            actor,
            EventBody::GrantRecorded {
                cap: params.cap,
                amount,
                node: params.node.clone(),
            },
        )?;
        Ok(RunGrantResult {
            run: self.get_run(&params.run_id)?,
            granted: yunta_domain::grant::granted(params.cap, amount, params.node.as_ref()),
        })
    }

    /// What the organization's ceiling leaves for a grant of `cap` to the run of `state`, or
    /// `None` for a cap the organization does not bound. It bounds the run's tokens alone. A run
    /// with no token cap of its own is held at the ceiling already, so a grant has no room.
    fn org_grant_room(&self, state: &RunState, cap: CapKind) -> Option<OrgGrantRoom> {
        if cap != CapKind::Tokens {
            return None;
        }
        let ceiling = self
            .active_policy()?
            .max_tokens_per_run
            .filter(|n| *n > 0)?;
        let run_cap = state.effective_token_cap();
        let room = if run_cap == 0 {
            0
        } else {
            ceiling.saturating_sub(run_cap)
        };
        Some(OrgGrantRoom { ceiling, room })
    }

    /// The grant a cap decision on `node` of `run_id` offers now: the proposal of the cap that
    /// stopped `node`, at most the room the organization's ceiling leaves, once it passes
    /// `check_grant`. A decision's view and `decision.resolve` both read it when they run, so a
    /// grant with no amount applies what the view shows. Refused, with the reason `grant` is
    /// withheld, when no cap stopped `node`, when the ceiling leaves no room, and when
    /// `check_grant` refuses the proposal.
    fn offered_grant(
        &self,
        run_id: &RunId,
        state: &RunState,
        events: &[Event],
        node: &NodePath,
    ) -> Result<GrantProposal, ProtocolError> {
        let mut proposal = events
            .iter()
            .rev()
            .find_map(|ev| match &ev.body {
                EventBody::NodeFailed {
                    node: failed,
                    failure: yunta_domain::event::Failure::Cap { cap, used, allowed },
                    ..
                } if failed == node => Some(GrantProposal::for_cap(*cap, *used, *allowed, node)),
                _ => None,
            })
            .ok_or_else(|| {
                ProtocolError::refused(
                    "grant_without_cap",
                    format!(
                        "no cap stopped `{node}`, so there is nothing to grant; choose another option"
                    ),
                )
            })?;
        if let Some(org) = self.org_grant_room(state, proposal.cap) {
            if org.room == 0 {
                return Err(ProtocolError::refused(
                    "option_not_offered",
                    format!(
                        "the organization caps a run at {} weighted tokens and the run is at that ceiling, so a grant changes nothing",
                        yunta_domain::grant::grouped(org.ceiling)
                    ),
                ));
            }
            proposal.amount = proposal.amount.min(org.room);
        }
        self.check_grant_in(
            run_id,
            state,
            events,
            proposal.cap,
            proposal.amount,
            proposal.node.as_ref(),
        )?;
        Ok(proposal)
    }

    /// Closes a run permanently without finishing, terminating live sessions, releasing
    /// leases and ephemeral environments, and removing its run worktree and local git branch.
    /// Refuses runs already in a final state.
    pub async fn close_run(&self, run_id: &RunId, actor: Actor) -> Result<RunView, ProtocolError> {
        self.close_run_with_repo_available(run_id, actor, true)
            .await
    }

    /// Variant of [`Self::close_run`] allowing store-backed closure when the owning project
    /// repository has been removed (`repo_available == false`), skipping local git branch deletion
    /// so unrelated branches in the default repository are never touched.
    pub async fn close_run_with_repo_available(
        &self,
        run_id: &RunId,
        actor: Actor,
        repo_available: bool,
    ) -> Result<RunView, ProtocolError> {
        let state = self.load_existing_run_state(run_id)?;
        if state.status.is_final() {
            return Err(ProtocolError::refused(
                "run_already_final",
                format!(
                    "run `{run_id}` is already `{}` and cannot be closed",
                    state.status.as_str()
                ),
            ));
        }
        let worktrees = self.collect_run_worktrees(run_id);
        let bound_branch = state
            .bound_branch
            .clone()
            .or_else(|| self.run_branch_name(run_id));

        self.release_all_environments_for_run(run_id, "run_closed", true)
            .await;
        self.store
            .close_run_and_fence_workers_atomic(run_id, (self.clock)(), actor)
            .map_err(|err| match err {
                yunta_store::traits::StoreError::RunFinalized { .. } => ProtocolError::refused(
                    "run_already_final",
                    format!("run `{run_id}` is already finalized and cannot be closed"),
                ),
                other => store_err(other),
            })?;
        self.emit_run_event(run_id);
        self.terminate_live_sessions_for_run(run_id, &state).await;
        if let Ok(closed_state) = self.fold_run_state(run_id) {
            crate::learning::capture_run_completed_signal(self, run_id, &closed_state, None);
        }
        self.release_all_leases_for_run(run_id);
        if let Ok(mut map) = self.run_worktrees.lock() {
            map.remove(run_id);
        }
        for tree in &worktrees {
            // best-effort: remove closed run worktree under worktrees_root.
            let _ = if repo_available {
                self.workspace.remove_run_tree(tree)
            } else {
                self.workspace.remove_orphaned_run_tree(tree)
            };
        }
        self.remove_run_runtime_dirs(run_id);
        if repo_available {
            if let Some(branch) = bound_branch {
                let summaries = self.store.list_runs().unwrap_or_default();
                let excluded = BTreeSet::from([run_id]);
                let kept_branches = self.kept_branches_excluding(&summaries, &excluded);
                if !kept_branches.contains(&branch) {
                    // best-effort: remove local branch belonging exclusively to the closed run.
                    let _ = self.workspace.delete_local_branch(&branch);
                }
            }
        }
        self.get_run(run_id)
    }

    /// Permanently deletes a `finished` or `closed` run (or a `stopped` run when
    /// `params.force` is `true`) along with its database records, residual worktree,
    /// local git branch, and newly unreferenced blobs under the shared GC/backup lock.
    pub async fn delete_run(
        &self,
        params: &RunDeleteParams,
    ) -> Result<RunDeleteResult, ProtocolError> {
        self.delete_run_with_repo_available(params, true, |_| {})
            .await
    }

    /// Variant of [`Self::delete_run`] that skips local git branch deletion and repo-scoped
    /// git worktree commands when `repo_available == false` (deleted/unregistered repository),
    /// preventing deletion of unrelated same-named branches in the default repository.
    pub async fn delete_run_with_repo_available(
        &self,
        params: &RunDeleteParams,
        repo_available: bool,
        on_deleted: impl FnOnce(&RunId),
    ) -> Result<RunDeleteResult, ProtocolError> {
        let run_id = &params.run_id;
        // Pre-check status before taking the synchronous GC lock so any lingering
        // ephemeral environment can be released asynchronously first without holding a MutexGuard.
        let initial_state = self.load_existing_run_state(run_id)?;
        Self::ensure_deletable_status(run_id, initial_state.status, params.force)?;
        self.terminate_live_sessions_for_run(run_id, &initial_state)
            .await;
        self.release_all_environments_for_run(run_id, "run_deleted", false)
            .await;

        let _gc_guard = self.gc_backup_lock.lock().map_err(|_| lock_err())?;
        let state = self.load_existing_run_state(run_id)?;
        Self::ensure_deletable_status(run_id, state.status, params.force)?;

        let candidate_trees = self.collect_run_worktrees(run_id);
        let bound_branch = state
            .bound_branch
            .clone()
            .or_else(|| self.run_branch_name(run_id));
        let owned_digests = self.store.list_run_object_refs(run_id).map_err(store_err)?;
        let summaries = self.store.list_runs().map_err(store_err)?;
        let excluded_for_branches = BTreeSet::from([run_id]);
        let kept_branches = self.kept_branches_excluding(&summaries, &excluded_for_branches);

        let (deleted, _) = self
            .store
            .delete_runs_records_with_public_event(std::slice::from_ref(run_id), params.force, None)
            .map_err(store_err)?;
        if deleted.is_empty() {
            return Err(ProtocolError::not_found("run", run_id.as_str()));
        }
        on_deleted(run_id);
        self.evict_run_in_memory_state(run_id);

        let mut removed_trees = Vec::new();
        for tree in &candidate_trees {
            let removed = if repo_available {
                self.workspace.remove_run_tree(tree).map_err(ws_err)?
            } else {
                self.workspace
                    .remove_orphaned_run_tree(tree)
                    .map_err(ws_err)?
            };
            if removed {
                removed_trees.push(tree.display().to_string());
            }
        }
        self.remove_run_runtime_dirs(run_id);

        let removed_branch = if repo_available {
            match bound_branch {
                Some(branch)
                    if !kept_branches.contains(&branch)
                        && self.workspace.delete_local_branch(&branch).unwrap_or(false) =>
                {
                    Some(branch)
                }
                _ => None,
            }
        } else {
            None
        };

        let still_referenced: BTreeSet<Digest> = self
            .store
            .referenced_objects()
            .map_err(store_err)?
            .into_iter()
            .collect();
        let grace = Duration::from_secs(INFLIGHT_BLOB_GC_GRACE_SECS);
        let mut removed_blobs = 0usize;
        let mut reclaimed_bytes = 0u64;
        for digest in owned_digests {
            if still_referenced.contains(&digest) || self.is_blob_pinned_in_flight(&digest) {
                continue;
            }
            if self
                .blobs
                .modified_age(&digest)
                .is_none_or(|age| age < grace)
            {
                continue;
            }
            let size = self.blobs.size(&digest).unwrap_or(0);
            if self.reclaim_unreferenced_blob(&digest, grace)? {
                removed_blobs = removed_blobs.saturating_add(1);
                reclaimed_bytes = reclaimed_bytes.saturating_add(size);
            }
        }
        if let Ok(mut cache) = self.checked_wf_cache.lock() {
            cache.invalidate();
        }
        Ok(RunDeleteResult {
            deleted: true,
            run_id: run_id.clone(),
            removed_trees,
            removed_branch,
            removed_blobs,
            reclaimed_bytes,
        })
    }

    fn reclaim_unreferenced_blob(
        &self,
        digest: &Digest,
        grace: Duration,
    ) -> Result<bool, ProtocolError> {
        if self.is_blob_pinned_in_flight(digest)
            || self.store.is_object_referenced(digest).map_err(store_err)?
        {
            return Ok(false);
        }
        self.blobs
            .delete_if_older_than(digest, grace)
            .map_err(store_err)
    }

    fn ensure_deletable_status(
        run_id: &RunId,
        status: RunStatus,
        force: bool,
    ) -> Result<(), ProtocolError> {
        match status {
            RunStatus::Running | RunStatus::Waiting => Err(ProtocolError::refused(
                "run_active",
                format!(
                    "run `{run_id}` is `{}` and cannot be deleted while active; stop or close it first",
                    status.as_str()
                ),
            )),
            RunStatus::Stopped if !force => Err(ProtocolError::refused(
                "run_stopped_requires_force",
                format!(
                    "run `{run_id}` is stopped and retains its worktree; pass `--force` to delete it permanently"
                ),
            )),
            RunStatus::Finished | RunStatus::Closed | RunStatus::Stopped => Ok(()),
        }
    }

    /// Bulk-deletes all `closed` runs (plus `finished` runs when `params.include_finished`
    /// is `true`) and reclaims orphaned worktrees, local branches, and unreferenced blobs in
    /// one atomic lock-guarded pass. When `params.dry_run` is `true`, returns the exact
    /// preview without mutating state.
    pub fn prune_runs(&self, params: &RunPruneParams) -> Result<RunPruneResult, ProtocolError> {
        self.prune_runs_with_resolver(
            params,
            None,
            |_| Ok(Some(("default".into(), PruneRunOwner::DefaultRepo))),
            None,
            |_, _| {},
        )
    }

    /// Multi-project variant of [`Self::prune_runs`] that resolves each run's owning
    /// [`PruneRunOwner`] (sharing the same store and GC lock) so worktrees, local git branches,
    /// and in-memory caches across registered repositories are pruned atomically under
    /// one GC lock critical section while orphaned runs never touch local git branches in the
    /// default repository.
    pub fn prune_runs_with_resolver<F>(
        &self,
        params: &RunPruneParams,
        scope: Option<&str>,
        mut resolve_owner: F,
        public_event_kind: Option<&str>,
        mut on_deleted: impl FnMut(&RunId, String),
    ) -> Result<RunPruneResult, ProtocolError>
    where
        F: FnMut(&RunId) -> Result<Option<(String, PruneRunOwner)>, ProtocolError>,
    {
        struct RepoPrunePlan {
            owner: Option<Arc<Engine>>,
            kept_branches: BTreeSet<String>,
            candidate_runs: Vec<RunId>,
            target_trees: BTreeSet<PathBuf>,
            target_branches: BTreeSet<String>,
        }

        let _gc_guard = self.gc_backup_lock.lock().map_err(|_| lock_err())?;
        let summaries = self.store.list_runs().map_err(store_err)?;
        let mut candidates = Vec::new();
        let mut projects = BTreeMap::new();
        let mut keep_runs = BTreeSet::new();

        let self_root_key =
            std::fs::canonicalize(&self.project_root).unwrap_or_else(|_| self.project_root.clone());
        let mut repo_plans: BTreeMap<PathBuf, RepoPrunePlan> = BTreeMap::new();
        let mut orphaned_candidate_runs: Vec<RunId> = Vec::new();
        let mut orphaned_target_trees: BTreeSet<PathBuf> = BTreeSet::new();
        repo_plans.insert(
            self_root_key.clone(),
            RepoPrunePlan {
                owner: None,
                kept_branches: BTreeSet::new(),
                candidate_runs: Vec::new(),
                target_trees: BTreeSet::new(),
                target_branches: BTreeSet::new(),
            },
        );

        for s in &summaries {
            let Some((project, owner)) = resolve_owner(&s.run)? else {
                // Another pod can delete a run between enumeration and owner lookup.
                if self
                    .store
                    .get_run_status(s.run.as_str())
                    .map_err(store_err)?
                    .is_none()
                {
                    continue;
                }
                return Err(ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("prune_owner_unavailable"),
                    "Cannot determine ownership for all runs",
                ));
            };
            let candidate = scope.is_none_or(|sc| sc == project)
                && (s.status == RunStatus::Closed
                    || (params.include_finished && s.status == RunStatus::Finished));
            if candidate {
                projects.insert(s.run.clone(), project);
                candidates.push(s.run.clone());
            } else {
                keep_runs.insert(s.run.to_string());
            }
            let owner_opt = match owner {
                PruneRunOwner::OrphanedStoreOnly => {
                    if candidate {
                        orphaned_candidate_runs.push(s.run.clone());
                    }
                    continue;
                }
                PruneRunOwner::DefaultRepo => None,
                PruneRunOwner::ProjectRepo(arc) => {
                    (!std::ptr::eq(Arc::as_ptr(&arc), self)).then_some(arc)
                }
            };
            let key = {
                let eng: &Engine = owner_opt.as_deref().unwrap_or(self);
                std::fs::canonicalize(&eng.project_root)
                    .unwrap_or_else(|_| eng.project_root.clone())
            };
            let plan = repo_plans.entry(key).or_insert_with(|| RepoPrunePlan {
                owner: owner_opt,
                kept_branches: BTreeSet::new(),
                candidate_runs: Vec::new(),
                target_trees: BTreeSet::new(),
                target_branches: BTreeSet::new(),
            });
            if candidate {
                plan.candidate_runs.push(s.run.clone());
            } else {
                let eng: &Engine = plan.owner.as_deref().unwrap_or(self);
                if let Some(branch) = eng.run_branch_name(&s.run) {
                    plan.kept_branches.insert(branch);
                }
            }
        }

        let mut claimed_trees: BTreeSet<PathBuf> = BTreeSet::new();
        for plan in repo_plans.values_mut() {
            plan.candidate_runs.sort();
            let eng: &Engine = plan.owner.as_deref().unwrap_or(self);
            for rid in &plan.candidate_runs {
                for tree in eng.collect_run_worktrees(rid) {
                    if claimed_trees.insert(tree.clone()) {
                        plan.target_trees.insert(tree);
                    }
                }
            }
        }
        orphaned_candidate_runs.sort();
        for rid in &orphaned_candidate_runs {
            for tree in self.collect_run_worktrees(rid) {
                if claimed_trees.insert(tree.clone()) {
                    orphaned_target_trees.insert(tree);
                }
            }
        }

        candidates.sort();
        // Orphans have no owner that a project-scoped caller can verify.
        if scope.is_none() {
            let orphan_scan = self.workspace.gc(&keep_runs, true).map_err(ws_err)?;
            if let Some(self_plan) = repo_plans.get_mut(&self_root_key) {
                for tree in orphan_scan.removed_trees {
                    if let Some(canon) = self.workspace.confine_existing_run_tree(&tree) {
                        if claimed_trees.insert(canon.clone()) {
                            self_plan.target_trees.insert(canon);
                        }
                    }
                }
            }
        }
        for plan in repo_plans.values_mut() {
            let eng: &Engine = plan.owner.as_deref().unwrap_or(self);
            for rid in &plan.candidate_runs {
                if let Some(branch) = eng.run_branch_name(rid) {
                    if !plan.kept_branches.contains(&branch)
                        && eng.workspace.is_deletable_local_branch_ignoring_worktrees(
                            &branch,
                            &plan.target_trees,
                        )
                    {
                        plan.target_branches.insert(branch);
                    }
                }
            }
        }

        let stored = if scope.is_some() {
            let mut owned = BTreeSet::new();
            for rid in &candidates {
                owned.extend(self.store.list_run_object_refs(rid).map_err(store_err)?);
            }
            owned.into_iter().collect()
        } else {
            self.blobs.list().map_err(store_err)?
        };
        let still_referenced = self
            .store
            .referenced_objects_excluding_runs(&candidates)
            .map_err(store_err)?;
        let grace = Duration::from_secs(INFLIGHT_BLOB_GC_GRACE_SECS);
        let mut candidate_blobs: Vec<(Digest, u64)> = Vec::new();
        for digest in stored {
            if still_referenced.contains(&digest) || self.is_blob_pinned_in_flight(&digest) {
                continue;
            }
            if self
                .blobs
                .modified_age(&digest)
                .is_none_or(|age| age < grace)
            {
                continue;
            }
            let size = self.blobs.size(&digest).unwrap_or(0);
            candidate_blobs.push((digest, size));
        }

        if params.dry_run {
            let mut removed_trees: Vec<String> = repo_plans
                .values()
                .flat_map(|p| p.target_trees.iter().map(|t| t.display().to_string()))
                .chain(
                    orphaned_target_trees
                        .iter()
                        .map(|t| t.display().to_string()),
                )
                .collect();
            removed_trees.sort();
            let mut removed_branches: Vec<String> = repo_plans
                .values()
                .flat_map(|p| p.target_branches.iter().cloned())
                .collect();
            removed_branches.sort();
            let reclaimed_bytes = candidate_blobs
                .iter()
                .fold(0u64, |acc, (_, sz)| acc.saturating_add(*sz));
            return Ok(RunPruneResult {
                dry_run: true,
                deleted_runs: candidates,
                removed_trees,
                removed_branches,
                removed_blobs: candidate_blobs.len(),
                reclaimed_bytes,
            });
        }

        let planned_trees: Vec<String> = {
            let mut t: Vec<String> = repo_plans
                .values()
                .flat_map(|p| p.target_trees.iter().map(|p| p.display().to_string()))
                .chain(
                    orphaned_target_trees
                        .iter()
                        .map(|t| t.display().to_string()),
                )
                .collect();
            t.sort();
            t
        };
        let planned_branches: Vec<String> = {
            let mut b: Vec<String> = repo_plans
                .values()
                .flat_map(|p| p.target_branches.iter().cloned())
                .collect();
            b.sort();
            b
        };
        let planned_reclaimed_bytes = candidate_blobs
            .iter()
            .fold(0u64, |acc, (_, sz)| acc.saturating_add(*sz));
        // Commit DB run deletion and the `RunsPruned` public event atomically BEFORE
        // best-effort filesystem worktree/blob reclamation so failed DB commits never
        // destroy live run artifacts. Because filesystem cleanup follows the DB commit,
        // the event labels filesystem counts explicitly as `planned_*` rather than
        // overstating them as already-reclaimed.
        let event_meta = public_event_kind.map(|kind| {
            let at_ms = (self.clock)().as_millis();
            (
                at_ms,
                kind,
                serde_json::json!({
                    "event": kind,
                    "include_finished": params.include_finished,
                    "reclamation": "planned",
                    "planned_trees": planned_trees,
                    "planned_branches": planned_branches,
                    "planned_blobs": candidate_blobs.len(),
                    "planned_reclaimed_bytes": planned_reclaimed_bytes,
                }),
            )
        });
        let (deleted_runs, _) = self
            .store
            .delete_runs_records_with_public_event(&candidates, false, event_meta)
            .map_err(store_err)?;
        // Notify at the commit boundary, even if filesystem cleanup fails.
        for rid in &deleted_runs {
            if let Some(project) = projects.remove(rid) {
                on_deleted(rid, project);
            }
        }
        let deleted_set: BTreeSet<&RunId> = deleted_runs.iter().collect();

        for plan in repo_plans.values() {
            let eng: &Engine = plan.owner.as_deref().unwrap_or(self);
            for rid in &plan.candidate_runs {
                if !deleted_set.contains(rid) {
                    continue;
                }
                for (_, prov) in eng.take_all_run_environments(rid) {
                    // best-effort: ensure no lingering Compose env survives run prune.
                    let _ = eng.compose_envs.release(&prov.stack_id);
                }
                eng.evict_run_in_memory_state(rid);
                if plan.owner.is_some() {
                    self.evict_run_in_memory_state(rid);
                }
                eng.remove_run_runtime_dirs(rid);
            }
        }
        for rid in &orphaned_candidate_runs {
            if !deleted_set.contains(rid) {
                continue;
            }
            for (_, prov) in self.take_all_run_environments(rid) {
                // best-effort: ensure no lingering Compose env survives orphaned run prune.
                let _ = self.compose_envs.release(&prov.stack_id);
            }
            self.evict_run_in_memory_state(rid);
            self.remove_run_runtime_dirs(rid);
        }

        let mut removed_trees = Vec::new();
        let mut removed_branches = Vec::new();
        for plan in repo_plans.values() {
            let eng: &Engine = plan.owner.as_deref().unwrap_or(self);
            for tree in &plan.target_trees {
                if eng.workspace.remove_run_tree(tree).map_err(ws_err)? {
                    removed_trees.push(tree.display().to_string());
                }
            }
            for branch in &plan.target_branches {
                if eng.workspace.delete_local_branch(branch).unwrap_or(false) {
                    removed_branches.push(branch.clone());
                }
            }
            if let Ok(mut cache) = eng.checked_wf_cache.lock() {
                cache.invalidate();
            }
        }
        for tree in &orphaned_target_trees {
            if self
                .workspace
                .remove_orphaned_run_tree(tree)
                .map_err(ws_err)?
            {
                removed_trees.push(tree.display().to_string());
            }
        }
        removed_trees.sort();
        removed_branches.sort();

        let mut removed_blobs = 0usize;
        let mut reclaimed_bytes = 0u64;
        for (digest, size) in candidate_blobs {
            if self.reclaim_unreferenced_blob(&digest, grace)? {
                removed_blobs = removed_blobs.saturating_add(1);
                reclaimed_bytes = reclaimed_bytes.saturating_add(size);
            }
        }
        Ok(RunPruneResult {
            dry_run: false,
            deleted_runs,
            removed_trees,
            removed_branches,
            removed_blobs,
            reclaimed_bytes,
        })
    }

    /// Records acceptance for one live target. The dispatcher forwards only to the selected lease.
    pub async fn steer_session(
        &self,
        params: &SessionMessageParams,
        interrupt: bool,
        actor: Actor,
    ) -> Result<Option<yunta_domain::cluster::WorkerLeaseRecord>, ProtocolError> {
        let state = self.load_existing_run_state(&params.run_id)?;
        let target = self.steering_target(params, &state)?;
        let session = match &target {
            SteeringTarget::Local(id, _) | SteeringTarget::Worker(id, _) => id,
        };
        let msg = params.message.as_deref().unwrap_or("");
        let digest = self
            .blobs
            .put(msg.as_bytes(), effective_object_size_limit(&state.config))
            .map_err(store_err)?;
        let _steer_blob_pin = self.pin_in_flight_blob(digest.clone());
        self.append_next(
            &params.run_id,
            actor,
            EventBody::MessageAccepted {
                session: session.clone(),
                text: digest.clone(),
                interrupt,
            },
        )?;
        match target {
            SteeringTarget::Worker(_, lease) => Ok(Some(lease)),
            SteeringTarget::Local(_, handle) => {
                if !msg.trim().is_empty() {
                    handle
                        .steer_inbox
                        .lock()
                        .map_err(|_| {
                            ProtocolError::refused(
                                "session_unavailable",
                                "Session inbox unavailable. Keep your draft.",
                            )
                        })?
                        .push_back((msg.to_string(), digest, interrupt));
                }
                if interrupt {
                    handle.control.interrupt().await.map_err(|_|ProtocolError::refused("interrupt_unconfirmed","Yunta records the request but the agent does not confirm interruption. Check the session before retrying."))?;
                }
                Ok(None)
            }
        }
    }

    /// Returns the folded [`RunView`] snapshot for `run_id`.
    pub fn get_run(&self, run_id: &RunId) -> Result<RunView, ProtocolError> {
        let (events, live) = self.budgets.snapshot(self, run_id)?;
        if events.is_empty() {
            return Err(ProtocolError::not_found("run", run_id.as_str()));
        }
        let checked = self.checked_workflow_for_run(run_id);
        let fallback = checked
            .is_none()
            .then(|| self.workflow_for_run(run_id))
            .flatten();
        let wf = checked.as_ref().map(|c| &c.workflow).or(fallback.as_ref());
        let req = self
            .requests
            .lock()
            .ok()
            .and_then(|m| m.get(run_id).cloned())
            .or_else(|| {
                events.iter().find_map(|ev| match &ev.body {
                    EventBody::RunCreated { inputs, .. } => inputs.get("request").cloned(),
                    _ => None,
                })
            });
        let mut view =
            project_run_view(run_id, &events, wf, req, &|digest| self.recent_blob(digest));
        if let Some(original) = &view.corrects {
            if self
                .store_arc()
                .get_run_status(original.as_str())
                .map_err(store_err)?
                .is_none()
            {
                view.corrects = None;
            }
        }
        if let Some(checked) = checked.as_ref() {
            let state = events.iter().fold(RunState::default(), fold);
            let reasons = yunta_domain::scheduler::excluded_reasons(&state, checked);
            for entry in &mut view.route.nodes {
                entry.excluded_reason = reasons.get(&entry.path).map(|s| s.to_string());
                entry.in_walk = entry.excluded_reason.is_none();
            }
            view.route.stops = yunta_domain::outline::stops(&state, checked);
            view.usage.cap =
                crate::exec_loop::budget::ceiling(self, &state, false).unwrap_or_default();
        }
        for session in &mut view.sessions {
            if let Some(a) = &mut session.accounting {
                if let Some(reported) = live.get(&session.id) {
                    let held = a.reserved_weighted.saturating_add(a.in_flight_weighted);
                    a.in_flight_weighted = *reported;
                    a.reserved_weighted = held.saturating_sub(*reported);
                }
            }
        }
        Ok(view)
    }

    /// Returns `(live_running_count, waiting_count)` from the lock-free atomic snapshot
    /// maintained by [`SqliteStore`] on every committed run transition.
    #[must_use]
    pub fn run_status_counts(&self) -> (usize, usize) {
        self.run_counts.snapshot()
    }

    /// Returns the observed raw token floor and liveness at one log revision.
    /// A waiting run can have sibling turns in flight. Storage failure cannot
    /// authorize an empty budget.
    pub fn live_gateway_usage(&self, run_id: &str) -> Result<Option<u64>, ProtocolError> {
        let Ok(parsed) = RunId::parse(run_id) else {
            return Ok(None);
        };
        let state = self.fold_run_state(&parsed)?;
        if state.last_seq == 0 || !matches!(state.status, RunStatus::Running | RunStatus::Waiting) {
            return Ok(None);
        }
        let mut t = state.tokens;
        // Gateway quotas count raw observed tokens. A final receipt removes the
        // partial observation in the same fold that adds its settled counters.
        for reported in state.partial_usage.values() {
            t.add_assign(*reported);
        }
        Ok(Some(
            t.uncached_input
                .saturating_add(t.cache_write)
                .saturating_add(t.cache_read)
                .saturating_add(t.output),
        ))
    }

    /// Lists all runs in the store as [`RunView`] snapshots.
    pub fn list_runs(&self) -> Result<Vec<RunView>, ProtocolError> {
        let summaries = self.store.list_runs().map_err(store_err)?;
        let mut out = Vec::with_capacity(summaries.len());
        for s in summaries {
            if let Ok(v) = self.get_run(&s.run) {
                out.push(v);
            }
        }
        Ok(out)
    }

    /// Returns all raw events for `run_id`.
    pub fn events_for_run(&self, run_id: &RunId) -> Result<Vec<Event>, ProtocolError> {
        self.store.events_for_run(run_id).map_err(store_err)
    }

    /// Returns the hydrated [`DecisionView`] for `(run_id, decision_id)`, as a local reader sees
    /// it.
    pub fn get_decision(
        &self,
        run_id: &RunId,
        decision_id: &DecisionId,
    ) -> Result<DecisionView, ProtocolError> {
        self.get_decision_for_reader(run_id, decision_id, false)
    }

    /// Returns the hydrated [`DecisionView`] for `(run_id, decision_id)`. A `remote` reader's view
    /// is projected from events redacted for a remote reader, so it holds no daemon-side detail
    /// of a launch, and why `rebind` is withheld reads as a remote reader may read it. What an
    /// open decision offers that the configuration or the organization decides is read now: the
    /// runner `rebind` applies, and the grant a cap decision proposes.
    pub fn get_decision_for_reader(
        &self,
        run_id: &RunId,
        decision_id: &DecisionId,
        remote: bool,
    ) -> Result<DecisionView, ProtocolError> {
        let events = self.events_for_run(run_id)?;
        let mut read = events.clone();
        if remote {
            for event in &mut read {
                event.body.redact_launch_for_remote();
            }
        }
        let wf = self.workflow_for_run(run_id);
        let mut view =
            project_decision_view(run_id, decision_id, &read, wf.as_ref(), self.blobs.as_ref())?;
        let lists = |option: &str| view.menu.iter().any(|e| e.option.as_str() == option);
        let rebind = view.kind == DecisionKind::Failure && lists("rebind");
        let grant = view.kind == DecisionKind::Cap && lists("grant");
        if view.open && (rebind || grant) {
            let state = events.iter().fold(RunState::default(), fold);
            if rebind {
                let drift = self.live_drift(run_id, &state, &events, &view.node, remote);
                show_live_drift(&mut view, &state, drift);
            }
            if grant {
                let offered = self.offered_grant(run_id, &state, &events, &view.node);
                show_offered_grant(&mut view, offered);
            }
        }
        Ok(view)
    }

    /// Returns one paginated slice of recorded events for `run_id` strictly after `after_seq`.
    pub fn events_for_run_page(
        &self,
        run_id: &RunId,
        after_seq: u64,
        limit: Option<usize>,
    ) -> Result<(Vec<Event>, bool), ProtocolError> {
        self.store
            .events_for_run_page(run_id, after_seq, limit)
            .map_err(store_err)
    }

    /// Returns the stored [`Receipt`] for `run_id`.
    pub fn get_receipt(&self, run_id: &RunId) -> Result<Receipt, ProtocolError> {
        let verify = self.verify_run(run_id)?;
        verify
            .receipt
            .ok_or_else(|| ProtocolError::not_found("receipt", run_id.as_str()))
    }

    /// A plan accepted in `run_id` with every check it promises, whether or not a gate shows it.
    pub fn run_plan(&self, run_id: &RunId, document: &Digest) -> Result<RunPlan, ProtocolError> {
        let events = self.events_for_run(run_id)?;
        if events.is_empty() {
            return Err(ProtocolError::not_found("run", run_id.as_str()));
        }
        project_run_plan(document, &events, &|digest| self.recent_blob(digest))
            .ok_or_else(|| ProtocolError::not_found("plan", document.as_str()))
    }

    /// Verifies receipt integrity for `run_id`.
    pub fn verify_run(&self, run_id: &RunId) -> Result<VerifyReport, ProtocolError> {
        let events = self.events_for_run(run_id)?;
        if events.is_empty() {
            return Err(ProtocolError::not_found("run", run_id.as_str()));
        }
        Ok(verify_run_receipt(run_id, &events, self.blobs.as_ref()))
    }

    /// Returns the set of content-addressed blob digests currently referenced by `run_id`,
    /// used to scope `RunTool::Read` strictly to the active run.
    #[must_use]
    pub fn run_blob_digests(&self, run_id: &RunId) -> BTreeSet<Digest> {
        self.store
            .list_run_object_refs(run_id)
            .unwrap_or_default()
            .into_iter()
            .collect()
    }

    /// Returns aggregate [`StatsView`] across all runs (or filtered to one run/workflow).
    pub fn stats(
        &self,
        run_id: Option<&RunId>,
        workflow: Option<&str>,
    ) -> Result<StatsView, ProtocolError> {
        if self.active_policy().is_some_and(|p| !p.metrics_allowed) {
            return Err(ProtocolError::refused(
                "feature_disabled",
                "organization metrics are disabled by policy",
            ));
        }
        let runs: Vec<RunView> = if let Some(id) = run_id {
            vec![self.get_run(id)?]
        } else {
            self.list_runs()?
                .into_iter()
                .filter(|r| workflow.is_none_or(|w| r.workflow == w))
                .collect()
        };
        Ok(compute_stats(&runs))
    }

    /// Computes aggregate [`StatsView`] over an already-authorized slice of runs.
    pub fn stats_for_runs(&self, runs: &[RunView]) -> Result<StatsView, ProtocolError> {
        if self.active_policy().is_some_and(|p| !p.metrics_allowed) {
            return Err(ProtocolError::refused(
                "feature_disabled",
                "organization metrics are disabled by policy",
            ));
        }
        Ok(compute_stats(runs))
    }

    /// Runs workspace and blob garbage collection keeping worktrees for live runs
    /// and every content-addressed object referenced in `object_refs`, serialized with [`Self::backup`].
    ///
    /// Lists blob candidates before reading `object_refs` so concurrent writers that
    /// `put` a blob and commit its event cannot be raced, and skips young unreferenced
    /// blobs when any run is actively executing.
    pub fn gc(&self, dry_run: bool) -> Result<GcReport, ProtocolError> {
        let _gc_guard = self.gc_backup_lock.lock().map_err(|_| lock_err())?;
        if !dry_run {
            if let Ok(mut cache) = self.checked_wf_cache.lock() {
                cache.invalidate();
            }
            if let Some(pol) = self.active_policy() {
                let now_ms = (self.clock)().as_millis();
                if pol.metrics_retention_max_days > 0 {
                    let cutoff = now_ms.saturating_sub(
                        i64::from(pol.metrics_retention_max_days).saturating_mul(RETENTION_DAY_MS),
                    );
                    // best-effort: enforce metrics retention window during gc.
                    let _ = self.store.prune_metrics_before(cutoff);
                }
                if pol.learning_retention_max_days > 0 {
                    let cutoff = now_ms.saturating_sub(
                        i64::from(pol.learning_retention_max_days).saturating_mul(RETENTION_DAY_MS),
                    );
                    // best-effort: enforce learning retention window during gc.
                    let _ = self.store.prune_learning_before(cutoff);
                }
            }
        }
        let runs = self.list_runs()?;
        let keep: BTreeSet<String> = runs
            .into_iter()
            .filter(|r| !r.status.is_final())
            .map(|r| r.id.to_string())
            .collect();
        let ws_report = self.workspace.gc(&keep, dry_run).map_err(ws_err)?;

        let stored = self.blobs.list().map_err(store_err)?;
        let referenced: BTreeSet<Digest> = {
            let store = &*self.store;
            store
                .referenced_objects()
                .map_err(store_err)?
                .into_iter()
                .collect()
        };
        let grace = Duration::from_secs(INFLIGHT_BLOB_GC_GRACE_SECS);
        let mut removed_blobs = Vec::new();
        for digest in stored {
            if referenced.contains(&digest) || self.is_blob_pinned_in_flight(&digest) {
                continue;
            }
            if dry_run {
                if self
                    .blobs
                    .modified_age(&digest)
                    .is_none_or(|age| age < grace)
                {
                    continue;
                }
                removed_blobs.push(digest);
            } else {
                // Skip young blobs via cheap stat pre-filter before hitting durable object_refs.
                if self
                    .blobs
                    .modified_age(&digest)
                    .is_none_or(|age| age < grace)
                {
                    continue;
                }
                if self.reclaim_unreferenced_blob(&digest, grace)? {
                    removed_blobs.push(digest);
                }
            }
        }
        // Invalidate again after deleting blobs so any in-flight `prepare_work_item_blocking`
        // that populated a cache entry during GC cannot leave a digest pointing at a deleted blob.
        if !dry_run {
            if let Ok(mut cache) = self.checked_wf_cache.lock() {
                cache.invalidate();
            }
        }
        Ok(GcReport {
            removed_trees: ws_report.removed_trees,
            removed_blobs,
        })
    }

    /// Recover a driver's state after restart. A waiting run can lose its process
    /// between opening a question and closing the session. Release only process
    /// ownership, preserving parked handles, pending decisions and token claims.
    pub async fn resume_interrupted_run(
        &self,
        run_id: &RunId,
        actor: Actor,
    ) -> Result<(), ProtocolError> {
        for _ in 0..MAX_WORKER_TRANSITION_RETRIES {
            let state = self.fold_run_state(run_id)?;
            if !matches!(state.status, RunStatus::Running | RunStatus::Waiting)
                || self
                    .run_drivers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(run_id)
                    .and_then(|driver| driver.upgrade())
                    .is_some()
            {
                return Ok(());
            }
            let waiting = state.status == RunStatus::Waiting;
            let recovery = if waiting {
                state
                    .active_sessions
                    .keys()
                    .map(|session| {
                        (
                            actor.clone(),
                            EventBody::SessionLost {
                                session: session.clone(),
                                cause: "Driver restarted while waiting for a decision".to_string(),
                            },
                        )
                    })
                    .collect::<Vec<_>>()
            } else {
                if let Some(org) = self.active_policy() {
                    self.validate_run_continuation_or_fault(run_id, &state, &org)?;
                }

                if !state.active_sessions.is_empty() || state.nodes.values().any(|ns| ns.in_flight)
                {
                    vec![(
                        actor.clone(),
                        EventBody::RunResumed {
                            runner_override: None,
                        },
                    )]
                } else {
                    Vec::new()
                }
            };
            if !recovery.is_empty() {
                match self.store.append_checked_batch(
                    run_id,
                    state.last_seq,
                    (self.clock)(),
                    recovery,
                ) {
                    Ok(Some(_)) => self.emit_run_event(run_id),
                    Err(StoreError::SequenceMismatch { .. }) => continue,
                    Ok(None) | Err(StoreError::RunFinalized { .. }) => return Ok(()),
                    Err(err) => return Err(store_err(err)),
                }
            }
            if waiting {
                return Ok(());
            }
            return self.drive_run(run_id, actor).await;
        }
        Err(ProtocolError::new(
            ErrorCode::Conflict,
            Some("concurrent_run_event"),
            "run changed during recovery",
        ))
    }

    /// Rebuilds all derived projections from the append-only event log.
    pub fn rebuild_projections(&self) -> Result<(), ProtocolError> {
        self.store.rebuild_projections().map_err(store_err)
    }

    /// Provisions an egress-blocked ephemeral environment stack (`internal: true`),
    /// enforcing `policy.environments_registries_allow`, `@sha256:` digest pins, and
    /// `limits.parallel_environments`, and appends `environment_provisioned` to the run log.
    pub fn provision_environment(
        &self,
        run_id: &RunId,
        spec: &yunta_domain::environment::EnvironmentSpec,
        policy: Option<&OrgPolicy>,
    ) -> Result<ProvisionedEnvironment, ProtocolError> {
        let allowed = policy.map_or(&[][..], |p| p.environments_registries_allow.as_slice());
        let env_name = yunta_domain::id::EnvName::parse(&spec.name)
            .map_err(|e| ProtocolError::invalid("env_name", e.to_string()))?;
        let provisioned = self
            .compose_envs
            .provision(run_id.as_str(), spec, allowed)
            .map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Refused,
                    Some("environment_policy"),
                    e.to_string(),
                )
            })?;
        let mut endpoint_map = BTreeMap::new();
        for ep in &provisioned.endpoints {
            let label = if ep.port > 0 {
                format!("{}:{}", ep.host, ep.port)
            } else if let Some(ref sock) = ep.unix_socket {
                format!("unix:{sock}")
            } else {
                format!("{}:{}", ep.host, ep.port)
            };
            endpoint_map.insert(ep.service.clone(), label);
        }
        self.append_next(
            run_id,
            Actor::engine(),
            EventBody::EnvironmentProvisioned {
                env_name,
                endpoints: endpoint_map,
            },
        )?;
        Ok(provisioned)
    }

    /// Tears down a provisioned ephemeral environment stack cleanly and appends
    /// `environment_released` to the run log.
    pub fn release_environment(
        &self,
        run_id: &RunId,
        env_name: &str,
        stack_id: &str,
        reason: &str,
    ) -> Result<TeardownReport, ProtocolError> {
        let parsed_name = yunta_domain::id::EnvName::parse(env_name)
            .map_err(|e| ProtocolError::invalid("env_name", e.to_string()))?;
        let report = self.compose_envs.release(stack_id).map_err(|e| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("environment_release"),
                e.to_string(),
            )
        })?;
        self.append_next(
            run_id,
            Actor::engine(),
            EventBody::EnvironmentReleased {
                env_name: parsed_name,
                reason: reason.to_string(),
            },
        )?;
        Ok(report)
    }

    /// Returns the number of currently active ephemeral environment stacks.
    pub fn active_environment_count(&self) -> usize {
        self.compose_envs.active_count()
    }

    /// Returns a reference to the engine's Compose (`bollard`) environment manager.
    pub fn compose_envs(&self) -> &ComposeEnvManager {
        &self.compose_envs
    }

    /// Registers a daemon-owned loopback TCP port (such as `--listen` or `yunta open`) that
    /// macOS Seatbelt `loopback_ipc` sessions must deny direct outbound access to unless authorized.
    pub fn register_denied_loopback_port(&self, port: u16) {
        if let Ok(mut guard) = self.denied_loopback_ports.lock() {
            if !guard.contains(&port) {
                guard.push(port);
            }
        }
    }

    /// Removes an ephemeral daemon loopback port (such as `yunta open`) once its listener stops
    /// so reused ephemeral ports are not left permanently denied.
    pub fn unregister_denied_loopback_port(&self, port: u16) {
        if let Ok(mut guard) = self.denied_loopback_ports.lock() {
            guard.retain(|&p| p != port);
        }
    }

    /// Returns loopback TCP ports (daemon listeners + other runs' active Compose forwarders)
    /// that `exclude_run_id` must not reach directly over `loopback_ipc`.
    pub(crate) fn denied_loopback_ports_for_run(&self, exclude_run_id: &RunId) -> Vec<u16> {
        let mut ports = self
            .denied_loopback_ports
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        for port in self
            .compose_envs
            .active_loopback_ports_excluding(exclude_run_id.as_str())
        {
            if !ports.contains(&port) {
                ports.push(port);
            }
        }
        ports
    }

    /// Returns all daemon listener and active Compose forwarder loopback ports (used outside a
    /// specific run, such as `box.run`, `run.preflight`, and model discovery).
    pub fn all_denied_loopback_ports(&self) -> Vec<u16> {
        let mut ports = self
            .denied_loopback_ports
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        for port in self.compose_envs.active_loopback_ports_excluding("") {
            if !ports.contains(&port) {
                ports.push(port);
            }
        }
        ports
    }

    /// Returns a reference to the engine's Kubernetes (`kube`) environment manager.
    pub fn k8s_envs(&self) -> &crate::cluster::K8sEnvManager {
        &self.k8s_envs
    }

    /// Configures the runtime backend used for ephemeral environments (for example enabling
    /// real Docker/Podman provisioning via [`ComposeBackend::Bollard`]).
    pub fn set_compose_backend(&self, backend: ComposeBackend) -> Result<(), ProtocolError> {
        self.compose_envs.set_backend(backend).map_err(|e| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("environment_backend"),
                e.to_string(),
            )
        })
    }

    pub(crate) fn record_run_environment(
        &self,
        run_id: &RunId,
        env_name: yunta_domain::id::EnvName,
        provisioned: ProvisionedEnvironment,
    ) -> Result<(), ProtocolError> {
        self.run_environments
            .lock()
            .map_err(|_| lock_err())?
            .insert((run_id.clone(), env_name), provisioned);
        Ok(())
    }

    pub(crate) fn take_run_environment(
        &self,
        run_id: &RunId,
        env_name: &yunta_domain::id::EnvName,
    ) -> Result<Option<ProvisionedEnvironment>, ProtocolError> {
        Ok(self
            .run_environments
            .lock()
            .map_err(|_| lock_err())?
            .remove(&(run_id.clone(), env_name.clone())))
    }

    pub(crate) fn take_all_run_environments(
        &self,
        run_id: &RunId,
    ) -> Vec<(yunta_domain::id::EnvName, ProvisionedEnvironment)> {
        let Ok(mut guard) = self.run_environments.lock() else {
            return Vec::new();
        };
        let keys: Vec<(RunId, yunta_domain::id::EnvName)> = guard
            .keys()
            .filter(|(rid, _)| rid == run_id)
            .cloned()
            .collect();
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(prov) = guard.remove(&key) {
                out.push((key.1, prov));
            }
        }
        out
    }

    /// Returns all active sandbox forwarder endpoints and `YUNTA_ENV_*` environment variables
    /// currently provisioned for `run_id`.
    pub(crate) fn active_run_env_bindings(
        &self,
        run_id: &RunId,
    ) -> (
        Vec<yunta_sandbox::confinement::EnvEndpoint>,
        BTreeMap<String, String>,
    ) {
        let Ok(guard) = self.run_environments.lock() else {
            return (Vec::new(), BTreeMap::new());
        };
        let mut endpoints = Vec::new();
        let mut env_vars = BTreeMap::new();
        for ((rid, _), prov) in guard.iter() {
            if rid == run_id {
                endpoints.extend(prov.sandbox_endpoints.iter().cloned());
                env_vars.extend(yunta_domain::environment::env_vars_for_endpoints(
                    &prov.endpoints,
                ));
            }
        }
        (endpoints, env_vars)
    }

    /// Parses `$YUNTA_REPORT` JUnit XML, enforces vacuous-subset rejection, records
    /// `flake_diagnosed` into the run log, and updates `flaky_tests` when a preexisting
    /// base flake is proven (`F_head != empty && F_head <= F_base`).
    pub fn diagnose_guard_flakiness(
        &self,
        run_id: &RunId,
        project_id: &str,
        command: &str,
        head_exit_ok: bool,
        head_junit_xml: &str,
        base_junit_xmls: &[&str],
    ) -> Result<yunta_domain::flakiness::FlakeDiagnosis, ProtocolError> {
        let head_parsed = yunta_domain::flakiness::parse_junit_xml(head_junit_xml);
        let mut base_reports = Vec::new();
        for xml in base_junit_xmls {
            if let Ok(r) = yunta_domain::flakiness::parse_junit_xml(xml) {
                base_reports.push(r);
            }
        }
        let diagnosis = yunta_domain::flakiness::diagnose_preexisting_base_flake(
            head_exit_ok,
            head_parsed.as_ref(),
            &base_reports,
        );
        if let yunta_domain::flakiness::FlakeDiagnosis::PreexistingBaseFlake {
            ref failing_head,
            ..
        } = diagnosis
        {
            self.append_next(
                run_id,
                Actor::engine(),
                EventBody::FlakeDiagnosed {
                    command: command.to_string(),
                    classification: yunta_domain::event::FlakeClass::PreexistingBaseFlake,
                },
            )?;
            let now_ms = (self.clock)().as_millis();
            let store = &*self.store;
            for test_id in failing_head {
                store
                    .upsert_flaky_test(project_id, test_id, now_ms, false)
                    .map_err(store_err)?;
            }
        }
        Ok(diagnosis)
    }

    /// Updates project merge queue configuration override (`mode`, `on_stale_approval`, `max_repairs`).
    pub fn set_merge_queue_config(
        &self,
        cfg: yunta_domain::merge_queue::MergeQueueConfig,
    ) -> Result<(), ProtocolError> {
        *self.merge_queue_config.lock().map_err(|_| lock_err())? = Some(cfg);
        Ok(())
    }

    /// Returns effective merge queue configuration (explicit override if set, otherwise parsed from project config).
    pub fn effective_merge_queue_config(
        &self,
    ) -> Result<yunta_domain::merge_queue::MergeQueueConfig, ProtocolError> {
        if let Some(cfg) = self
            .merge_queue_config
            .lock()
            .map_err(|_| lock_err())?
            .clone()
        {
            return Ok(cfg);
        }
        Ok(self.load_config().run.merge_queue)
    }

    /// Enqueues a PR into the PR-only merge queue without mutating the finished parent run.
    ///
    /// Requires the parent run to exist, be in [`RunStatus::Finished`], pass full cryptographic
    /// receipt verification against its durable blob, target a non-protected PR branch, and match
    /// live forge PR identity (non-fork, open, matching head/base branches) whenever known.
    pub fn merge_queue_enqueue(
        &self,
        params: &yunta_protocol::methods::MergeQueueEnqueueParams,
    ) -> Result<yunta_domain::merge_queue::MergeQueueItem, ProtocolError> {
        yunta_workspace::git::validate_branch_name(&params.branch_name).map_err(ws_err)?;
        yunta_workspace::git::validate_branch_name(&params.target_branch).map_err(ws_err)?;
        if params.branch_name == params.target_branch
            || yunta_domain::merge_queue::is_protected_branch(&params.branch_name)
        {
            return Err(ProtocolError::refused(
                "protected_branch_push",
                format!(
                    "refusing to enqueue protected branch `{}` as PR head branch",
                    params.branch_name
                ),
            ));
        }
        let parent = self.get_run(&params.run_id)?;
        if parent.status != RunStatus::Finished {
            return Err(ProtocolError::refused(
                "parent_run_not_finished",
                format!(
                    "parent run `{}` must be finished before enqueueing PR #{}",
                    params.run_id.as_str(),
                    params.pr_number
                ),
            ));
        }
        let Some(parent_receipt) = parent.receipt else {
            return Err(ProtocolError::refused(
                "missing_parent_receipt",
                format!(
                    "parent run `{}` has no persisted receipt digest and cannot be enqueued",
                    params.run_id.as_str()
                ),
            ));
        };
        let verified = self.verify_run(&params.run_id)?;
        if !verified.ok || verified.receipt_digest.as_ref() != Some(&parent_receipt) {
            return Err(ProtocolError::refused(
                "parent_receipt_invalid",
                format!(
                    "parent run `{}` receipt verification failed: {}",
                    params.run_id.as_str(),
                    if verified.reasons.is_empty() {
                        "recorded receipt digest mismatch".to_string()
                    } else {
                        verified.reasons.join("; ")
                    }
                ),
            ));
        }
        let parent_events = self.events_for_run(&params.run_id)?;
        if let Some(recorded_pr_number) = parent_events.iter().rev().find_map(|ev| match ev.body {
            EventBody::PullRequestOpened { number, .. } => Some(number),
            _ => None,
        }) {
            if recorded_pr_number != params.pr_number {
                return Err(ProtocolError::refused(
                    "parent_pr_mismatch",
                    format!(
                        "parent run `{}` opened PR #{recorded_pr_number} and cannot authorize PR #{}",
                        params.run_id.as_str(),
                        params.pr_number
                    ),
                ));
            }
        }
        let project_key = params
            .project_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("default");
        let tracked_prs = self
            .store
            .list_tracked_prs(Some(project_key))
            .map_err(store_err)?;
        if let Some(existing_tracked) = tracked_prs
            .iter()
            .find(|p| p.run_id == params.run_id.as_str() && p.pr_number != params.pr_number)
        {
            return Err(ProtocolError::refused(
                "parent_pr_mismatch",
                format!(
                    "parent run `{}` is already bound to tracked PR #{} and cannot authorize PR #{}",
                    params.run_id.as_str(),
                    existing_tracked.pr_number,
                    params.pr_number
                ),
            ));
        }
        crate::merge_queue::verify_live_pr_for_queue_item(
            self.forge.as_ref(),
            params.pr_number,
            &params.branch_name,
            &params.target_branch,
            None,
        )?;
        let now = (self.clock)();
        let store = &*self.store;
        crate::merge_queue::enqueue_item(store, params, parent_receipt, now)
    }

    /// Returns current PR-only merge queue status.
    pub fn merge_queue_status(
        &self,
        params: &yunta_protocol::methods::MergeQueueStatusParams,
    ) -> Result<yunta_protocol::methods::MergeQueueStatusView, ProtocolError> {
        let cfg = self.effective_merge_queue_config()?;
        let store = &*self.store;
        crate::merge_queue::queue_status(store, &cfg, params.project_id.as_deref())
    }

    /// Pauses one merge queue item.
    pub fn merge_queue_pause(
        &self,
        item_id: &str,
    ) -> Result<yunta_domain::merge_queue::MergeQueueItem, ProtocolError> {
        let now = (self.clock)();
        let store = &*self.store;
        crate::merge_queue::pause_item(store, item_id, now)
    }

    /// Resumes one paused merge queue item.
    pub fn merge_queue_resume(
        &self,
        item_id: &str,
    ) -> Result<yunta_domain::merge_queue::MergeQueueItem, ProtocolError> {
        let now = (self.clock)();
        let store = &*self.store;
        crate::merge_queue::resume_item(store, item_id, now)
    }

    /// Evicts one merge queue item and publishes `PublicEvent::MergeQueueEvicted`.
    pub fn merge_queue_evict(
        &self,
        params: &yunta_protocol::methods::MergeQueueEvictParams,
    ) -> Result<yunta_domain::merge_queue::MergeQueueItem, ProtocolError> {
        let now = (self.clock)();
        let store = &*self.store;
        crate::merge_queue::evict_item(store, self.forge.as_ref(), params, now)
    }

    /// Evicts one merge queue item in the control store without posting a forge comment
    /// (used when the item's owning project repository is no longer available).
    pub fn merge_queue_evict_store_only(
        &self,
        params: &yunta_protocol::methods::MergeQueueEvictParams,
    ) -> Result<yunta_domain::merge_queue::MergeQueueItem, ProtocolError> {
        let now = (self.clock)();
        let store = &*self.store;
        crate::merge_queue::evict_item(
            store,
            &yunta_forge::port::UnconfiguredForge::default(),
            params,
            now,
        )
    }

    /// Verifies a merge queue item and its persisted `RejudgmentReceipt` (`yunta verify --queue-item <id>`).
    pub fn merge_queue_verify(
        &self,
        item_id: &str,
    ) -> Result<yunta_protocol::methods::MergeQueueVerifyResult, ProtocolError> {
        let store = &*self.store;
        crate::merge_queue::verify_queue_item(store, self.blobs.as_ref(), item_id)
    }

    /// Runs one real end-to-end PR-only merge queue reconciliation tick:
    /// 1. Syncs the PR branch via the forge API (never direct `git push` to protected target branches).
    /// 2. Checks out the synced ref in an isolated temporary worktree and runs real `DeliveryJudge`
    ///    over the union of current `target_branch` project `guards` and parent run `criteria`
    ///    (provisioning virgin isolated environments when declared).
    /// 3. Persists a content-addressed `RejudgmentReceipt`, publishes `yunta/verified`, and merges
    ///    via `pr_api_strict` (updating clean PR streaks + Phase B learning signals) or spawns a
    ///    real `yunta/merge-repair` child run (evicting after `max_repairs`).
    pub async fn merge_queue_reconcile_next(
        self: &Arc<Self>,
        project_id: Option<&str>,
    ) -> Result<Option<yunta_domain::merge_queue::MergeQueueItem>, ProtocolError> {
        let (item, _) = self
            .merge_queue_reconcile_next_with_activity(project_id)
            .await?;
        Ok(item)
    }

    /// Runs one merge queue reconciliation tick and also returns whether the background
    /// watcher transitioned any `AwaitingReapproval`, `Repairing`, or `Rejudging` item even
    /// when no queued item was reconciled afterwards (so callers can broadcast live queue updates).
    pub async fn merge_queue_reconcile_next_with_activity(
        self: &Arc<Self>,
        project_id: Option<&str>,
    ) -> Result<(Option<yunta_domain::merge_queue::MergeQueueItem>, bool), ProtocolError> {
        let (res, watcher_changed) = self.merge_queue_reconcile_next_report(project_id).await;
        res.map(|item| (item, watcher_changed))
    }

    /// Runs one merge queue reconciliation tick returning `(result, watcher_changed)` so callers
    /// still broadcast live queue changes made by the watcher even when a subsequent queued item
    /// fails reconciliation.
    pub async fn merge_queue_reconcile_next_report(
        self: &Arc<Self>,
        project_id: Option<&str>,
    ) -> (
        Result<Option<yunta_domain::merge_queue::MergeQueueItem>, ProtocolError>,
        bool,
    ) {
        let now = (self.clock)();
        let concrete_project = if let Some(p) = project_id.map(str::trim).filter(|s| !s.is_empty())
        {
            p.to_string()
        } else {
            let items = match self.store.list_merge_queue_items(None).map_err(store_err) {
                Ok(items) => items,
                Err(err) => return (Err(err), false),
            };
            let Some(first) = items.into_iter().find(|i| {
                matches!(
                    i.state,
                    yunta_domain::merge_queue::MergeQueueItemState::Queued
                        | yunta_domain::merge_queue::MergeQueueItemState::Syncing
                        | yunta_domain::merge_queue::MergeQueueItemState::Rejudging
                        | yunta_domain::merge_queue::MergeQueueItemState::Repairing
                        | yunta_domain::merge_queue::MergeQueueItemState::AwaitingReapproval
                )
            }) else {
                return (Ok(None), false);
            };
            first.project_id
        };
        let lock_key = concrete_project.as_str();
        let holder = match random_lease_holder_id("mq") {
            Ok(h) => h,
            Err(err) => return (Err(err), false),
        };
        let acquired = match self
            .store
            .try_acquire_merge_queue_reconcile_lock(
                lock_key,
                &holder,
                now.as_millis(),
                MERGE_QUEUE_RECONCILE_LOCK_MS,
            )
            .map_err(store_err)
        {
            Ok(a) => a,
            Err(err) => return (Err(err), false),
        };
        if !acquired {
            return (Ok(None), false);
        }
        /// Renewal cadence fraction (`1/3` of lock TTL) for background reconciliation lock heartbeats.
        const LOCK_RENEWAL_DIVISOR: i64 = 3;
        let renew_ms = (MERGE_QUEUE_RECONCILE_LOCK_MS / LOCK_RENEWAL_DIVISOR).max(1_000);
        let (renew_tx, mut renew_rx) = tokio::sync::watch::channel(false);
        let lease_lost = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let renew_store = Arc::clone(&self.store);
        let renew_clock = Arc::clone(&self.clock);
        let renew_key = concrete_project.clone();
        let renew_holder = holder.clone();
        let renew_lost = Arc::clone(&lease_lost);
        let renew_task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_millis(
                u64::try_from(renew_ms).unwrap_or(1_000),
            ));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = renew_rx.changed() => break,
                    _ = ticker.tick() => {
                        let ts = (renew_clock)().as_millis();
                        let still_held = renew_store
                            .try_acquire_merge_queue_reconcile_lock(
                                &renew_key,
                                &renew_holder,
                                ts,
                                MERGE_QUEUE_RECONCILE_LOCK_MS,
                            )
                            .unwrap_or(false);
                        if !still_held {
                            renew_lost.store(true, std::sync::atomic::Ordering::Release);
                            break;
                        }
                    }
                }
            }
        });
        // Every watcher, eviction and repair also uses the synchronous forge port.
        // Run the entire locked tick on the blocking pool so no sibling path can
        // starve the async lock heartbeat while waiting for the forge.
        let engine = Arc::clone(self);
        let project = concrete_project.clone();
        let owner = holder.clone();
        let tick = tokio::task::spawn_blocking(move || {
            let mut changed = false;
            let result = tokio::runtime::Handle::current().block_on(
                engine.merge_queue_reconcile_next_locked(
                    Some(&project),
                    &project,
                    &owner,
                    &lease_lost,
                    now,
                    &mut changed,
                ),
            );
            (result, changed)
        })
        .await;
        // best-effort: signal cancellation of reconciliation lock renewal heartbeat task.
        let _ = renew_tx.send(true);
        // best-effort: await cancellation of reconciliation lock renewal heartbeat task.
        let _ = renew_task.await;
        // best-effort: release merge queue reconcile lock once tick finishes.
        let _ = self
            .store
            .release_merge_queue_reconcile_lock(lock_key, &holder);
        tick.unwrap_or_else(|err| {
            (
                Err(ProtocolError::new(
                    ErrorCode::Internal,
                    Some("merge_queue"),
                    err.to_string(),
                )),
                false,
            )
        })
    }

    /// Classifies code files modified by a `merge-repair` child run using an immutable
    /// no-rename NUL-delimited git diff (`expected_base_sha..head_commit`) unioned with
    /// durably folded `TreeAudited` paths. Fails closed whenever a new commit cannot be
    /// positively proven to modify documentation only.
    fn classify_repair_code_changes(
        &self,
        child_state: &RunState,
        expected_base_sha: &str,
    ) -> Vec<String> {
        let mut paths: BTreeSet<String> = child_state
            .changed_paths
            .iter()
            .map(|p| p.strip_prefix("./").unwrap_or(p.as_str()).to_string())
            .filter(|p| !p.is_empty())
            .collect();
        let mut diff_verified = false;
        let head_sha = child_state.head_commit.trim();
        let base_sha = expected_base_sha.trim();
        if !head_sha.is_empty() && !base_sha.is_empty() && head_sha != base_sha {
            match self
                .workspace
                .git()
                .diff_name_only_strict(&self.project_root, base_sha, head_sha)
            {
                Ok(diff_paths) => {
                    diff_verified = true;
                    for raw_path in diff_paths {
                        let norm = raw_path.strip_prefix("./").unwrap_or(&raw_path);
                        if !norm.is_empty() {
                            paths.insert(norm.to_string());
                        }
                    }
                }
                Err(_) => {
                    return vec!["<unverified-repair-diff>".to_string()];
                }
            }
        }
        let code_files: Vec<String> = paths
            .iter()
            .filter(|p| !p.ends_with(".md") && !p.starts_with("docs/"))
            .cloned()
            .collect();
        if !code_files.is_empty() {
            return code_files;
        }
        if !head_sha.is_empty() && head_sha != base_sha && (!diff_verified || paths.is_empty()) {
            return vec!["<unverified-repair-diff>".to_string()];
        }
        Vec::new()
    }

    /// Publishes a verified `merge-repair` commit to the pull request branch using an
    /// explicit `--force-with-lease=refs/heads/<branch>:<expected_sha>` guard when a git
    /// remote is configured, re-verifying durable lease ownership and protected `Syncing` state
    /// right before `git push`, and confirming the forge PR head reflects `repaired_sha`.
    #[allow(clippy::too_many_arguments)]
    async fn publish_repaired_branch_to_forge<F>(
        &self,
        item: &yunta_domain::merge_queue::MergeQueueItem,
        expected_syncing_rev: i64,
        expected_repair_run_id: &str,
        expected_pr_sha: &str,
        expected_git_sha: &str,
        repaired_sha: &str,
        check_lock: &F,
    ) -> Result<(), ProtocolError>
    where
        F: Fn() -> Result<bool, ProtocolError>,
    {
        if item.branch_name == item.target_branch
            || yunta_domain::merge_queue::is_protected_branch(&item.branch_name)
        {
            return Err(ProtocolError::refused(
                "protected_branch_push",
                format!(
                    "refusing to publish merge-repair commit to protected branch `{}`",
                    item.branch_name
                ),
            ));
        }
        // Resolve and verify authoritative PR identity on the forge BEFORE any git push so a
        // caller-supplied branch name, fork PR, or closed/diverged PR can never receive writes.
        let ensure_owner = || -> Result<(), ProtocolError> {
            if !check_lock()?
                || !self
                    .store
                    .get_merge_queue_item(&item.item_id)
                    .map_err(store_err)?
                    .is_some_and(|live| {
                        live.updated_at_ms == expected_syncing_rev
                            && live.state == yunta_domain::merge_queue::MergeQueueItemState::Syncing
                            && live.repair_run_id.as_deref() == Some(expected_repair_run_id)
                    })
            {
                return Err(ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("merge_queue_lease_lost"),
                    "merge queue ownership changed during repair publication",
                ));
            }
            Ok(())
        };
        ensure_owner()?;
        let pre_pr = crate::merge_queue::verify_live_pr_for_queue_item(
            self.forge.as_ref(),
            item.pr_number,
            &item.branch_name,
            &item.target_branch,
            None,
        )?;
        if pre_pr.head_sha != expected_pr_sha && pre_pr.head_sha != repaired_sha {
            return Err(ProtocolError::new(
                ErrorCode::Conflict,
                Some("pr_head_mismatch"),
                format!(
                    "PR #{} head `{}` moved away from expected `{expected_pr_sha}` before repair push",
                    item.pr_number, pre_pr.head_sha
                ),
            ));
        }

        let cfg = self.load_config();
        let remote = cfg.run.forge.remote.clone();
        let git = self.workspace.git().clone();
        let repo_root = self.project_root.clone();
        let remote_check = remote.clone();
        let has_remote = tokio::task::spawn_blocking(move || {
            git.run(&repo_root, &["remote", "get-url", "--", &remote_check])
                .is_ok()
        })
        .await
        .unwrap_or(false);

        if has_remote {
            let git_ls = self.workspace.git().clone();
            let repo_ls = self.project_root.clone();
            let remote_ls = remote.clone();
            let branch_ls = item.branch_name.clone();
            let auth_ls = self.remote_git_auth();
            let live_remote_sha = tokio::task::spawn_blocking(move || {
                git_ls
                    .ls_remote_branch_sha_with_auth(&repo_ls, &remote_ls, &branch_ls, &auth_ls)
                    .ok()
                    .flatten()
            })
            .await
            .ok()
            .flatten();

            if live_remote_sha.as_deref() != Some(repaired_sha) {
                let auth = self.remote_git_auth();
                ensure_owner()?;
                self.workspace
                    .git()
                    .push_commit_with_auth(
                        &self.project_root,
                        &remote,
                        repaired_sha,
                        &item.branch_name,
                        Some(expected_git_sha),
                        &auth,
                    )
                    .map_err(|e| {
                        ProtocolError::new(
                            ErrorCode::Conflict,
                            Some("forge_repair_push"),
                            format!("failed publishing repaired commit `{repaired_sha}`: {e}"),
                        )
                    })?;
            }
        }
        ensure_owner()?;
        let live = crate::merge_queue::verify_live_pr_for_queue_item(
            self.forge.as_ref(),
            item.pr_number,
            &item.branch_name,
            &item.target_branch,
            None,
        )?;
        ensure_owner()?;
        let confirmed_sha = if live.head_sha == repaired_sha {
            live.head_sha
        } else if live.head_sha == expected_pr_sha {
            self.forge
                .update_pull_request(item.pr_number, None, None, Some(repaired_sha))
                .map_err(|e| {
                    ProtocolError::new(
                        ErrorCode::Conflict,
                        Some("forge_repair_sync"),
                        e.to_string(),
                    )
                })?
                .head_sha
        } else {
            live.head_sha
        };
        ensure_owner()?;
        if confirmed_sha != repaired_sha {
            return Err(ProtocolError::new(
                ErrorCode::Conflict,
                Some("forge_repair_head_mismatch"),
                format!(
                    "forge PR #{} head is `{confirmed_sha}`, expected repaired commit `{repaired_sha}`",
                    item.pr_number
                ),
            ));
        }
        Ok(())
    }

    async fn reconcile_awaiting_reapproval_and_repairing<F>(
        &self,
        project_id: Option<&str>,
        cfg: &yunta_domain::merge_queue::MergeQueueConfig,
        now: Timestamp,
        check_lock: &F,
        watcher_changed: &mut bool,
    ) -> Result<(), ProtocolError>
    where
        F: Fn() -> Result<bool, ProtocolError>,
    {
        let store = &*self.store;
        let items = store
            .list_merge_queue_items(project_id)
            .map_err(store_err)?;
        for item in items {
            if !check_lock()? {
                return Ok(());
            }
            match item.state {
                yunta_domain::merge_queue::MergeQueueItemState::Syncing => {
                    // Recover an interrupted repair publication (`Syncing`) by inspecting live
                    // forge state: evict closed/merged PRs, or restore `Repairing` (preserving
                    // `repair_run_id`, `repair_expected_sha`, and `requires_human_reapproval`)
                    // so the next tick retries confirmation idempotently.
                    let prev_rev = item.updated_at_ms;
                    let forge = Arc::clone(&self.forge);
                    let pr_num = item.pr_number;
                    let pr_res =
                        tokio::task::spawn_blocking(move || forge.get_pull_request(pr_num))
                            .await
                            .ok()
                            .and_then(Result::ok);
                    if !check_lock()? {
                        return Ok(());
                    }
                    let Some(pr) = pr_res else {
                        continue;
                    };
                    if matches!(
                        pr.state,
                        yunta_forge::port::PullRequestState::Merged
                            | yunta_forge::port::PullRequestState::Closed
                    ) || pr.is_fork
                        || pr.head_branch != item.branch_name
                        || pr.base_branch != item.target_branch
                    {
                        if crate::merge_queue::evict_item_fenced(
                            store,
                            self.forge.as_ref(),
                            &yunta_protocol::methods::MergeQueueEvictParams {
                                item_id: item.item_id.clone(),
                                reason: format!(
                                    "PR #{} became ineligible while publication/sync was in progress",
                                    item.pr_number
                                ),
                            },
                            now,
                            prev_rev,
                            yunta_domain::merge_queue::MergeQueueItemState::Syncing,
                            check_lock,
                        )
                        .ok()
                        .flatten()
                        .is_some()
                        {
                            *watcher_changed = true;
                        }
                    } else {
                        let mut restored = item;
                        restored.state = if restored.repair_run_id.is_some() {
                            yunta_domain::merge_queue::MergeQueueItemState::Repairing
                        } else {
                            yunta_domain::merge_queue::MergeQueueItemState::Queued
                        };
                        restored.updated_at_ms =
                            crate::merge_queue::next_updated_at_ms(prev_rev, now);
                        if store
                            .cas_upsert_merge_queue_item(
                                &restored,
                                prev_rev,
                                Some(yunta_domain::merge_queue::MergeQueueItemState::Syncing),
                            )
                            .unwrap_or(false)
                        {
                            *watcher_changed = true;
                        }
                    }
                }
                yunta_domain::merge_queue::MergeQueueItemState::Rejudging => {
                    // Recover an interrupted in-flight forge merge (`Rejudging`) by inspecting
                    // live forge PR state before resuming queue processing.
                    let prev_rev = item.updated_at_ms;
                    let forge = Arc::clone(&self.forge);
                    let pr_num = item.pr_number;
                    let pr_res =
                        tokio::task::spawn_blocking(move || forge.get_pull_request(pr_num))
                            .await
                            .ok()
                            .and_then(Result::ok);
                    if !check_lock()? {
                        return Ok(());
                    }
                    let Some(pr) = pr_res else {
                        continue;
                    };
                    match pr.state {
                        yunta_forge::port::PullRequestState::Merged => {
                            let identity_matches = !pr.is_fork
                                && pr.head_branch == item.branch_name
                                && pr.base_branch == item.target_branch
                                && pr.head_sha == item.pr_head_sha;
                            if !identity_matches {
                                // An external actor merged a different head SHA or retargeted
                                // branch; never bind the prior RejudgmentReceipt to that merge.
                                if crate::merge_queue::evict_item_fenced(
                                    store,
                                    self.forge.as_ref(),
                                    &yunta_protocol::methods::MergeQueueEvictParams {
                                        item_id: item.item_id.clone(),
                                        reason: format!(
                                            "PR #{} merged externally with diverged identity/head `{}` (expected `{}`)",
                                            item.pr_number, pr.head_sha, item.pr_head_sha
                                        ),
                                    },
                                    now,
                                    prev_rev,
                                    yunta_domain::merge_queue::MergeQueueItemState::Rejudging,
                                    check_lock,
                                )
                                .ok()
                                .flatten()
                                .is_some()
                                {
                                    *watcher_changed = true;
                                }
                                continue;
                            }
                            match crate::merge_queue::validate_passing_rejudgment_receipt(
                                self.blobs.as_ref(),
                                &item,
                            ) {
                                Ok(_) => {}
                                Err(
                                    crate::merge_queue::RejudgmentReceiptCheckError::Transient(
                                        transient_reason,
                                    ),
                                ) => {
                                    tracing::warn!(
                                        item_id = %item.item_id,
                                        pr_number = item.pr_number,
                                        error = %transient_reason,
                                        "transient error reading RejudgmentReceipt during recovery; keeping Rejudging for retry"
                                    );
                                    continue;
                                }
                                Err(crate::merge_queue::RejudgmentReceiptCheckError::Invalid(
                                    receipt_reason,
                                )) => {
                                    if crate::merge_queue::evict_item_fenced(
                                        store,
                                        self.forge.as_ref(),
                                        &yunta_protocol::methods::MergeQueueEvictParams {
                                            item_id: item.item_id.clone(),
                                            reason: format!(
                                                "PR #{} merged externally without valid passing rejudgment receipt: {receipt_reason}",
                                                item.pr_number
                                            ),
                                        },
                                        now,
                                        prev_rev,
                                        yunta_domain::merge_queue::MergeQueueItemState::Rejudging,
                                        check_lock,
                                    )
                                    .ok()
                                    .flatten()
                                    .is_some()
                                    {
                                        *watcher_changed = true;
                                    }
                                    continue;
                                }
                            }
                            let Some(merge_sha) = pr
                                .merge_commit_sha
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            else {
                                tracing::warn!(
                                    item_id = %item.item_id,
                                    pr_number = item.pr_number,
                                    "forge reported PR as merged without merge_commit_sha; waiting for authoritative SHA"
                                );
                                continue;
                            };
                            let initial_head = store
                                .list_merge_queue_events(&item.item_id)
                                .ok()
                                .and_then(|evs| {
                                    evs.into_iter().rev().find_map(|ev| {
                                        (ev.kind
                                            == yunta_domain::merge_queue::MergeQueueEventKind::Enqueued)
                                            .then_some(ev.sha)
                                            .flatten()
                                    })
                                })
                                .unwrap_or_else(|| item.pr_head_sha.clone());
                            let mut merged = item;
                            let receipt_clone = merged.rejudgment_receipt.clone();
                            let detail = format!(
                                "recovered merged PR #{} after interrupted merge tick",
                                merged.pr_number
                            );
                            if crate::merge_queue::finalize_merged_evidence_and_state(
                                store,
                                &mut merged,
                                prev_rev,
                                &pr.head_sha,
                                merge_sha,
                                receipt_clone.as_ref(),
                                &detail,
                                now,
                            )
                            .unwrap_or(false)
                            {
                                self.record_merge_queue_outcome_hooks(&merged, &initial_head);
                                *watcher_changed = true;
                            }
                        }
                        yunta_forge::port::PullRequestState::Closed => {
                            if crate::merge_queue::evict_item_fenced(
                                store,
                                self.forge.as_ref(),
                                &yunta_protocol::methods::MergeQueueEvictParams {
                                    item_id: item.item_id.clone(),
                                    reason: format!(
                                        "PR #{} was closed while merge was in progress",
                                        item.pr_number
                                    ),
                                },
                                now,
                                prev_rev,
                                yunta_domain::merge_queue::MergeQueueItemState::Rejudging,
                                check_lock,
                            )
                            .ok()
                            .flatten()
                            .is_some()
                            {
                                *watcher_changed = true;
                            }
                        }
                        _ => {
                            let mut requeued = item;
                            requeued.state = yunta_domain::merge_queue::MergeQueueItemState::Queued;
                            requeued.updated_at_ms =
                                crate::merge_queue::next_updated_at_ms(prev_rev, now);
                            if store
                                .cas_upsert_merge_queue_item(
                                    &requeued,
                                    prev_rev,
                                    Some(yunta_domain::merge_queue::MergeQueueItemState::Rejudging),
                                )
                                .unwrap_or(false)
                            {
                                *watcher_changed = true;
                            }
                        }
                    }
                }
                yunta_domain::merge_queue::MergeQueueItemState::AwaitingReapproval => {
                    let prev_rev = item.updated_at_ms;
                    if item.human_approved_sha.as_deref() == Some(item.pr_head_sha.as_str()) {
                        let mut promoted = item;
                        promoted.state = yunta_domain::merge_queue::MergeQueueItemState::Queued;
                        promoted.updated_at_ms =
                            crate::merge_queue::next_updated_at_ms(prev_rev, now);
                        if store
                            .cas_upsert_merge_queue_item(
                                &promoted,
                                prev_rev,
                                Some(
                                    yunta_domain::merge_queue::MergeQueueItemState::AwaitingReapproval,
                                ),
                            )
                            .unwrap_or(false)
                        {
                            *watcher_changed = true;
                        }
                        continue;
                    }
                    let forge = Arc::clone(&self.forge);
                    let pr_num = item.pr_number;
                    let pr_res =
                        tokio::task::spawn_blocking(move || forge.get_pull_request(pr_num))
                            .await
                            .ok()
                            .and_then(Result::ok);
                    if !check_lock()? {
                        return Ok(());
                    }
                    if let Some(pr) = pr_res {
                        if let Some(approver) = pr
                            .approved_by
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            if pr.state == yunta_forge::port::PullRequestState::Approved
                                && pr.head_sha == item.pr_head_sha
                                && pr.approved_head_sha.as_deref()
                                    == Some(item.pr_head_sha.as_str())
                                && crate::merge_queue::record_human_reapproval_fenced(
                                    store,
                                    &item.item_id,
                                    &pr.head_sha,
                                    &format!("forge:{approver}"),
                                    now,
                                    prev_rev,
                                    check_lock,
                                )
                                .ok()
                                .flatten()
                                .is_some()
                            {
                                *watcher_changed = true;
                            }
                        }
                    }
                }
                yunta_domain::merge_queue::MergeQueueItemState::Repairing => {
                    let mut cur_item = item;
                    let mut cur_rev = cur_item.updated_at_ms;
                    let Some(child_id_str) = cur_item.repair_run_id.clone() else {
                        // Recover unbound `Repairing` items left behind by transient errors or
                        // lock loss between failed rejudgment and child spawn. Always verify
                        // live forge PR identity and head SHA BEFORE evaluating repair exhaustion
                        // so an external push never triggers a stale-head eviction.
                        let forge = Arc::clone(&self.forge);
                        let pr_number = cur_item.pr_number;
                        let branch_name = cur_item.branch_name.clone();
                        let target_branch = cur_item.target_branch.clone();
                        let verify_res = tokio::task::spawn_blocking(move || {
                            crate::merge_queue::verify_live_pr_for_queue_item(
                                forge.as_ref(),
                                pr_number,
                                &branch_name,
                                &target_branch,
                                None,
                            )
                        })
                        .await;
                        if !check_lock()? {
                            return Ok(());
                        }
                        let live_pr = match verify_res {
                            Ok(Ok(pr)) => pr,
                            Ok(Err(pr_err))
                                if pr_err.code == ErrorCode::Refused
                                    || pr_err.code == ErrorCode::NotFound =>
                            {
                                if crate::merge_queue::evict_item_fenced(
                                    store,
                                    self.forge.as_ref(),
                                    &yunta_protocol::methods::MergeQueueEvictParams {
                                        item_id: cur_item.item_id.clone(),
                                        reason: format!(
                                            "PR #{} became ineligible before merge-repair recovery: {}",
                                            cur_item.pr_number, pr_err.fix
                                        ),
                                    },
                                    now,
                                    cur_rev,
                                    yunta_domain::merge_queue::MergeQueueItemState::Repairing,
                                    check_lock,
                                )
                                .ok()
                                .flatten()
                                .is_some()
                                {
                                    *watcher_changed = true;
                                }
                                continue;
                            }
                            Ok(Err(_)) | Err(_) => {
                                // Transient forge or blocking-task failure: leave unbound Repairing intact for next tick.
                                continue;
                            }
                        };
                        if live_pr.head_sha != cur_item.pr_head_sha {
                            let mut refreshed = cur_item;
                            refreshed.pr_head_sha = live_pr.head_sha.clone();
                            if cfg.on_stale_approval
                                == yunta_domain::merge_queue::StaleApprovalPolicy::RequireReapproval
                                && refreshed.human_approved_sha.as_deref()
                                    != Some(live_pr.head_sha.as_str())
                            {
                                refreshed.requires_human_reapproval = true;
                            }
                            refreshed.state = if refreshed.requires_human_reapproval
                                && refreshed.human_approved_sha.as_deref()
                                    != Some(live_pr.head_sha.as_str())
                            {
                                yunta_domain::merge_queue::MergeQueueItemState::AwaitingReapproval
                            } else {
                                yunta_domain::merge_queue::MergeQueueItemState::Queued
                            };
                            refreshed.repair_run_id = None;
                            refreshed.repair_expected_sha = None;
                            refreshed.updated_at_ms =
                                crate::merge_queue::next_updated_at_ms(cur_rev, now);
                            if check_lock().unwrap_or(false)
                                && store
                                    .cas_upsert_merge_queue_item(
                                        &refreshed,
                                        cur_rev,
                                        Some(
                                            yunta_domain::merge_queue::MergeQueueItemState::Repairing,
                                        ),
                                    )
                                    .unwrap_or(false)
                            {
                                *watcher_changed = true;
                            }
                            continue;
                        }
                        if cur_item.repair_count >= cfg.max_repairs {
                            if crate::merge_queue::evict_item_fenced(
                                store,
                                self.forge.as_ref(),
                                &yunta_protocol::methods::MergeQueueEvictParams {
                                    item_id: cur_item.item_id.clone(),
                                    reason: format!(
                                        "exhausted max_repairs ({}) for PR #{}",
                                        cfg.max_repairs, cur_item.pr_number
                                    ),
                                },
                                now,
                                cur_rev,
                                yunta_domain::merge_queue::MergeQueueItemState::Repairing,
                                check_lock,
                            )
                            .ok()
                            .flatten()
                            .is_some()
                            {
                                *watcher_changed = true;
                            }
                        } else {
                            let mut requeued = cur_item;
                            requeued.state = if requeued.requires_human_reapproval
                                && requeued.human_approved_sha.as_deref()
                                    != Some(requeued.pr_head_sha.as_str())
                            {
                                yunta_domain::merge_queue::MergeQueueItemState::AwaitingReapproval
                            } else {
                                yunta_domain::merge_queue::MergeQueueItemState::Queued
                            };
                            requeued.repair_expected_sha = None;
                            requeued.updated_at_ms =
                                crate::merge_queue::next_updated_at_ms(cur_rev, now);
                            if check_lock().unwrap_or(false)
                                && store
                                    .cas_upsert_merge_queue_item(
                                        &requeued,
                                        cur_rev,
                                        Some(
                                            yunta_domain::merge_queue::MergeQueueItemState::Repairing,
                                        ),
                                    )
                                    .unwrap_or(false)
                            {
                                *watcher_changed = true;
                            }
                        }
                        continue;
                    };
                    let Ok(child_id) = RunId::parse(&child_id_str) else {
                        continue;
                    };
                    let child_proj = self
                        .store
                        .get_run_project(child_id.as_str())
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| "default".to_string());
                    if child_proj != cur_item.project_id {
                        continue;
                    }
                    let Ok(child_state) = self.fold_run_state(&child_id) else {
                        continue;
                    };
                    if child_state.merge_repair_item_id.as_deref()
                        != Some(cur_item.item_id.as_str())
                    {
                        continue;
                    }
                    if matches!(child_state.status, RunStatus::Running | RunStatus::Waiting) {
                        continue;
                    }
                    let expected_sha = cur_item
                        .repair_expected_sha
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(&cur_item.pr_head_sha)
                        .to_string();
                    let expected_git_base = self
                        .resolve_pr_head_commit(&cur_item.branch_name, &expected_sha, true)
                        .ok()
                        .or_else(|| {
                            (self.forge.uses_synthetic_sync_shas()
                                && expected_sha.starts_with("sync-pr"))
                            .then(|| child_state.inputs.get("repair-base-sha").cloned())
                            .flatten()
                        });
                    let provenance_matches =
                        child_state.inputs.get("parent-run-id").map(String::as_str)
                            == Some(cur_item.run_id.as_str())
                            && child_state.inputs.get("pr-head-sha").map(String::as_str)
                                == Some(expected_sha.as_str())
                            && expected_git_base
                                .as_deref()
                                .is_some_and(|b| b == child_state.base_sha);
                    let delivered_new_sha = expected_sha == cur_item.pr_head_sha
                        && provenance_matches
                        && child_state.status == RunStatus::Finished
                        && child_state.outcome == Some(yunta_domain::event::RunOutcome::Delivered)
                        && !child_state.head_commit.is_empty()
                        && child_state.head_commit != child_state.base_sha
                        && child_state.head_commit != expected_sha;
                    if delivered_new_sha {
                        // Classify code changes and CAS into protected `Syncing` state (with
                        // `requires_human_reapproval` durably persisted) BEFORE pushing so
                        // concurrent pause/evict/re-enqueue cannot race with the push and
                        // crashes/timeouts remain cleanly recoverable.
                        let guard_baseline_sha = child_state
                            .inputs
                            .get("guard-baseline-sha")
                            .or_else(|| child_state.inputs.get("guard_baseline_sha"))
                            .cloned()
                            .unwrap_or_else(|| child_state.base_sha.clone());
                        let modified_code_files =
                            self.classify_repair_code_changes(&child_state, &child_state.base_sha);
                        if !check_lock()? {
                            return Ok(());
                        }
                        let mut syncing = cur_item.clone();
                        syncing.state = yunta_domain::merge_queue::MergeQueueItemState::Syncing;
                        if !modified_code_files.is_empty() {
                            syncing.requires_human_reapproval = true;
                        }
                        syncing.updated_at_ms =
                            crate::merge_queue::next_updated_at_ms(cur_rev, now);
                        if !store
                            .cas_upsert_merge_queue_item(
                                &syncing,
                                cur_rev,
                                Some(yunta_domain::merge_queue::MergeQueueItemState::Repairing),
                            )
                            .unwrap_or(false)
                        {
                            continue;
                        }
                        cur_rev = syncing.updated_at_ms;
                        cur_item = syncing;
                        *watcher_changed = true;
                        let git_lease_sha = if self.forge.uses_synthetic_sync_shas()
                            && expected_sha.starts_with("sync-pr")
                        {
                            child_state.base_sha.as_str()
                        } else {
                            expected_sha.as_str()
                        };
                        if let Err(pub_err) = self
                            .publish_repaired_branch_to_forge(
                                &cur_item,
                                cur_rev,
                                &child_id_str,
                                &expected_sha,
                                git_lease_sha,
                                &child_state.head_commit,
                                check_lock,
                            )
                            .await
                        {
                            if !check_lock()? {
                                return Ok(());
                            }
                            let permanent_pub_err = pub_err.code == ErrorCode::Refused
                                || pub_err.code == ErrorCode::NotFound
                                || matches!(
                                    pub_err.rule.as_deref(),
                                    Some(
                                        "pr_head_mismatch"
                                            | "pr_branch_mismatch"
                                            | "fork_pr_unsupported"
                                            | "pr_not_open"
                                            | "protected_branch_push"
                                    )
                                );
                            if permanent_pub_err {
                                if crate::merge_queue::evict_item_fenced(
                                    store,
                                    self.forge.as_ref(),
                                    &yunta_protocol::methods::MergeQueueEvictParams {
                                        item_id: cur_item.item_id.clone(),
                                        reason: format!(
                                            "failed publishing merge-repair commit `{}`: {}",
                                            child_state.head_commit, pub_err.fix
                                        ),
                                    },
                                    now,
                                    cur_rev,
                                    yunta_domain::merge_queue::MergeQueueItemState::Syncing,
                                    check_lock,
                                )
                                .ok()
                                .flatten()
                                .is_some()
                                {
                                    *watcher_changed = true;
                                }
                            } else {
                                // Transient or ambiguous error: transition back to `Repairing`
                                // (preserving `repair_run_id`, `repair_expected_sha`, and
                                // `requires_human_reapproval`) so the next tick retries cleanly.
                                let mut restored = cur_item.clone();
                                restored.state =
                                    yunta_domain::merge_queue::MergeQueueItemState::Repairing;
                                restored.updated_at_ms =
                                    crate::merge_queue::next_updated_at_ms(cur_rev, now);
                                // best-effort: restore Repairing after transient publish failure.
                                let _ = store.cas_upsert_merge_queue_item(
                                    &restored,
                                    cur_rev,
                                    Some(yunta_domain::merge_queue::MergeQueueItemState::Syncing),
                                );
                            }
                            continue;
                        }
                        let spec = yunta_domain::merge_queue::MergeRepairSpec {
                            parent_run_id: cur_item.run_id.clone(),
                            pr_number: cur_item.pr_number,
                            branch_name: cur_item.branch_name.clone(),
                            guard_baseline_sha,
                            inherited_criteria: Vec::new(),
                            modified_code_files,
                        };
                        if crate::merge_queue::record_merge_repair_fenced(
                            store,
                            self.forge.as_ref(),
                            cfg,
                            &cur_item.item_id,
                            &spec,
                            &child_state.head_commit,
                            now,
                            false,
                            (
                                cur_rev,
                                yunta_domain::merge_queue::MergeQueueItemState::Syncing,
                                Some(child_id_str.as_str()),
                            ),
                            check_lock,
                        )
                        .ok()
                        .flatten()
                        .is_some()
                        {
                            *watcher_changed = true;
                        }
                    } else if cur_item.repair_count >= cfg.max_repairs {
                        if crate::merge_queue::evict_item_fenced(
                            store,
                            self.forge.as_ref(),
                            &yunta_protocol::methods::MergeQueueEvictParams {
                                item_id: cur_item.item_id.clone(),
                                reason: format!(
                                    "merge-repair child run `{}` ended without delivering a verified repair commit",
                                    child_id.as_str()
                                ),
                            },
                            now,
                            cur_rev,
                            yunta_domain::merge_queue::MergeQueueItemState::Repairing,
                            check_lock,
                        )
                        .ok()
                        .flatten()
                        .is_some()
                        {
                            *watcher_changed = true;
                        }
                    } else {
                        if !check_lock()? {
                            return Ok(());
                        }
                        let mut requeued = cur_item;
                        requeued.state = if requeued.requires_human_reapproval
                            && requeued.human_approved_sha.as_deref()
                                != Some(requeued.pr_head_sha.as_str())
                        {
                            yunta_domain::merge_queue::MergeQueueItemState::AwaitingReapproval
                        } else {
                            yunta_domain::merge_queue::MergeQueueItemState::Queued
                        };
                        requeued.repair_run_id = None;
                        requeued.repair_expected_sha = None;
                        requeued.updated_at_ms =
                            crate::merge_queue::next_updated_at_ms(cur_rev, now);
                        if store
                            .cas_upsert_merge_queue_item(
                                &requeued,
                                cur_rev,
                                Some(yunta_domain::merge_queue::MergeQueueItemState::Repairing),
                            )
                            .unwrap_or(false)
                        {
                            *watcher_changed = true;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn merge_queue_reconcile_next_locked(
        &self,
        project_id: Option<&str>,
        lock_key: &str,
        holder: &str,
        lease_lost: &std::sync::atomic::AtomicBool,
        now: Timestamp,
        watcher_changed_out: &mut bool,
    ) -> Result<Option<yunta_domain::merge_queue::MergeQueueItem>, ProtocolError> {
        let cfg = self.effective_merge_queue_config()?;
        let store = &*self.store;
        let check_lock = || -> Result<bool, ProtocolError> {
            if lease_lost.load(std::sync::atomic::Ordering::Acquire) {
                return Ok(false);
            }
            store
                .is_merge_queue_reconcile_lock_held(lock_key, holder, (self.clock)().as_millis())
                .map_err(store_err)
        };
        if !check_lock()? {
            return Ok(None);
        }
        self.reconcile_awaiting_reapproval_and_repairing(
            project_id,
            &cfg,
            now,
            &check_lock,
            watcher_changed_out,
        )
        .await?;
        if !check_lock()? {
            return Ok(None);
        }
        let Some(mut item) = crate::merge_queue::next_queued_item_checked(store, project_id, now)?
        else {
            return Ok(None);
        };
        let initial_head = item.pr_head_sha.clone();
        let cur_item_rev = item.updated_at_ms;

        // 1. Sync PR branch via forge API (evict on ineligible/retargeted/fork PR, pause on
        //    transient transport failure, spawn merge_repair / evict on real sync conflict).
        let synced_sha = match crate::merge_queue::sync_queued_item_fenced(
            store,
            self.forge.as_ref(),
            &cfg,
            &mut item,
            now,
            &check_lock,
        ) {
            Ok(crate::merge_queue::SyncOutcome::Synced(sha)) => sha,
            Ok(crate::merge_queue::SyncOutcome::AwaitingReapproval) => {
                return Ok(Some(item));
            }
            Ok(crate::merge_queue::SyncOutcome::FencedOut) => {
                return Ok(None);
            }
            Err(sync_err) if sync_err.code == ErrorCode::Unavailable => {
                if !check_lock()? {
                    return Ok(None);
                }
                return crate::merge_queue::pause_with_reason(store, item, now, &sync_err.fix)
                    .map(Some);
            }
            Err(sync_err)
                if sync_err.code == ErrorCode::Refused || sync_err.code == ErrorCode::NotFound =>
            {
                let evicted = crate::merge_queue::evict_item_fenced(
                    store,
                    self.forge.as_ref(),
                    &yunta_protocol::methods::MergeQueueEvictParams {
                        item_id: item.item_id.clone(),
                        reason: format!(
                            "PR #{} ineligible before sync: {}",
                            item.pr_number, sync_err.fix
                        ),
                    },
                    now,
                    cur_item_rev,
                    yunta_domain::merge_queue::MergeQueueItemState::Queued,
                    &check_lock,
                )?;
                return Ok(evicted);
            }
            Err(sync_err) => {
                let handled = self
                    .handle_merge_queue_repair_or_evict(
                        item,
                        yunta_domain::merge_queue::MergeQueueItemState::Queued,
                        &cfg,
                        &format!("forge sync conflict: {}", sync_err.fix),
                        now,
                        &check_lock,
                        watcher_changed_out,
                    )
                    .await?;
                return Ok(handled);
            }
        };

        // 2. Execute real DeliveryJudge over union of target_branch guards + parent criteria.
        let judgment = self
            .evaluate_merge_queue_rejudgment(&item, &synced_sha)
            .await;

        // 3. Persist RejudgmentReceipt, publish `yunta/verified`, and merge or repair/evict,
        //    re-checking lock ownership and item revision before every external forge mutation.
        let item_id_for_fin = item.item_id.clone();
        let pr_num_for_fin = item.pr_number;
        let rev_for_fin = item.updated_at_ms;
        let updated_opt = match crate::merge_queue::finalize_rejudged_item_fenced(
            store,
            self.blobs.as_ref(),
            self.forge.as_ref(),
            &cfg,
            item,
            &synced_sha,
            &judgment,
            now,
            check_lock,
        ) {
            Ok(opt) => opt,
            Err(fin_err) if fin_err.rule.as_deref() == Some("forge_merge_ambiguous") => {
                *watcher_changed_out = true;
                return Err(fin_err);
            }
            Err(fin_err)
                if fin_err.code == ErrorCode::Refused || fin_err.code == ErrorCode::NotFound =>
            {
                let evicted = crate::merge_queue::evict_item_fenced(
                    store,
                    self.forge.as_ref(),
                    &yunta_protocol::methods::MergeQueueEvictParams {
                        item_id: item_id_for_fin,
                        reason: format!(
                            "PR #{pr_num_for_fin} became ineligible before merge: {}",
                            fin_err.fix
                        ),
                    },
                    now,
                    rev_for_fin,
                    yunta_domain::merge_queue::MergeQueueItemState::Queued,
                    &check_lock,
                )?;
                return Ok(evicted);
            }
            Err(fin_err) => return Err(fin_err),
        };
        let Some(updated) = updated_opt else {
            return Ok(None);
        };

        if updated.state == yunta_domain::merge_queue::MergeQueueItemState::Merged {
            self.record_merge_queue_outcome_hooks(&updated, &initial_head);
            return Ok(Some(updated));
        }

        if let QueueJudgment::Failed(failure_summary) = judgment {
            *watcher_changed_out = true;
            let handled = self
                .handle_merge_queue_repair_or_evict(
                    updated,
                    yunta_domain::merge_queue::MergeQueueItemState::Repairing,
                    &cfg,
                    &failure_summary,
                    now,
                    &check_lock,
                    watcher_changed_out,
                )
                .await?;
            return Ok(handled);
        }

        Ok(Some(updated))
    }

    fn load_verified_parent_workflow_from_blobs(
        &self,
        parent_id: &RunId,
    ) -> Result<CheckedWorkflow, String> {
        let events = self.events_for_run(parent_id).map_err(|e| {
            format!(
                "failed loading events for parent run `{parent_id}`: {}",
                e.fix
            )
        })?;
        for ev in &events {
            if let EventBody::RunCreated {
                workflow,
                workflow_digest,
                config,
                effective_level,
                ask_always,
                runner_overrides,
                ..
            } = &ev.body
            {
                let bytes = self.blobs.get(workflow_digest).map_err(|e| {
                    format!(
                        "missing parent workflow blob `{}` for run `{parent_id}`: {e}",
                        workflow_digest.as_str()
                    )
                })?;
                let actual = Digest::of_bytes(&bytes);
                if actual != *workflow_digest {
                    return Err(format!(
                        "workflow blob digest mismatch for parent run `{parent_id}` (recorded {}, actual {})",
                        workflow_digest.as_str(),
                        actual.as_str()
                    ));
                }
                let src = String::from_utf8(bytes)
                    .map_err(|e| format!("parent workflow blob is not valid UTF-8: {e}"))?;
                let mut wf = parse_workflow(&src)
                    .map_err(|e| format!("parent workflow blob failed to parse: {e}"))?;
                let mut dummy_gates = BTreeMap::new();
                apply_run_request_overrides_raw(
                    &mut wf,
                    &mut dummy_gates,
                    *ask_always,
                    runner_overrides,
                    config,
                )
                .map_err(|e| format!("parent workflow overrides invalid: {}", e.fix))?;
                let (active_pol, _) = self.active_policy_snapshot();
                if let Some(ref pol) = active_pol {
                    enforce_ask_floor(&mut wf, &mut dummy_gates, pol);
                }
                let wf_path = self.run_workflow_path(parent_id);
                let mut ctx = self.workflows.build_check_context_for_workflow(
                    &wf,
                    Some(workflow.as_str()),
                    wf_path.as_deref(),
                    CheckProfile::Standard,
                    !self.is_remote_mode(),
                    config.limits.call_depth,
                );
                // Rehydrate recorded call blobs over mutable disk files and ignore stale disk
                // prompt metadata when the on-disk root workflow differs from the verified blob.
                self.rehydrate_entered_calls(&events, config.limits.call_depth, &mut ctx)?;
                ctx.runner_overrides = runner_overrides.clone();
                if let Some(lvl) = *effective_level {
                    enforce_adoption_level_on_workflow(
                        &mut wf,
                        &mut dummy_gates,
                        config,
                        AdoptionLevel::from_u8(lvl),
                        &ctx,
                    )
                    .map_err(|e| {
                        format!("parent workflow adoption level invalid: {}", e.message())
                    })?;
                }
                if wf_path
                    .as_deref()
                    .and_then(|p| std::fs::read(p).ok())
                    .map(|b| Digest::of_bytes(&b))
                    .as_ref()
                    != Some(workflow_digest)
                {
                    ctx.known_prompt_files = None;
                    ctx.prompt_file_contents.clear();
                }
                let mut checked = check_recorded_workflow(wf, config, &ctx).map_err(|diags| {
                    diags
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("; ")
                })?;
                checked.ignore_given_gates =
                    active_pol.as_ref().is_some_and(|p| p.no_self_approval);
                return Ok(checked);
            }
        }
        Err(format!(
            "parent run `{parent_id}` is missing RunCreated event"
        ))
    }

    fn queue_checks(
        &self,
        item: &yunta_domain::merge_queue::MergeQueueItem,
    ) -> Result<QueueChecks, String> {
        let mut specs: Vec<yunta_exec::judge::CheckSpec> = Vec::new();
        let mut proofs = crate::tools::validate::ProofFiles::default();
        let mut pending_proofs = Vec::new();
        let mut gone_checks: Vec<(String, String, String)> = Vec::new();
        let mut evidence_errors: Vec<String> = Vec::new();
        let allow_person = !self.is_remote_mode();
        let target_commit = self.resolve_target_branch_commit(&item.target_branch)?;
        let report = self.load_config_report_for_target_commit(allow_person, &target_commit);
        for (scope, state) in report.invalid_layers() {
            if let Some(sanitized) =
                sanitize_config_layer_error(scope, state, self.is_remote_mode())
            {
                evidence_errors.push(format!(
                    "{} config `{}` is invalid ({}): {}",
                    sanitized.scope, sanitized.path, sanitized.rule, sanitized.message
                ));
            } else {
                let scope_label = match scope {
                    yunta_domain::config::ConfigScope::Machine => "machine",
                    yunta_domain::config::ConfigScope::Organization => "organization",
                    yunta_domain::config::ConfigScope::Person => "person",
                    yunta_domain::config::ConfigScope::Project => "project",
                    yunta_domain::config::ConfigScope::RunFlags => "run_flags",
                };
                evidence_errors.push(format!("{scope_label} configuration layer failed to load"));
            }
        }
        let mut cfg = (*report.effective).clone();
        let active_policy = self.active_policy();
        if let Some(ref pol) = active_policy {
            apply_policy_to_config(&mut cfg, pol);
            for req_guard in &pol.guards_required {
                let in_guards = cfg
                    .run
                    .guards
                    .iter()
                    .any(|g| g.as_str() == req_guard.as_str());
                let in_cmds = cfg
                    .run
                    .commands
                    .keys()
                    .any(|k| k.as_str() == req_guard.as_str());
                if !in_guards || !in_cmds {
                    evidence_errors.push(format!(
                        "organization policy requires guard `{req_guard}` to be declared in `guards:` and `commands:`"
                    ));
                }
            }
        }
        for guard_name in &cfg.run.guards {
            if let Some(def) = cfg.run.commands.get(guard_name) {
                specs.push(yunta_exec::judge::CheckSpec {
                    id: format!("guard:{guard_name}"),
                    proves: format!("target branch guard `{guard_name}` holds"),
                    command: def.cmd.clone(),
                    is_guard: true,
                    is_compile_fast_fail: false,
                    requires_base_proof: false,
                    report_junit: def.report == yunta_domain::config::CommandReportFormat::JunitXml,
                    flake_sensitive: def.flake_sensitive,
                    repeatable: def.repeatable,
                    environment: def.environment.as_ref().map(|e| e.as_str().to_string()),
                    command_name: Some(guard_name.as_str().to_string()),
                });
            } else {
                evidence_errors.push(format!(
                    "configured target-branch guard `{guard_name}` is not defined in `commands`"
                ));
            }
        }

        // Verify parent run receipt cryptographically and reconstruct the parent workflow directly
        // from its durable blob (never trusting an in-memory workflow cache).
        match RunId::parse(&item.run_id) {
            Err(err) => {
                evidence_errors.push(format!("invalid parent run id `{}`: {err}", item.run_id));
            }
            Ok(parent_id) => {
                match self.verify_run(&parent_id) {
                    Ok(verified)
                        if verified.ok
                            && verified.receipt_digest.as_ref() == Some(&item.parent_receipt) => {}
                    Ok(verified) => {
                        evidence_errors.push(format!(
                            "parent run `{}` receipt verification failed: {}",
                            parent_id.as_str(),
                            if verified.reasons.is_empty() {
                                "receipt digest mismatch".to_string()
                            } else {
                                verified.reasons.join("; ")
                            }
                        ));
                    }
                    Err(err) => {
                        evidence_errors.push(format!(
                            "failed verifying parent run `{}` receipt: {}",
                            parent_id.as_str(),
                            err.fix
                        ));
                    }
                }
                let parent_checked = match self.load_verified_parent_workflow_from_blobs(&parent_id)
                {
                    Err(err) => {
                        evidence_errors.push(err);
                        None
                    }
                    Ok(checked) => {
                        for inv_id in &checked.invariants {
                            let Some(node) = checked.workflow.nodes.get(inv_id) else {
                                evidence_errors.push(format!(
                                    "workflow invariant node `{inv_id}` missing from parent workflow"
                                ));
                                continue;
                            };
                            if let NodeKind::Command(c) = &node.kind {
                                let (cmd, cmd_spec, cmd_name) = if let Some((_, s)) = &c.script {
                                    (Some(s.clone()), None, None)
                                } else if let Some((_, name)) = &c.run {
                                    let def = cfg.run.commands.get(name);
                                    if def.is_none() {
                                        evidence_errors.push(format!(
                                            "workflow invariant `{inv_id}` references missing command `{name}`"
                                        ));
                                    }
                                    (
                                        def.map(|d| d.cmd.clone()),
                                        def,
                                        Some(name.as_str().to_string()),
                                    )
                                } else {
                                    evidence_errors.push(format!(
                                        "workflow invariant `{inv_id}` defines neither `script` nor `run`"
                                    ));
                                    (None, None, None)
                                };
                                if let Some(command) = cmd {
                                    specs.push(yunta_exec::judge::CheckSpec {
                                        id: format!("invariant:{inv_id}"),
                                        proves: format!("workflow invariant `{inv_id}` holds"),
                                        command,
                                        is_guard: true,
                                        is_compile_fast_fail: false,
                                        requires_base_proof: false,
                                        report_junit: cmd_spec.is_some_and(|d| {
                                            d.report
                                                == yunta_domain::config::CommandReportFormat::JunitXml
                                        }),
                                        flake_sensitive: cmd_spec
                                            .is_some_and(|d| d.flake_sensitive),
                                        repeatable: cmd_spec.is_some_and(|d| d.repeatable),
                                        environment: c
                                            .environment
                                            .as_ref()
                                            .or_else(|| {
                                                cmd_spec.and_then(|d| d.environment.as_ref())
                                            })
                                            .map(|e| e.as_str().to_string()),
                                        command_name: cmd_name,
                                    });
                                }
                            }
                        }
                        Some(checked)
                    }
                };
                match self.events_for_run(&parent_id) {
                    Err(err) => {
                        evidence_errors.push(format!(
                            "failed loading parent run `{}` events: {}",
                            parent_id.as_str(),
                            err.fix
                        ));
                    }
                    Ok(events) if events.is_empty() => {
                        evidence_errors.push(format!(
                            "parent run `{}` has no persisted events",
                            parent_id.as_str()
                        ));
                    }
                    Ok(events) => {
                        // Enforce invariants declared by completed, non-evicted, active-walk (or
                        // standby) sub-workflows using the exact same helper as delivery judgment.
                        if let Some(ref root_checked) = parent_checked {
                            let parent_state = events
                                .iter()
                                .fold(RunState::default(), yunta_domain::fold::fold);
                            let call_invs = crate::exec_loop::tasks::completed_invariants(
                                self,
                                &parent_state,
                                &events,
                                root_checked,
                            )
                            .unwrap_or_else(|error| {
                                evidence_errors.push(error);
                                Vec::new()
                            });
                            for (call_path_str, sub_wf) in call_invs {
                                for (inv_id, node) in &sub_wf.nodes {
                                    if !node.is_invariant() {
                                        continue;
                                    }
                                    let check_id = format!("invariant:{call_path_str}/{inv_id}");
                                    if let NodeKind::Command(c) = &node.kind {
                                        let (cmd, cmd_spec, cmd_name) = if let Some((_, s)) =
                                            &c.script
                                        {
                                            (Some(s.clone()), None, None)
                                        } else if let Some((_, name)) = &c.run {
                                            let def = cfg.run.commands.get(name);
                                            if def.is_none() {
                                                evidence_errors.push(format!(
                                                        "called workflow invariant `{call_path_str}/{inv_id}` references missing command `{name}`"
                                                    ));
                                            }
                                            (
                                                def.map(|d| d.cmd.clone()),
                                                def,
                                                Some(name.as_str().to_string()),
                                            )
                                        } else {
                                            (None, None, None)
                                        };
                                        if let Some(command) = cmd {
                                            specs.push(yunta_exec::judge::CheckSpec {
                                                id: check_id,
                                                proves: format!(
                                                    "called workflow invariant `{call_path_str}/{inv_id}` holds"
                                                ),
                                                command,
                                                is_guard: true,
                                                is_compile_fast_fail: false,
                                                requires_base_proof: false,
                                                report_junit: cmd_spec.is_some_and(|d| {
                                                    d.report
                                                        == yunta_domain::config::CommandReportFormat::JunitXml
                                                }),
                                                flake_sensitive: cmd_spec
                                                    .is_some_and(|d| d.flake_sensitive),
                                                repeatable: cmd_spec
                                                    .is_some_and(|d| d.repeatable),
                                                environment: c
                                                    .environment
                                                    .as_ref()
                                                    .or_else(|| {
                                                        cmd_spec
                                                            .and_then(|d| d.environment.as_ref())
                                                    })
                                                    .map(|e| e.as_str().to_string()),
                                                command_name: cmd_name,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(checked) = parent_checked {
                            let state = events.iter().fold(RunState::default(), fold);
                            match crate::exec_loop::tasks::delivery_tasks(
                                self, &state, &events, &checked, &cfg,
                            ) {
                                Ok(tasks) => {
                                    proofs = tasks.proofs;
                                    pending_proofs = tasks.pending_proofs;
                                    specs.extend(
                                        tasks
                                            .specs
                                            .into_iter()
                                            .filter(|spec| !tasks.waived.contains(&spec.id)),
                                    );
                                    gone_checks.extend(
                                        tasks
                                            .gone
                                            .into_iter()
                                            .filter(|(id, ..)| !tasks.waived.contains(id))
                                            .map(|(id, needle, glob, _)| (id, needle, glob)),
                                    );
                                }
                                Err(error) => evidence_errors.push(error),
                            }
                        }
                    }
                }
            }
        }

        if !evidence_errors.is_empty() {
            return Err(format!(
                "merge queue rejudgment evidence reconstruction failed: {}",
                evidence_errors.join("; ")
            ));
        }
        Ok(QueueChecks {
            pending_proofs,
            cfg,
            proofs,
            specs,
            gone_checks,
            target_commit,
        })
    }

    async fn evaluate_merge_queue_rejudgment(
        &self,
        item: &yunta_domain::merge_queue::MergeQueueItem,
        synced_sha: &str,
    ) -> QueueJudgment {
        let QueueChecks {
            pending_proofs,
            cfg,
            proofs,
            specs,
            gone_checks,
            target_commit,
        } = match self.queue_checks(item) {
            Ok(checks) => checks,
            Err(reason) => return QueueJudgment::Unavailable(reason),
        };
        let git = self.workspace.git();
        let commit_sha = match self.resolve_pr_head_commit(&item.branch_name, synced_sha, true) {
            Ok(sha) => sha,
            Err(reason) => {
                return QueueJudgment::Unavailable(format!(
                    "failed to resolve synced PR commit `{synced_sha}`: {reason}"
                ));
            }
        };
        if !self.forge.uses_synthetic_sync_shas() {
            if let Err(err) = git.run(
                &self.project_root,
                &["merge-base", "--is-ancestor", &target_commit, &commit_sha],
            ) {
                if !matches!(err, WorkspaceError::GitFailed { code: Some(1), .. }) {
                    return QueueJudgment::Unavailable(format!(
                        "cannot check target ancestry: {err}"
                    ));
                }
                return QueueJudgment::Failed(
                        format!(
                            "synced PR commit `{commit_sha}` does not incorporate target branch `{}` commit `{target_commit}`",
                            item.target_branch
                        ),
                    );
            }
        }

        if specs.is_empty() && gone_checks.is_empty() && proofs.is_empty() {
            return QueueJudgment::Passed;
        }

        let Ok(tmp_dir) = tempfile::TempDir::new() else {
            return QueueJudgment::Unavailable(
                "failed to create temp worktree for rejudgment".to_string(),
            );
        };
        let wt_path = tmp_dir.path().join("rejudge-tree");
        if let Err(err) = git.add_worktree(&self.project_root, &wt_path, &commit_sha) {
            return QueueJudgment::Unavailable(format!(
                "failed to checkout synced PR worktree: {err}"
            ));
        }

        if let Some(path) = proofs.changed(&wt_path) {
            // best-effort: remove the temporary checkout after a rejected proof.
            let _ = git.remove_worktree(&self.project_root, &wt_path);
            return QueueJudgment::Unavailable(format!(
                "Proof file differs from the accepted specification: {}",
                path.escape_debug()
            ));
        }

        // Provision virgin isolated environments via shared helper (enforces `parallel_environments` + `seed_command`).
        let needed_envs: Vec<yunta_domain::id::EnvName> = specs
            .iter()
            .filter_map(|s| s.environment.as_deref())
            .filter_map(|raw| yunta_domain::id::EnvName::parse(raw).ok())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let synth_run_id = RunId::parse(&item.run_id).unwrap_or_else(|_| RunId::example());
        let base = crate::exec_loop::closing::ProofBase {
            run_id: &synth_run_id,
            config: &cfg,
            commit: &target_commit,
            candidate: &wt_path,
        };
        if let Err(unproven) = Box::pin(base.verify_pending(self, &pending_proofs)).await {
            // best-effort: preserve the proof failure on checkout cleanup errors.
            let _ = git.remove_worktree(&self.project_root, &wt_path);
            return QueueJudgment::Unavailable(match unproven {
                crate::exec_loop::closing::UnprovenProof::Unproven(cause) => cause,
                crate::exec_loop::closing::UnprovenProof::Refused(issue) => {
                    crate::refusal::LaunchFailure::Refused(issue).into_text(self.is_remote_mode())
                }
            });
        }
        let nonce = u64::try_from(self.bump_counter()).unwrap_or(1);
        let virgin_lease = if !needed_envs.is_empty() {
            match crate::environments::provision_virgin_envs_for_delivery(
                self,
                &synth_run_id,
                &cfg,
                &needed_envs,
                &wt_path,
                nonce,
            )
            .await
            {
                Ok(lease) => Some(lease),
                Err(err) => {
                    // best-effort: remove temporary rejudgment worktree on provisioning failure.
                    let _ = git.remove_worktree(&self.project_root, &wt_path);
                    return QueueJudgment::Unavailable(format!(
                        "failed to provision virgin environments for rejudgment: {}",
                        err.into_text(self.is_remote_mode())
                    ));
                }
            }
        } else {
            None
        };

        let mut unavailable = None;
        let mut failures = Vec::new();
        for (id, needle, in_glob) in &gone_checks {
            if crate::exec_loop::judge::evaluate_gone_criterion(&wt_path, needle, in_glob) {
                failures.push(format!("{id} (gone_still_present)"));
            }
        }

        if !specs.is_empty() {
            let session_dir = tmp_dir.path().join("session");
            let process_mark =
                ProcessMark::new(self.data_dir(), &format!("mq-rejudge-{}", item.item_id));
            let env_bindings = virgin_lease
                .as_ref()
                .map(|lease| (lease.sandbox_endpoints.clone(), lease.env_vars.clone()));
            let judge_out = crate::exec_loop::closing::judge_specs_with_command_specs(
                self,
                yunta_exec::judge::JudgmentPhase::Delivery,
                &specs,
                &wt_path,
                &session_dir,
                &process_mark,
                Some("merge-queue-rejudgment"),
                &cfg,
                env_bindings.as_ref(),
                cfg.run.limits.judgment_timeout(),
                0,
            )
            .await;
            match judge_out {
                Ok(outcome) => {
                    for v in outcome.verdicts {
                        match v.status {
                            yunta_exec::judge::CheckStatus::NoResult => {
                                unavailable = Some(format!(
                                    "{}: {}",
                                    v.id,
                                    v.cause.unwrap_or(v.distilled_output)
                                ));
                            }
                            yunta_exec::judge::CheckStatus::Red => {
                                failures.push(format!("{} (red)", v.id))
                            }
                            yunta_exec::judge::CheckStatus::Green
                            | yunta_exec::judge::CheckStatus::Skipped => {}
                        }
                    }
                }
                Err(err) => {
                    unavailable = Some(format!(
                        "judge error: {}",
                        err.into_text(self.is_remote_mode())
                    ));
                }
            }
        }

        if let Some(ref lease) = virgin_lease {
            crate::environments::release_virgin_envs(self, &lease.stack_ids).await;
        }
        // best-effort: remove temporary rejudgment worktree after verdicts are collected.
        let _ = git.remove_worktree(&self.project_root, &wt_path);

        if let Some(reason) = unavailable {
            QueueJudgment::Unavailable(reason)
        } else if failures.is_empty() {
            QueueJudgment::Passed
        } else {
            QueueJudgment::Failed(format!(
                "delivery rejudgment failed: {}",
                failures.join(", ")
            ))
        }
    }

    /// Resolves and verifies the exact authoritative Git commit for `pr_head_sha`, fetching
    /// `+refs/heads/{branch_name}` from the configured forge remote if absent locally.
    ///
    /// Never silently falls back to stale local branches or `target_branch` on real forges;
    /// synthetic `sync-pr*` fallback is restricted strictly to test doubles declaring
    /// [`yunta_forge::port::ForgePort::uses_synthetic_sync_shas`].
    fn resolve_pr_head_commit(
        &self,
        branch_name: &str,
        pr_head_sha: &str,
        allow_synthetic_branch_fallback: bool,
    ) -> Result<String, String> {
        if !self.project_root.join(".git").exists() {
            return Err("project root is not a Git repository".to_string());
        }
        yunta_workspace::git::validate_branch_name(branch_name).map_err(|e| e.to_string())?;
        let git = self.workspace.git();
        let commit_spec = format!("{pr_head_sha}^{{commit}}");
        let resolve = || {
            let sha = git
                .rev_parse(&self.project_root, &commit_spec)
                .map_err(|e| e.to_string())?;
            if sha != pr_head_sha {
                return Err("expected an exact pull request commit ID".to_string());
            }
            Ok(sha)
        };
        match resolve() {
            Ok(sha) => Ok(sha),
            Err(err)
                if allow_synthetic_branch_fallback
                    && self.forge.uses_synthetic_sync_shas()
                    && pr_head_sha.starts_with("sync-pr") =>
            {
                git.rev_parse(
                    &self.project_root,
                    &format!("refs/heads/{branch_name}^{{commit}}"),
                )
                .map_err(|branch_err| format!("{err}; branch `{branch_name}`: {branch_err}"))
            }
            Err(err) => {
                let cfg = self.load_config();
                let remote = &cfg.run.forge.remote;
                if git
                    .run(&self.project_root, &["remote", "get-url", "--", remote])
                    .is_ok()
                {
                    let remote_auth = self.remote_git_auth();
                    let fetch_refspec =
                        format!("+refs/heads/{branch_name}:refs/remotes/{remote}/{branch_name}");
                    // best-effort: fetch remote PR branch commit before re-verifying SHA.
                    let _ = git.fetch_with_auth(
                        &self.project_root,
                        remote,
                        &fetch_refspec,
                        &remote_auth,
                    );
                    resolve()
                } else {
                    Err(err)
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_merge_queue_repair_or_evict<F>(
        &self,
        mut item: yunta_domain::merge_queue::MergeQueueItem,
        expected_state: yunta_domain::merge_queue::MergeQueueItemState,
        cfg: &yunta_domain::merge_queue::MergeQueueConfig,
        failure_summary: &str,
        now: Timestamp,
        check_lock: &F,
        watcher_changed_out: &mut bool,
    ) -> Result<Option<yunta_domain::merge_queue::MergeQueueItem>, ProtocolError>
    where
        F: Fn() -> Result<bool, ProtocolError>,
    {
        let store = &*self.store;
        let mut cur_rev = item.updated_at_ms;
        let item_id_key = item.item_id.clone();
        let still_owned = |rev: i64| -> Result<bool, ProtocolError> {
            if !check_lock()? {
                return Ok(false);
            }
            let Some(live) = store
                .get_merge_queue_item(&item_id_key)
                .map_err(store_err)?
            else {
                return Ok(false);
            };
            Ok(live.updated_at_ms == rev && live.state == expected_state)
        };
        if !still_owned(cur_rev)? {
            return Ok(None);
        }
        // Re-verify live forge PR identity and head SHA before deciding to repair or evict so an
        // external push (or retarget/close) before a sync conflict or rejudgment failure never
        // runs repair against—or evicts based on—a stale PR head.
        let live_pr = match crate::merge_queue::verify_live_pr_for_queue_item(
            self.forge.as_ref(),
            item.pr_number,
            &item.branch_name,
            &item.target_branch,
            None,
        ) {
            Ok(pr) => pr,
            Err(pr_err)
                if pr_err.code == ErrorCode::Refused || pr_err.code == ErrorCode::NotFound =>
            {
                return crate::merge_queue::evict_item_fenced(
                    store,
                    self.forge.as_ref(),
                    &yunta_protocol::methods::MergeQueueEvictParams {
                        item_id: item.item_id.clone(),
                        reason: format!(
                            "PR #{} became ineligible before merge-repair: {}",
                            item.pr_number, pr_err.fix
                        ),
                    },
                    now,
                    cur_rev,
                    expected_state,
                    check_lock,
                );
            }
            Err(pr_err) => return Err(pr_err),
        };
        if !still_owned(cur_rev)? {
            return Ok(None);
        }
        if live_pr.head_sha != item.pr_head_sha {
            let mut refreshed = item;
            refreshed.pr_head_sha = live_pr.head_sha.clone();
            if cfg.on_stale_approval
                == yunta_domain::merge_queue::StaleApprovalPolicy::RequireReapproval
                && refreshed.human_approved_sha.as_deref() != Some(live_pr.head_sha.as_str())
            {
                refreshed.requires_human_reapproval = true;
            }
            refreshed.state = if refreshed.requires_human_reapproval
                && refreshed.human_approved_sha.as_deref() != Some(live_pr.head_sha.as_str())
            {
                yunta_domain::merge_queue::MergeQueueItemState::AwaitingReapproval
            } else {
                yunta_domain::merge_queue::MergeQueueItemState::Queued
            };
            refreshed.repair_run_id = None;
            refreshed.repair_expected_sha = None;
            refreshed.updated_at_ms = crate::merge_queue::next_updated_at_ms(cur_rev, now);
            if !still_owned(cur_rev)? {
                return Ok(None);
            }
            let updated = store
                .cas_upsert_merge_queue_item(&refreshed, cur_rev, Some(expected_state))
                .map_err(store_err)?;
            if !updated {
                return Ok(None);
            }
            *watcher_changed_out = true;
            return Ok(Some(refreshed));
        }
        if item.repair_count >= cfg.max_repairs {
            return crate::merge_queue::evict_item_fenced(
                store,
                self.forge.as_ref(),
                &yunta_protocol::methods::MergeQueueEvictParams {
                    item_id: item.item_id.clone(),
                    reason: format!(
                        "exhausted max_repairs ({}) for PR #{}: {failure_summary}",
                        cfg.max_repairs, item.pr_number
                    ),
                },
                now,
                cur_rev,
                expected_state,
                check_lock,
            );
        }

        // Resolve authoritative target_branch guard baseline commit (`^{commit}`), failing closed
        // instead of substituting local `HEAD` or the PR head when the target branch is absent.
        let guard_baseline_sha = match self.resolve_target_branch_commit(&item.target_branch) {
            Ok(sha) => sha,
            Err(err) => {
                return crate::merge_queue::evict_item_fenced(
                    store,
                    self.forge.as_ref(),
                    &yunta_protocol::methods::MergeQueueEvictParams {
                        item_id: item.item_id.clone(),
                        reason: format!(
                            "cannot resolve target branch `{}` baseline for merge-repair: {err}",
                            item.target_branch
                        ),
                    },
                    now,
                    cur_rev,
                    expected_state,
                    check_lock,
                );
            }
        };

        // Spawn a real `yunta/merge-repair` (or `merge-repair`) child run when installed.
        let allow_person = !self.is_remote_mode();
        let repair_wf = ["yunta/merge-repair", "merge-repair"]
            .into_iter()
            .find(|name| {
                self.workflows
                    .get_with_path_scoped(name, None, allow_person)
                    .is_ok()
            });

        if let Some(wf_name) = repair_wf {
            let diff_base = match self.resolve_pr_head_commit(
                &item.branch_name,
                &item.pr_head_sha,
                true,
            ) {
                Ok(sha) => sha,
                Err(_)
                    if self.forge.uses_synthetic_sync_shas()
                        && item.pr_head_sha.starts_with("sync-pr") =>
                {
                    guard_baseline_sha.clone()
                }
                Err(reason) => {
                    return Err(ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some("pr_head_commit_unavailable"),
                        format!(
                            "cannot start merge-repair for PR #{}: authoritative head commit `{}` is unavailable in Git ({reason})",
                            item.pr_number, item.pr_head_sha
                        ),
                    ));
                }
            };
            let repair_base_sha = Some(diff_base.clone());
            let mut inputs = BTreeMap::new();
            inputs.insert("parent-run-id".to_string(), item.run_id.clone());
            inputs.insert("pr-number".to_string(), item.pr_number.to_string());
            inputs.insert("branch-name".to_string(), item.branch_name.clone());
            inputs.insert("pr-head-sha".to_string(), item.pr_head_sha.clone());
            inputs.insert("repair-base-sha".to_string(), diff_base.clone());
            inputs.insert("guard-baseline-sha".to_string(), guard_baseline_sha.clone());
            inputs.insert("failure-summary".to_string(), failure_summary.to_string());
            let mut inherited_criteria = Vec::new();
            if let Ok(parent_id) = RunId::parse(&item.run_id) {
                if let Ok(parent_events) = self.events_for_run(&parent_id) {
                    let active_plans =
                        crate::exec_loop::judge::collect_active_plans_and_closed_tasks(
                            self,
                            &parent_events,
                        );
                    for entry in active_plans.plans {
                        for task in entry.plan.tasks {
                            for crit in task.criteria {
                                let proves = match crit {
                                    yunta_domain::document::TaskCriterion::Cmd {
                                        proves, ..
                                    }
                                    | yunta_domain::document::TaskCriterion::Run {
                                        proves, ..
                                    }
                                    | yunta_domain::document::TaskCriterion::Gone {
                                        proves, ..
                                    } => proves,
                                };
                                inherited_criteria.push(proves);
                            }
                        }
                    }
                }
            }
            let req = RunRequest {
                workspace: None,
                work_item: None,
                workflow: wf_name.to_string(),
                request: Some(format!(
                    "Repair PR #{} ({}) against `{}`: {failure_summary}",
                    item.pr_number, item.branch_name, item.target_branch
                )),
                inputs,
                gates: BTreeMap::new(),
                ask_always: false,
                runners: BTreeMap::new(),
                base: repair_base_sha.clone(),
                with_changes: false,
                idempotency_key: Some(format!(
                    "{INTERNAL_IDEMPOTENCY_PREFIX}merge-repair:{}:{}:{}:{}",
                    item.item_id,
                    item.pr_head_sha,
                    cur_rev,
                    item.repair_count + 1
                )),
                project: Some(item.project_id.clone()),
            };
            if !still_owned(cur_rev)? {
                return Ok(None);
            }
            let child = match self
                .start_run_internal(
                    &req,
                    Some(&item.project_id),
                    Actor::engine(),
                    allow_person,
                    RunOrigin::MergeRepair(item.item_id.clone()),
                )
                .await
            {
                Ok(child) => child,
                Err(err)
                    if (err.code == ErrorCode::Refused
                        && !matches!(
                            err.rule.as_deref(),
                            Some(
                                "parallel_runs"
                                    | "config_invalid"
                                    | "project_not_initialized"
                                    | "io"
                            )
                        ))
                        || err.code == ErrorCode::Forbidden =>
                {
                    let rule = err.rule.as_deref().unwrap_or("refused");
                    return crate::merge_queue::evict_item_fenced(
                        store,
                        self.forge.as_ref(),
                        &yunta_protocol::methods::MergeQueueEvictParams {
                            item_id: item.item_id.clone(),
                            reason: format!("merge-repair workflow refused ({rule}): {}", err.fix),
                        },
                        now,
                        cur_rev,
                        expected_state,
                        check_lock,
                    );
                }
                Err(err) => {
                    // Transient failure (for example `parallel_runs`): never strand an unbound
                    // `Repairing` item permanently; requeue it cleanly if still owned.
                    if expected_state == yunta_domain::merge_queue::MergeQueueItemState::Repairing
                        && still_owned(cur_rev).unwrap_or(false)
                    {
                        let mut requeued = item;
                        requeued.state = if requeued.requires_human_reapproval
                            && requeued.human_approved_sha.as_deref()
                                != Some(requeued.pr_head_sha.as_str())
                        {
                            yunta_domain::merge_queue::MergeQueueItemState::AwaitingReapproval
                        } else {
                            yunta_domain::merge_queue::MergeQueueItemState::Queued
                        };
                        requeued.repair_run_id = None;
                        requeued.repair_expected_sha = None;
                        requeued.updated_at_ms =
                            crate::merge_queue::next_updated_at_ms(cur_rev, now);
                        // best-effort: requeue item so next tick retries transient repair spawn failure.
                        let _ = store.cas_upsert_merge_queue_item(
                            &requeued,
                            cur_rev,
                            Some(expected_state),
                        );
                    }
                    return Err(err);
                }
            };
            if !still_owned(cur_rev)? {
                return Ok(None);
            }
            // best-effort: bind repair child run to existing PR branch name.
            let _ = self.bind_run_branch(
                &child.id,
                &item.branch_name,
                self.load_config().run.forge.remote,
            );
            let child_state = self.fold_run_state(&child.id).ok();
            let valid_repair_child = child_state.as_ref().is_some_and(|st| {
                st.merge_repair_item_id.as_deref() == Some(item.item_id.as_str())
                    && st.inputs.get("parent-run-id").map(String::as_str)
                        == Some(item.run_id.as_str())
                    && st.inputs.get("pr-head-sha").map(String::as_str)
                        == Some(item.pr_head_sha.as_str())
                    && st.base_sha == diff_base
            });
            let real_repaired_sha = if valid_repair_child
                && child.status == RunStatus::Finished
                && child.outcome == Some(yunta_domain::event::RunOutcome::Delivered)
            {
                child_state
                    .as_ref()
                    .map(|st| st.head_commit.clone())
                    .filter(|s| {
                        !s.is_empty()
                            && s != &guard_baseline_sha
                            && s != &item.pr_head_sha
                            && s != &diff_base
                    })
            } else {
                None
            };
            if let (Some(repaired_sha), Some(ref st)) = (real_repaired_sha, &child_state) {
                let modified_code_files = self.classify_repair_code_changes(st, &diff_base);
                if !still_owned(cur_rev)? {
                    return Ok(None);
                }
                // Bind the finished repair child and transition into protected `Syncing` state
                // (with `requires_human_reapproval` durably persisted) BEFORE pushing to the forge
                // so concurrent pause/evict/re-enqueue cannot race with the push and an ambiguous
                // push + forge confirmation error remains cleanly recoverable by the watcher.
                let expected_pr_sha = item.pr_head_sha.clone();
                let mut bound_repair = item.clone();
                bound_repair.state = yunta_domain::merge_queue::MergeQueueItemState::Syncing;
                bound_repair.repair_count = bound_repair.repair_count.saturating_add(1);
                bound_repair.repair_run_id = Some(child.id.as_str().to_string());
                bound_repair.repair_expected_sha = Some(expected_pr_sha.clone());
                if !modified_code_files.is_empty() {
                    bound_repair.requires_human_reapproval = true;
                }
                bound_repair.updated_at_ms = crate::merge_queue::next_updated_at_ms(cur_rev, now);
                if !store
                    .cas_upsert_merge_queue_item(&bound_repair, cur_rev, Some(expected_state))
                    .map_err(store_err)?
                {
                    return Ok(None);
                }
                cur_rev = bound_repair.updated_at_ms;
                item = bound_repair;
                *watcher_changed_out = true;
                if !check_lock()? {
                    return Ok(None);
                }
                let git_lease_sha = if self.forge.uses_synthetic_sync_shas()
                    && expected_pr_sha.starts_with("sync-pr")
                {
                    diff_base.as_str()
                } else {
                    expected_pr_sha.as_str()
                };
                if let Err(pub_err) = self
                    .publish_repaired_branch_to_forge(
                        &item,
                        cur_rev,
                        child.id.as_str(),
                        &expected_pr_sha,
                        git_lease_sha,
                        &repaired_sha,
                        check_lock,
                    )
                    .await
                {
                    if !check_lock()? {
                        return Err(pub_err);
                    }
                    let permanent_pub_err = pub_err.code == ErrorCode::Refused
                        || pub_err.code == ErrorCode::NotFound
                        || matches!(
                            pub_err.rule.as_deref(),
                            Some(
                                "pr_head_mismatch"
                                    | "pr_branch_mismatch"
                                    | "fork_pr_unsupported"
                                    | "pr_not_open"
                                    | "protected_branch_push"
                            )
                        );
                    if permanent_pub_err {
                        return crate::merge_queue::evict_item_fenced(
                            store,
                            self.forge.as_ref(),
                            &yunta_protocol::methods::MergeQueueEvictParams {
                                item_id: item.item_id.clone(),
                                reason: format!(
                                    "failed publishing merge-repair commit `{repaired_sha}`: {}",
                                    pub_err.fix
                                ),
                            },
                            now,
                            cur_rev,
                            yunta_domain::merge_queue::MergeQueueItemState::Syncing,
                            check_lock,
                        );
                    }
                    // Transient or ambiguous publication failure: transition back to `Repairing`
                    // preserving `repair_run_id`, `repair_expected_sha`, and
                    // `requires_human_reapproval` so the watcher retries confirmation cleanly.
                    let mut restored = item.clone();
                    restored.state = yunta_domain::merge_queue::MergeQueueItemState::Repairing;
                    restored.updated_at_ms = crate::merge_queue::next_updated_at_ms(cur_rev, now);
                    // best-effort: restore Repairing state after transient publish error.
                    let _ = store.cas_upsert_merge_queue_item(
                        &restored,
                        cur_rev,
                        Some(yunta_domain::merge_queue::MergeQueueItemState::Syncing),
                    );
                    return Err(pub_err);
                }
                let spec = yunta_domain::merge_queue::MergeRepairSpec {
                    parent_run_id: item.run_id.clone(),
                    pr_number: item.pr_number,
                    branch_name: item.branch_name.clone(),
                    guard_baseline_sha,
                    inherited_criteria,
                    modified_code_files,
                };
                return crate::merge_queue::record_merge_repair_fenced(
                    store,
                    self.forge.as_ref(),
                    cfg,
                    &item.item_id,
                    &spec,
                    &repaired_sha,
                    now,
                    false,
                    (
                        cur_rev,
                        yunta_domain::merge_queue::MergeQueueItemState::Syncing,
                        Some(child.id.as_str()),
                    ),
                    check_lock,
                );
            }
            if !still_owned(cur_rev)? {
                return Ok(None);
            }
            // Repair run did not deliver a new commit (waiting on human decision or failed/no-changes).
            // Never fabricate a synthetic SHA; record attempt count or evict when max_repairs is reached.
            let mut repairing = item;
            repairing.repair_count = repairing.repair_count.saturating_add(1);
            if !matches!(child.status, RunStatus::Waiting | RunStatus::Running)
                && repairing.repair_count >= cfg.max_repairs
            {
                return crate::merge_queue::evict_item_fenced(
                    store,
                    self.forge.as_ref(),
                    &yunta_protocol::methods::MergeQueueEvictParams {
                        item_id: repairing.item_id.clone(),
                        reason: format!(
                            "merge-repair child run `{}` failed to produce a verified fix commit: {failure_summary}",
                            child.id.as_str()
                        ),
                    },
                    now,
                    cur_rev,
                    expected_state,
                    check_lock,
                );
            }
            repairing.state = yunta_domain::merge_queue::MergeQueueItemState::Repairing;
            repairing.repair_run_id = Some(child.id.as_str().to_string());
            repairing.repair_expected_sha = Some(repairing.pr_head_sha.clone());
            repairing.updated_at_ms = crate::merge_queue::next_updated_at_ms(cur_rev, now);
            let ok = store
                .cas_upsert_merge_queue_item(&repairing, cur_rev, Some(expected_state))
                .map_err(store_err)?;
            if !ok {
                return Ok(None);
            }
            store
                .append_merge_queue_event(
                    &repairing.item_id,
                    now.as_millis(),
                    yunta_domain::merge_queue::MergeQueueEventKind::RepairSpawned,
                    &format!(
                        "merge-repair child run `{}` spawned (status: {})",
                        child.id.as_str(),
                        match child.status {
                            RunStatus::Waiting => "waiting",
                            RunStatus::Running => "running",
                            RunStatus::Finished => "finished_no_commit",
                            RunStatus::Stopped => "stopped",
                            RunStatus::Closed => "closed",
                        }
                    ),
                    Some(&repairing.pr_head_sha),
                    repairing.rejudgment_receipt.as_ref(),
                )
                .map_err(store_err)?;
            return Ok(Some(repairing));
        }

        // No repair workflow installed: evict cleanly rather than leaving an unbound `Repairing` row.
        crate::merge_queue::evict_item_fenced(
            store,
            self.forge.as_ref(),
            &yunta_protocol::methods::MergeQueueEvictParams {
                item_id: item.item_id.clone(),
                reason: format!("no merge-repair workflow installed: {failure_summary}"),
            },
            now,
            cur_rev,
            expected_state,
            check_lock,
        )
    }

    fn record_merge_queue_outcome_hooks(
        &self,
        item: &yunta_domain::merge_queue::MergeQueueItem,
        initial_head_sha: &str,
    ) {
        let mut had_external_commits = false;
        let mut pack_key = "project/default".to_string();
        if let Ok(run_id) = RunId::parse(&item.run_id) {
            if let Ok(events) = self.events_for_run(&run_id) {
                let mut state = RunState::default();
                for ev in &events {
                    state = fold(state, ev);
                }
                if let Some(wf) = state.workflow.as_ref() {
                    let s = wf.as_str();
                    pack_key = if s.contains('/') {
                        s.to_string()
                    } else {
                        format!("project/{s}")
                    };
                }
                // Detect human commits pushed onto the PR branch outside Yunta's authored head commit.
                if item.repair_count == 0
                    && !state.head_commit.is_empty()
                    && state.head_commit != "0000000000000000000000000000000000000000"
                    && !initial_head_sha.is_empty()
                    && initial_head_sha != state.head_commit
                {
                    // Ignore purely synthetic test SHAs that do not look like hex commits when base_sha is real.
                    let both_hex = initial_head_sha.len() >= 7
                        && initial_head_sha.chars().all(|c| c.is_ascii_hexdigit())
                        && state.head_commit.len() >= 7
                        && state.head_commit.chars().all(|c| c.is_ascii_hexdigit());
                    if both_hex {
                        had_external_commits = true;
                    }
                }
            }
        }
        let had_repair = item.repair_count > 0;
        if had_external_commits || had_repair {
            // best-effort: reset clean PR streak when repair or external rework occurred.
            let _ = self
                .store
                .set_clean_pr_streak(&item.project_id, &pack_key, 0);
        } else if let Ok(current) = self.store.get_clean_pr_streak(&item.project_id, &pack_key) {
            // best-effort: increment clean PR streak after clean merge.
            let _ = self.store.set_clean_pr_streak(
                &item.project_id,
                &pack_key,
                current.saturating_add(1),
            );
        }
        crate::learning::capture_merge_outcome_signal(
            self,
            &item.project_id,
            &item.run_id,
            item.pr_number,
            had_repair,
            had_external_commits,
        );
    }

    /// Records an externally completed repair under the same project lock as the watcher.
    pub async fn merge_queue_record_repair(
        self: &Arc<Self>,
        item_id: &str,
        spec: &yunta_domain::merge_queue::MergeRepairSpec,
        repaired_head_sha: &str,
    ) -> Result<yunta_domain::merge_queue::MergeQueueItem, ProtocolError> {
        let engine = Arc::clone(self);
        let item_id = item_id.to_string();
        let spec = spec.clone();
        let head = repaired_head_sha.to_string();
        tokio::task::spawn_blocking(move || {
            let store = &*engine.store;
            let item = store
                .get_merge_queue_item(&item_id)
                .map_err(store_err)?
                .ok_or_else(|| ProtocolError::not_found("merge_queue_item", &item_id))?;
            let cfg = engine.effective_merge_queue_config()?;
            let holder = random_lease_holder_id("mq")?;
            let now = (engine.clock)();
            let key = &item.project_id;
            let conflict = || {
                ProtocolError::new(
                    ErrorCode::Conflict,
                    Some("merge_queue_busy"),
                    "queue item changed during repair",
                )
            };
            if !store
                .try_acquire_merge_queue_reconcile_lock(
                    key,
                    &holder,
                    now.as_millis(),
                    MERGE_QUEUE_RECONCILE_LOCK_MS,
                )
                .map_err(store_err)?
            {
                return Err(conflict());
            }
            let result = crate::merge_queue::record_merge_repair_fenced(
                store,
                engine.forge.as_ref(),
                &cfg,
                &item_id,
                &spec,
                &head,
                now,
                true,
                (
                    item.updated_at_ms,
                    item.state,
                    item.repair_run_id.as_deref(),
                ),
                &|| {
                    store
                        .is_merge_queue_reconcile_lock_held(
                            key,
                            &holder,
                            (engine.clock)().as_millis(),
                        )
                        .map_err(store_err)
                },
            );
            store
                .release_merge_queue_reconcile_lock(key, &holder)
                .map_err(store_err)?;
            result?.ok_or_else(conflict)
        })
        .await
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("merge_queue"), e.to_string()))?
    }

    /// Records fresh human approval on `approved_sha` for a repaired PR.
    pub fn merge_queue_record_human_approval(
        &self,
        item_id: &str,
        approved_sha: &str,
        approver: &str,
    ) -> Result<yunta_domain::merge_queue::MergeQueueItem, ProtocolError> {
        let now = (self.clock)();
        let store = &*self.store;
        crate::merge_queue::record_human_reapproval(store, item_id, approved_sha, approver, now)
    }

    /// Provisions a Kubernetes ephemeral environment (`PodSecurity: restricted` + default-deny egress
    /// `NetworkPolicy`) and appends `environment_provisioned` to the run log.
    pub fn provision_k8s_environment(
        &self,
        run_id: &RunId,
        spec: &yunta_domain::environment::EnvironmentSpec,
        policy: Option<&OrgPolicy>,
    ) -> Result<crate::cluster::ProvisionedK8sEnv, ProtocolError> {
        let allowed = policy.map_or(&[][..], |p| p.environments_registries_allow.as_slice());
        let env_name = yunta_domain::id::EnvName::parse(&spec.name)
            .map_err(|e| ProtocolError::invalid("env_name", e.to_string()))?;
        let prov = self
            .k8s_envs
            .provision(run_id.as_str(), spec, allowed)
            .map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Refused,
                    Some("environment_policy"),
                    e.to_string(),
                )
            })?;
        let mut endpoints = BTreeMap::new();
        for (svc_name, svc) in &spec.services {
            endpoints.insert(
                svc_name.clone(),
                format!(
                    "{svc_name}.{}.svc.cluster.local:{}",
                    prov.manifests.namespace, svc.port
                ),
            );
        }
        self.append_next(
            run_id,
            Actor::engine(),
            EventBody::EnvironmentProvisioned {
                env_name,
                endpoints,
            },
        )?;
        Ok(prov)
    }

    /// Releases a Kubernetes ephemeral environment namespace and appends `environment_released`.
    pub fn release_k8s_environment(
        &self,
        run_id: &RunId,
        env_name: &str,
        stack_id: &str,
        reason: &str,
    ) -> Result<(u64, usize), ProtocolError> {
        let parsed = yunta_domain::id::EnvName::parse(env_name)
            .map_err(|e| ProtocolError::invalid("env_name", e.to_string()))?;
        let res = self
            .k8s_envs
            .release(stack_id)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("k8s_release"), e))?;
        self.append_next(
            run_id,
            Actor::engine(),
            EventBody::EnvironmentReleased {
                env_name: parsed,
                reason: reason.to_string(),
            },
        )?;
        Ok(res)
    }

    /// Registers or refreshes a standalone `yunta-worker` node heartbeat and capability pool.
    pub fn worker_register(
        &self,
        params: &yunta_protocol::methods::WorkerRegisterParams,
    ) -> Result<yunta_domain::cluster::WorkerNodeRecord, ProtocolError> {
        let rec = yunta_domain::cluster::WorkerNodeRecord {
            worker_id: params.worker_id.clone(),
            capabilities: params.capabilities.clone(),
            last_heartbeat_ms: (self.clock)().as_millis(),
        };
        self.store.upsert_worker_node(&rec).map_err(store_err)?;
        Ok(rec)
    }

    /// Exports a read-only git bundle of `base_sha` (or `HEAD`) into `BlobStore`, records
    /// its GC root under `run_id`, and enqueues `run_id` into `worker_queue` for WFQ dispatch.
    pub fn worker_enqueue_run(
        &self,
        run_id: &RunId,
        project_id: &str,
        pool: &str,
        priority: yunta_domain::cluster::QueuePriority,
        is_merge_repair: bool,
        work_spec: Option<yunta_domain::cluster::WorkerWorkSpec>,
    ) -> Result<Option<Digest>, ProtocolError> {
        let (base_sha, bundle_digest) = self.export_run_source_bundle(run_id)?;
        let cfg = self.load_config();
        let effective_work_spec = work_spec.map(|mut spec| {
            if spec.max_checkpoint_bytes.is_none() {
                spec.max_checkpoint_bytes = Some(effective_checkpoint_limit(&cfg));
            }
            if !spec.repeatable {
                if let Some(wf) = self.workflow_for_run(run_id) {
                    let has_exec = wf.nodes.values().any(|n| {
                        matches!(
                            n.kind,
                            NodeKind::Agent(_) | NodeKind::Command(_) | NodeKind::Tasks(_)
                        )
                    });
                    if has_exec
                        && wf
                            .nodes
                            .values()
                            .filter(|n| {
                                matches!(
                                    n.kind,
                                    NodeKind::Agent(_) | NodeKind::Command(_) | NodeKind::Tasks(_)
                                )
                            })
                            .all(|n| n.common.repeatable)
                    {
                        spec.repeatable = true;
                    }
                }
            }
            spec
        });
        let work_spec_json = effective_work_spec
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string()))?;
        let row = yunta_store::traits::WorkerQueueRow {
            run_id: run_id.as_str().to_string(),
            project_id: project_id.to_string(),
            pool: pool.to_string(),
            priority,
            enqueued_at_ms: (self.clock)().as_millis(),
            is_merge_repair,
            source_bundle_digest: bundle_digest.clone(),
            base_sha,
            work_spec_json,
        };
        self.store.enqueue_worker_run(&row).map_err(store_err)?;
        Ok(bundle_digest)
    }

    /// Exports the run's base commit as a deduplicated read-only git bundle stored in `BlobBackend`.
    fn export_run_source_bundle(
        &self,
        run_id: &RunId,
    ) -> Result<(Option<String>, Option<Digest>), ProtocolError> {
        let events = self.events_for_run(run_id)?;
        let base_sha = events.iter().find_map(|ev| match &ev.body {
            EventBody::RunCreated { base_sha, .. } if !base_sha.trim().is_empty() => {
                Some(base_sha.clone())
            }
            _ => None,
        });
        let git = self.workspace.git();
        let target_rev = match base_sha.as_deref() {
            Some(sha) if git.rev_parse(&self.project_root, sha).is_ok() => Some(sha.to_string()),
            _ => git.rev_parse(&self.project_root, "HEAD").ok(),
        };
        let Some(rev) = target_rev else {
            return Ok((base_sha, None));
        };
        let tmp = tempfile::tempdir().map_err(io_err)?;
        let bundle_path = tmp.path().join("source.bundle");
        if git
            .create_bundle(&self.project_root, &rev, &bundle_path)
            .is_err()
        {
            return Ok((Some(rev), None));
        }
        let raw = std::fs::read(&bundle_path).map_err(io_err)?;
        let ckpt_limit = effective_checkpoint_limit(&self.load_config());
        let digest = self.blobs.put(&raw, ckpt_limit).map_err(store_err)?;
        self.store
            .record_object_ref(ObjectRefOwner::Run, run_id.as_str(), &digest)
            .map_err(store_err)?;
        Ok((Some(rev), Some(digest)))
    }

    /// Claims either an explicit `run_id` or the next WFQ-selected run from `worker_queue`,
    /// atomically incrementing `lease_epoch` and appending `worker_leased`.
    ///
    /// Refuses to steal an already-active lease so concurrent workers cannot clobber each
    /// other; failover re-dispatch uses [`Self::worker_mark_lost_and_redispatch`].
    pub fn worker_claim(
        &self,
        params: &yunta_protocol::methods::WorkerClaimParams,
    ) -> Result<yunta_protocol::methods::WorkerClaimResult, ProtocolError> {
        self.worker_claim_inner(params, None, &BTreeMap::new(), false)
    }

    /// Claims a queued run constrained to `project_scope` when `Some`, preventing a
    /// project-scoped worker token from polling or claiming another tenant's run.
    pub fn worker_claim_scoped(
        &self,
        params: &yunta_protocol::methods::WorkerClaimParams,
        project_scope: Option<&str>,
    ) -> Result<yunta_protocol::methods::WorkerClaimResult, ProtocolError> {
        self.worker_claim_inner(params, project_scope, &BTreeMap::new(), false)
    }

    /// Claims a queued run atomically while enforcing per-project `max_concurrent_runs_per_repo`
    /// limits resolved from each candidate project's own effective configuration.
    ///
    /// Projects absent from `per_project_limits` are skipped rather than inheriting the default
    /// repository's concurrency limit.
    pub fn worker_claim_scoped_with_limits(
        &self,
        params: &yunta_protocol::methods::WorkerClaimParams,
        project_scope: Option<&str>,
        per_project_limits: &BTreeMap<String, u32>,
    ) -> Result<yunta_protocol::methods::WorkerClaimResult, ProtocolError> {
        self.worker_claim_inner(params, project_scope, per_project_limits, true)
    }

    fn worker_claim_inner(
        &self,
        params: &yunta_protocol::methods::WorkerClaimParams,
        project_scope: Option<&str>,
        per_project_limits: &BTreeMap<String, u32>,
        strict_project_limits: bool,
    ) -> Result<yunta_protocol::methods::WorkerClaimResult, ProtocolError> {
        let wid = yunta_domain::id::WorkerId::parse(&params.worker_id)
            .map_err(|e| ProtocolError::invalid("worker_id", e.to_string()))?;
        let now_ms = (self.clock)().as_millis();

        let (run_id, lease, source_bundle_digest, base_sha, work_spec, dequeued_row) = if let Some(
            explicit_run,
        ) =
            params.run_id.clone()
        {
            let raw_proj = self
                .store
                .get_run_project(explicit_run.as_str())
                .map_err(store_err)?;
            let owner = yunta_domain::cluster::worker_project(raw_proj.as_deref());
            if let Some(scoped) = project_scope {
                if owner != scoped {
                    return Err(ProtocolError::new(
                            ErrorCode::Forbidden,
                            Some("project_scope_denied"),
                            format!(
                                "worker is scoped to project `{scoped}`; cannot claim run `{explicit_run}` belonging to `{owner}`"
                            ),
                        ));
                }
            }
            let max_concurrent = if strict_project_limits {
                let Some(&limit) = per_project_limits.get(owner) else {
                    return Err(ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some("project_limit_unresolved"),
                        format!(
                            "cannot claim run `{explicit_run}`: effective concurrency limit for project `{owner}` is unavailable"
                        ),
                    ));
                };
                Some(limit.max(1))
            } else {
                Some(
                    per_project_limits
                        .get(owner)
                        .copied()
                        .unwrap_or_else(|| {
                            self.load_config()
                                .run
                                .limits
                                .max_concurrent_runs_per_repo
                                .max(1)
                        })
                        .max(1),
                )
            };
            let claimed = match self
                .store
                .claim_explicit_queued_run_atomic(
                    explicit_run.as_str(),
                    &params.worker_id,
                    now_ms,
                    max_concurrent,
                )
                .map_err(store_err)?
            {
                yunta_store::traits::ExplicitClaimOutcome::Claimed(c) => *c,
                yunta_store::traits::ExplicitClaimOutcome::AlreadyLeased => {
                    return Err(ProtocolError::new(
                        ErrorCode::Conflict,
                        Some("already_leased"),
                        format!("run `{explicit_run}` already has an active worker lease"),
                    ));
                }
                yunta_store::traits::ExplicitClaimOutcome::RunNotFound => {
                    return Err(ProtocolError::not_found("run", explicit_run.as_str()));
                }
                yunta_store::traits::ExplicitClaimOutcome::RunTerminal(status) => {
                    let rule = if status == "stopped" {
                        "run_stopped"
                    } else {
                        "run_already_final"
                    };
                    return Err(ProtocolError::refused(
                        rule,
                        format!("run `{explicit_run}` is `{status}` and cannot be leased"),
                    ));
                }
                yunta_store::traits::ExplicitClaimOutcome::RunAwaitingHumanAuthorization => {
                    return Err(ProtocolError::refused(
                        "run_awaiting_human_authorization",
                        format!(
                            "run `{explicit_run}` has an unresolved interruption or failure decision awaiting human authorization"
                        ),
                    ));
                }
                yunta_store::traits::ExplicitClaimOutcome::ProjectConcurrencyLimitReached {
                    project_id,
                    active,
                    limit,
                } => {
                    return Err(ProtocolError::refused(
                        "project_concurrency_limit",
                        format!(
                            "project `{project_id}` already has {active} active worker leases, reaching max_concurrent_runs_per_repo={limit}"
                        ),
                    ));
                }
            };
            (
                explicit_run,
                claimed.lease,
                claimed.source_bundle_digest,
                claimed.base_sha,
                claimed.work_spec,
                claimed.dequeued_row,
            )
        } else {
            let pool = match params.pool.clone() {
                Some(p) if !p.trim().is_empty() => p,
                _ => self
                    .store
                    .list_worker_nodes()
                    .map_err(store_err)?
                    .into_iter()
                    .find(|n| n.worker_id == params.worker_id)
                    .map(|n| n.capabilities.pool)
                    .unwrap_or_else(|| "linux-default".to_string()),
            };
            let fallback_max_concurrent = if strict_project_limits {
                None
            } else {
                Some(
                    self.load_config()
                        .run
                        .limits
                        .max_concurrent_runs_per_repo
                        .max(1),
                )
            };
            let Some(claimed) = self
                .store
                .claim_next_queued_run_atomic(
                    &pool,
                    project_scope,
                    &params.worker_id,
                    now_ms,
                    per_project_limits,
                    fallback_max_concurrent,
                )
                .map_err(store_err)?
            else {
                return Err(ProtocolError::not_found("queued_run", &pool));
            };
            let parsed_run = RunId::parse(&claimed.run_id)
                .map_err(|e| ProtocolError::invalid("run_id", e.to_string()))?;
            (
                parsed_run,
                claimed.lease,
                claimed.source_bundle_digest,
                claimed.base_sha,
                claimed.work_spec,
                claimed.dequeued_row,
            )
        };

        let epoch = yunta_domain::id::LeaseEpoch(lease.lease_epoch);
        let rollback = || {
            // best-effort: roll back committed lease and restore any dequeued worker_queue row.
            let _ = self.store.rollback_worker_claim_atomic(
                run_id.as_str(),
                lease.lease_epoch,
                dequeued_row.as_ref(),
            );
        };
        // Read checkpoint history and derive any one-use retry authorization BEFORE appending
        // `WorkerLeased` so a transient history read failure rolls back cleanly without writing
        // an orphaned `WorkerLeased` event that would burn the human retry authorization.
        let events = match self.events_for_run(&run_id) {
            Ok(evs) => evs,
            Err(err) => {
                rollback();
                return Err(err);
            }
        };
        let folded_status = events
            .iter()
            .fold(RunState::default(), yunta_domain::fold::fold)
            .status;
        if !matches!(folded_status, RunStatus::Running | RunStatus::Waiting) {
            rollback();
            let rule = if folded_status == RunStatus::Stopped {
                "run_stopped"
            } else {
                "run_already_final"
            };
            return Err(ProtocolError::refused(
                rule,
                format!(
                    "run `{run_id}` is `{}` and cannot be leased",
                    folded_status.as_str()
                ),
            ));
        }
        let step = yunta_domain::cluster::worker_step_history(&events);
        let checkpoint_digest = step.checkpoint.cloned();
        let retry_authorization = yunta_domain::cluster::derive_worker_retry_authorization(
            &events,
            lease.lease_epoch,
            checkpoint_digest.as_ref(),
        );
        let retry_required = step.interruption.is_some();
        if retry_required
            && (retry_authorization.is_none() || !step.permits_spec(work_spec.as_ref()))
        {
            rollback();
            return Err(ProtocolError::refused(
                "run_awaiting_human_authorization",
                "interrupted worker step requires an unused retry decision",
            ));
        }
        match self.store.append_worker_leased_if_active_atomic(
            &run_id,
            &params.worker_id,
            lease.lease_epoch,
            (self.clock)(),
            EventBody::WorkerLeased {
                worker_id: wid,
                lease_epoch: epoch,
            },
        ) {
            Ok(true) => {
                self.emit_run_event(&run_id);
            }
            Ok(false) => {
                rollback();
                return Err(ProtocolError::new(
                    ErrorCode::Conflict,
                    Some("stale_lease"),
                    format!(
                        "worker lease `{}` epoch {} for run `{run_id}` is no longer active or run is no longer eligible",
                        params.worker_id, lease.lease_epoch
                    ),
                ));
            }
            Err(err) => {
                rollback();
                return Err(store_err(err));
            }
        }
        Ok(yunta_protocol::methods::WorkerClaimResult {
            lease_ttl_ms: self.worker_lease_ttl_ms(),
            lease,
            source_bundle_digest,
            checkpoint_digest,
            base_sha,
            work_spec,
            retry_required,
            checkpoint_settled: step.checkpoint_settled,
            retry_authorization,
        })
    }

    /// Sets the reaping threshold advertised to workers by this control plane.
    pub fn set_worker_lease_ttl_ms(&self, ttl_ms: i64) {
        self.worker_lease_ttl_ms
            .store(ttl_ms.max(1), std::sync::atomic::Ordering::Release);
    }

    #[must_use]
    pub fn worker_lease_ttl_ms(&self) -> i64 {
        self.worker_lease_ttl_ms
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Updates a worker's heartbeat timestamp, verifies an optional active lease, and
    /// drains any queued control-plane signals for that run.
    pub fn worker_heartbeat(
        &self,
        params: &yunta_protocol::methods::WorkerHeartbeatParams,
    ) -> Result<yunta_protocol::methods::WorkerHeartbeatResult, ProtocolError> {
        let now_ms = (self.clock)().as_millis();
        let known = self
            .store
            .touch_worker_heartbeat(&params.worker_id, now_ms)
            .map_err(store_err)?;
        if !known {
            return Err(ProtocolError::not_found("worker", &params.worker_id));
        }
        let mut lease_valid = true;
        let mut control_signals = Vec::new();
        if let (Some(ref run_id), Some(epoch)) = (&params.run_id, params.lease_epoch) {
            let touched = self
                .store
                .touch_worker_lease_heartbeat(run_id.as_str(), &params.worker_id, epoch, now_ms)
                .map_err(store_err)?;
            lease_valid = touched;
            if lease_valid {
                control_signals = self.drain_worker_signals(run_id, &params.worker_id, epoch);
            }
        }
        Ok(yunta_protocol::methods::WorkerHeartbeatResult {
            lease_ttl_ms: self.worker_lease_ttl_ms(),
            ok: true,
            server_time_ms: now_ms,
            lease_valid,
            control_signals,
        })
    }

    /// Enqueues a control signal (`steer`, `interrupt`, `park_at_turn_boundary`) for a leased worker.
    pub fn worker_queue_control_signal(
        &self,
        run_id: &RunId,
        worker_id: &str,
        epoch: u64,
        signal: yunta_domain::cluster::WorkerControlSignal,
    ) {
        if let Ok(mut guard) = self.worker_control_signals.lock() {
            let pending = guard
                .entry(run_id.clone())
                .or_insert_with(|| PendingWorkerSignals {
                    worker_id: worker_id.to_string(),
                    epoch,
                    signals: Vec::new(),
                });
            if pending.epoch < epoch {
                pending.epoch = epoch;
                pending.worker_id = worker_id.to_string();
                pending.signals.clear();
            }
            if pending.epoch == epoch && pending.worker_id == worker_id {
                pending.signals.push(signal);
            }
        }
    }

    fn drain_worker_signals(
        &self,
        run_id: &RunId,
        worker_id: &str,
        epoch: u64,
    ) -> Vec<yunta_domain::cluster::WorkerControlSignal> {
        let Ok(mut guard) = self.worker_control_signals.lock() else {
            return Vec::new();
        };
        if guard.get(run_id).is_some_and(|p| p.epoch <= epoch) {
            if let Some(pending) = guard.remove(run_id) {
                if pending.worker_id == worker_id && pending.epoch == epoch {
                    return pending.signals;
                }
            }
        }
        Vec::new()
    }

    /// Drains queued control signals for a leased run strictly fenced by `(run_id, worker_id, lease_epoch)`.
    pub fn worker_poll_control_signals(
        &self,
        params: &yunta_protocol::methods::WorkerControlStreamParams,
    ) -> Result<yunta_protocol::methods::WorkerControlStreamResult, ProtocolError> {
        self.worker_verify_active_lease(&params.run_id, &params.worker_id, params.lease_epoch)?;
        let signals =
            self.drain_worker_signals(&params.run_id, &params.worker_id, params.lease_epoch);
        Ok(yunta_protocol::methods::WorkerControlStreamResult { signals })
    }

    /// Verifies that `(run_id, worker_id, lease_epoch)` matches the active worker lease,
    /// returning `conflict/stale_lease` on mismatch or absence.
    pub fn worker_verify_active_lease(
        &self,
        run_id: &RunId,
        worker_id: &str,
        lease_epoch: u64,
    ) -> Result<(), ProtocolError> {
        let current = self
            .store
            .get_worker_lease(run_id.as_str())
            .map_err(store_err)?;
        match current {
            Some(ref lease)
                if lease.lease_epoch == lease_epoch && lease.worker_id == worker_id =>
            {
                Ok(())
            }
            Some(ref lease) => Err(ProtocolError::new(
                ErrorCode::Conflict,
                Some("stale_lease"),
                format!(
                    "worker `{worker_id}` presented stale lease_epoch {lease_epoch} (active owner `{}` holds epoch {})",
                    lease.worker_id, lease.lease_epoch
                ),
            )),
            None => Err(ProtocolError::new(
                ErrorCode::Conflict,
                Some("stale_lease"),
                format!("no active worker lease for run `{run_id}`"),
            )),
        }
    }

    /// Returns whether `digest` is authorized for read access under `run_id` (`object_refs`
    /// owned by `run_id` or its active worker source bundle digest).
    pub fn is_object_scoped_to_run(
        &self,
        run_id: &RunId,
        digest: &Digest,
    ) -> Result<bool, ProtocolError> {
        self.store
            .is_object_scoped_to_run(run_id.as_str(), digest)
            .map_err(store_err)
    }

    /// Authorizes `digest` for presigned worker upload on `run_id`.
    ///
    /// Refuses blind pre-authorization when `digest` already belongs to a different
    /// run and is not already scoped to `run_id`, closing cross-run blob laundering.
    pub fn record_worker_presigned_put(
        &self,
        run_id: &RunId,
        digest: &Digest,
    ) -> Result<(), ProtocolError> {
        // The 0-byte empty blob carries no confidential payload and may be uploaded across
        // independent runs without colliding on cross-run ownership checks.
        if *digest == Digest::of_bytes(b"") {
            return self
                .store
                .record_object_ref(ObjectRefOwner::WorkerUpload, run_id.as_str(), digest)
                .map_err(store_err);
        }
        if self
            .store
            .is_object_scoped_to_run(run_id.as_str(), digest)
            .map_err(store_err)?
        {
            return Ok(());
        }
        if self
            .store
            .is_object_owned_by_other_run(run_id.as_str(), digest)
            .map_err(store_err)?
        {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("blob_owned_by_other_run"),
                format!(
                    "blob `{digest}` is owned by another run and cannot be claimed by `{run_id}`"
                ),
            ));
        }
        self.store
            .record_object_ref(ObjectRefOwner::WorkerUpload, run_id.as_str(), digest)
            .map_err(store_err)
    }

    /// Appends worker-produced events strictly fenced inside one atomic DB transaction
    /// by `(run_id, worker_id, lease_epoch)`.
    ///
    /// Enforces a closed worker event allowlist (rejecting governance/control events),
    /// validates every `CheckpointSaved` artifact fail-closed against actual stored byte
    /// sizes (`<= 32 MiB`), the run's frozen `workspace.warm`, and per-run blob scoping,
    /// and embeds sub-artifact digests in `CheckpointSaved.refs` so `rebuild_projections`
    /// preserves every checkpoint GC root.
    pub fn worker_append_events(
        &self,
        params: &yunta_protocol::methods::WorkerAppendEventsParams,
    ) -> Result<usize, ProtocolError> {
        self.worker_verify_active_lease(&params.run_id, &params.worker_id, params.lease_epoch)?;
        let frozen_warm_paths: Vec<String> = self
            .events_for_run(&params.run_id)?
            .into_iter()
            .find_map(|ev| match ev.body {
                EventBody::RunCreated { config, .. } => Some(config.workspace.warm),
                _ => None,
            })
            .unwrap_or_default();

        let mut validated_bodies = Vec::with_capacity(params.bodies.len());
        for body in &params.bodies {
            if !is_worker_allowed_event(body) {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("worker_event_forbidden"),
                    format!(
                        "workers are not permitted to append `{}` events",
                        body.kind_name()
                    ),
                ));
            }
            if let EventBody::WorkerRetryConsumed {
                worker_id: ev_wid,
                lease_epoch: ev_ep,
                ..
            } = body
            {
                if ev_wid.as_str() != params.worker_id || ev_ep.0 != params.lease_epoch {
                    return Err(ProtocolError::new(
                        ErrorCode::Forbidden,
                        Some("worker_event_forbidden"),
                        "worker_retry_consumed event must match the authenticated worker_id and active lease_epoch",
                    ));
                }
            }
            if let EventBody::CheckpointSaved { digest, .. } = body {
                if !self
                    .store
                    .is_worker_upload_authorized(params.run_id.as_str(), digest)
                    .map_err(store_err)?
                {
                    return Err(ProtocolError::new(
                        ErrorCode::Forbidden,
                        Some("blob_not_scoped_to_run"),
                        format!(
                            "checkpoint digest `{digest}` was not uploaded for run `{}`",
                            params.run_id
                        ),
                    ));
                }
                let raw = self.blobs.get(digest).map_err(|e| {
                    if matches!(e, yunta_store::traits::StoreError::DigestMismatch { .. }) {
                        // best-effort: purge poisoned content-addressed object whose payload failed SHA-256.
                        let _ = self.blobs.delete(digest);
                    }
                    ProtocolError::new(
                        ErrorCode::Refused,
                        Some("checkpoint_missing"),
                        format!("checkpoint blob `{digest}` missing or corrupt: {e}"),
                    )
                })?;
                let mut artifact: yunta_domain::cluster::CheckpointArtifact =
                    serde_json::from_slice(&raw).map_err(|e| {
                        ProtocolError::new(
                            ErrorCode::Refused,
                            Some("checkpoint_invalid"),
                            format!("checkpoint blob `{digest}` is not valid JSON: {e}"),
                        )
                    })?;
                if artifact.run_id != params.run_id.as_str() {
                    return Err(ProtocolError::new(
                        ErrorCode::Forbidden,
                        Some("checkpoint_run_mismatch"),
                        format!(
                            "checkpoint artifact run_id `{}` does not match `{}`",
                            artifact.run_id, params.run_id
                        ),
                    ));
                }

                let mut sub_digests = vec![artifact.bundle_digest.clone()];
                if let Some(ref patch) = artifact.patch_digest {
                    sub_digests.push(patch.clone());
                }
                if let Some(ref untracked) = artifact.untracked_digest {
                    sub_digests.push(untracked.clone());
                }

                let mut actual_total_bytes = u64::try_from(raw.len()).unwrap_or(u64::MAX);
                for sub in &sub_digests {
                    if !self
                        .store
                        .is_worker_upload_authorized(params.run_id.as_str(), sub)
                        .map_err(store_err)?
                    {
                        return Err(ProtocolError::new(
                            ErrorCode::Forbidden,
                            Some("blob_not_scoped_to_run"),
                            format!(
                                "checkpoint sub-artifact `{sub}` is not scoped to run `{}`",
                                params.run_id
                            ),
                        ));
                    }
                    let sub_bytes = self.blobs.get(sub).map_err(|e| {
                        if matches!(e, yunta_store::traits::StoreError::DigestMismatch { .. }) {
                            // best-effort: purge poisoned content-addressed object whose payload failed SHA-256.
                            let _ = self.blobs.delete(sub);
                        }
                        ProtocolError::new(
                            ErrorCode::Refused,
                            Some("checkpoint_missing"),
                            format!("checkpoint sub-artifact `{sub}` missing or corrupt: {e}"),
                        )
                    })?;
                    actual_total_bytes = actual_total_bytes
                        .saturating_add(u64::try_from(sub_bytes.len()).unwrap_or(u64::MAX));
                }
                artifact.compressed_bytes = actual_total_bytes;

                let mut warm_check_paths = frozen_warm_paths.clone();
                for path in &artifact.excluded_warm_paths {
                    if !warm_check_paths.contains(path) {
                        warm_check_paths.push(path.clone());
                    }
                }
                let ckpt_limit = effective_checkpoint_limit(&self.load_config());
                yunta_domain::cluster::validate_checkpoint_artifact(
                    &artifact,
                    &warm_check_paths,
                    ckpt_limit,
                )
                .map_err(|e| {
                    ProtocolError::new(
                        ErrorCode::Refused,
                        Some("checkpoint_invalid"),
                        e.to_string(),
                    )
                })?;

                validated_bodies.push(EventBody::CheckpointSaved {
                    digest: digest.clone(),
                    refs: sub_digests,
                });
            } else if let EventBody::TurnStarted {
                carried_messages, ..
            } = body
            {
                for msg_digest in carried_messages {
                    if !self
                        .store
                        .is_object_scoped_to_run(params.run_id.as_str(), msg_digest)
                        .map_err(store_err)?
                    {
                        return Err(ProtocolError::new(
                            ErrorCode::Forbidden,
                            Some("blob_not_scoped_to_run"),
                            format!(
                                "carried message digest `{msg_digest}` is not scoped to run `{}`",
                                params.run_id
                            ),
                        ));
                    }
                }
                validated_bodies.push(body.clone());
            } else {
                validated_bodies.push(body.clone());
            }
        }

        let now = (self.clock)();
        let Some(committed) = self
            .store
            .append_fenced_worker_events(
                &params.run_id,
                &params.worker_id,
                params.lease_epoch,
                &Actor::engine(),
                now,
                &validated_bodies,
            )
            .map_err(store_err)?
        else {
            return Err(ProtocolError::new(
                ErrorCode::Conflict,
                Some("stale_lease"),
                format!(
                    "worker `{}` presented stale lease_epoch {} for run `{}`",
                    params.worker_id, params.lease_epoch, params.run_id
                ),
            ));
        };
        if !committed.is_empty() {
            let has_turn_finished = committed
                .iter()
                .any(|ev| matches!(ev.body, EventBody::TurnFinished { .. }));
            if has_turn_finished {
                let mut session_models: BTreeMap<SessionId, String> = BTreeMap::new();
                let mut fallback_project = "default".to_string();
                if let Ok(all_events) = self.events_for_run(&params.run_id) {
                    for ev in all_events {
                        match ev.body {
                            EventBody::RunCreated { spend_project, .. } => {
                                if let Some(proj) = spend_project
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    fallback_project = proj.to_string();
                                }
                            }
                            EventBody::SessionOpened { session, model, .. }
                            | EventBody::SessionModelResolved { session, model, .. } => {
                                session_models.insert(session, model);
                            }
                            _ => {}
                        }
                    }
                }
                for ev in &committed {
                    if let EventBody::TurnFinished { session, usage, .. } = &ev.body {
                        let model = session_models.get(session).map(String::as_str);
                        self.record_turn_spend(
                            &params.run_id,
                            &fallback_project,
                            usage.weighted_tokens,
                            model,
                        );
                    }
                }
            }
            self.emit_run_event(&params.run_id);
        }
        Ok(committed.len())
    }

    fn active_worker_meta(
        &self,
        run_id: &RunId,
        worker_id: &str,
        epoch: u64,
    ) -> Result<yunta_store::traits::ActiveWorkerLeaseRow, ProtocolError> {
        self.store
            .get_worker_lease_with_meta(run_id.as_str())
            .map_err(store_err)?
            .filter(|m| m.worker_id == worker_id && m.lease_epoch == epoch)
            .ok_or_else(|| {
                ProtocolError::new(
                    ErrorCode::Conflict,
                    Some("stale_lease"),
                    format!("worker `{worker_id}` epoch {epoch} does not hold run `{run_id}`"),
                )
            })
    }

    fn worker_recovery_row(
        &self,
        lease: &yunta_store::traits::ActiveWorkerLeaseRow,
        now_ms: i64,
    ) -> Result<yunta_store::traits::WorkerQueueRow, ProtocolError> {
        let starter = self
            .store
            .get_run_project(&lease.run_id)
            .map_err(store_err)?;
        let pool = self
            .store
            .list_worker_nodes()
            .map_err(store_err)?
            .into_iter()
            .find(|n| n.worker_id == lease.worker_id)
            .map(|n| n.capabilities.pool)
            .unwrap_or_else(|| "linux-default".to_string());
        Ok(yunta_store::traits::WorkerQueueRow {
            run_id: lease.run_id.clone(),
            project_id: yunta_domain::cluster::worker_project(starter.as_deref()).to_string(),
            pool,
            priority: yunta_domain::cluster::QueuePriority::High,
            enqueued_at_ms: now_ms,
            is_merge_repair: false,
            source_bundle_digest: lease.source_bundle_digest.clone(),
            base_sha: lease.base_sha.clone(),
            work_spec_json: lease.work_spec_json.clone(),
        })
    }

    fn classify_worker_interruption(
        &self,
        lease: &yunta_store::traits::ActiveWorkerLeaseRow,
        checkpoint: Option<&Digest>,
    ) -> Result<(Option<yunta_domain::cluster::WorkerWorkSpec>, bool), ProtocolError> {
        let spec = match lease
            .work_spec_json
            .as_deref()
            .map(serde_json::from_str::<yunta_domain::cluster::WorkerWorkSpec>)
            .transpose()
        {
            Ok(spec) => spec,
            Err(err) => {
                tracing::warn!(run_id = %lease.run_id, error = %err, "corrupt worker specification requires human review");
                return Ok((None, true));
            }
        };
        let interrupted = match checkpoint {
            Some(digest) => match self.blobs.get(digest) {
                Ok(raw) => {
                    serde_json::from_slice::<yunta_domain::cluster::CheckpointArtifact>(&raw)
                        .map_or(true, |art| art.interrupted_non_repeatable)
                }
                Err(StoreError::ObjectNotFound { .. } | StoreError::DigestMismatch { .. }) => true,
                Err(err) => return Err(store_err(err)),
            },
            None => false,
        };
        let needs_review = interrupted
            || spec
                .as_ref()
                .is_some_and(|s| s.has_network_or_secrets && !s.repeatable);
        Ok((spec, needs_review))
    }

    /// Gracefully releases a worker lease fenced by `(worker_id, lease_epoch)` and appends
    /// `worker_released`.
    ///
    /// When a worker parks after an interrupted non-repeatable step, records
    /// `Failure::Interrupted` and opens a 3-option human decision (`retry`, `treat_done`,
    /// `stop`) so the run never auto-retries external side effects.
    pub fn worker_release(
        &self,
        params: &yunta_protocol::methods::WorkerReleaseParams,
    ) -> Result<(), ProtocolError> {
        let wid = yunta_domain::id::WorkerId::parse(&params.worker_id)
            .map_err(|e| ProtocolError::invalid("worker_id", e.to_string()))?;
        let reason = match params.reason.as_str() {
            "parked" => yunta_domain::event::WorkerReleaseReason::Parked,
            "preempted" => yunta_domain::event::WorkerReleaseReason::Preempted,
            _ => yunta_domain::event::WorkerReleaseReason::Completed,
        };
        let needs_recovery_classification = matches!(
            reason,
            yunta_domain::event::WorkerReleaseReason::Parked
                | yunta_domain::event::WorkerReleaseReason::Preempted
        );
        if !needs_recovery_classification {
            let always_events = vec![(
                Actor::engine(),
                EventBody::WorkerReleased {
                    worker_id: wid,
                    lease_epoch: yunta_domain::id::LeaseEpoch(params.lease_epoch),
                    reason,
                },
            )];
            let transition = self
                .store
                .release_worker_lease_atomic(
                    &params.run_id,
                    &params.worker_id,
                    params.lease_epoch,
                    None,
                    (self.clock)(),
                    always_events,
                    Vec::new(),
                    None,
                )
                .map_err(store_err)?;
            if transition != yunta_store::traits::AtomicLeaseTransition::Applied {
                return Err(ProtocolError::new(
                    ErrorCode::Conflict,
                    Some("stale_lease"),
                    format!(
                        "worker `{}` cannot release stale lease_epoch {}",
                        params.worker_id, params.lease_epoch
                    ),
                ));
            }
            self.emit_run_event(&params.run_id);
            return Ok(());
        }

        for _attempt in 0..MAX_WORKER_TRANSITION_RETRIES {
            let lease_meta =
                self.active_worker_meta(&params.run_id, &params.worker_id, params.lease_epoch)?;
            let events = self.events_for_run(&params.run_id)?;
            let observed_last_seq = events.last().map_or(0, |ev| ev.seq.get());
            let step = yunta_domain::cluster::worker_step_history(&events);
            let cp_digest = step.checkpoint.cloned();
            let (work_spec, non_repeatable_effect) =
                self.classify_worker_interruption(&lease_meta, step.unsettled_checkpoint())?;
            let always_events = vec![(
                Actor::engine(),
                EventBody::WorkerReleased {
                    worker_id: wid.clone(),
                    lease_epoch: yunta_domain::id::LeaseEpoch(params.lease_epoch),
                    reason,
                },
            )];
            let (active_only_events, requeue_row) = if non_repeatable_effect {
                (
                    self.build_interrupted_non_repeatable_events(
                        work_spec.as_ref(),
                        params.lease_epoch,
                        cp_digest,
                    )?,
                    None,
                )
            } else {
                (
                    Vec::new(),
                    Some(self.worker_recovery_row(&lease_meta, (self.clock)().as_millis())?),
                )
            };
            match self
                .store
                .release_worker_lease_atomic(
                    &params.run_id,
                    &params.worker_id,
                    params.lease_epoch,
                    Some(observed_last_seq),
                    (self.clock)(),
                    always_events,
                    active_only_events,
                    requeue_row,
                )
                .map_err(store_err)?
            {
                yunta_store::traits::AtomicLeaseTransition::Applied => {
                    self.emit_run_event(&params.run_id);
                    return Ok(());
                }
                yunta_store::traits::AtomicLeaseTransition::NotMatched => {
                    return Err(ProtocolError::new(
                        ErrorCode::Conflict,
                        Some("stale_lease"),
                        format!(
                            "worker `{}` cannot release stale lease_epoch {}",
                            params.worker_id, params.lease_epoch
                        ),
                    ));
                }
                yunta_store::traits::AtomicLeaseTransition::SequenceChanged => continue,
            }
        }
        Err(ProtocolError::new(
            ErrorCode::Conflict,
            Some("concurrent_run_event"),
            format!(
                "run `{}` event log changed concurrently while classifying worker release; retry",
                params.run_id
            ),
        ))
    }

    fn build_interrupted_non_repeatable_events(
        &self,
        work_spec: Option<&yunta_domain::cluster::WorkerWorkSpec>,
        lease_epoch: u64,
        checkpoint_digest: Option<Digest>,
    ) -> Result<Vec<(Actor, EventBody)>, ProtocolError> {
        let node = NodePath::parse("worker").unwrap_or_else(|_| NodePath::example());
        let network = if work_spec.is_some_and(|s| s.has_network_or_secrets) {
            vec!["external".to_string()]
        } else {
            Vec::new()
        };
        let mut events = vec![(
            Actor::engine(),
            EventBody::NodeFailed {
                node: node.clone(),
                visit: 1,
                failure: yunta_domain::event::Failure::Interrupted {
                    step: yunta_domain::id::StepId::run_level(
                        yunta_domain::id::StepKind::Command,
                        1,
                    ),
                    network,
                    secrets: Vec::new(),
                },
                retry_at: None,
            },
        )];
        let work_spec_digest = work_spec
            .map(yunta_domain::cluster::WorkerWorkSpec::digest)
            .transpose()
            .map_err(|e| store_err(StoreError::Serde(e)))?;
        events.extend(self.worker_interruption_decision(
            node,
            lease_epoch,
            checkpoint_digest,
            work_spec_digest,
        ));
        Ok(events)
    }

    fn worker_interruption_decision(
        &self,
        node: NodePath,
        lease_epoch: u64,
        checkpoint_digest: Option<Digest>,
        work_spec_digest: Option<Digest>,
    ) -> [(Actor, EventBody); 2] {
        let dec_id = self.next_decision_id();
        [
            (
                Actor::engine(),
                EventBody::DecisionOpened {
                    decision: dec_id.clone(),
                    decision_kind: DecisionKind::Failure,
                    node,
                    menu: vec![
                        DecisionOption {
                            id: OptionId::parse("retry").unwrap_or_else(|_| OptionId::example()),
                            label: "Run step again (confirm idempotent)".to_string(),
                            offered: true,
                            withheld_reason: None,
                            to: None,
                        },
                        DecisionOption {
                            id: OptionId::parse("treat_done")
                                .unwrap_or_else(|_| OptionId::example()),
                            label: "Treat step as already completed".to_string(),
                            offered: true,
                            withheld_reason: None,
                            to: None,
                        },
                        DecisionOption {
                            id: OptionId::parse("stop").unwrap_or_else(|_| OptionId::example()),
                            label: "Stop run".to_string(),
                            offered: true,
                            withheld_reason: None,
                            to: None,
                        },
                    ],
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                },
            ),
            (
                Actor::engine(),
                EventBody::WorkerInterruptionRecorded {
                    decision: dec_id,
                    lease_epoch: yunta_domain::id::LeaseEpoch(lease_epoch),
                    checkpoint_digest,
                    work_spec_digest,
                },
            ),
        ]
    }

    /// Scans active worker leases for workers whose heartbeat expired beyond
    /// `heartbeat_timeout_ms`, records `worker_lost`, releases their stale leases,
    /// and re-enqueues repeatable runs for surviving workers (refusing silent retry
    /// of non-repeatable network/secret steps by emitting an `interrupted` decision).
    pub fn worker_reap_stale_leases(
        &self,
        now_ms: i64,
        heartbeat_timeout_ms: i64,
    ) -> Result<Vec<(RunId, String, u64)>, ProtocolError> {
        let leases = self.store.list_active_worker_leases().map_err(store_err)?;
        if leases.is_empty() {
            return Ok(Vec::new());
        }
        let mut reaped = Vec::new();
        for lease in leases {
            let last_hb = lease.last_heartbeat_ms.max(lease.leased_at_ms);
            if now_ms.saturating_sub(last_hb) <= heartbeat_timeout_ms {
                continue;
            }
            let Ok(run_id) = RunId::parse(&lease.run_id) else {
                continue;
            };
            let stale_cutoff_ms = now_ms.saturating_sub(heartbeat_timeout_ms);
            let wid = yunta_domain::id::WorkerId::parse(&lease.worker_id)
                .unwrap_or_else(|_| yunta_domain::id::WorkerId::example());
            for _attempt in 0..MAX_WORKER_TRANSITION_RETRIES {
                let events = match self.events_for_run(&run_id) {
                    Ok(evs) => evs,
                    Err(err) => {
                        tracing::warn!(
                            run_id = %run_id.as_str(),
                            error = %err,
                            "transient error reading event history while reaping stale worker lease; retrying next tick"
                        );
                        break;
                    }
                };
                let observed_last_seq = events.last().map_or(0, |ev| ev.seq.get());
                let step = yunta_domain::cluster::worker_step_history(&events);
                let cp_digest = step.checkpoint.cloned();
                let (work_spec, non_repeatable_effect) = match self
                    .classify_worker_interruption(&lease, step.unsettled_checkpoint())
                {
                    Ok(result) => result,
                    Err(err) => {
                        tracing::warn!(run_id = %run_id, error = %err, "cannot classify worker interruption; retrying next tick");
                        break;
                    }
                };
                let cause = if non_repeatable_effect {
                    "heartbeat_timeout:non_repeatable".to_string()
                } else {
                    "heartbeat_timeout".to_string()
                };
                let mut reap_events = vec![(
                    Actor::engine(),
                    EventBody::WorkerLost {
                        worker_id: wid.clone(),
                        lease_epoch: yunta_domain::id::LeaseEpoch(lease.lease_epoch),
                        cause,
                    },
                )];
                let requeue_row = if non_repeatable_effect {
                    reap_events.extend(self.build_interrupted_non_repeatable_events(
                        work_spec.as_ref(),
                        lease.lease_epoch,
                        cp_digest,
                    )?);
                    None
                } else {
                    match self.worker_recovery_row(&lease, now_ms) {
                        Ok(row) => Some(row),
                        Err(err) => {
                            tracing::warn!(run_id = %run_id, error = %err, "cannot prepare worker recovery; retrying next tick");
                            break;
                        }
                    }
                };
                match self.store.reap_stale_worker_lease_atomic(
                    &run_id,
                    lease.lease_epoch,
                    stale_cutoff_ms,
                    Some(observed_last_seq),
                    Timestamp::from_millis(now_ms),
                    reap_events,
                    requeue_row,
                ) {
                    Ok(yunta_store::traits::AtomicLeaseTransition::Applied) => {
                        self.emit_run_event(&run_id);
                        reaped.push((run_id.clone(), lease.worker_id.clone(), lease.lease_epoch));
                        break;
                    }
                    Ok(yunta_store::traits::AtomicLeaseTransition::NotMatched) => break,
                    Ok(yunta_store::traits::AtomicLeaseTransition::SequenceChanged) => continue,
                    Err(err) => {
                        tracing::warn!(
                            run_id = %run_id.as_str(),
                            error = %err,
                            "transient store error reaping stale worker lease; lease remains intact for retry"
                        );
                        break;
                    }
                }
            }
        }
        Ok(reaped)
    }

    /// Records a hard worker loss (`worker_lost`) fenced by `(lost_worker_id, lost_epoch)` and
    /// re-leases repeatable runs to `replacement_worker_id` with an incremented `lease_epoch`,
    /// returning the new lease and latest checkpoint digest. Non-repeatable losses open the
    /// standard 3-option human interruption decision and refuse automatic redispatch.
    pub fn worker_mark_lost_and_redispatch(
        &self,
        run_id: &RunId,
        lost_worker_id: &str,
        lost_epoch: u64,
        cause: &str,
        replacement_worker_id: &str,
    ) -> Result<(yunta_domain::cluster::WorkerLeaseRecord, Option<Digest>), ProtocolError> {
        let wid = yunta_domain::id::WorkerId::parse(lost_worker_id)
            .map_err(|e| ProtocolError::invalid("worker_id", e.to_string()))?;
        yunta_domain::id::WorkerId::parse(replacement_worker_id)
            .map_err(|e| ProtocolError::invalid("replacement_worker_id", e.to_string()))?;
        for _attempt in 0..MAX_WORKER_TRANSITION_RETRIES {
            let lease_meta = self.active_worker_meta(run_id, lost_worker_id, lost_epoch)?;
            let events = self.events_for_run(run_id)?;
            let observed_last_seq = events.last().map_or(0, |ev| ev.seq.get());
            let step = yunta_domain::cluster::worker_step_history(&events);
            let cp_digest = step.checkpoint.cloned();
            let (work_spec, non_repeatable_effect) =
                self.classify_worker_interruption(&lease_meta, step.unsettled_checkpoint())?;
            let always_events = vec![(
                Actor::engine(),
                EventBody::WorkerLost {
                    worker_id: wid.clone(),
                    lease_epoch: yunta_domain::id::LeaseEpoch(lost_epoch),
                    cause: cause.to_string(),
                },
            )];
            let active_only_events = if non_repeatable_effect {
                self.build_interrupted_non_repeatable_events(
                    work_spec.as_ref(),
                    lost_epoch,
                    cp_digest.clone(),
                )?
            } else {
                Vec::new()
            };
            match self
                .store
                .release_worker_lease_atomic(
                    run_id,
                    lost_worker_id,
                    lost_epoch,
                    Some(observed_last_seq),
                    (self.clock)(),
                    always_events,
                    active_only_events,
                    (!non_repeatable_effect)
                        .then(|| self.worker_recovery_row(&lease_meta, (self.clock)().as_millis()))
                        .transpose()?,
                )
                .map_err(store_err)?
            {
                yunta_store::traits::AtomicLeaseTransition::Applied => {
                    self.emit_run_event(run_id);
                    if non_repeatable_effect {
                        return Err(ProtocolError::refused(
                            "run_awaiting_human_authorization",
                            format!(
                                "run `{run_id}` had a non-repeatable step interrupted on worker `{lost_worker_id}` epoch {lost_epoch}; human decision required before redispatch"
                            ),
                        ));
                    }
                    let claimed =
                        self.worker_claim(&yunta_protocol::methods::WorkerClaimParams {
                            run_id: Some(run_id.clone()),
                            worker_id: replacement_worker_id.to_string(),
                            pool: None,
                        })?;
                    return Ok((claimed.lease, claimed.checkpoint_digest));
                }
                yunta_store::traits::AtomicLeaseTransition::NotMatched => {
                    return Err(ProtocolError::new(
                        ErrorCode::Conflict,
                        Some("stale_lease"),
                        format!(
                            "worker `{lost_worker_id}` lease_epoch {lost_epoch} is not the active lease for run `{run_id}`"
                        ),
                    ));
                }
                yunta_store::traits::AtomicLeaseTransition::SequenceChanged => continue,
            }
        }
        Err(ProtocolError::new(
            ErrorCode::Conflict,
            Some("concurrent_run_event"),
            format!(
                "run `{run_id}` event log changed concurrently while recording worker loss; retry"
            ),
        ))
    }

    /// Validates a filtered [`yunta_domain::cluster::CheckpointArtifact`] (`<= 32 MiB`, excluding
    /// `workspace.warm`), persists it in `BlobStore`, and appends `checkpoint_saved` to the run log.
    pub fn save_checkpoint(
        &self,
        run_id: &RunId,
        artifact: &yunta_domain::cluster::CheckpointArtifact,
        warm_paths: &[String],
    ) -> Result<Digest, ProtocolError> {
        let ckpt_limit = effective_checkpoint_limit(&self.load_config());
        yunta_domain::cluster::validate_checkpoint_artifact(artifact, warm_paths, ckpt_limit)
            .map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Refused,
                    Some("checkpoint_invalid"),
                    e.to_string(),
                )
            })?;
        let raw = serde_json::to_vec(artifact)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string()))?;
        let digest = self.blobs.put(&raw, ckpt_limit).map_err(store_err)?;
        let mut refs = vec![artifact.bundle_digest.clone()];
        if let Some(ref patch) = artifact.patch_digest {
            refs.push(patch.clone());
        }
        if let Some(ref untracked) = artifact.untracked_digest {
            refs.push(untracked.clone());
        }
        self.append_next(
            run_id,
            Actor::engine(),
            EventBody::CheckpointSaved {
                digest: digest.clone(),
                refs,
            },
        )?;
        Ok(digest)
    }

    /// Returns the most recent `checkpoint_saved` digest recorded on `run_id`, if any.
    pub fn latest_checkpoint_digest(
        &self,
        run_id: &RunId,
    ) -> Result<Option<Digest>, ProtocolError> {
        let events = self.events_for_run(run_id)?;
        Ok(events.into_iter().rev().find_map(|ev| match ev.body {
            EventBody::CheckpointSaved { digest, .. } => Some(digest),
            _ => None,
        }))
    }

    /// Validates a multi-repository [`yunta_domain::initiative::InitiativeSpec`], including
    /// DAG acyclicity, `${stages.<id>.*}` output visibility, and registered `(project_id, workflow)`
    /// availability whenever projects are registered in the control store.
    pub fn initiative_check(
        &self,
        spec: &yunta_domain::initiative::InitiativeSpec,
    ) -> yunta_protocol::methods::InitiativeCheckResult {
        self.initiative_check_scoped(spec, true)
    }

    /// Variant of [`Self::initiative_check`] that excludes host `WorkflowPlace::Person`
    /// workflows and `~/.yunta/packs` when `allow_person` is `false` (remote servers).
    pub fn initiative_check_scoped(
        &self,
        spec: &yunta_domain::initiative::InitiativeSpec,
        allow_person: bool,
    ) -> yunta_protocol::methods::InitiativeCheckResult {
        let mut errors = match yunta_domain::initiative::check_initiative_spec(spec) {
            Ok(()) => Vec::new(),
            Err(errs) => errs,
        };
        if let Ok(projects) = self.store.list_projects() {
            if !projects.is_empty() {
                let by_id: BTreeMap<String, String> = projects.into_iter().collect();
                for stage in &spec.stages {
                    if stage.operation.is_some() {
                        if stage.project_id != "default" && !by_id.contains_key(&stage.project_id) {
                            errors.push(format!(
                                "stage `{}` targets unregistered project `{}`",
                                stage.id, stage.project_id
                            ));
                        }
                        continue;
                    }
                    if stage.project_id == "default" {
                        if let Err(err) =
                            self.workflows
                                .get_with_path_scoped(&stage.workflow, None, allow_person)
                        {
                            errors.push(format!(
                                "stage `{}` workflow `{}` in `default` project invalid: {}",
                                stage.id, stage.workflow, err.fix
                            ));
                        }
                        continue;
                    }
                    match by_id.get(&stage.project_id) {
                        None => errors.push(format!(
                            "stage `{}` targets unregistered project `{}`",
                            stage.id, stage.project_id
                        )),
                        Some(root) => {
                            let ws =
                                WorkflowStore::new(PathBuf::from(root), self.person_root.clone());
                            if let Err(err) =
                                ws.get_with_path_scoped(&stage.workflow, None, allow_person)
                            {
                                errors.push(format!(
                                    "stage `{}` workflow `{}` not found or invalid in project `{}`: {}",
                                    stage.id, stage.workflow, stage.project_id, err.fix
                                ));
                            }
                        }
                    }
                }
            }
        }
        yunta_protocol::methods::InitiativeCheckResult {
            ok: errors.is_empty(),
            errors,
        }
    }

    /// Registers a validated multi-repository initiative in `initiatives`.
    pub fn initiative_define(
        &self,
        spec: &yunta_domain::initiative::InitiativeSpec,
    ) -> Result<yunta_domain::initiative::InitiativeView, ProtocolError> {
        self.initiative_define_scoped(spec, true)
    }

    /// Variant of [`Self::initiative_define`] that excludes host `WorkflowPlace::Person`
    /// workflows and `~/.yunta/packs` when `allow_person` is `false` (remote servers).
    pub fn initiative_define_scoped(
        &self,
        spec: &yunta_domain::initiative::InitiativeSpec,
        allow_person: bool,
    ) -> Result<yunta_domain::initiative::InitiativeView, ProtocolError> {
        let check = self.initiative_check_scoped(spec, allow_person);
        if !check.ok {
            return Err(ProtocolError::invalid(
                "initiative_invalid",
                check.errors.join("; "),
            ));
        }
        let now_ms = (self.clock)().as_millis();
        let view = yunta_domain::initiative::initial_initiative_view(spec, now_ms);
        let store = &*self.store;
        store.upsert_initiative(spec, &view).map_err(store_err)?;
        store
            .append_initiative_event(&spec.id, now_ms, "initiative defined")
            .map_err(store_err)?;
        Ok(view)
    }

    /// Associates a real spawned child `run_id` with a stage inside an initiative.
    pub fn initiative_set_stage_run(
        &self,
        id: &str,
        stage_id: &str,
        run_id: &str,
    ) -> Result<yunta_domain::initiative::InitiativeView, ProtocolError> {
        let now_ms = (self.clock)().as_millis();
        let store = &*self.store;
        let (spec, mut view) = store
            .get_initiative(id)
            .map_err(store_err)?
            .ok_or_else(|| ProtocolError::not_found("initiative", id))?;
        let Some(rt) = view.stages.iter_mut().find(|s| s.id == stage_id) else {
            return Err(ProtocolError::not_found("initiative_stage", stage_id));
        };
        if rt.run_id.as_deref() == Some(run_id) {
            return Ok(view);
        }
        if rt.status != yunta_domain::initiative::InitiativeStageStatus::Running {
            return Err(ProtocolError::conflict(
                "initiative_stage_state",
                serde_json::json!({ "stage_id": stage_id, "status": rt.status }),
                format!("stage `{stage_id}` is no longer running"),
            ));
        }
        if let Some(existing) = rt.run_id.as_deref() {
            return Err(ProtocolError::conflict(
                "initiative_stage_run",
                serde_json::json!({ "stage_id": stage_id, "existing_run_id": existing }),
                format!("stage `{stage_id}` is already linked to run `{existing}`"),
            ));
        }
        rt.run_id = Some(run_id.to_string());
        view.updated_at_ms = now_ms;
        store.upsert_initiative(&spec, &view).map_err(store_err)?;
        store
            .append_initiative_event(
                id,
                now_ms,
                &format!("stage `{stage_id}` spawned child run `{run_id}`"),
            )
            .map_err(store_err)?;
        Ok(view)
    }

    /// Associates a safe published-operation work item with an initiative stage without
    /// storing any owner repository, workflow, or private run identifier.
    pub fn initiative_set_stage_operation(
        &self,
        id: &str,
        stage_id: &str,
        work_item_id: &str,
        operation_status: yunta_domain::workspaces::WorkStatus,
    ) -> Result<yunta_domain::initiative::InitiativeView, ProtocolError> {
        let now_ms = (self.clock)().as_millis();
        let store = &*self.store;
        let (spec, mut view) = store
            .get_initiative(id)
            .map_err(store_err)?
            .ok_or_else(|| ProtocolError::not_found("initiative", id))?;
        let Some(rt) = view.stages.iter_mut().find(|s| s.id == stage_id) else {
            return Err(ProtocolError::not_found("initiative_stage", stage_id));
        };
        if rt.work_item_id.as_deref() == Some(work_item_id)
            && rt.operation_status == Some(operation_status)
            && rt.run_id.is_none()
        {
            return Ok(view);
        }
        if rt.status != yunta_domain::initiative::InitiativeStageStatus::Running {
            return Err(ProtocolError::conflict(
                "initiative_stage_state",
                serde_json::json!({ "stage_id": stage_id, "status": rt.status }),
                format!("stage `{stage_id}` is no longer running"),
            ));
        }
        if let Some(existing) = rt.work_item_id.as_deref() {
            if existing != work_item_id {
                return Err(ProtocolError::conflict(
                    "initiative_stage_operation",
                    serde_json::json!({ "stage_id": stage_id, "existing_work_item_id": existing }),
                    format!("stage `{stage_id}` is already linked to work item `{existing}`"),
                ));
            }
        }
        rt.run_id = None;
        rt.work_item_id = Some(work_item_id.to_string());
        rt.operation_status = Some(operation_status);
        view.updated_at_ms = now_ms;
        store.upsert_initiative(&spec, &view).map_err(store_err)?;
        store
            .append_initiative_event(
                id,
                now_ms,
                &format!("stage `{stage_id}` linked operation work item `{work_item_id}`"),
            )
            .map_err(store_err)?;
        Ok(view)
    }

    /// Updates the safe operation lifecycle status of a running operation stage when changed.
    pub fn initiative_update_stage_operation_status(
        &self,
        id: &str,
        stage_id: &str,
        operation_status: yunta_domain::workspaces::WorkStatus,
    ) -> Result<yunta_domain::initiative::InitiativeView, ProtocolError> {
        let now_ms = (self.clock)().as_millis();
        let store = &*self.store;
        let (spec, mut view) = store
            .get_initiative(id)
            .map_err(store_err)?
            .ok_or_else(|| ProtocolError::not_found("initiative", id))?;
        let mut changed = false;
        if let Some(rt) = view.stages.iter_mut().find(|s| s.id == stage_id) {
            if rt.status == yunta_domain::initiative::InitiativeStageStatus::Running
                && rt.operation_status != Some(operation_status)
            {
                rt.operation_status = Some(operation_status);
                changed = true;
            }
        }
        if !changed {
            return Ok(view);
        }
        view.updated_at_ms = now_ms;
        store.upsert_initiative(&spec, &view).map_err(store_err)?;
        Ok(view)
    }

    /// Starts an initiative, transitioning ready root stages to `Running`.
    pub fn initiative_start(
        &self,
        id: &str,
    ) -> Result<yunta_domain::initiative::InitiativeView, ProtocolError> {
        let now_ms = (self.clock)().as_millis();
        let store = &*self.store;
        let (spec, mut view) = store
            .get_initiative(id)
            .map_err(store_err)?
            .ok_or_else(|| ProtocolError::not_found("initiative", id))?;
        view.state = yunta_domain::initiative::InitiativeState::Running;
        let ready = yunta_domain::initiative::ready_stage_ids(&spec, &view);
        for stage_id in ready {
            if let Some(rt) = view.stages.iter_mut().find(|s| s.id == stage_id) {
                rt.status = yunta_domain::initiative::InitiativeStageStatus::Running;
            }
        }
        view.updated_at_ms = now_ms;
        store.upsert_initiative(&spec, &view).map_err(store_err)?;
        store
            .append_initiative_event(id, now_ms, "initiative started")
            .map_err(store_err)?;
        Ok(view)
    }

    /// Returns the engine clock timestamp in epoch milliseconds for initiative and work records.
    pub fn initiative_now_ms(&self) -> i64 {
        (self.clock)().as_millis()
    }

    /// Loads one initiative view.
    pub fn initiative_get(
        &self,
        id: &str,
    ) -> Result<yunta_domain::initiative::InitiativeView, ProtocolError> {
        let store = &*self.store;
        let (_, view) = store
            .get_initiative(id)
            .map_err(store_err)?
            .ok_or_else(|| ProtocolError::not_found("initiative", id))?;
        Ok(view)
    }

    /// Lists all defined initiatives.
    pub fn initiative_list(
        &self,
    ) -> Result<yunta_protocol::methods::InitiativeListResult, ProtocolError> {
        let store = &*self.store;
        let initiatives = store.list_initiatives().map_err(store_err)?;
        Ok(yunta_protocol::methods::InitiativeListResult { initiatives })
    }

    /// Pauses an initiative.
    pub fn initiative_pause(
        &self,
        id: &str,
    ) -> Result<yunta_domain::initiative::InitiativeView, ProtocolError> {
        let now_ms = (self.clock)().as_millis();
        let store = &*self.store;
        let (spec, mut view) = store
            .get_initiative(id)
            .map_err(store_err)?
            .ok_or_else(|| ProtocolError::not_found("initiative", id))?;
        view.state = yunta_domain::initiative::InitiativeState::Paused;
        view.updated_at_ms = now_ms;
        store.upsert_initiative(&spec, &view).map_err(store_err)?;
        store
            .append_initiative_event(id, now_ms, "initiative paused")
            .map_err(store_err)?;
        Ok(view)
    }

    /// Resumes a paused initiative or retries failed stages without duplicating completed stages.
    pub fn initiative_resume(
        &self,
        id: &str,
    ) -> Result<yunta_domain::initiative::InitiativeView, ProtocolError> {
        let now_ms = (self.clock)().as_millis();
        let store = &*self.store;
        let (spec, mut view) = store
            .get_initiative(id)
            .map_err(store_err)?
            .ok_or_else(|| ProtocolError::not_found("initiative", id))?;
        match view.state {
            yunta_domain::initiative::InitiativeState::Completed
            | yunta_domain::initiative::InitiativeState::Aborted => {
                return Err(ProtocolError::invalid(
                    "initiative_not_resumable",
                    "completed or aborted initiatives cannot be resumed",
                ));
            }
            yunta_domain::initiative::InitiativeState::Failed => {
                for rt in &mut view.stages {
                    if rt.status == yunta_domain::initiative::InitiativeStageStatus::Failed {
                        rt.status = yunta_domain::initiative::InitiativeStageStatus::Pending;
                        rt.attempt = rt.attempt.saturating_add(1);
                        rt.run_id = None;
                        rt.work_item_id = None;
                        rt.operation_status = None;
                        rt.failure_reason = None;
                        rt.outputs.clear();
                    }
                }
                view.state = yunta_domain::initiative::InitiativeState::Running;
                let ready = yunta_domain::initiative::ready_stage_ids(&spec, &view);
                for stage_id in ready {
                    if let Some(rt) = view.stages.iter_mut().find(|s| s.id == stage_id) {
                        rt.status = yunta_domain::initiative::InitiativeStageStatus::Running;
                    }
                }
            }
            yunta_domain::initiative::InitiativeState::Paused
            | yunta_domain::initiative::InitiativeState::Defined => {
                view.state = yunta_domain::initiative::InitiativeState::Running;
                let ready = yunta_domain::initiative::ready_stage_ids(&spec, &view);
                for stage_id in ready {
                    if let Some(rt) = view.stages.iter_mut().find(|s| s.id == stage_id) {
                        rt.status = yunta_domain::initiative::InitiativeStageStatus::Running;
                    }
                }
            }
            yunta_domain::initiative::InitiativeState::Running => return Ok(view),
        }
        view.updated_at_ms = now_ms;
        store.upsert_initiative(&spec, &view).map_err(store_err)?;
        store
            .append_initiative_event(id, now_ms, "initiative resumed")
            .map_err(store_err)?;
        Ok(view)
    }

    /// Aborts an initiative and marks already-merged stages as `merged_needs_compensation`.
    pub fn initiative_abort(
        &self,
        id: &str,
    ) -> Result<yunta_protocol::methods::InitiativeAbortResult, ProtocolError> {
        let now_ms = (self.clock)().as_millis();
        let store = &*self.store;
        let (spec, mut view) = store
            .get_initiative(id)
            .map_err(store_err)?
            .ok_or_else(|| ProtocolError::not_found("initiative", id))?;
        let compensation_reverts =
            yunta_domain::initiative::abort_with_compensation(&mut view, now_ms);
        store.upsert_initiative(&spec, &view).map_err(store_err)?;
        store
            .append_initiative_event(
                id,
                now_ms,
                &format!(
                    "initiative aborted ({} stages require revert compensation)",
                    compensation_reverts.len()
                ),
            )
            .map_err(store_err)?;
        Ok(yunta_protocol::methods::InitiativeAbortResult {
            initiative: view,
            compensation_reverts,
        })
    }

    /// Records completion of one initiative stage, propagates skips/readiness to downstream stages,
    /// and resolves `${stages.<id>.* }` inputs for newly ready stages.
    pub fn initiative_complete_stage(
        &self,
        id: &str,
        stage_id: &str,
        status: yunta_domain::initiative::InitiativeStageStatus,
        pr_url: Option<String>,
        head_sha: Option<String>,
        merge_sha: Option<String>,
    ) -> Result<(yunta_domain::initiative::InitiativeView, StageInputMap), ProtocolError> {
        self.initiative_complete_stage_detailed(
            id,
            stage_id,
            StageCompletion {
                status,
                expected_attempt: None,
                pr_url,
                head_sha,
                merge_sha,
                outputs: BTreeMap::new(),
                operation_status: None,
                failure_reason: None,
            },
        )
    }

    /// Records stage completion including safe declared outputs, operation status, and failure
    /// detail, propagating skips and unlocking ready downstream stages.
    pub fn initiative_complete_stage_detailed(
        &self,
        id: &str,
        stage_id: &str,
        completion: StageCompletion,
    ) -> Result<(yunta_domain::initiative::InitiativeView, StageInputMap), ProtocolError> {
        let now_ms = (self.clock)().as_millis();
        let store = &*self.store;
        let (spec, mut view) = store
            .get_initiative(id)
            .map_err(store_err)?
            .ok_or_else(|| ProtocolError::not_found("initiative", id))?;
        let StageCompletion {
            status,
            expected_attempt,
            pr_url,
            head_sha,
            merge_sha,
            outputs,
            operation_status,
            failure_reason,
        } = completion;
        let Some(rt) = view.stages.iter_mut().find(|s| s.id == stage_id) else {
            return Err(ProtocolError::not_found("initiative_stage", stage_id));
        };
        if let Some(expected) = expected_attempt {
            if rt.attempt != expected {
                return Err(ProtocolError::conflict(
                    "initiative_stage_attempt",
                    serde_json::json!({
                        "stage_id": stage_id,
                        "expected_attempt": expected,
                        "current_attempt": rt.attempt,
                    }),
                    format!(
                        "stage `{stage_id}` is on attempt {}, not attempt {expected}",
                        rt.attempt
                    ),
                ));
            }
        }
        if rt.status != yunta_domain::initiative::InitiativeStageStatus::Running {
            if rt.status == status {
                return Ok((view, BTreeMap::new()));
            }
            return Err(ProtocolError::conflict(
                "initiative_stage_state",
                serde_json::json!({ "stage_id": stage_id, "status": rt.status }),
                format!("stage `{stage_id}` is no longer running"),
            ));
        }
        rt.status = status;
        rt.pr_url = pr_url;
        rt.head_sha = head_sha;
        rt.merge_sha = merge_sha;
        rt.outputs = outputs;
        if let Some(op_status) = operation_status {
            rt.operation_status = Some(op_status);
        }
        rt.failure_reason = failure_reason;
        let mut rendered_inputs = BTreeMap::new();
        if status == yunta_domain::initiative::InitiativeStageStatus::Failed {
            let any_running = view
                .stages
                .iter()
                .any(|s| s.status == yunta_domain::initiative::InitiativeStageStatus::Running);
            if !any_running {
                view.state = yunta_domain::initiative::InitiativeState::Failed;
            }
        } else {
            yunta_domain::initiative::propagate_no_changes_and_skips(&spec, &mut view);
            let ready = yunta_domain::initiative::ready_stage_ids(&spec, &view);
            for next_id in &ready {
                if let Some(stage_spec) = spec.stages.iter().find(|s| s.id == *next_id) {
                    let inputs = yunta_domain::initiative::render_stage_inputs(stage_spec, &view)
                        .map_err(|e| ProtocolError::invalid("initiative_inputs", e))?;
                    rendered_inputs.insert(next_id.clone(), inputs);
                }
                if let Some(rt) = view.stages.iter_mut().find(|s| s.id == *next_id) {
                    rt.status = yunta_domain::initiative::InitiativeStageStatus::Running;
                }
            }
            let all_terminal = view.stages.iter().all(|s| {
                matches!(
                    s.status,
                    yunta_domain::initiative::InitiativeStageStatus::Succeeded
                        | yunta_domain::initiative::InitiativeStageStatus::NoChanges
                        | yunta_domain::initiative::InitiativeStageStatus::Skipped
                )
            });
            if all_terminal {
                view.state = yunta_domain::initiative::InitiativeState::Completed;
            }
        }
        view.updated_at_ms = now_ms;
        store.upsert_initiative(&spec, &view).map_err(store_err)?;
        store
            .append_initiative_event(id, now_ms, &format!("stage `{stage_id}` finished"))
            .map_err(store_err)?;
        Ok((view, rendered_inputs))
    }

    /// Validates a published operation's static contract definition against the owner workflow
    /// without requiring supplied invocation values. Intended for owner/admin boundaries
    /// (`workspace.save` and owner-side rechecks); errors may name required workflow inputs.
    pub fn validate_operation_contract_definition(
        &self,
        definition: OperationContractDefinition<'_>,
    ) -> Result<(), String> {
        self.check_operation_contract_definition(definition, true)
            .map(|_| ())
    }

    /// Validates a concrete published-operation invocation against the owner workflow,
    /// type-checking every supplied scalar value (including strings that resemble stage
    /// placeholders) without leaking private workflow structure or undeclared input names.
    /// Not for unrendered initiative plans; use [`Self::validate_operation_contract_plan`] there.
    pub fn validate_operation_contract(
        &self,
        check: OperationContractCheck<'_>,
    ) -> Result<BTreeMap<String, String>, String> {
        self.check_operation_contract(check, OperationContractInputMode::Concrete)
    }

    /// Validates a static initiative stage plan against a published operation contract,
    /// deferring scalar type checks only for well-formed `${stages.<id>.<field>}` references
    /// while still validating non-template literals and redacting private workflow details.
    /// Not for concrete invocations or rendered handoffs; use [`Self::validate_operation_contract`] there.
    pub fn validate_operation_contract_plan(
        &self,
        check: OperationContractCheck<'_>,
    ) -> Result<BTreeMap<String, String>, String> {
        self.check_operation_contract(check, OperationContractInputMode::StaticPlan)
    }

    fn check_operation_contract(
        &self,
        check: OperationContractCheck<'_>,
        mode: OperationContractInputMode,
    ) -> Result<BTreeMap<String, String>, String> {
        let OperationContractCheck {
            operation_name,
            workflow,
            allowed_inputs,
            declared_outputs,
            supplied,
            allow_person,
        } = check;
        let checked = self.check_operation_contract_definition(
            OperationContractDefinition {
                operation_name,
                workflow,
                allowed_inputs,
                declared_outputs,
                allow_person,
            },
            false,
        )?;
        for key in supplied.keys() {
            if key != "request" && !allowed_inputs.iter().any(|allowed| allowed == key) {
                return Err(format!(
                    "input `{key}` is not allowed by published operation `{operation_name}`"
                ));
            }
        }
        let mut sanitized = BTreeMap::new();
        for in_key in allowed_inputs {
            let decl = yunta_domain::id::InputName::parse(in_key)
                .ok()
                .and_then(|in_id| checked.workflow.inputs.get(&in_id));
            let required = decl.is_some_and(|d| Self::workflow_input_requires_caller(in_key, d));
            let Some(raw) = supplied.get(in_key) else {
                if required {
                    return Err(format!(
                        "missing required input `{in_key}` for published operation `{operation_name}`"
                    ));
                }
                continue;
            };
            if raw.trim().is_empty() && (required || in_key == "request") {
                return Err(format!(
                    "input `{in_key}` for published operation `{operation_name}` must not be empty"
                ));
            }
            let defer_type_check = matches!(mode, OperationContractInputMode::StaticPlan)
                && yunta_domain::initiative::has_valid_stage_reference_template(raw);
            if !defer_type_check {
                if let Some(decl) = decl {
                    Self::check_scalar_input_value(operation_name, in_key, decl, raw)?;
                }
            }
            sanitized.insert(in_key.clone(), raw.clone());
        }
        Ok(sanitized)
    }

    fn check_operation_contract_definition(
        &self,
        definition: OperationContractDefinition<'_>,
        include_private_details: bool,
    ) -> Result<CheckedWorkflow, String> {
        let OperationContractDefinition {
            operation_name,
            workflow,
            allowed_inputs,
            declared_outputs,
            allow_person,
        } = definition;
        let (_, wf, wf_path) = self
            .workflows
            .get_with_path_scoped(workflow, None, allow_person)
            .map_err(|_| {
                format!("published operation `{operation_name}` is currently unavailable")
            })?;
        let cfg = self.load_config_scoped(allow_person);
        let check_ctx = self.workflows.build_check_context_for_workflow(
            &wf,
            Some(workflow),
            Some(&wf_path),
            CheckProfile::Standard,
            allow_person,
            cfg.run.limits.call_depth,
        );
        let checked = yunta_domain::check::check_workflow(wf, &cfg, &check_ctx).map_err(|_| {
            if include_private_details {
                format!("published operation `{operation_name}` references an invalid workflow")
            } else {
                format!("published operation `{operation_name}` is currently unavailable")
            }
        })?;
        for out_key in declared_outputs {
            let out_id = OutputName::parse(out_key).map_err(|_| {
                format!(
                    "published operation `{operation_name}` declares invalid output `{out_key}`"
                )
            })?;
            if !checked.workflow.outputs.contains_key(&out_id) {
                return Err(format!(
                    "published operation `{operation_name}` output `{out_key}` is unavailable"
                ));
            }
            if !checked.is_scalar_output(&out_id) {
                return Err(format!(
                    "published operation `{operation_name}` output `{out_key}` is not a safe scalar output"
                ));
            }
        }
        for in_key in allowed_inputs {
            let in_id = yunta_domain::id::InputName::parse(in_key).map_err(|_| {
                format!("published operation `{operation_name}` declares invalid input `{in_key}`")
            })?;
            let Some(decl) = checked.workflow.inputs.get(&in_id) else {
                if in_key == "request" {
                    continue;
                }
                return Err(format!(
                    "published operation `{operation_name}` input `{in_key}` is unavailable"
                ));
            };
            if matches!(decl.kind, yunta_domain::workflow::InputType::Document(_)) {
                return Err(format!(
                    "published operation `{operation_name}` input `{in_key}` is not a scalar input"
                ));
            }
            if matches!(decl.kind, yunta_domain::workflow::InputType::Enum)
                && decl.values.is_empty()
            {
                return Err(format!(
                    "published operation `{operation_name}` input `{in_key}` is unavailable"
                ));
            }
        }
        for (wf_in_id, decl) in &checked.workflow.inputs {
            let wf_key = wf_in_id.as_str();
            if decl.default.is_some() && !Self::workflow_input_default_is_valid(decl) {
                return Err(if include_private_details {
                    format!(
                        "published operation `{operation_name}` workflow input `{wf_key}` has an invalid default value"
                    )
                } else {
                    format!("published operation `{operation_name}` is currently unavailable")
                });
            }
            let exposed = allowed_inputs.iter().any(|allowed| allowed == wf_key);
            if Self::workflow_input_requires_caller(wf_key, decl) && !exposed {
                return Err(if include_private_details {
                    if matches!(decl.kind, yunta_domain::workflow::InputType::Document(_)) {
                        format!(
                            "published operation `{operation_name}` workflow requires non-scalar input `{wf_key}`"
                        )
                    } else {
                        format!(
                            "published operation `{operation_name}` must declare required workflow input `{wf_key}`"
                        )
                    }
                } else {
                    format!("published operation `{operation_name}` is currently unavailable")
                });
            }
        }
        Ok(checked)
    }

    fn workflow_input_auto_mapped_from_request(
        key: &str,
        decl: &yunta_domain::workflow::WorkflowInput,
    ) -> bool {
        matches!(decl.kind, yunta_domain::workflow::InputType::Text)
            && (key == "request" || decl.request == Some(true))
    }

    fn workflow_input_default_is_valid(decl: &yunta_domain::workflow::WorkflowInput) -> bool {
        let Some(def) = &decl.default else {
            return false;
        };
        if decl.required
            && def.trim().is_empty()
            && matches!(decl.kind, yunta_domain::workflow::InputType::Text)
        {
            return false;
        }
        yunta_domain::scheduler::input_value(decl, def).is_ok()
    }

    fn workflow_input_requires_caller(
        key: &str,
        decl: &yunta_domain::workflow::WorkflowInput,
    ) -> bool {
        if Self::workflow_input_auto_mapped_from_request(key, decl) {
            return false;
        }
        if (key == "request" || decl.request == Some(true))
            && !matches!(decl.kind, yunta_domain::workflow::InputType::Text)
        {
            return true;
        }
        decl.required && !Self::workflow_input_default_is_valid(decl)
    }

    fn check_scalar_input_value(
        operation_name: &str,
        key: &str,
        decl: &yunta_domain::workflow::WorkflowInput,
        raw: &str,
    ) -> Result<(), String> {
        let valid = !matches!(decl.kind, yunta_domain::workflow::InputType::Document(_))
            && yunta_domain::scheduler::input_value(decl, raw).is_ok();
        if !valid {
            return Err(format!(
                "input `{key}` does not satisfy published operation `{operation_name}` contract"
            ));
        }
        Ok(())
    }

    /// Evaluates ONLY the declared safe scalar workflow outputs for a finished run so published
    /// operations never leak private artifacts, file paths, or undeclared workflow outputs.
    pub fn evaluate_declared_outputs(
        &self,
        run_id: &RunId,
        allowed_outputs: &[String],
        allow_person: bool,
    ) -> Result<BTreeMap<String, String>, ProtocolError> {
        /// Maximum UTF-8 byte length of one scalar output exported across workspace boundaries.
        const MAX_OPERATION_OUTPUT_BYTES: usize = 4096;

        let events = self.events_for_run(run_id)?;
        let mut state = yunta_domain::fold::RunState::default();
        for ev in &events {
            state = yunta_domain::fold::fold(state, ev);
        }
        if state.status != yunta_domain::event::RunStatus::Finished {
            return Err(ProtocolError::invalid(
                "operation_incomplete",
                "published operation run has not finished",
            ));
        }
        if allowed_outputs.is_empty() {
            return Ok(BTreeMap::new());
        }
        let wf_name = state
            .workflow
            .as_ref()
            .map(yunta_domain::id::WorkflowName::as_str)
            .ok_or_else(|| {
                ProtocolError::invalid("operation_outputs", "missing workflow on finished run")
            })?;
        let (_, wf, wf_path) = self
            .workflows
            .get_with_path_scoped(wf_name, None, allow_person)?;
        let cfg = self.load_config_scoped(allow_person);
        let check_ctx = self.workflows.build_check_context_for_workflow(
            &wf,
            Some(wf_name),
            Some(&wf_path),
            CheckProfile::Standard,
            allow_person,
            cfg.run.limits.call_depth,
        );
        let checked = yunta_domain::check::check_workflow(wf, &cfg, &check_ctx).map_err(|_| {
            ProtocolError::invalid("operation_outputs", "invalid operation workflow")
        })?;
        let env = yunta_domain::scheduler::value_env_from_state(&state, &checked);
        let active_nodes = yunta_domain::scheduler::active_walk_nodes(&state, &checked);
        let mut exported = BTreeMap::new();
        for key in allowed_outputs {
            let out_id = OutputName::parse(key).map_err(|_| {
                ProtocolError::invalid("operation_outputs", "invalid declared output name")
            })?;
            let (_, target_ref) = checked.workflow.outputs.get(&out_id).ok_or_else(|| {
                ProtocolError::invalid("operation_outputs", "declared output missing from workflow")
            })?;
            if !checked.is_scalar_output(&out_id) {
                return Err(ProtocolError::invalid(
                    "operation_outputs",
                    "declared output is not a safe scalar",
                ));
            }
            let trimmed = target_ref.trim().trim_end_matches('?');
            let is_plain_ref = trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
            let scalar = if is_plain_ref && trimmed.starts_with("nodes.") {
                trimmed
                    .strip_prefix("nodes.")
                    .and_then(|rest| rest.split_once('.'))
                    .and_then(|(nid_s, out_s)| {
                        let nid = NodeId::parse(nid_s).ok()?;
                        let on = OutputName::parse(out_s).ok()?;
                        if !active_nodes.contains(&nid) {
                            return None;
                        }
                        let ns = state.nodes.get(&NodePath::from_node(&nid))?;
                        Self::json_scalar_to_string(ns.outputs.get(&on)?)
                    })
            } else if is_plain_ref && trimmed.starts_with("inputs.") {
                trimmed.strip_prefix("inputs.").and_then(|in_s| {
                    let in_id = yunta_domain::id::InputName::parse(in_s).ok()?;
                    state
                        .inputs
                        .get(in_s)
                        .or_else(|| {
                            checked
                                .workflow
                                .inputs
                                .get(&in_id)
                                .and_then(|d| d.default.as_ref())
                        })
                        .cloned()
                })
            } else if is_plain_ref && trimmed.starts_with("gates.") {
                trimmed.strip_prefix("gates.").and_then(|gate_s| {
                    let gid = yunta_domain::id::GateId::parse(gate_s).ok()?;
                    state
                        .gates
                        .get(&gid)
                        .or_else(|| state.given_gates.get(&gid))
                        .map(|opt| opt.as_str().to_string())
                })
            } else if let Some(ev) = env.values.get(trimmed) {
                Self::expr_scalar_to_string(ev)
            } else if let Ok(parsed) = yunta_domain::expr::parse_expr(trimmed) {
                yunta_domain::expr::eval_expr(&parsed, &env)
                    .ok()
                    .flatten()
                    .and_then(|ev| Self::expr_scalar_to_string(&ev))
            } else {
                None
            };
            let value = scalar.ok_or_else(|| {
                ProtocolError::invalid(
                    "operation_outputs",
                    format!("published operation did not produce declared output `{key}`"),
                )
            })?;
            if value.len() > MAX_OPERATION_OUTPUT_BYTES {
                return Err(ProtocolError::invalid(
                    "operation_outputs",
                    format!("declared output `{key}` exceeds size limit"),
                ));
            }
            exported.insert(key.clone(), value);
        }
        Ok(exported)
    }

    fn json_scalar_to_string(val: &serde_json::Value) -> Option<String> {
        match val {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Bool(b) => Some(b.to_string()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    }

    fn expr_scalar_to_string(val: &yunta_domain::expr::ExprValue) -> Option<String> {
        match val {
            yunta_domain::expr::ExprValue::Text(s) => Some(s.clone()),
            yunta_domain::expr::ExprValue::Bool(b) => Some(b.to_string()),
            yunta_domain::expr::ExprValue::Int(i) => Some(i.to_string()),
            _ => None,
        }
    }

    /// Records `deployment.status` (`deployer` token), correlates with `tracked_prs`,
    /// and immediately demotes Level 3 packs to Level 2 on `RolledBack`.
    pub fn record_deployment_status(
        &self,
        params: &yunta_protocol::methods::DeploymentStatusParams,
    ) -> Result<yunta_protocol::methods::DeploymentStatusResult, ProtocolError> {
        let project_id = params
            .project_id
            .clone()
            .unwrap_or_else(|| "default".to_string());
        let now_ms = (self.clock)().as_millis();
        let record = yunta_domain::cluster::DeploymentStatusRecord {
            project_id: project_id.clone(),
            environment: params.environment.clone(),
            merge_sha: params.merge_sha.clone(),
            outcome: params.outcome,
            recorded_at_ms: now_ms,
        };
        let demoted_packs = {
            // Keep `adoption_levels -> store` lock order matching `adoption_status` so SQLite
            // demotion and cache invalidation execute atomically without lost-update races.
            let mut cache = self.adoption_levels.lock().map_err(|_| lock_err())?;
            let demoted = {
                let store = &*self.store;
                store.record_deployment_event(&record).map_err(store_err)?;
                if params.outcome == yunta_domain::cluster::DeploymentOutcome::RolledBack {
                    store
                        .demote_level_3_to_2(&project_id, now_ms)
                        .map_err(store_err)?
                } else {
                    0
                }
            };
            if demoted > 0 {
                for ((proj, _), level) in cache.iter_mut() {
                    if proj == &project_id && *level >= 3 {
                        *level = 2;
                    }
                }
            }
            demoted
        };
        Ok(yunta_protocol::methods::DeploymentStatusResult {
            record,
            demoted_packs,
        })
    }

    /// Records the consecutive clean merged PR streak for `(project_id, pack_ref)` (Adoption Level 3 gate).
    pub fn set_clean_pr_streak(
        &self,
        project_id: &str,
        pack_ref: &str,
        streak: u32,
    ) -> Result<(), ProtocolError> {
        let store = &*self.store;
        store
            .set_clean_pr_streak(project_id, pack_ref, streak)
            .map_err(store_err)
    }

    /// Returns the number of runs currently in [`RunStatus::Running`] from the store projection.
    pub fn count_active_running_runs(&self) -> Result<usize, ProtocolError> {
        self.store.count_running_runs().map_err(store_err)
    }

    pub(crate) fn checked_workflow_for_run(&self, run_id: &RunId) -> Option<CheckedWorkflow> {
        let (active_pol, gen_snap) = self.active_policy_snapshot();
        if let Ok(map) = self.run_workflows.lock() {
            if let Some((cached_gen, wf)) = map.get(run_id) {
                if *cached_gen == gen_snap {
                    return Some(wf.clone());
                }
            }
        }
        let events_copy = self.events_for_run(run_id).ok()?;
        for ev in &events_copy {
            if let EventBody::RunCreated {
                workflow,
                workflow_digest,
                config,
                effective_level,
                ask_always,
                runner_overrides,
                ..
            } = &ev.body
            {
                let bytes = self.blobs.get(workflow_digest).ok()?;
                let src = String::from_utf8(bytes).ok()?;
                let mut wf = parse_workflow(&src).ok()?;
                let mut dummy_gates = BTreeMap::new();
                apply_run_request_overrides_raw(
                    &mut wf,
                    &mut dummy_gates,
                    *ask_always,
                    runner_overrides,
                    config,
                )
                .ok()?;
                if let Some(ref pol) = active_pol {
                    enforce_ask_floor(&mut wf, &mut dummy_gates, pol);
                }
                let wf_path = self.run_workflow_path(run_id);
                let mut ctx = self.workflows.build_check_context_for_workflow(
                    &wf,
                    Some(workflow.as_str()),
                    wf_path.as_deref(),
                    CheckProfile::Standard,
                    !self.is_remote_mode(),
                    config.limits.call_depth,
                );
                self.rehydrate_entered_calls(&events_copy, config.limits.call_depth, &mut ctx)
                    .ok()?;
                ctx.runner_overrides = runner_overrides.clone();
                if let Some(lvl) = *effective_level {
                    enforce_adoption_level_on_workflow(
                        &mut wf,
                        &mut dummy_gates,
                        config,
                        AdoptionLevel::from_u8(lvl),
                        &ctx,
                    )
                    .ok()?;
                }
                if wf_path
                    .as_deref()
                    .and_then(|p| std::fs::read(p).ok())
                    .map(|b| Digest::of_bytes(&b))
                    .as_ref()
                    != Some(workflow_digest)
                {
                    ctx.known_prompt_files = None;
                    ctx.prompt_file_contents.clear();
                }
                let mut checked = check_recorded_workflow(wf, config, &ctx).ok()?;
                checked.ignore_given_gates =
                    active_pol.as_ref().is_some_and(|p| p.no_self_approval);
                if self
                    .policy_generation
                    .load(std::sync::atomic::Ordering::Acquire)
                    == gen_snap
                {
                    if let Ok(mut map) = self.run_workflows.lock() {
                        map.insert(run_id.clone(), (gen_snap, checked.clone()));
                    }
                }
                return Some(checked);
            }
        }
        None
    }

    /// Returns the immutable workflow topology recorded for `run_id`, falling back to
    /// parsing the recorded `RunCreated` workflow blob directly when disk files moved or changed.
    pub fn workflow_for_run(&self, run_id: &RunId) -> Option<Workflow> {
        if let Some(checked) = self.checked_workflow_for_run(run_id) {
            return Some(checked.workflow);
        }
        let events = self.events_for_run(run_id).ok()?;
        for ev in events {
            if let EventBody::RunCreated {
                workflow_digest, ..
            } = ev.body
            {
                let bytes = self.blobs.get(&workflow_digest).ok()?;
                let src = String::from_utf8(bytes).ok()?;
                return parse_workflow(&src).ok();
            }
        }
        None
    }

    /// Returns the immutable workflow definition owning `node_path` (either the root workflow
    /// or the enclosing `CallEntered` sub-workflow recorded in `events`).
    pub(crate) fn workflow_for_node_path(
        &self,
        run_id: &RunId,
        events: &[Event],
        node_path: &NodePath,
    ) -> Option<Workflow> {
        if let Some(call_path) = node_path.parent() {
            let digest = events.iter().rev().find_map(|ev| match &ev.body {
                EventBody::CallEntered {
                    node,
                    workflow_digest,
                    ..
                } if node == &call_path => Some(workflow_digest.clone()),
                _ => None,
            })?;
            let bytes = self.blobs.get(&digest).ok()?;
            let src = String::from_utf8(bytes).ok()?;
            return parse_workflow(&src).ok();
        }
        self.workflow_for_run(run_id)
    }

    /// Loads an immutable `prompt_file` template recorded in the latest `CallEntered.prompt_files`
    /// for `call_path` so resumed sub-workflow sessions never read mutated, deleted, or prior-visit files.
    pub(crate) fn call_prompt_file_blob(
        &self,
        run_id: &RunId,
        call_path: &NodePath,
        rel: &str,
    ) -> Option<String> {
        let events = self.events_for_run(run_id).ok()?;
        let latest = events.iter().rev().find(|ev| {
            matches!(
                &ev.body,
                EventBody::CallEntered { node, .. } if node == call_path
            )
        })?;
        let EventBody::CallEntered { prompt_files, .. } = &latest.body else {
            return None;
        };
        let digest = prompt_files.get(rel)?;
        let bytes = self.blobs.get(digest).ok()?;
        String::from_utf8(bytes).ok()
    }

    /// Overlays recorded `CallEntered` blobs and prompt files onto `ctx` (keyed by exact call
    /// path as well as workflow name) with strict precedence over mutable on-disk files so
    /// replay preserves per-invocation definitions and prompt-derived dependencies.
    /// Fails closed if any surviving recorded call's workflow or prompt blob is unreadable or corrupt.
    fn rehydrate_entered_calls(
        &self,
        events: &[Event],
        max_call_depth: u32,
        ctx: &mut yunta_domain::check::CheckContext,
    ) -> Result<(), String> {
        let restored_wfs = Self::restore_call_definitions(self.blobs.as_ref(), events, ctx)?;
        if !restored_wfs.is_empty() {
            // Traverse restored call definitions to discover still-valid unentered leaf
            // dependencies when an intermediate workflow disappeared from disk after entry.
            let seed_refs: Vec<(&Workflow, u32)> =
                restored_wfs.iter().map(|(w, d)| (w, *d)).collect();
            self.workflows.discover_called_workflows_into(
                &seed_refs,
                max_call_depth,
                !self.is_remote_mode(),
                ctx,
            );
        }
        Ok(())
    }

    /// Resolve exact per-invocation definitions from the log. Projection
    /// and execution use the same exports even after local files change.
    pub(crate) fn restore_call_definitions(
        blobs: &impl BlobStore,
        events: &[Event],
        ctx: &mut yunta_domain::check::CheckContext,
    ) -> Result<Vec<(Workflow, u32)>, String> {
        let mut surviving: BTreeMap<
            NodePath,
            (WorkflowName, Digest, BTreeMap<String, Digest>, u32),
        > = BTreeMap::new();
        for ev in events {
            if let EventBody::CallEntered {
                node: call_node,
                workflow: sub_name,
                workflow_digest: sub_digest,
                prompt_files,
                call_depth,
                ..
            } = &ev.body
            {
                // Evict obsolete descendant call paths when an ancestor call re-enters.
                surviving.retain(|p, _| p.strip_prefix(call_node).is_none());
                surviving.insert(
                    call_node.clone(),
                    (
                        sub_name.clone(),
                        sub_digest.clone(),
                        prompt_files.clone(),
                        *call_depth,
                    ),
                );
            }
        }
        let mut restored_wfs: Vec<(Workflow, u32)> = Vec::new();
        for (call_node, (sub_name, sub_digest, prompt_files, call_depth)) in surviving {
            let sub_bytes = blobs.get(&sub_digest).map_err(|err| {
                format!(
                    "missing recorded workflow blob `{}` for `{sub_name}` at `{call_node}`: {err}",
                    sub_digest.as_str()
                )
            })?;
            if Digest::of_bytes(&sub_bytes) != sub_digest {
                return Err(format!(
                    "recorded workflow blob digest mismatch for `{sub_name}` at `{call_node}`"
                ));
            }
            let sub_src = String::from_utf8(sub_bytes).map_err(|err| {
                format!(
                    "corrupt UTF-8 in recorded workflow blob `{}` for `{sub_name}` at `{call_node}`: {err}",
                    sub_digest.as_str()
                )
            })?;
            let sub_wf = parse_workflow(&sub_src).map_err(|err| {
                format!("failed to parse recorded workflow `{sub_name}` at `{call_node}`: {err}")
            })?;
            let name = sub_name.as_str().to_string();
            ctx.known_workflows.insert(name.clone());
            let mut prompt_contents = BTreeMap::new();
            let mut known_prompts = BTreeSet::new();
            for (rel, d) in &prompt_files {
                let pbytes = blobs.get(d).map_err(|err| {
                    format!(
                        "missing recorded prompt blob `{}` (`{rel}`) for `{sub_name}` at `{call_node}`: {err}",
                        d.as_str()
                    )
                })?;
                if Digest::of_bytes(&pbytes) != *d {
                    return Err(format!(
                        "recorded prompt blob digest mismatch for `{rel}` in `{sub_name}` at `{call_node}`"
                    ));
                }
                let ptext = String::from_utf8(pbytes).map_err(|err| {
                    format!(
                        "corrupt UTF-8 in recorded prompt blob `{}` (`{rel}`) for `{sub_name}` at `{call_node}`: {err}",
                        d.as_str()
                    )
                })?;
                known_prompts.insert(rel.clone());
                prompt_contents.insert(rel.clone(), ptext);
            }
            let prompt_meta = if known_prompts.is_empty() {
                (None, BTreeMap::new())
            } else {
                (Some(known_prompts), prompt_contents)
            };
            ctx.called_workflow_prompts_by_path
                .insert(call_node.clone(), prompt_meta.clone());
            ctx.called_workflows_by_path
                .insert(call_node, sub_wf.clone());
            // Preserve live on-disk definitions in name-keyed maps for unentered
            // paths; only populate name fallback when disk has no valid copy.
            if !ctx.called_workflows.contains_key(&name) {
                ctx.called_workflow_errors.remove(&name);
                ctx.called_workflow_prompts
                    .insert(name.clone(), prompt_meta);
                ctx.called_workflows.insert(name, sub_wf.clone());
            }
            restored_wfs.push((sub_wf, call_depth));
        }
        Ok(restored_wfs)
    }

    /// Rehydrates a [`CheckedWorkflow`] for an active `kind: call` invocation from its immutable
    /// recorded `workflow_digest` blob, applying the run's overrides, active policy, and adoption level.
    fn checked_workflow_for_call(
        &self,
        run_id: &RunId,
        root_state: &RunState,
        call_path: &NodePath,
        frame: &ActiveCallFrame,
    ) -> Option<CheckedWorkflow> {
        let events = self.events_for_run(run_id).ok()?;
        let mut ancestors: Vec<&ActiveCallFrame> = root_state
            .active_calls
            .values()
            .filter(|f| f.call_depth < frame.call_depth)
            .collect();
        ancestors.sort_by_key(|f| f.call_depth);
        let ancestor_wfs: Vec<WorkflowName> =
            ancestors.into_iter().map(|f| f.workflow.clone()).collect();
        self.checked_workflow_for_recorded_call(
            run_id,
            &events,
            root_state,
            call_path,
            frame,
            &ancestor_wfs,
        )
    }

    /// Canonical call-frame reconstruction helper shared by live execution (`checked_workflow_for_call`)
    /// and replay-based invariant verification (`completed_invariants`).
    pub(crate) fn checked_workflow_for_recorded_call(
        &self,
        run_id: &RunId,
        events: &[Event],
        root_state: &RunState,
        call_path: &NodePath,
        frame: &ActiveCallFrame,
        ancestor_workflows: &[WorkflowName],
    ) -> Option<CheckedWorkflow> {
        let (active_pol, _) = self.active_policy_snapshot();
        let bytes = self.blobs.get(&frame.workflow_digest).ok()?;
        if Digest::of_bytes(&bytes) != frame.workflow_digest {
            return None;
        }
        let src = String::from_utf8(bytes).ok()?;
        let mut wf = parse_workflow(&src).ok()?;
        let mut dummy_gates = BTreeMap::new();
        apply_call_overrides_raw(
            &mut wf,
            &mut dummy_gates,
            call_path,
            root_state.ask_always,
            &root_state.runner_overrides,
            &root_state.config,
        )
        .ok()?;
        if let Some(ref pol) = active_pol {
            enforce_ask_floor(&mut wf, &mut dummy_gates, pol);
        }
        let wf_path = self.call_workflow_path(run_id, call_path);
        let mut ctx = self.workflows.build_check_context_for_workflow_at_depth(
            &wf,
            Some(frame.workflow.as_str()),
            wf_path.as_deref(),
            CheckProfile::Standard,
            !self.is_remote_mode(),
            frame.call_depth,
            root_state.config.limits.call_depth,
        );
        self.rehydrate_entered_calls(events, root_state.config.limits.call_depth, &mut ctx)
            .ok()?;
        ctx.call_depth = frame.call_depth;
        ctx.call_path_prefix = Some(call_path.clone());
        ctx.runner_overrides = root_state.runner_overrides.clone();
        if let Some(lvl) = root_state.effective_level {
            enforce_adoption_level_on_workflow(
                &mut wf,
                &mut dummy_gates,
                &root_state.config,
                AdoptionLevel::from_u8(lvl),
                &ctx,
            )
            .ok()?;
        }
        if !frame.prompt_files.is_empty() {
            // Rehydrate prompt contents from immutable entry blobs so prompt-derived
            // dependency edges survive disk mutations or deletion.
            let mut known = BTreeSet::new();
            let mut contents = BTreeMap::new();
            for (rel, d) in &frame.prompt_files {
                let pbytes = self.blobs.get(d).ok()?;
                let ptext = String::from_utf8(pbytes).ok()?;
                known.insert(rel.clone());
                contents.insert(rel.clone(), ptext);
            }
            ctx.known_prompt_files = Some(known);
            ctx.prompt_file_contents = contents;
        } else if wf_path
            .as_deref()
            .and_then(|p| std::fs::read(p).ok())
            .map(|b| Digest::of_bytes(&b))
            .as_ref()
            != Some(&frame.workflow_digest)
        {
            ctx.known_prompt_files = None;
            ctx.prompt_file_contents.clear();
        }
        if let Some(root_wf) = &root_state.workflow {
            ctx.call_stack.push(root_wf.as_str().to_string());
        }
        for anc in ancestor_workflows {
            ctx.call_stack.push(anc.as_str().to_string());
        }
        let mut checked = check_recorded_workflow(wf, &root_state.config, &ctx).ok()?;
        checked.ignore_given_gates = active_pol.as_ref().is_some_and(|p| p.no_self_approval);
        Some(checked)
    }

    /// Enters a `NodeKind::Call` sub-workflow invocation after enforcing dynamic cycle rejection,
    /// `limits.call_depth`, typed input/gate template evaluation, and transitive `OrgPolicy`.
    #[allow(clippy::too_many_arguments)]
    async fn execute_run_call(
        &self,
        run_id: &RunId,
        root_state: &RunState,
        active_state: &RunState,
        active_checked: &CheckedWorkflow,
        active_call_depth: u32,
        full_call_path: NodePath,
        visit: u32,
    ) -> Result<(), ProtocolError> {
        let Some(wf_node) = active_checked.workflow.nodes.get(&full_call_path.leaf()) else {
            return Err(ProtocolError::not_found("node", full_call_path.as_str()));
        };
        let NodeKind::Call(call_node) = &wf_node.kind else {
            return Err(ProtocolError::invalid(
                "node_kind",
                format!("node `{full_call_path}` is not a call node"),
            ));
        };

        let mut active_stack: Vec<String> = Vec::new();
        if let Some(root_wf) = &root_state.workflow {
            active_stack.push(root_wf.as_str().to_string());
        }
        let mut sorted_frames: Vec<&ActiveCallFrame> = root_state.active_calls.values().collect();
        sorted_frames.sort_by_key(|f| f.call_depth);
        for f in sorted_frames {
            active_stack.push(f.workflow.as_str().to_string());
        }

        if active_stack
            .iter()
            .any(|w| w == call_node.workflow.as_str())
        {
            let chain = format!("{} -> {}", active_stack.join(" -> "), call_node.workflow);
            crate::exec_loop::judge::emit_run_stopped(
                self,
                run_id,
                StopReason::EngineFault {
                    fault_id: "call_cycle".into(),
                },
            )?;
            return Err(ProtocolError::refused(
                "call_cycle",
                format!("workflow `call` cycle rejected at runtime: {chain}"),
            ));
        }

        let next_depth = active_call_depth.saturating_add(1);
        if next_depth > root_state.config.limits.call_depth {
            crate::exec_loop::judge::emit_run_stopped(
                self,
                run_id,
                StopReason::EngineFault {
                    fault_id: "call_depth_exceeded".into(),
                },
            )?;
            return Err(ProtocolError::refused(
                "call_depth_exceeded",
                format!(
                    "workflow `call` depth {next_depth} exceeds `limits.call_depth` ({})",
                    root_state.config.limits.call_depth
                ),
            ));
        }

        let allow_person = !self.is_remote_mode();
        let launch_config = self.run_launch_config(root_state)?;
        let (callee_view, mut callee_wf, callee_path) =
            self.workflows
                .get_with_path_scoped(call_node.workflow.as_str(), None, allow_person)?;

        let run_events = self.events_for_run(run_id)?;
        let active_nodes = yunta_domain::scheduler::active_walk_nodes(active_state, active_checked);
        let parent_frame = full_call_path
            .parent()
            .and_then(|cp| root_state.active_calls.get(&cp));
        let mut rendered_inputs = BTreeMap::new();
        let mut input_documents: BTreeMap<String, yunta_domain::event::CallInputDocument> =
            BTreeMap::new();
        for (in_name, raw_val) in &call_node.inputs {
            let expected_doc_kind = callee_wf.inputs.get(in_name).and_then(|d| match d.kind {
                yunta_domain::workflow::InputType::Document(dk) => Some(dk),
                _ => None,
            });
            let mut resolved_from_doc_blob: Option<String> = None;
            if let Some(expected_dk) = expected_doc_kind {
                if let Some(inner_ref) = raw_val
                    .trim()
                    .strip_prefix("${")
                    .and_then(|s| s.strip_suffix('}'))
                    .map(str::trim)
                {
                    let inner_trimmed = inner_ref.trim_end_matches('?');
                    if let Some(rest) = inner_trimmed.strip_prefix("nodes.") {
                        if let Some((nid_s, out_s)) = rest.split_once('.') {
                            if let (Ok(nid), Ok(out)) =
                                (NodeId::parse(nid_s), OutputName::parse(out_s))
                            {
                                if active_nodes.contains(&nid) {
                                    let declared_match =
                                        active_checked.declared_outputs_for(&nid).get(&out)
                                            == Some(&yunta_domain::workflow::OutputType::Document(
                                                expected_dk,
                                            ));
                                    if declared_match {
                                        if let Some(digest) = active_state
                                            .nodes
                                            .get(&NodePath::from_node(&nid))
                                            .and_then(|ns| ns.documents.get(&out))
                                        {
                                            let bytes = self.blobs.get(digest).map_err(|err| {
                                                ProtocolError::new(
                                                    ErrorCode::Internal,
                                                    Some("call_input_blob"),
                                                    format!(
                                                        "missing accepted document blob `{}` for input `{in_name}` on `{full_call_path}`: {err}",
                                                        digest.as_str()
                                                    ),
                                                )
                                            })?;
                                            let raw_doc =
                                                String::from_utf8(bytes).map_err(|err| {
                                                    ProtocolError::new(
                                                        ErrorCode::Internal,
                                                        Some("call_input_blob"),
                                                        format!(
                                                            "corrupt UTF-8 in accepted document blob `{}` for input `{in_name}` on `{full_call_path}`: {err}",
                                                            digest.as_str()
                                                        ),
                                                    )
                                                })?;
                                            let full_src_node = match full_call_path.parent() {
                                                Some(cp) => cp.join(&nid),
                                                None => NodePath::from_node(&nid),
                                            };
                                            let (source_session, origin_seq) = run_events
                                                .iter()
                                                .rev()
                                                .find_map(|ev| match &ev.body {
                                                    EventBody::DocumentAccepted {
                                                        node,
                                                        output,
                                                        digest: d,
                                                        session,
                                                        origin_seq,
                                                        ..
                                                    } if node == &full_src_node
                                                        && output == &out
                                                        && d == digest =>
                                                    {
                                                        Some((
                                                            session.clone(),
                                                            Some(
                                                                origin_seq.unwrap_or(ev.seq.get()),
                                                            ),
                                                        ))
                                                    }
                                                    _ => None,
                                                })
                                                .unwrap_or((None, None));
                                            input_documents.insert(
                                                in_name.as_str().to_string(),
                                                yunta_domain::event::CallInputDocument {
                                                    doc_kind: expected_dk,
                                                    digest: digest.clone(),
                                                    source_session,
                                                    origin_seq,
                                                },
                                            );
                                            resolved_from_doc_blob = Some(raw_doc);
                                        }
                                    }
                                }
                            }
                        }
                    } else if let Some(parent_in) = inner_trimmed.strip_prefix("inputs.") {
                        if let Some(parent_doc) = parent_frame
                            .and_then(|pf| pf.input_documents.get(parent_in))
                            .filter(|d| d.doc_kind == expected_dk)
                        {
                            let bytes = self.blobs.get(&parent_doc.digest).map_err(|err| {
                                ProtocolError::new(
                                    ErrorCode::Internal,
                                    Some("call_input_blob"),
                                    format!(
                                        "missing forwarded document blob `{}` for input `{in_name}` on `{full_call_path}`: {err}",
                                        parent_doc.digest.as_str()
                                    ),
                                )
                            })?;
                            let raw_doc = String::from_utf8(bytes).map_err(|err| {
                                ProtocolError::new(
                                    ErrorCode::Internal,
                                    Some("call_input_blob"),
                                    format!(
                                        "corrupt UTF-8 in forwarded document blob `{}` for input `{in_name}` on `{full_call_path}`: {err}",
                                        parent_doc.digest.as_str()
                                    ),
                                )
                            })?;
                            input_documents
                                .insert(in_name.as_str().to_string(), parent_doc.clone());
                            resolved_from_doc_blob = Some(raw_doc);
                        }
                    }
                }
            }
            let rendered = if let Some(raw_doc) = resolved_from_doc_blob {
                raw_doc
            } else {
                crate::exec_loop::prompt::render_prompt_templates_strict(
                    raw_val,
                    active_state,
                    active_checked,
                    Some(&full_call_path),
                    None,
                )
                .map_err(|msg| {
                    ProtocolError::invalid(
                        "call_input_template",
                        format!(
                            "failed to evaluate input `{in_name}` on `{full_call_path}`: {msg}"
                        ),
                    )
                })?
            };
            rendered_inputs.insert(in_name.as_str().to_string(), rendered);
        }
        let resolved_inputs =
            validate_and_resolve_workflow_inputs(&callee_wf, &rendered_inputs, None)?;

        let mut callee_given_gates: BTreeMap<GateId, OptionId> = BTreeMap::new();
        for (gate_nid, raw_opt) in &call_node.gates {
            let rendered = crate::exec_loop::prompt::render_prompt_templates_strict(
                raw_opt,
                active_state,
                active_checked,
                Some(&full_call_path),
                None,
            )
            .map_err(|msg| {
                ProtocolError::invalid(
                    "call_gate_template",
                    format!("failed to evaluate gate `{gate_nid}` on `{full_call_path}`: {msg}"),
                )
            })?;
            let Some(NodeKind::Gate(g)) = callee_wf.nodes.get(gate_nid).map(|n| &n.kind) else {
                return Err(ProtocolError::invalid(
                    "call_unknown_gate",
                    format!(
                        "called workflow `{}` has no gate `{gate_nid}`",
                        call_node.workflow
                    ),
                ));
            };
            let opt_id = OptionId::parse(rendered.trim()).map_err(|e| {
                ProtocolError::invalid(
                    "call_invalid_gate_option",
                    format!("invalid gate option `{rendered}` for `{gate_nid}`: {e}"),
                )
            })?;
            if !g.options.iter().any(|o| o.id == opt_id) {
                return Err(ProtocolError::invalid(
                    "call_unknown_gate_option",
                    format!(
                        "gate `{gate_nid}` in `{}` has no option `{opt_id}`",
                        call_node.workflow
                    ),
                ));
            }
            let gid = GateId::parse(gate_nid.as_str()).map_err(|e| {
                ProtocolError::invalid("invalid_gate_id", format!("invalid gate id: {e}"))
            })?;
            callee_given_gates.insert(gid, opt_id);
        }

        apply_call_overrides_raw(
            &mut callee_wf,
            &mut callee_given_gates,
            &full_call_path,
            root_state.ask_always,
            &root_state.runner_overrides,
            &root_state.config,
        )?;

        let (active_pol, _) = self.active_policy_snapshot();
        if let Some(pol) = active_pol.as_ref() {
            self.enforce_packs_require_signature(Some(pol))?;
            self.enforce_workflow_pack_policy(
                Some(&callee_path),
                &callee_wf,
                None,
                None,
                false,
                allow_person,
                Some(pol),
                next_depth,
                root_state.config.limits.call_depth,
            )?;
            validate_policy_for_run_with_recorded(
                &callee_wf,
                &launch_config,
                &self.workflows,
                allow_person,
                self.external_sandbox,
                pol,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &root_state.runner_overrides,
                Some(&full_call_path),
                CeilingCheck::AtLaunch,
            )?;
            enforce_ask_floor(&mut callee_wf, &mut callee_given_gates, pol);
        }
        let mut callee_ctx = self.workflows.build_check_context_for_workflow_at_depth(
            &callee_wf,
            Some(call_node.workflow.as_str()),
            Some(&callee_path),
            CheckProfile::Standard,
            allow_person,
            next_depth,
            root_state.config.limits.call_depth,
        );
        callee_ctx.call_depth = next_depth;
        callee_ctx.call_stack = active_stack;
        callee_ctx.call_path_prefix = Some(full_call_path.clone());
        callee_ctx.runner_overrides = root_state.runner_overrides.clone();
        if let Some(lvl) = root_state.effective_level {
            enforce_adoption_level_on_workflow(
                &mut callee_wf,
                &mut callee_given_gates,
                &root_state.config,
                AdoptionLevel::from_u8(lvl),
                &callee_ctx,
            )?;
        }
        // Require every referenced `prompt_file` in the called workflow to have been captured
        // into immutable blobs (never silently dropping oversized templates above the check cap).
        for (nid, node) in &callee_wf.nodes {
            let pf = match &node.kind {
                NodeKind::Agent(a) => match &a.prompt {
                    Some((_, yunta_domain::workflow::PromptSource::File(rel))) => Some(rel),
                    _ => None,
                },
                NodeKind::Tasks(t) => match &t.prompt {
                    Some((_, yunta_domain::workflow::PromptSource::File(rel))) => Some(rel),
                    _ => None,
                },
                _ => None,
            };
            if let Some(rel) = pf {
                if !callee_ctx.prompt_file_contents.contains_key(rel) {
                    return Err(ProtocolError::refused(
                        "prompt_file_uncapturable",
                        format!(
                            "called workflow `{}` node `{nid}` references prompt file `{rel}` that could not be captured into immutable replay storage (missing, unreadable, or exceeds size limit)",
                            call_node.workflow
                        ),
                    ));
                }
            }
        }
        check_workflow(callee_wf, &launch_config, &callee_ctx).map_err(|diags| {
            let msg = diags
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ");
            ProtocolError::invalid("workflow_check", msg)
        })?;

        let wf_blob_limit =
            DEFAULT_MAX_OBJECT_BYTES.max(effective_object_size_limit(&root_state.config));
        let callee_digest = self
            .blobs
            .put(callee_view.source.as_bytes(), wf_blob_limit)
            .map_err(store_err)?;
        let _pin = self.pin_in_flight_blob(callee_digest.clone());
        let mut prompt_files: BTreeMap<String, Digest> = BTreeMap::new();
        let mut _prompt_pins = Vec::new();
        for (rel, content) in &callee_ctx.prompt_file_contents {
            let d = self
                .blobs
                .put(content.as_bytes(), wf_blob_limit)
                .map_err(store_err)?;
            _prompt_pins.push(self.pin_in_flight_blob(d.clone()));
            prompt_files.insert(rel.clone(), d);
        }
        let (workflow_pack, workflow_pack_digest) =
            self.classify_workflow_pack_origin(&callee_path);
        if let Ok(mut map) = self.run_call_workflow_paths.lock() {
            map.insert((run_id.clone(), full_call_path.clone()), callee_path);
        }

        let batch = vec![
            (
                Actor::engine(),
                EventBody::NodeStarted {
                    node: full_call_path.clone(),
                    visit,
                    base_commit: root_state.head_commit.clone(),
                    reads: Vec::new(),
                    owed_by_route: None,
                    run_changed_digest: None,
                },
            ),
            (
                Actor::engine(),
                EventBody::CallEntered {
                    node: full_call_path,
                    visit,
                    workflow: call_node.workflow.clone(),
                    workflow_digest: callee_digest,
                    inputs: resolved_inputs,
                    given_gates: callee_given_gates,
                    call_depth: next_depth,
                    workflow_pack,
                    workflow_pack_digest,
                    input_documents,
                    prompt_files,
                },
            ),
        ];
        self.append_next_batch(run_id, batch)?;
        Ok(())
    }

    fn document_output_summary(
        doc_kind: yunta_domain::document::DocumentKind,
        digest: &Digest,
        bytes: &[u8],
    ) -> serde_json::Value {
        use yunta_domain::document::{
            DocumentKind, FindingsDocument, RecommendationDocument, TasksDocument,
        };
        match doc_kind {
            DocumentKind::Tasks => serde_json::from_slice::<TasksDocument>(bytes)
                .map(|doc| {
                    let task_ids: Vec<&str> = doc.tasks.iter().map(|t| t.id.as_str()).collect();
                    serde_json::json!({ "digest": digest.as_str(), "tasks": task_ids })
                })
                .unwrap_or_else(|_| serde_json::json!(digest.as_str())),
            DocumentKind::Findings => serde_json::from_slice::<FindingsDocument>(bytes)
                .map(|doc| {
                    let finding_ids: Vec<&str> =
                        doc.findings.iter().map(|f| f.id.as_str()).collect();
                    serde_json::json!({ "digest": digest.as_str(), "findings": finding_ids })
                })
                .unwrap_or_else(|_| serde_json::json!(digest.as_str())),
            DocumentKind::Recommendation => serde_json::from_slice::<RecommendationDocument>(bytes)
                .map(|doc| {
                    let gates_map: BTreeMap<String, String> = doc
                        .gates
                        .iter()
                        .map(|(g, r)| (g.as_str().to_string(), r.option.as_str().to_string()))
                        .collect();
                    serde_json::json!({ "digest": digest.as_str(), "gates": gates_map })
                })
                .unwrap_or_else(|_| serde_json::json!(digest.as_str())),
            DocumentKind::Text => String::from_utf8(bytes.to_vec())
                .map(|t| serde_json::json!(t))
                .unwrap_or_else(|_| serde_json::json!(digest.as_str())),
            DocumentKind::Spec | DocumentKind::Questions => serde_json::json!(digest.as_str()),
        }
    }

    /// Completes an active `NodeKind::Call` sub-workflow invocation, mapping declared child
    /// `outputs` (including document digests) onto the parent call node and emitting `NodeFinished`.
    fn finish_active_call(
        &self,
        run_id: &RunId,
        call_path: &NodePath,
        frame: &ActiveCallFrame,
        child_state: &RunState,
        child_checked: &CheckedWorkflow,
    ) -> Result<(), ProtocolError> {
        let child_env = yunta_domain::scheduler::value_env_from_state(child_state, child_checked);
        let active_nodes = yunta_domain::scheduler::active_walk_nodes(child_state, child_checked);
        let mut outputs: BTreeMap<OutputName, serde_json::Value> = BTreeMap::new();
        let mut batch: Vec<(Actor, EventBody)> = Vec::new();
        let run_events = self.events_for_run(run_id)?;
        let obj_limit =
            DEFAULT_MAX_OBJECT_BYTES.max(effective_object_size_limit(&child_state.config));

        for (out_name, (_, target_ref)) in &child_checked.workflow.outputs {
            let is_optional = target_ref.trim().ends_with('?');
            let trimmed = target_ref.trim().trim_end_matches('?');
            let mut resolved_this = false;

            let is_plain_ref = trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));

            if is_plain_ref && trimmed.starts_with("nodes.") {
                if let Some(rest) = trimmed.strip_prefix("nodes.") {
                    if let Some((nid_s, child_out_s)) = rest.split_once('.') {
                        if let (Ok(nid), Ok(child_out)) =
                            (NodeId::parse(nid_s), OutputName::parse(child_out_s))
                        {
                            if active_nodes.contains(&nid) {
                                if let Some(ns) = child_state.nodes.get(&NodePath::from_node(&nid))
                                {
                                    let declared_doc_kind = match child_checked
                                        .declared_outputs_for(&nid)
                                        .get(&child_out)
                                    {
                                        Some(yunta_domain::workflow::OutputType::Document(dk)) => {
                                            Some(*dk)
                                        }
                                        _ => None,
                                    };
                                    if let (Some(digest), Some(doc_kind)) =
                                        (ns.documents.get(&child_out), declared_doc_kind)
                                    {
                                        // Verify the document blob is readable BEFORE queueing
                                        // `DocumentAccepted` or `NodeFinished`, matching the
                                        // forwarded `inputs.*` export path.
                                        let bytes = self.blobs.get(digest).map_err(store_err)?;
                                        let full_child_node = call_path.join(&nid);
                                        let (source_session, origin_seq) = run_events
                                            .iter()
                                            .rev()
                                            .find_map(|ev| {
                                                if ev.seq.get() <= frame.entered_seq {
                                                    return None;
                                                }
                                                match &ev.body {
                                                    EventBody::DocumentAccepted {
                                                        node,
                                                        output,
                                                        digest: d,
                                                        session,
                                                        origin_seq,
                                                        ..
                                                    } if node == &full_child_node
                                                        && output == &child_out
                                                        && d == digest =>
                                                    {
                                                        Some((
                                                            session.clone(),
                                                            Some(
                                                                origin_seq.unwrap_or(ev.seq.get()),
                                                            ),
                                                        ))
                                                    }
                                                    _ => None,
                                                }
                                            })
                                            .unwrap_or((None, None));
                                        batch.push((
                                            Actor::engine(),
                                            EventBody::DocumentAccepted {
                                                node: call_path.clone(),
                                                visit: frame.visit,
                                                output: out_name.clone(),
                                                doc_kind,
                                                digest: digest.clone(),
                                                session: source_session,
                                                origin_seq,
                                            },
                                        ));
                                        let val =
                                            ns.outputs.get(&child_out).cloned().unwrap_or_else(
                                                || {
                                                    Self::document_output_summary(
                                                        doc_kind, digest, &bytes,
                                                    )
                                                },
                                            );
                                        outputs.insert(out_name.clone(), val);
                                        resolved_this = true;
                                    } else if let Some(val) = ns.outputs.get(&child_out) {
                                        outputs.insert(out_name.clone(), val.clone());
                                        resolved_this = true;
                                    }
                                }
                            }
                        }
                    }
                }
            } else if is_plain_ref && trimmed.starts_with("inputs.") {
                let in_s = trimmed.strip_prefix("inputs.").unwrap_or_default();
                if let Ok(in_id) = yunta_domain::id::InputName::parse(in_s) {
                    let raw = child_state.inputs.get(in_s).or_else(|| {
                        child_checked
                            .workflow
                            .inputs
                            .get(&in_id)
                            .and_then(|d| d.default.as_ref())
                    });
                    if let Some(raw_val) = raw {
                        if let Some(yunta_domain::workflow::InputType::Document(doc_kind)) =
                            child_checked.workflow.inputs.get(&in_id).map(|d| d.kind)
                        {
                            if let Some(doc_ref) = frame
                                .input_documents
                                .get(in_s)
                                .filter(|d| d.doc_kind == doc_kind)
                            {
                                let bytes = self.blobs.get(&doc_ref.digest).map_err(store_err)?;
                                batch.push((
                                    Actor::engine(),
                                    EventBody::DocumentAccepted {
                                        node: call_path.clone(),
                                        visit: frame.visit,
                                        output: out_name.clone(),
                                        doc_kind,
                                        digest: doc_ref.digest.clone(),
                                        session: doc_ref.source_session.clone(),
                                        origin_seq: doc_ref.origin_seq,
                                    },
                                ));
                                outputs.insert(
                                    out_name.clone(),
                                    Self::document_output_summary(
                                        doc_kind,
                                        &doc_ref.digest,
                                        &bytes,
                                    ),
                                );
                                resolved_this = true;
                            } else if doc_kind == yunta_domain::document::DocumentKind::Text {
                                let digest = self
                                    .blobs
                                    .put(raw_val.as_bytes(), obj_limit)
                                    .map_err(store_err)?;
                                batch.push((
                                    Actor::engine(),
                                    EventBody::DocumentAccepted {
                                        node: call_path.clone(),
                                        visit: frame.visit,
                                        output: out_name.clone(),
                                        doc_kind,
                                        digest,
                                        session: None,
                                        origin_seq: None,
                                    },
                                ));
                                outputs.insert(out_name.clone(), serde_json::json!(raw_val));
                                resolved_this = true;
                            }
                            // Unaccepted structured document inputs (tasks/spec/recommendation/findings/questions)
                            // cannot bypass the acceptance and approval pipeline to forge `DocumentAccepted`.
                        } else if let Some(ev) = child_env.values.get(trimmed) {
                            if let Some(jv) = expr_value_to_json(ev) {
                                outputs.insert(out_name.clone(), jv);
                                resolved_this = true;
                            }
                        } else {
                            outputs.insert(out_name.clone(), serde_json::json!(raw_val));
                            resolved_this = true;
                        }
                    }
                }
            } else if let Some(ev) = child_env.values.get(trimmed) {
                if let Some(jv) = expr_value_to_json(ev) {
                    outputs.insert(out_name.clone(), jv);
                    resolved_this = true;
                }
            } else if let Ok(expr) = yunta_domain::expr::parse_expr(trimmed) {
                if let Ok(Some(ev)) = yunta_domain::expr::eval_expr(&expr, &child_env) {
                    if let Some(jv) = expr_value_to_json(&ev) {
                        outputs.insert(out_name.clone(), jv);
                        resolved_this = true;
                    }
                }
            }

            if !resolved_this && !is_optional {
                self.append_next_event(
                    run_id,
                    Actor::engine(),
                    EventBody::NodeFailed {
                        node: call_path.clone(),
                        visit: frame.visit,
                        failure: yunta_domain::event::Failure::Document {
                            output: out_name.clone(),
                            problems: vec![format!(
                                "called workflow `{}` finished without producing required output `{out_name}` (`{trimmed}`)",
                                frame.workflow
                            )],
                        },
                        retry_at: None,
                    },
                )?;
                return Ok(());
            }
        }

        batch.push((
            Actor::engine(),
            EventBody::NodeFinished {
                node: call_path.clone(),
                visit: frame.visit,
                outputs,
            },
        ));
        self.append_next_batch(run_id, batch)?;
        Ok(())
    }

    fn append_next(
        &self,
        run_id: &RunId,
        actor: Actor,
        body: EventBody,
    ) -> Result<Event, ProtocolError> {
        let mut appended = self.append_next_batch_raw(run_id, vec![(actor, body)])?;
        appended.pop().ok_or_else(empty_append)
    }

    pub(crate) fn next_run_id(&self) -> RunId {
        let n = self.bump_counter();
        let ts = u64::try_from((self.clock)().as_millis())
            .unwrap_or(crate::exec_loop::FALLBACK_EPOCH_MS);
        RunId::from_parts(ts, n)
    }

    pub(crate) fn next_decision_id(&self) -> DecisionId {
        let n = self.bump_counter();
        let ts = u64::try_from((self.clock)().as_millis())
            .unwrap_or(crate::exec_loop::FALLBACK_EPOCH_MS);
        DecisionId::from_parts(ts, n)
    }

    pub(crate) fn next_lease_id(&self) -> LeaseId {
        let n = self.bump_counter();
        let ts = u64::try_from((self.clock)().as_millis())
            .unwrap_or(crate::exec_loop::FALLBACK_EPOCH_MS);
        LeaseId::from_parts(ts, n)
    }

    fn bump_counter(&self) -> u128 {
        self.id_counter
            .lock()
            .map(|mut g| {
                let v = *g;
                *g = g.saturating_add(1);
                v
            })
            .unwrap_or(1)
    }

    /// Computes SHA-256 hex digest of bytes.
    pub fn digest_hex(bytes: &[u8]) -> String {
        sha256_hex(bytes)
    }
}

fn normalize_dns_host(host: &str) -> &str {
    host.trim().trim_end_matches('.')
}

fn apply_policy_to_config(cfg: &mut Config, policy: &OrgPolicy) {
    use yunta_domain::policy::NetworkCeiling;

    if policy.network_ceiling == NetworkCeiling::None {
        cfg.run.network_hosts.clear();
    } else if !policy.network_hosts_deny.is_empty() {
        cfg.run.network_hosts.retain(|h| !policy.is_host_denied(h));
    }
    for denied in &policy.permissions_paths_deny {
        if !cfg.run.permissions.org_paths_deny.contains(denied) {
            cfg.run.permissions.org_paths_deny.push(denied.clone());
        }
        if !cfg.run.permissions.paths_deny.contains(denied) {
            cfg.run.permissions.paths_deny.push(denied.clone());
        }
    }
    if let Some(cap) = policy.max_tokens_per_run.filter(|&c| c > 0) {
        cfg.run.limits.weighted_tokens_per_run = if cfg.run.limits.weighted_tokens_per_run == 0 {
            cap
        } else {
            cfg.run.limits.weighted_tokens_per_run.min(cap)
        };
    }
}

/// Built-ins and named profiles share one effective identity across status and discovery.
struct ProviderBinding<'a> {
    id: &'a str,
    cli: Option<KnownCli>,
    /// The profile `providers:` declares under this id; `None` for a built-in no profile names.
    configured: Option<(
        &'a yunta_domain::id::ProviderId,
        &'a yunta_domain::config::ProviderConfig,
    )>,
}

impl<'a> ProviderBinding<'a> {
    fn profile(&self) -> Option<&'a yunta_domain::config::ProviderConfig> {
        self.configured.map(|(_, profile)| profile)
    }
}

/// Keep the executable alias separate when a profile takes the canonical name.
fn builtin_key(config: &HostConfig, cli: KnownCli) -> Option<&'static str> {
    let profile = cli.profile();
    [profile.id, profile.binary]
        .into_iter()
        .find(|name| !config.providers.keys().any(|key| key.as_str() == *name))
}

/// A launch preflight report and the configuration it was checked under.
pub struct CheckedPreflight {
    pub report: PreflightReport,
    /// The layered configuration before the organization policy's clamp, what a run-start
    /// policy outside the engine reads. `None` while a configuration layer does not load or the
    /// project is not initialized, which the report says: what reads the configuration next is
    /// not asked then.
    pub config: Option<Arc<Config>>,
}

/// What admitting a start did: the run exists either way, and the variant says who drives it.
/// Not the run's outcome: an admitted run has run no node yet.
#[derive(Debug)]
pub enum Admission {
    /// This start wrote the run with this id, so its caller drives it. The caller reads the run
    /// only once its drive is under way: a read that fails then cannot leave the run undriven,
    /// which a retry of its idempotency key would not drive either.
    Created(RunId),
    /// A start before this one wrote the run under the request's idempotency key or reserved
    /// id, and that start drives it.
    AlreadyStarted(Box<RunView>),
}

/// The sessions a preflighted run would start, each a provider under a `loads:`, and the
/// configuration the preflight checked them with: what its gateway step dials. Built only when
/// the configuration loads.
struct PreflightLaunches {
    /// The layers as they merge, before the organization policy's clamp.
    layered: Arc<Config>,
    /// The configuration a start freezes: [`Self::layered`] clamped by the policy.
    config: Config,
    launches: Vec<(
        yunta_domain::id::ProviderId,
        yunta_domain::config::LoadsPolicy,
    )>,
}

/// One issue of the launch value as the preflight reports it: the issue's code, message and fix
/// for its reader, under the provider whose session it stops. An issue of a trusted layer's key
/// is that key's ([`host_key_preflight_issue`]). An issue the organization's policy states is the
/// policy's refusal under the issue's code: nothing on this machine fixes it.
fn launch_preflight_issue(
    provider: &yunta_domain::id::ProviderId,
    issue: &LaunchIssue,
    is_remote: bool,
) -> PreflightIssue {
    if let Some(reported) = host_key_preflight_issue(issue, is_remote) {
        return reported;
    }
    if issue.stated_by_policy() {
        return PreflightIssue {
            kind: PreflightIssueKind::PolicyDenied {
                rule: issue.code().to_string(),
            },
            message: issue.message(is_remote),
            fix: issue.fix(is_remote),
            remediation: None,
        };
    }
    PreflightIssue {
        kind: PreflightIssueKind::Provider {
            provider: provider.to_string(),
            issue: issue.code().to_string(),
            binary: match issue {
                LaunchIssue::Provider {
                    issue: ProviderIssue::BinaryNotFound { binary, .. },
                } if !is_remote => Some(binary.clone()),
                _ => None,
            },
        },
        message: issue.message(is_remote),
        fix: issue.fix(is_remote),
        remediation: Some(RemediationAction::CheckProviders),
    }
}

/// An `issue` of a key of the trusted layers that stops every launch reading it, the trust store's
/// or a secret's, as the preflight reports it: the key at fault (`network.ca_bundle`,
/// `secrets.<NAME>`) with the issue's own message and fix. `None` for an issue of one provider's
/// launch.
fn host_key_preflight_issue(issue: &LaunchIssue, is_remote: bool) -> Option<PreflightIssue> {
    let path = match issue {
        LaunchIssue::TrustStore { .. } => "network.ca_bundle".to_string(),
        LaunchIssue::Secret {
            issue: SecretIssue::Undeclared { name } | SecretIssue::Unresolved { name, .. },
        } => format!("secrets.{name}"),
        LaunchIssue::ConfigLayer { .. }
        | LaunchIssue::Provider { .. }
        | LaunchIssue::NetworkCeiling { .. }
        | LaunchIssue::Redacted { .. } => return None,
    };
    Some(PreflightIssue {
        kind: PreflightIssueKind::ConfigInvalid {
            scope: if is_remote { "server" } else { "effective" }.to_string(),
            path,
            line: None,
            column: None,
        },
        message: issue.message(is_remote),
        fix: issue.fix(is_remote),
        remediation: (!is_remote).then_some(RemediationAction::CheckProviders),
    })
}

/// A declared loopback gateway nothing answers at, as the preflight's gateway step reports it.
fn gateway_unavailable_issue(
    provider: &yunta_domain::id::ProviderId,
    origin: &str,
    is_remote: bool,
) -> PreflightIssue {
    let (message, fix) = if is_remote {
        (
            format!(
                "the loopback gateway of provider `{provider}` is not reachable on this server"
            ),
            "contact a server administrator to start or repair the configured gateway".to_string(),
        )
    } else {
        (
            format!(
                "the loopback gateway of provider `{provider}` ({origin}) refused connection or timed out"
            ),
            format!(
                "start the local gateway listener at {origin} or update `providers.{provider}.gateway` in your configuration"
            ),
        )
    };
    PreflightIssue {
        kind: PreflightIssueKind::GatewayUnavailable {
            provider: provider.to_string(),
        },
        message,
        fix,
        remediation: Some(RemediationAction::CheckProviders),
    }
}

/// The gateway a provider's status shows, from the launch value: how its network finds the
/// gateway (or, when the network does not resolve, the gateway the profile declares), its state
/// from the value's issues, and its origin when the URL needs no host source. A remote reader
/// does not see the built-in gateway's loopback origin.
fn provider_gateway_status(
    declared: Option<&yunta_domain::config::ProviderGateway>,
    network: Option<&Result<yunta_providers::launch::CheckedNetwork, Vec<ProviderIssue>>>,
    issues: &[LaunchIssue],
    origin: impl FnOnce() -> Option<String>,
    is_remote: bool,
) -> Option<ProviderGatewayStatusView> {
    use yunta_domain::launch::GatewaySource;
    use yunta_protocol::views::GatewayStatusState;

    let (source, access) = match network {
        Some(Ok(network)) => network.gateway?,
        _ => {
            let gateway = declared?;
            let source = match gateway.url {
                yunta_domain::config::GatewayUrl::Literal(_) => GatewaySource::Literal,
                _ => GatewaySource::Dynamic,
            };
            (source, gateway.access)
        }
    };
    let provider_issues = || {
        issues.iter().filter_map(|issue| match issue {
            LaunchIssue::Provider { issue } => Some(issue),
            _ => None,
        })
    };
    let state =
        if provider_issues().any(|issue| matches!(issue, ProviderIssue::GatewayDenied { .. })) {
            GatewayStatusState::PolicyDenied
        } else if provider_issues().any(|issue| {
            matches!(
                issue,
                ProviderIssue::GatewayInvalid { .. }
                    | ProviderIssue::GatewayUrlInvalid { .. }
                    | ProviderIssue::GatewayPortDenied { .. }
                    | ProviderIssue::ProjectBypassesGateway { .. }
            )
        }) {
            GatewayStatusState::Invalid
        } else if source == GatewaySource::Dynamic {
            GatewayStatusState::Dynamic
        } else {
            GatewayStatusState::Configured
        };
    let origin = match source {
        GatewaySource::Dynamic => None,
        GatewaySource::Builtin if is_remote => None,
        GatewaySource::Builtin | GatewaySource::Literal => origin(),
    };
    Some(ProviderGatewayStatusView {
        builtin: source == GatewaySource::Builtin,
        origin,
        access,
        state,
    })
}

fn provider_bindings(cfg: &HostConfig) -> impl Iterator<Item = ProviderBinding<'_>> {
    let builtins = KnownCli::ALL.iter().filter_map(|&cli| {
        if cfg.cli_gateway_bindings.contains_key(&cli) {
            return None;
        }
        Some(ProviderBinding {
            id: builtin_key(cfg, cli)?,
            cli: Some(cli),
            configured: None,
        })
    });
    builtins.chain(cfg.providers.iter().map(|(id, profile)| ProviderBinding {
        id: id.as_str(),
        cli: profile.cli,
        configured: Some((id, profile)),
    }))
}

fn provider_key<'a>(config: &'a HostConfig, provider: &'a yunta_domain::id::ProviderId) -> &'a str {
    if config.providers.contains_key(provider) {
        return provider.as_str();
    }
    if let Some(cli) = KnownCli::lookup(provider.as_str()) {
        if let Some(yunta_domain::config::CliGatewayResolution::Unique {
            provider: bound, ..
        }) = config.cli_gateway_bindings.get(&cli)
        {
            return bound.as_str();
        }
        if let Some(key) = builtin_key(config, cli) {
            return key;
        }
    }
    provider.as_str()
}

/// Lists every built-in CLI as unavailable with the diagnostic of a host config that does not
/// resolve, so no discovery probe launches with part of one.
fn host_config_unresolved_catalogs(
    err: &ProtocolError,
    is_remote: bool,
) -> Vec<ProviderModelCatalogView> {
    let note = Some(err.fix.clone());
    let note = if is_remote {
        sanitize_remote_discovery_note(note)
    } else {
        note
    };
    provider_bindings(&HostConfig::default())
        .map(|binding| ProviderModelCatalogView {
            provider: binding.id.to_string(),
            source: ModelDiscoverySource::Unavailable,
            supports_auto: binding.cli.is_none_or(|cli| cli.profile().supports_auto),
            default_model: None,
            models: Vec::new(),
            note: note.clone(),
        })
        .collect()
}

fn sanitize_remote_discovery_note(note: Option<String>) -> Option<String> {
    let raw = note?;
    let safe_static = matches!(
        raw.as_str(),
        "codex CLI binary not found on PATH"
            | "live Codex discovery is cached on demand by local or admin callers"
            | "models are observed automatically when an ACP session opens"
            | "models are observed automatically when a Codex session opens"
            | "no permitted Codex discovery hosts under active organization policy"
            | "codex returned an empty model list"
    );
    if safe_static {
        Some(raw)
    } else {
        Some("live model discovery is currently unavailable on this server".to_string())
    }
}

fn validate_policy_for_run(
    wf: &Workflow,
    cfg: &Config,
    workflows: &WorkflowStore,
    allow_person: bool,
    external_sandbox: bool,
    policy: &OrgPolicy,
) -> Result<(), ProtocolError> {
    validate_policy_for_run_with_recorded(
        wf,
        cfg,
        workflows,
        allow_person,
        external_sandbox,
        policy,
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        CeilingCheck::Refuse,
    )
}

/// Where a policy check meets what the organization's `network.ceiling` forbids.
/// Not `network.hosts_deny`: a denied host is refused wherever the policy is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CeilingCheck {
    /// Refuse the request: a run's start, a preflight, an ingested work item.
    Refuse,
    /// Leave it to each launch of a run that already started: the policy can change while the
    /// run lives, and a launch the ceiling forbids fails its step with the ceiling's issue,
    /// which a person repairs and retries, instead of stopping the run.
    AtLaunch,
}

#[allow(clippy::too_many_arguments)]
fn validate_policy_for_run_with_recorded(
    wf: &Workflow,
    cfg: &Config,
    workflows: &WorkflowStore,
    allow_person: bool,
    external_sandbox: bool,
    policy: &OrgPolicy,
    recorded_calls_by_path: &BTreeMap<NodePath, Workflow>,
    recorded_calls: &BTreeMap<String, Workflow>,
    runner_overrides: &BTreeMap<String, RunnerName>,
    root_call_prefix: Option<&NodePath>,
    ceiling: CeilingCheck,
) -> Result<(), ProtocolError> {
    use yunta_domain::policy::NetworkCeiling;
    use yunta_domain::workflow::NetworkSpec;

    let is_remote = !allow_person;
    for runner_name in runner_overrides.values() {
        validate_runner_override_against_policy(runner_name.as_str(), cfg, policy, is_remote)?;
    }

    if policy.sandbox_external_forbid && external_sandbox {
        return Err(ProtocolError::new(
            ErrorCode::Refused,
            Some("policy_sandbox_external"),
            "organization policy forbids running on a machine declaring `sandbox: external`",
        ));
    }

    for req_guard in &policy.guards_required {
        let in_guards = cfg
            .run
            .guards
            .iter()
            .any(|g| g.as_str() == req_guard.as_str());
        let in_cmds = cfg
            .run
            .commands
            .keys()
            .any(|k| k.as_str() == req_guard.as_str());
        if !in_guards || !in_cmds {
            return Err(ProtocolError::new(
                ErrorCode::Refused,
                Some("policy_guards_required"),
                format!(
                    "organization policy requires guard `{req_guard}` to be declared in `guards:` and `commands:`"
                ),
            ));
        }
    }

    // Collect all transitively reachable workflows (`NodeKind::Call`), enforcing
    // `cfg.limits.call_depth` before enqueueing descendants and deduplicating `(target, depth)`
    // states whenever no path-specific override or recorded call targets that subtree.
    let mut reachable_wfs: Vec<Workflow> = Vec::new();
    {
        let start_depth = root_call_prefix.map_or(0u32, |p| {
            u32::try_from(p.as_str().split('/').count()).unwrap_or(u32::MAX)
        });
        let has_path_specific_state = |path: &NodePath| -> bool {
            let prefix = format!("{}/", path.as_str());
            recorded_calls_by_path
                .keys()
                .any(|p| p == path || p.strip_prefix(path).is_some())
                || runner_overrides.keys().any(|k| {
                    let t = k.trim();
                    t != "*" && t != "default" && (t == path.as_str() || t.starts_with(&prefix))
                })
        };
        let mut wf_queue: std::collections::VecDeque<(
            Option<NodePath>,
            Workflow,
            Vec<String>,
            u32,
        )> = std::collections::VecDeque::from([(
            root_call_prefix.cloned(),
            wf.clone(),
            Vec::new(),
            start_depth,
        )]);
        let mut visited_states: BTreeSet<(Option<NodePath>, String, u32)> = BTreeSet::new();
        while let Some((cur_prefix, cur_wf, stack, cur_depth)) = wf_queue.pop_front() {
            for (nid, node) in &cur_wf.nodes {
                if let NodeKind::Call(c) = &node.kind {
                    let target = c.workflow.as_str().to_string();
                    if stack.contains(&target) {
                        continue;
                    }
                    let next_depth = cur_depth.saturating_add(1);
                    if next_depth > cfg.run.limits.call_depth {
                        return Err(ProtocolError::invalid(
                            "call_depth_exceeded",
                            format!(
                                "workflow `call` depth {next_depth} exceeds `limits.call_depth` ({})",
                                cfg.run.limits.call_depth
                            ),
                        ));
                    }
                    let child_path = match &cur_prefix {
                        Some(p) => p.join(nid),
                        None => NodePath::from_node(nid),
                    };
                    let state_key = if has_path_specific_state(&child_path) {
                        (Some(child_path.clone()), target.clone(), next_depth)
                    } else {
                        (None, target.clone(), next_depth)
                    };
                    if visited_states.insert(state_key) {
                        let mut sub_wf = if let Some(rec_wf) =
                            recorded_calls_by_path.get(&child_path)
                        {
                            rec_wf.clone()
                        } else if let Ok((_, disk_wf, _)) =
                            workflows.get_with_path_scoped(&target, None, allow_person)
                        {
                            disk_wf
                        } else if let Some(rec_wf) = recorded_calls.get(&target) {
                            rec_wf.clone()
                        } else {
                            workflows
                                .get_with_path_scoped(&target, None, allow_person)
                                .map_err(|err| {
                                    ProtocolError::refused(
                                        "policy_unresolved_call",
                                        format!(
                                            "cannot evaluate organization policy for called workflow `{target}`: {}",
                                            err.fix
                                        ),
                                    )
                                })?
                                .1
                        };
                        if !runner_overrides.is_empty() {
                            let mut dummy_gates = BTreeMap::new();
                            apply_call_overrides_raw(
                                &mut sub_wf,
                                &mut dummy_gates,
                                &child_path,
                                false,
                                runner_overrides,
                                &cfg.run,
                            )?;
                        }
                        let mut next_stack = stack.clone();
                        next_stack.push(target);
                        wf_queue.push_back((Some(child_path), sub_wf, next_stack, next_depth));
                    }
                }
            }
            reachable_wfs.push(cur_wf);
        }
    }

    // Enforce `providers_allow`, `models_allow`, and gateway organization policies transitively
    // across all workflow nodes, `NodeKind::Call` target workflows, and `RunnerConfig.fallback` chains.
    {
        let mut runner_queue: std::collections::VecDeque<String> =
            std::collections::VecDeque::new();

        for cur_wf in &reachable_wfs {
            for node in cur_wf.nodes.values() {
                match &node.kind {
                    NodeKind::Agent(a) => {
                        if !a.runners.is_empty() {
                            for r in &a.runners {
                                runner_queue.push_back(r.to_string());
                            }
                        } else if let Some(rn) =
                            a.runner.as_ref().or(cur_wf.defaults.runner.as_ref())
                        {
                            runner_queue.push_back(rn.to_string());
                        } else if let Some(first) = cfg.run.runners.keys().next() {
                            runner_queue.push_back(first.to_string());
                        } else {
                            runner_queue.push_back(KnownCli::DEFAULT.profile().id.to_string());
                        }
                    }
                    NodeKind::Tasks(t) => {
                        if let Some(rn) = t.runner.as_ref().or(cur_wf.defaults.runner.as_ref()) {
                            runner_queue.push_back(rn.to_string());
                        } else if let Some(first) = cfg.run.runners.keys().next() {
                            runner_queue.push_back(first.to_string());
                        } else {
                            runner_queue.push_back(KnownCli::DEFAULT.profile().id.to_string());
                        }
                    }
                    NodeKind::Call(_)
                    | NodeKind::Command(_)
                    | NodeKind::Gate(_)
                    | NodeKind::PullRequest(_) => {}
                }
            }
        }

        let mut seen_runners: BTreeSet<String> = BTreeSet::new();
        while let Some(rn) = runner_queue.pop_front() {
            if !seen_runners.insert(rn.clone()) {
                continue;
            }
            if let Ok(rn_id) = RunnerName::parse(&rn) {
                if let Some(rc) = cfg.run.runners.get(&rn_id) {
                    for fb in &rc.fallback {
                        runner_queue.push_back(fb.to_string());
                    }
                    let effective_provider = cfg
                        .host
                        .resolve_provider_config(&rc.provider)
                        .ok()
                        .flatten()
                        .map(|(cid, _)| cid.as_str())
                        .unwrap_or(rc.provider.as_str());
                    if let Err((rule, msg)) =
                        policy.check_provider_and_model(effective_provider, rc.model.as_deref())
                    {
                        return Err(ProtocolError::new(ErrorCode::Refused, Some(rule), msg));
                    }
                    enforce_provider_gateway_policy(&rc.provider, cfg, policy, is_remote)?;
                    continue;
                }
            }
            // Bare-provider runner names (for example `--runner codex`) fail closed against policy.
            let bare_pid = yunta_domain::id::ProviderId::parse(&rn).ok();
            let effective_provider = bare_pid
                .as_ref()
                .and_then(|pid| cfg.host.resolve_provider_config(pid).ok().flatten())
                .map(|(cid, _)| cid.as_str())
                .unwrap_or(rn.as_str());
            if let Err((rule, msg)) = policy.check_provider_and_model(effective_provider, None) {
                return Err(ProtocolError::new(ErrorCode::Refused, Some(rule), msg));
            }
            if let Some(pid) = bare_pid {
                enforce_provider_gateway_policy(&pid, cfg, policy, is_remote)?;
            }
        }
    }

    for cur_wf in &reachable_wfs {
        for (node_id, node) in &cur_wf.nodes {
            let net = match &node.kind {
                NodeKind::Agent(a) => a.network.as_ref(),
                NodeKind::Tasks(t) => t.network.as_ref(),
                NodeKind::Command(c) => c.network.as_ref(),
                _ => None,
            };
            match net {
                Some(NetworkSpec::Open)
                    if ceiling == CeilingCheck::Refuse
                        && policy.network_ceiling != NetworkCeiling::Open =>
                {
                    return Err(ProtocolError::new(
                        ErrorCode::Refused,
                        Some("policy_network_ceiling"),
                        format!(
                            "node `{node_id}` declares `network: open`, which exceeds organization `network.ceiling`"
                        ),
                    ));
                }
                Some(NetworkSpec::Hosts(hosts)) => {
                    if ceiling == CeilingCheck::Refuse
                        && policy.network_ceiling == NetworkCeiling::None
                        && !hosts.is_empty()
                    {
                        return Err(ProtocolError::new(
                            ErrorCode::Refused,
                            Some("policy_network_ceiling"),
                            format!(
                                "node `{node_id}` declares extra network hosts, which exceeds organization `network.ceiling: none`"
                            ),
                        ));
                    }
                    for host in hosts {
                        if policy.is_host_denied(host) {
                            return Err(ProtocolError::new(
                                ErrorCode::Refused,
                                Some("policy_network_host_denied"),
                                format!(
                                    "node `{node_id}` requests host `{host}`, which is denied by organization policy"
                                ),
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    for (prov_id, pcfg) in &cfg.host.providers {
        let builtin = builtin_hosts(pcfg.cli);
        for host in &pcfg.hosts {
            let norm = normalize_dns_host(host).to_ascii_lowercase();
            if norm.is_empty() {
                continue;
            }
            if policy.is_host_denied(&norm) {
                return Err(ProtocolError::new(
                    ErrorCode::Refused,
                    Some("policy_network_host_denied"),
                    format!(
                        "provider `{prov_id}` declares host `{host}`, which is denied by organization policy"
                    ),
                ));
            }
            if ceiling == CeilingCheck::Refuse
                && policy.network_ceiling == NetworkCeiling::None
                && !builtin.contains(&norm)
            {
                return Err(ProtocolError::new(
                    ErrorCode::Refused,
                    Some("policy_network_ceiling"),
                    format!(
                        "provider `{prov_id}` declares custom host `{host}`, which exceeds organization `network.ceiling: none`"
                    ),
                ));
            }
        }
    }

    for (mcp_name, mcfg) in &cfg.run.mcp {
        for host in &mcfg.hosts {
            let norm = normalize_dns_host(host).to_ascii_lowercase();
            if norm.is_empty() {
                continue;
            }
            if ceiling == CeilingCheck::Refuse && policy.network_ceiling == NetworkCeiling::None {
                return Err(ProtocolError::new(
                    ErrorCode::Refused,
                    Some("policy_network_ceiling"),
                    format!(
                        "MCP server `{mcp_name}` declares host `{host}`, which exceeds organization `network.ceiling: none`"
                    ),
                ));
            }
            if policy.is_host_denied(&norm) {
                return Err(ProtocolError::new(
                    ErrorCode::Refused,
                    Some("policy_network_host_denied"),
                    format!(
                        "MCP server `{mcp_name}` declares host `{host}`, which is denied by organization policy"
                    ),
                ));
            }
        }
    }

    for (cmd_name, cspec) in &cfg.run.commands {
        if cspec.network.is_empty() {
            continue;
        }
        for host in &cspec.network {
            let norm = normalize_dns_host(host);
            if norm.is_empty() {
                continue;
            }
            if norm.eq_ignore_ascii_case("open") {
                if ceiling == CeilingCheck::Refuse && policy.network_ceiling != NetworkCeiling::Open
                {
                    return Err(ProtocolError::new(
                        ErrorCode::Refused,
                        Some("policy_network_ceiling"),
                        format!(
                            "command `{cmd_name}` declares `network: open`, which exceeds organization `network.ceiling`"
                        ),
                    ));
                }
                continue;
            }
            if ceiling == CeilingCheck::Refuse && policy.network_ceiling == NetworkCeiling::None {
                return Err(ProtocolError::new(
                    ErrorCode::Refused,
                    Some("policy_network_ceiling"),
                    format!(
                        "command `{cmd_name}` declares extra network hosts, which exceeds organization `network.ceiling: none`"
                    ),
                ));
            }
            if policy.is_host_denied(norm) {
                return Err(ProtocolError::new(
                    ErrorCode::Refused,
                    Some("policy_network_host_denied"),
                    format!(
                        "command `{cmd_name}` requests host `{host}`, which is denied by organization policy"
                    ),
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn builtin_hosts(cli: Option<KnownCli>) -> BTreeSet<String> {
    cli.map(|cli| {
        cli.profile()
            .hosts
            .iter()
            .map(|h| normalize_dns_host(h).to_ascii_lowercase())
            .filter(|h| !h.is_empty())
            .collect()
    })
    .unwrap_or_default()
}

/// What a person can do about a runner the organization's policy refuses.
pub(crate) const POLICY_REFUSAL_FIX: &str =
    "update runner/provider configuration or contact an organization administrator";

pub(crate) fn validate_runner_override_against_policy(
    runner_name: &str,
    cfg: &Config,
    policy: &OrgPolicy,
    is_remote: bool,
) -> Result<(), ProtocolError> {
    let mut queue = std::collections::VecDeque::from([runner_name.to_string()]);
    let mut seen: BTreeSet<String> = BTreeSet::new();
    while let Some(rn) = queue.pop_front() {
        if !seen.insert(rn.clone()) {
            continue;
        }
        if let Ok(rn_id) = RunnerName::parse(&rn) {
            if let Some(rc) = cfg.run.runners.get(&rn_id) {
                for fb in &rc.fallback {
                    queue.push_back(fb.to_string());
                }
                let effective_provider = cfg
                    .host
                    .resolve_provider_config(&rc.provider)
                    .ok()
                    .flatten()
                    .map(|(cid, _)| cid.as_str())
                    .unwrap_or(rc.provider.as_str());
                if let Err((rule, msg)) =
                    policy.check_provider_and_model(effective_provider, rc.model.as_deref())
                {
                    return Err(ProtocolError::new(ErrorCode::Refused, Some(rule), msg));
                }
                enforce_provider_gateway_policy(&rc.provider, cfg, policy, is_remote)?;
                continue;
            }
        }
        let bare_pid = yunta_domain::id::ProviderId::parse(&rn).ok();
        let effective_provider = bare_pid
            .as_ref()
            .and_then(|pid| cfg.host.resolve_provider_config(pid).ok().flatten())
            .map(|(cid, _)| cid.as_str())
            .unwrap_or(rn.as_str());
        if let Err((rule, msg)) = policy.check_provider_and_model(effective_provider, None) {
            return Err(ProtocolError::new(ErrorCode::Refused, Some(rule), msg));
        }
        if let Some(pid) = bare_pid {
            enforce_provider_gateway_policy(&pid, cfg, policy, is_remote)?;
        }
    }
    Ok(())
}

fn enforce_provider_gateway_policy(
    pid: &yunta_domain::id::ProviderId,
    cfg: &Config,
    policy: &OrgPolicy,
    is_remote: bool,
) -> Result<(), ProtocolError> {
    if let Ok(Some((cid, pcfg))) = cfg.host.resolve_provider_config(pid) {
        if let Some(ref gw) = pcfg.gateway {
            let parsed = match &gw.url {
                yunta_domain::config::GatewayUrl::Literal(raw) => {
                    yunta_domain::config::parse_and_validate_gateway_url(raw, gw.access).ok()
                }
                _ => None,
            };
            crate::exec_loop::gateway::evaluate_gateway_policy(
                cid.as_str(),
                gw,
                pcfg.source_scope,
                parsed.as_ref(),
                policy,
                is_remote,
            )?;
        }
    }
    Ok(())
}

/// Puts what the configuration says now into the view of a failure decision that lists
/// `rebind`: whether `rebind` is offered and why not, the words of `retry` when it is, and the
/// drift a screen paints.
fn show_live_drift(view: &mut DecisionView, state: &RunState, drift: LiveDrift) {
    let offered = drift.refusal.is_none();
    for entry in &mut view.menu {
        match entry.option.as_str() {
            "rebind" => {
                entry.offered = offered;
                entry.not_offered_reason =
                    drift.refusal.as_ref().map(|refusal| refusal.fix.clone());
            }
            "retry" if offered => {
                entry.label = Some(yunta_domain::drift::RETRY_AS_IT_WAS_LABEL.to_string());
            }
            _ => {}
        }
    }
    if drift.change.is_empty() && drift.frozen.is_empty() {
        return;
    }
    view.config_drift = Some(yunta_protocol::views::ConfigDriftView {
        heading: yunta_domain::drift::heading(drift.defined_in),
        runners: drift
            .change
            .iter()
            .map(|(runner, to)| runner_change_view(runner, state.config.runners.get(runner), to))
            .collect(),
        kept: yunta_domain::drift::kept(&drift.frozen, !drift.change.is_empty()),
    });
}

/// Puts the grant a cap decision offers now into its view: the amount and the words of `grant`,
/// or, when the grant would be refused, why it is withheld.
fn show_offered_grant(view: &mut DecisionView, offered: Result<GrantProposal, ProtocolError>) {
    for entry in view
        .menu
        .iter_mut()
        .filter(|e| e.option.as_str() == "grant")
    {
        match &offered {
            Ok(proposal) => {
                entry.label = Some(proposal.label());
                entry.grant = Some(GrantProposalView::from(proposal));
            }
            Err(refusal) => {
                entry.offered = false;
                entry.not_offered_reason = Some(refusal.fix.clone());
            }
        }
    }
}

/// One runner row a screen paints: the definition the run has, or had, beside the one `rebind`
/// applies, or applied.
fn runner_change_view(
    runner: &RunnerName,
    from: Option<&RunnerConfig>,
    to: &RunnerConfig,
) -> RunnerChangeView {
    RunnerChangeView {
        runner: runner.clone(),
        from: from.map(RunnerConfig::label),
        to: to.label(),
    }
}

fn gateway_issue_to_protocol_error(
    issue: yunta_domain::config::ConfigGatewayIssue,
) -> ProtocolError {
    let code = if issue.rule == "config_project_provider_bypasses_gateway" {
        ErrorCode::Refused
    } else {
        ErrorCode::Invalid
    };
    let detail = format!("{}: {}", issue.message, issue.fix);
    ProtocolError::new(code, Some(issue.rule), detail)
}

fn validate_runner_override_gateways(
    cfg: &Config,
    runner_override: Option<&RunnerName>,
) -> Result<(), ProtocolError> {
    if let Some(ovr) = runner_override {
        let set = BTreeSet::from([ovr.clone()]);
        yunta_domain::config::validate_effective_config_gateways(cfg, Some(&set))
            .map_err(gateway_issue_to_protocol_error)?;
    } else if let Some(v) = cfg
        .host
        .gateway_violations
        .iter()
        .find(|v| v.project_scoped)
    {
        return Err(ProtocolError::refused(&v.rule, v.message.clone()));
    }
    Ok(())
}

/// What the start's gateway check refuses a start with, and whose it is to repair.
struct StartGatewayRefusal {
    issue: yunta_domain::config::ConfigGatewayIssue,
    /// Whether the runners the nodes use pass the check, so the issue is of a runner only the
    /// request's overrides name, one no node takes. Otherwise the configuration is what to
    /// repair.
    the_requests: bool,
}

/// The gateway check a start of `wf` under `cfg` makes: the gateways of the runners the nodes
/// name in the workflows `wf` reaches with `overrides` applied, every node counted whatever the
/// run's inputs, then of every runner `overrides` names, a node's or not. The start is refused
/// with the first issue, and the launch preflight reports that issue.
fn validate_start_gateways(
    wf: &Workflow,
    cfg: &Config,
    workflows: &WorkflowStore,
    allow_person: bool,
    overrides: &BTreeMap<String, RunnerName>,
) -> Result<Vec<Workflow>, StartGatewayRefusal> {
    let reachable =
        collect_reachable_workflows_for_gateways(wf, cfg, workflows, allow_person, overrides);
    let mut runners = collect_referenced_runners_for_workflows(&reachable, cfg);
    let check = |runners: &BTreeSet<RunnerName>, the_requests| {
        yunta_domain::config::validate_effective_config_gateways(cfg, Some(runners)).map_err(
            |issue| StartGatewayRefusal {
                issue,
                the_requests,
            },
        )
    };
    check(&runners, false)?;
    runners.extend(overrides.values().cloned());
    check(&runners, true)?;
    Ok(reachable)
}

/// Whether the provider names `a` and `b` are one provider under `cfg`: equal, or a bare CLI
/// and the one gateway-bound profile it resolves to.
fn same_provider(cfg: &Config, a: &str, b: &str) -> bool {
    let canonical = |name: &str| {
        yunta_domain::id::ProviderId::parse(name)
            .ok()
            .and_then(|id| {
                cfg.host
                    .resolve_provider_config(&id)
                    .ok()
                    .flatten()
                    .map(|(canonical, _)| canonical.to_string())
            })
            .unwrap_or_else(|| name.to_string())
    };
    a == b || canonical(a) == canonical(b)
}

/// Whether `a` and `b` name one provider profile under `cfg`: the same name, a bare CLI and the
/// profile it resolves to, or the name a lower layer gave that CLI, which gets a copy of the
/// profile.
fn same_profile(cfg: &Config, a: &ProviderId, b: &ProviderId) -> bool {
    let profile = |id: &ProviderId| {
        let found = cfg.host.resolve_provider_config(id).ok().flatten();
        found.map(|(_, profile)| profile)
    };
    a == b || profile(a).is_some_and(|own| profile(b) == Some(own))
}

fn collect_reachable_workflows_for_gateways(
    wf: &Workflow,
    cfg: &Config,
    workflows: &WorkflowStore,
    allow_person: bool,
    runner_overrides: &BTreeMap<String, RunnerName>,
) -> Vec<Workflow> {
    let mut reachable = Vec::new();
    let mut q: std::collections::VecDeque<(Option<NodePath>, Workflow, Vec<String>, u32)> =
        std::collections::VecDeque::from([(None, wf.clone(), Vec::new(), 0)]);
    let mut visited: BTreeSet<(Option<NodePath>, String, u32)> = BTreeSet::new();
    while let Some((cur_prefix, cur_wf, stack, cur_depth)) = q.pop_front() {
        for (nid, node) in &cur_wf.nodes {
            if let NodeKind::Call(c) = &node.kind {
                let target = c.workflow.as_str().to_string();
                if stack.contains(&target) {
                    continue;
                }
                let next_depth = cur_depth.saturating_add(1);
                if next_depth > cfg.run.limits.call_depth {
                    continue;
                }
                let child_path = match &cur_prefix {
                    Some(p) => p.join(nid),
                    None => NodePath::from_node(nid),
                };
                if visited.insert((Some(child_path.clone()), target.clone(), next_depth)) {
                    if let Ok((_, mut sub_wf, _)) =
                        workflows.get_with_path_scoped(&target, None, allow_person)
                    {
                        if !runner_overrides.is_empty() {
                            let mut dummy_gates = BTreeMap::new();
                            // best-effort: apply scoped overrides for gateway reachability checks.
                            let _ = apply_call_overrides_raw(
                                &mut sub_wf,
                                &mut dummy_gates,
                                &child_path,
                                false,
                                runner_overrides,
                                &cfg.run,
                            );
                        }
                        let mut next_stack = stack.clone();
                        next_stack.push(target);
                        q.push_back((Some(child_path), sub_wf, next_stack, next_depth));
                    }
                }
            }
        }
        reachable.push(cur_wf);
    }
    reachable
}

fn collect_referenced_runners_for_workflows(
    reachable_wfs: &[Workflow],
    cfg: &Config,
) -> BTreeSet<RunnerName> {
    let mut out = BTreeSet::new();
    let default_seed = || -> Option<RunnerName> {
        cfg.run
            .runners
            .keys()
            .next()
            .cloned()
            .or_else(|| RunnerName::parse(KnownCli::DEFAULT.profile().id).ok())
    };
    for cur_wf in reachable_wfs {
        for node in cur_wf.nodes.values() {
            match &node.kind {
                NodeKind::Agent(a) => {
                    if !a.runners.is_empty() {
                        for r in &a.runners {
                            out.insert(r.clone());
                        }
                    } else if let Some(rn) = a.runner.as_ref().or(cur_wf.defaults.runner.as_ref()) {
                        out.insert(rn.clone());
                    } else if let Some(seed) = default_seed() {
                        out.insert(seed);
                    }
                }
                NodeKind::Tasks(t) => {
                    if let Some(rn) = t.runner.as_ref().or(cur_wf.defaults.runner.as_ref()) {
                        out.insert(rn.clone());
                    } else if let Some(seed) = default_seed() {
                        out.insert(seed);
                    }
                }
                NodeKind::Call(_)
                | NodeKind::Command(_)
                | NodeKind::Gate(_)
                | NodeKind::PullRequest(_) => {}
            }
        }
    }
    out
}

fn enforce_ask_floor(
    wf: &mut Workflow,
    given_gates: &mut BTreeMap<yunta_domain::id::GateId, OptionId>,
    policy: &OrgPolicy,
) {
    use yunta_domain::config::AskPolicy;

    if policy.no_self_approval {
        given_gates.clear();
        for node in wf.nodes.values_mut() {
            if let NodeKind::Gate(gate) = &mut node.kind {
                if gate.external.is_none() {
                    gate.ask = Some(AskPolicy::Always);
                }
            }
        }
    }
    for gate_name in &policy.ask_floor {
        if let Ok(gate_id) = yunta_domain::id::GateId::parse(gate_name) {
            given_gates.remove(&gate_id);
        }
        if let Ok(node_id) = NodeId::parse(gate_name) {
            if let Some(node) = wf.nodes.get_mut(&node_id) {
                if let NodeKind::Gate(gate) = &mut node.kind {
                    gate.ask = Some(AskPolicy::Always);
                }
            }
        }
    }
}

/// What adoption level 0 (`repro_only`) refuses in a workflow before it runs: a node that edits
/// files where the run may not reach beyond the configured test paths.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AdoptionRefusal {
    /// The configuration names no `workspace.test_paths`, so `node` has nowhere it may edit.
    TestPathsRequired { node: NodeId, what: EditingNode },
    /// `node` edits without `scope: test_paths`.
    ScopeTestPaths { node: NodeId, what: EditingNode },
}

/// A kind of node that edits files, as adoption level 0 holds it back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditingNode {
    /// An agent node with `permissions: edit`.
    Agent,
    /// A tasks node, whose workers edit.
    Tasks,
    /// A command node with `permissions: edit`.
    Command,
}

impl std::fmt::Display for EditingNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Agent => "edit node",
            Self::Tasks => "tasks node",
            Self::Command => "edit command node",
        })
    }
}

impl AdoptionRefusal {
    /// The rule a start is refused with.
    const fn rule(&self) -> &'static str {
        match self {
            Self::TestPathsRequired { .. } => "adoption_level_0_test_paths_required",
            Self::ScopeTestPaths { .. } => "adoption_level_0_scope_test_paths",
        }
    }

    fn message(&self) -> String {
        match self {
            Self::TestPathsRequired { node, what } => format!(
                "Adoption Level 0 (repro_only) requires non-empty `workspace.test_paths` before running {what} `{node}`"
            ),
            Self::ScopeTestPaths { node, what } => format!(
                "Adoption Level 0 (repro_only) requires `scope: test_paths` on {what} `{node}`"
            ),
        }
    }

    /// What the person changes so the level lets the node run.
    fn fix(&self) -> String {
        match self {
            Self::TestPathsRequired { node, .. } => format!(
                "list the paths node `{node}` may edit under `workspace.test_paths` in the configuration"
            ),
            Self::ScopeTestPaths { node, .. } => {
                format!("set `scope: test_paths` on node `{node}` in the workflow")
            }
        }
    }

    /// The refusal as the preflight reports it, with a hint at what to edit.
    fn preflight_issue(&self, workflow: &str) -> PreflightIssue {
        let remediation = match self {
            Self::TestPathsRequired { .. } => RemediationAction::EditConfig {
                scope: "project".to_string(),
            },
            Self::ScopeTestPaths { .. } => RemediationAction::InspectWorkflow {
                workflow: workflow.to_string(),
            },
        };
        PreflightIssue {
            kind: PreflightIssueKind::PolicyDenied {
                rule: self.rule().to_string(),
            },
            message: self.message(),
            fix: self.fix(),
            remediation: Some(remediation),
        }
    }
}

impl From<AdoptionRefusal> for ProtocolError {
    fn from(refusal: AdoptionRefusal) -> Self {
        Self::refused(refusal.rule(), refusal.message())
    }
}

/// Why a start does not run its workflow as it would start it.
enum WorkflowRefusal {
    /// The adoption level in force refuses a node.
    Adoption(AdoptionRefusal),
    /// The workflow fails its check once the policy's floor and the adoption level apply.
    Check(Vec<yunta_domain::check::CheckDiagnostic>),
}

impl From<WorkflowRefusal> for ProtocolError {
    fn from(refusal: WorkflowRefusal) -> Self {
        match refusal {
            WorkflowRefusal::Adoption(refusal) => refusal.into(),
            WorkflowRefusal::Check(diags) => Self::invalid(
                "workflow_check",
                diags
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; "),
            ),
        }
    }
}

/// Enforces gradual adoption rules directly on a workflow AST before execution:
/// - Level 0 (`ReproOnly`): every edit agent node must use `scope: test_paths`, and any
///   editing workflow requires non-empty `workspace.test_paths`.
/// - Levels 0–1 (`<= GuardedUnproven`): raises `ask` to `Always` on every non-`external`
///   gate showing `tasks` or `changes` (leaving `external` gates untouched).
fn enforce_adoption_level_on_workflow(
    wf: &mut Workflow,
    given_gates: &mut BTreeMap<yunta_domain::id::GateId, OptionId>,
    cfg: &RunConfig,
    level: AdoptionLevel,
    ctx: &yunta_domain::check::CheckContext,
) -> Result<(), AdoptionRefusal> {
    use yunta_domain::config::AskPolicy;
    use yunta_domain::workflow::{PermissionsMode, ReadKind, ScopeSpec};

    if level == AdoptionLevel::ReproOnly {
        let no_test_paths = cfg.workspace.test_paths.is_empty();
        for (nid, step) in &wf.nodes {
            let node = nid.clone();
            match &step.kind {
                NodeKind::Agent(agent) if agent.permissions == PermissionsMode::Edit => {
                    let what = EditingNode::Agent;
                    if no_test_paths {
                        return Err(AdoptionRefusal::TestPathsRequired { node, what });
                    }
                    if !matches!(agent.scope, Some((_, ScopeSpec::TestPaths))) {
                        return Err(AdoptionRefusal::ScopeTestPaths { node, what });
                    }
                }
                NodeKind::Tasks(_) if no_test_paths => {
                    return Err(AdoptionRefusal::TestPathsRequired {
                        node,
                        what: EditingNode::Tasks,
                    });
                }
                NodeKind::Command(cmd) if cmd.permissions == PermissionsMode::Edit => {
                    let what = EditingNode::Command;
                    if no_test_paths {
                        return Err(AdoptionRefusal::TestPathsRequired { node, what });
                    }
                    if !matches!(cmd.scope, Some((_, ScopeSpec::TestPaths))) {
                        return Err(AdoptionRefusal::ScopeTestPaths { node, what });
                    }
                }
                _ => {}
            }
        }
    }

    if level <= AdoptionLevel::GuardedUnproven {
        let task_doc_outputs: BTreeSet<(NodeId, yunta_domain::id::OutputName)> = wf
            .nodes
            .iter()
            .flat_map(|(nid, node)| {
                let child_path = match &ctx.call_path_prefix {
                    Some(prefix) => prefix.join(nid),
                    None => NodePath::from_node(nid),
                };
                yunta_domain::check::resolve_node_outputs_in_context(
                    node,
                    Some(&child_path),
                    ctx,
                    cfg.limits.call_depth,
                )
                .into_iter()
                .filter(|(_, ty)| {
                    *ty == yunta_domain::workflow::OutputType::Document(
                        yunta_domain::document::DocumentKind::Tasks,
                    )
                })
                .map(move |(out, _)| (nid.clone(), out))
            })
            .collect();
        let task_doc_inputs: BTreeSet<yunta_domain::id::InputName> = wf
            .inputs
            .iter()
            .filter(|(_, def)| {
                def.kind
                    == yunta_domain::workflow::InputType::Document(
                        yunta_domain::document::DocumentKind::Tasks,
                    )
            })
            .map(|(name, _)| name.clone())
            .collect();
        for (nid, node) in &mut wf.nodes {
            if let NodeKind::Gate(gate) = &mut node.kind {
                if gate.external.is_some() {
                    continue;
                }
                let shows_tasks_or_changes = gate.shows.iter().any(|r| match &r.kind {
                    ReadKind::Changes => true,
                    ReadKind::NodeOutput {
                        node: prod, output, ..
                    } => {
                        output.as_str() == "tasks"
                            || task_doc_outputs.contains(&(prod.clone(), output.clone()))
                    }
                    ReadKind::Input { name, .. } => task_doc_inputs.contains(name),
                    _ => false,
                });
                if shows_tasks_or_changes {
                    gate.ask = Some(AskPolicy::Always);
                    if let Ok(gid) = yunta_domain::id::GateId::parse(nid.as_str()) {
                        given_gates.remove(&gid);
                    }
                }
            }
        }
    }
    Ok(())
}

fn resolve_question_answers(
    doc: &yunta_domain::document::QuestionsDocument,
    provided: &BTreeMap<String, Value>,
) -> Result<BTreeMap<String, Value>, ProtocolError> {
    let known_ids: BTreeSet<&str> = doc.questions.iter().map(|q| q.id.as_str()).collect();
    for key in provided.keys() {
        if !known_ids.contains(key.as_str()) {
            return Err(ProtocolError::invalid(
                "unknown_question",
                format!("answer key `{key}` does not match any question in this decision"),
            ));
        }
    }

    let mut resolved = BTreeMap::new();
    for q in &doc.questions {
        let qid = q.id.as_str();
        let raw = provided
            .get(qid)
            .filter(|v| !v.is_null() && !matches!(v, Value::String(s) if s.trim().is_empty()));
        let value = match raw {
            Some(v) => validate_question_value(q, v)?,
            None => match q
                .assumes
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(assumed) => validate_question_value(q, &Value::String(assumed.to_string()))?,
                None if q.required => {
                    return Err(ProtocolError::invalid(
                        "missing_required_answer",
                        format!("required question `{qid}` was not answered"),
                    ));
                }
                None => continue,
            },
        };
        resolved.insert(qid.to_string(), value);
    }
    Ok(resolved)
}

fn validate_question_value(
    q: &yunta_domain::document::QuestionItem,
    raw: &Value,
) -> Result<Value, ProtocolError> {
    use yunta_domain::document::QuestionType;
    let qid = q.id.as_str();
    match q.kind {
        QuestionType::Bool => match raw {
            Value::Bool(b) => Ok(Value::Bool(*b)),
            Value::String(s) => match yunta_domain::document::parse_bool_answer(s) {
                Some(b) => Ok(Value::Bool(b)),
                None => Err(ProtocolError::invalid(
                    "invalid_answer",
                    format!("question `{qid}` expects a boolean (`true` or `false`), got `{s}`"),
                )),
            },
            other => Err(ProtocolError::invalid(
                "invalid_answer",
                format!("question `{qid}` expects a boolean (`true` or `false`), got `{other}`"),
            )),
        },
        QuestionType::Choice => {
            let Some(s) = raw.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return Err(ProtocolError::invalid(
                    "invalid_answer",
                    format!("question `{qid}` expects one of [{}]", q.values.join(", ")),
                ));
            };
            if !q.values.is_empty() && !q.values.iter().any(|v| v == s) {
                return Err(ProtocolError::invalid(
                    "invalid_answer",
                    format!(
                        "question `{qid}` must be one of [{}], got `{s}`",
                        q.values.join(", ")
                    ),
                ));
            }
            Ok(Value::String(s.to_string()))
        }
        QuestionType::Text => match raw {
            Value::String(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() && q.required {
                    return Err(ProtocolError::invalid(
                        "missing_required_answer",
                        format!("required question `{qid}` cannot be empty"),
                    ));
                }
                Ok(Value::String(trimmed.to_string()))
            }
            other => Err(ProtocolError::invalid(
                "invalid_answer",
                format!("question `{qid}` expects text, got `{other}`"),
            )),
        },
    }
}

fn format_resolved_decision_payload(
    answers: &BTreeMap<String, Value>,
    freeform: Option<&str>,
) -> Option<String> {
    let trimmed_freeform = freeform.map(str::trim).filter(|s| !s.is_empty());
    if answers.is_empty() {
        return trimmed_freeform.map(str::to_string);
    }
    let mut lines = Vec::with_capacity(answers.len() + 2);
    lines.push("Structured answers:".to_string());
    for (k, v) in answers {
        let rendered = match v {
            Value::String(s) => s.clone(),
            Value::Bool(b) => b.to_string(),
            other => other.to_string(),
        };
        lines.push(format!("  - {k}: {rendered}"));
    }
    if let Some(note) = trimmed_freeform {
        lines.push(format!("Additional comment: {note}"));
    }
    Some(lines.join("\n"))
}

fn lock_err() -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, Some("lock"), "engine lock poisoned")
}

pub(crate) fn io_err(err: std::io::Error) -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, Some("io"), err.to_string())
}

/// The canonical id and catalog entry of the provider `provider` names under `config`, before
/// anything about the machine is checked. `None` when it names no provider, or a bare CLI bound
/// to several gateway profiles.
pub(crate) fn provider_declaration(
    config: &Config,
    provider: &yunta_domain::id::ProviderId,
) -> Option<(yunta_domain::id::ProviderId, ProviderDeclaration)> {
    let (canonical, pcfg) = match config.host.resolve_provider_config(provider).ok()? {
        Some((id, pcfg)) => (id.clone(), Some(pcfg)),
        None => (provider.clone(), None),
    };
    let declaration = ProviderDeclaration::resolve_checked(canonical.as_str(), pcfg).ok()?;
    Some((canonical, declaration))
}

/// What one live model discovery of a Codex provider resolves its launch from.
struct CodexDiscovery<'a> {
    provider: &'a str,
    config: &'a Config,
    loads: yunta_domain::config::LoadsPolicy,
    is_remote: bool,
    ca_bundle: &'a Result<yunta_sandbox::ca_bundle::CaBundle, ProtocolError>,
    policy: Option<&'a OrgPolicy>,
    builtin_gateway: Option<&'a yunta_providers::launch::BuiltinGateway>,
}

/// The refusal of a launch on a platform with neither Seatbelt nor `bwrap`.
pub(crate) fn sandbox_unavailable() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Unavailable,
        Some("sandbox_unavailable"),
        "this platform has no sandbox a launch can run under",
    )
}

/// Generates a globally unique lease holder identifier backed by OS CSPRNG entropy so
/// pods sharing identical PIDs or clock milliseconds can never collide on a durable lock.
fn random_lease_holder_id(prefix: &str) -> Result<String, ProtocolError> {
    /// Number of random entropy bytes (`128` bits) embedded in each distributed lease holder ID.
    const LEASE_HOLDER_ENTROPY_BYTES: usize = 16;
    let mut rnd = [0u8; LEASE_HOLDER_ENTROPY_BYTES];
    getrandom::fill(&mut rnd).map_err(|err| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("entropy_unavailable"),
            format!("OS cryptographic randomness unavailable: {err}"),
        )
    })?;
    Ok(format!("{prefix}-{}", const_hex::encode(rnd)))
}

/// Converts a [`yunta_store::traits::StoreError`] into an actionable [`ProtocolError`],
/// logging raw storage details via `tracing::error!` rather than exposing SQLite or
/// PostgreSQL internals directly on the wire.
#[must_use]
pub fn store_error_to_protocol(err: yunta_store::traits::StoreError) -> ProtocolError {
    use yunta_store::traits::StoreError;

    tracing::error!(error = %err, "storage operation failed");
    match err {
        StoreError::RunActive { run } => ProtocolError::refused(
            "run_active",
            format!("run `{run}` is no longer eligible for deletion"),
        ),
        StoreError::ParallelRuns => ProtocolError::refused(
            "parallel_runs",
            "wait for an active run to pause or finish, or raise `limits.parallel_runs`",
        ),
        StoreError::SchemaDrift { .. } => ProtocolError::new(
            ErrorCode::Unavailable,
            Some("store_schema_drift"),
            "database schema drift detected; run `yunta migrate --apply` or apply it from the Migration view",
        ),
        StoreError::ChecksumMismatch { migration, .. } => ProtocolError::new(
            ErrorCode::Incompatible,
            Some("store_checksum_mismatch"),
            format!("migration {migration} checksum mismatch; restore from a verified backup"),
        ),
        StoreError::NewerDatabase { found, supported } => ProtocolError::new(
            ErrorCode::Incompatible,
            Some("store_newer_database"),
            format!(
                "database version {found} is newer than this binary (supports up to {supported}); upgrade yunta"
            ),
        ),
        StoreError::MaintenanceRequired {
            reason,
            pending_rebuild_events,
        } => ProtocolError::new(
            ErrorCode::Unavailable,
            Some("migration_required"),
            format!(
                "pending storage maintenance required ({reason}); run `yunta migrate --apply` or apply it from the Migration view"
            ),
        )
        .with_data(serde_json::json!({
            "pending_rebuild_events": pending_rebuild_events,
        })),
        StoreError::Migration(_) => ProtocolError::new(
            ErrorCode::Internal,
            Some("store_migration"),
            "database migration failed; inspect daemon logs and run `yunta migrate --check`",
        ),
        other if other.is_locked() => ProtocolError::new(
            ErrorCode::Unavailable,
            Some("store_locked"),
            "database is locked by another process; retry or stop competing yunta daemons",
        ),
        StoreError::RunFinalized { run } => ProtocolError::new(
            ErrorCode::Conflict,
            Some("run_finalized"),
            format!("cannot append event to finalized run `{run}`"),
        ),
        StoreError::DelegatedReplay=>ProtocolError::conflict("delegated_approval_replay",serde_json::json!({}),"delegated bridge webhook event already processed"),
        StoreError::WorkerTurnUnsupported=>ProtocolError::refused("worker_turn_unsupported","Workers cannot authorize provider turns or replace a recorded usage receipt"),
        StoreError::RetryAuthorizationConsumed(detail) => {
            ProtocolError::refused("retry_authorization_consumed", detail)
        }
        StoreError::SequenceMismatch { run, expected, got } => ProtocolError::new(
            ErrorCode::Conflict,
            Some("sequence_mismatch"),
            format!("sequence mismatch for run `{run}`: expected {expected}, got {got}"),
        ),
        StoreError::ObjectNotFound { digest } => ProtocolError::new(
            ErrorCode::NotFound,
            Some("object_not_found"),
            format!("object `{digest}` not found"),
        ),
        StoreError::ObjectTooLarge { size, limit } => ProtocolError::invalid(
            "object_too_large",
            format!("object exceeds size limit ({size} bytes > {limit} bytes)"),
        ),
        StoreError::DigestMismatch { digest, .. } => ProtocolError::new(
            ErrorCode::Internal,
            Some("digest_mismatch"),
            format!("stored object `{digest}` failed integrity check"),
        ),
        StoreError::Sqlite(_)
        | StoreError::Postgres(_)
        | StoreError::S3(_)
        | StoreError::Serde(_)
        | StoreError::Io(_)
        | StoreError::Id(_) => ProtocolError::new(
            ErrorCode::Internal,
            Some("store"),
            "storage operation failed; inspect daemon logs or run `yunta doctor`",
        ),
    }
}

fn store_err(err: yunta_store::traits::StoreError) -> ProtocolError {
    store_error_to_protocol(err)
}

fn ws_err(err: WorkspaceError) -> ProtocolError {
    match err {
        err @ WorkspaceError::UnbornRepository(_) => {
            ProtocolError::invalid("unborn_repository", err.to_string())
        }
        other => ProtocolError::new(ErrorCode::Internal, Some("workspace"), other.to_string()),
    }
}

/// Closed allowlist of execution-progress events a remote worker may append under its lease.
///
/// Governance, judgment, decision, grant, and terminal lifecycle transitions remain strictly
/// owned by the Control Plane.
fn is_worker_allowed_event(body: &EventBody) -> bool {
    matches!(
        body,
        EventBody::CheckpointSaved { .. }
            | EventBody::WorkerRetryConsumed { .. }
            | EventBody::CommitRecorded { .. }
            | EventBody::SessionOpened { .. }
            | EventBody::SessionModelResolved { .. }
            | EventBody::TurnStarted {
                allocation: None,
                ..
            }
            | EventBody::TurnFinished { metrics: None, .. }
            | EventBody::SessionClosed { .. }
            | EventBody::SessionLost { .. }
            | EventBody::CapabilityDegraded { .. }
            | EventBody::ToolRefused { .. }
            | EventBody::EnvironmentProvisioned { .. }
            | EventBody::EnvironmentReleased { .. }
    )
}

/// Collects literal secret values from `cfg` (`secrets:` `env:`/`file:` entries, `forge.token`,
/// and any `upstream_proxy` password) and cached `exec:` secrets without calling `extra_hook`.
pub(crate) fn collect_config_and_cached_secrets_only(
    cfg: &Config,
    host_paths: &HostPaths,
    cached_resolved: &Mutex<VecDeque<String>>,
) -> Vec<String> {
    let mut vals: BTreeSet<String> = BTreeSet::new();
    let mut push_source = |src: &yunta_domain::config::SecretSource| match src {
        yunta_domain::config::SecretSource::Env(_)
        | yunta_domain::config::SecretSource::File(_) => {
            if let Ok(resolved) = yunta_sandbox::env::resolve_secret_source(src, host_paths) {
                if !resolved.is_empty() {
                    vals.insert(resolved);
                }
            }
        }
        yunta_domain::config::SecretSource::Exec(_) => {}
    };

    for src in cfg.host.secrets.values() {
        push_source(src);
    }
    if let Some(ref forge_tok) = cfg.run.forge.token {
        push_source(forge_tok);
    }
    if let Some(ref proxy_raw) = cfg.host.upstream_proxy {
        if let Ok(parsed) = url::Url::parse(proxy_raw) {
            if let Some(pass) = parsed.password() {
                if !pass.is_empty() {
                    vals.insert(pass.to_string());
                }
            }
        }
    }
    if let Ok(guard) = cached_resolved.lock() {
        for v in guard.iter() {
            if !v.is_empty() {
                vals.insert(v.clone());
            }
        }
    }
    vals.into_iter().collect()
}

/// Collects literal secret values from `cfg` (`secrets:` `env:`/`file:` entries, `forge.token`,
/// and any `upstream_proxy` password), cached `exec:` secrets, and daemon-level
/// secrets (such as gateway API keys, webhook signing secrets, and active service tokens).
///
/// Avoids invoking `SecretSource::Exec` subprocesses on the hot redactor path; `exec:` values
/// are remembered automatically whenever session or command secret resolution executes them.
pub(crate) fn collect_redaction_secrets_for_config(
    cfg: &Config,
    host_paths: &HostPaths,
    cached_resolved: &Mutex<VecDeque<String>>,
    extra_hook: &Mutex<Option<ExtraSecretsHook>>,
) -> Vec<String> {
    let mut vals: BTreeSet<String> =
        collect_config_and_cached_secrets_only(cfg, host_paths, cached_resolved)
            .into_iter()
            .collect();
    if let Some(hook) = extra_hook.lock().ok().and_then(|g| g.clone()) {
        for v in hook() {
            if !v.is_empty() {
                vals.insert(v);
            }
        }
    }
    vals.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use yunta_domain::document::Part;
    use yunta_domain::event::Surface;
    use yunta_forge::port::{InMemoryForge, PullRequestState};
    use yunta_protocol::views::{ExpectedRevision, WorkflowPlace};

    fn fixed_clock() -> Clock {
        Arc::new(Timestamp::example)
    }

    #[test]
    fn provider_keys_separate_custom_commands_from_builtin_aliases() {
        let bare_alias = yunta_domain::id::ProviderId::parse("agy").unwrap();
        assert_eq!(
            provider_key(&HostConfig::default(), &bare_alias),
            "antigravity"
        );
        for shadow in ["agy", "antigravity"] {
            let yaml = format!("version: 1\nproviders: {{{shadow}: {{acp: [custom]}}}}\n");
            let cfg = parse_config(&yaml, ConfigScope::Project).unwrap().config;
            let bindings: BTreeMap<_, _> = provider_bindings(&cfg.host)
                .map(|b| (b.id, b.cli))
                .collect();
            for id in ["agy", "antigravity"] {
                let provider = yunta_domain::id::ProviderId::parse(id).unwrap();
                assert_eq!(provider_key(&cfg.host, &provider), id);
                assert_eq!(
                    bindings[id],
                    (id != shadow).then_some(KnownCli::Antigravity)
                );
            }
        }
    }

    /// A plan approved before a command edit keeps its checks through delivery and queue sync.
    /// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/exec_loop/judge.rs`
    #[tokio::test]
    async fn engine_runs_gate_notes_external_pr_sync_and_receipt_verification() {
        use yunta_testkit::agent_double::{
            ProtocolTestMode, ProtocolTestProvider, TestProviderTrace,
        };
        let tmp = TempDir::new().unwrap();
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(proj.join(".yunta")).unwrap();
        std::fs::write(proj.join("README.md"), "base\n").unwrap();
        std::fs::write(
            proj.join(".yunta/config.yaml"),
            "version: 1\nrunners:\n  builder:\n    provider: codex\n    model: gpt-5.3-codex\n",
        )
        .unwrap();
        let git = yunta_workspace::git::HermeticGit::new(
            tmp.path().join("git-init"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        git.run(&proj, &["init", "-b", "main"]).unwrap();
        git.run(&proj, &["add", "."]).unwrap();
        git.run(&proj, &["commit", "-m", "initial"]).unwrap();

        let forge = Arc::new(InMemoryForge::new());
        let engine = Engine::open(
            proj.clone(),
            tmp.path().join("person"),
            tmp.path().join("data"),
            forge.clone(),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        engine.set_provider_factory(ProtocolTestProvider::factory(
            ProtocolTestMode::AutoFulfillWithPlanGuard {
                command: "grep -q base README.md".into(),
            },
            TestProviderTrace::new(),
        ));

        let wf_yaml = r#"
version: 1
description: Plan, review gate, edit, PR, and external approval gate
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    prompt: Write plan.
    outputs:
      tasks: tasks
  approve:
    kind: gate
    shows:
      - nodes.plan.tasks
    ask: always
    options:
      - id: go
        label: Approve plan
      - id: adjust
        label: Adjust plan
        to: plan
        max: 2
  apply:
    kind: command
    after: [approve]
    permissions: edit
    scope: tree
    script: "printf 'updated base\n' > README.md"
  open-pr:
    kind: pull_request
    after: [apply]
  wait-pr:
    kind: gate
    after: [open-pr]
    external: pull_request
    options:
      - id: approved
        label: Approved on forge
      - id: merged
        label: Merged on forge
      - id: closed
        label: Closed on forge
"#;
        engine
            .workflows()
            .save(
                "await-review",
                &WorkflowPlace::Project,
                wf_yaml,
                &ExpectedRevision::Absent,
            )
            .unwrap();

        let actor = Actor::person("alice", Surface::Cli);
        let run = engine
            .start_run(
                &RunRequest {
                    workflow: "await-review".into(),
                    request: Some("Fix ${HOME} and ${inputs.request}".into()),
                    idempotency_key: Some("k-1".into()),
                    ..Default::default()
                },
                actor.clone(),
            )
            .await
            .unwrap();

        let dup = engine
            .start_run(
                &RunRequest {
                    workflow: "await-review".into(),
                    idempotency_key: Some("k-1".into()),
                    ..Default::default()
                },
                actor.clone(),
            )
            .await
            .unwrap();
        assert_eq!(dup.id, run.id);

        assert_eq!(run.status, RunStatus::Waiting);
        let approve_dec = run.decisions.iter().find(|d| d.open).unwrap().id.clone();

        // A concurrent submission can arrive last without winning the declared output.
        let mut log = engine.events_for_run(&run.id).unwrap();
        let shown = engine
            .get_decision(&run.id, &approve_dec)
            .unwrap()
            .plan
            .unwrap();
        let mut other = shown.clone();
        other.summary = "Unpublished sibling proposal".into();
        let index = log
            .iter()
            .position(|e| {
                matches!(
                    e.body,
                    EventBody::DocumentAccepted {
                        doc_kind: yunta_domain::document::DocumentKind::Tasks,
                        ..
                    }
                )
            })
            .unwrap();
        let mut sibling = log[index].clone();
        if let EventBody::DocumentAccepted { digest, .. } = &mut sibling.body {
            *digest = engine
                .blobs
                .put(&serde_json::to_vec(&other).unwrap(), 65536)
                .unwrap();
        }
        log.insert(index + 1, sibling);
        for (i, event) in log.iter_mut().enumerate() {
            event.seq = yunta_domain::id::Seq::new(i as u64 + 1).unwrap();
        }
        let projected = project_decision_view(
            &run.id,
            &approve_dec,
            &log,
            engine.workflow_for_run(&run.id).as_ref(),
            engine.blobs.as_ref(),
        )
        .unwrap();
        assert_eq!(projected.plan.as_ref(), Some(&shown));
        assert_eq!(
            crate::exec_loop::prompt::latest_plan_and_spec_with_digests(
                &engine, &log, None, None, None, None
            )
            .plan
            .map(|(_, _, plan)| plan)
            .as_ref(),
            Some(&shown)
        );

        let noted = engine
            .note_decision(
                &DecisionNoteParams {
                    run_id: run.id.clone(),
                    decision_id: approve_dec.clone(),
                    part: Part::Plan,
                    passage: None,
                    text: "Check edge case".into(),
                    delegated_actor: None,
                },
                actor.clone(),
            )
            .unwrap();
        assert_eq!(noted.notes.len(), 1);
        assert_eq!(noted.notes[0].text, "Check edge case");

        let after_approve = engine
            .resolve_decision(
                &DecisionResolveParams {
                    run_id: run.id.clone(),
                    decision_id: approve_dec,
                    option: OptionId::parse("go").unwrap(),
                    text: None,
                    answers: BTreeMap::new(),
                    delegated_actor: None,
                    expected_revision: None,
                },
                actor.clone(),
            )
            .await
            .unwrap();
        assert_eq!(after_approve.status, RunStatus::Waiting);
        assert!(after_approve.pull_request.is_some());
        assert_eq!(
            engine.forge.get_pull_request(1).unwrap().title,
            "Fix ${HOME} and ${inputs.request}"
        );
        let ext_dec = after_approve
            .decisions
            .iter()
            .find(|d| d.open)
            .unwrap()
            .id
            .clone();

        let ext_note_err = engine
            .note_decision(
                &DecisionNoteParams {
                    run_id: run.id.clone(),
                    decision_id: ext_dec,
                    part: Part::Plan,
                    passage: None,
                    text: "should fail".into(),
                    delegated_actor: None,
                },
                actor.clone(),
            )
            .unwrap_err();
        assert_eq!(ext_note_err.rule.as_deref(), Some("external_gate_no_notes"));

        forge.set_state(1, PullRequestState::Approved).unwrap();
        let finished = engine.sync_run(&run.id, actor).await.unwrap();
        assert_eq!(finished.status, RunStatus::Finished);
        assert!(finished.receipt.is_some());

        let verified = engine.verify_run(&run.id).unwrap();
        assert!(verified.ok, "receipt must verify cleanly");
        let target = finished.target.as_ref().unwrap();
        assert_eq!(target.writable_paths, ["**"]);
        assert_eq!(target.changed_paths, ["README.md"]);
        let mut receipt = verified.receipt.unwrap();
        assert_eq!(receipt.target.as_ref(), Some(target));
        receipt.target = None;
        let tampered = engine
            .blobs
            .put(
                &serde_json::to_vec(&receipt).unwrap(),
                DEFAULT_MAX_OBJECT_BYTES,
            )
            .unwrap();
        let mut history = engine.events_for_run(&run.id).unwrap();
        for event in &mut history {
            if let EventBody::RunFinished { receipt, .. } = &mut event.body {
                *receipt = tampered.clone();
            }
        }
        let invalid = verify_run_receipt(&run.id, &history, engine.blobs.as_ref());
        assert!(!invalid.ok);
        assert!(invalid
            .reasons
            .iter()
            .any(|reason| reason.contains("receipt target")));

        // An unreadable workflow after a restart cannot stand in for an empty one.
        let sha = git.rev_parse(&proj, "HEAD").unwrap();
        let item = engine
            .merge_queue_enqueue(&yunta_protocol::methods::MergeQueueEnqueueParams {
                project_id: None,
                pr_number: 1,
                run_id: run.id.clone(),
                branch_name: engine.forge.get_pull_request(1).unwrap().head_branch,
                target_branch: "main".into(),
                pr_head_sha: sha.clone(),
            })
            .unwrap();
        let events = engine.events_for_run(&run.id).unwrap();
        assert!(events.iter().any(|event| matches!(&event.body,
            EventBody::DeliveryJudged { results, .. } if results.iter()
                .any(|check| check.name == "task:implement-change:c1")
        )));
        let tasks = events
            .iter()
            .find_map(|event| match &event.body {
                EventBody::DocumentAccepted {
                    doc_kind: yunta_domain::document::DocumentKind::Tasks,
                    digest,
                    ..
                } => Some(digest),
                _ => None,
            })
            .unwrap();
        assert!(matches!(
            engine.evaluate_merge_queue_rejudgment(&item, &sha).await,
            QueueJudgment::Passed
        ));
        git.run(&proj, &["checkout", "-b", "synced"]).unwrap();
        std::fs::write(proj.join("README.md"), "updated\n").unwrap();
        git.run(&proj, &["commit", "-am", "Change the checked text"])
            .unwrap();
        let changed = git.rev_parse(&proj, "HEAD").unwrap();
        let result = engine
            .evaluate_merge_queue_rejudgment(&item, &changed)
            .await;
        match result {
            QueueJudgment::Failed(reason) => {
                assert!(reason.contains("task:implement-change:c1"), "{reason}")
            }
            QueueJudgment::Passed => panic!("sync removed the approved text"),
            QueueJudgment::Unavailable(reason) => panic!("{reason}"),
        }
        engine.blobs.delete(tasks).unwrap();
        assert!(matches!(
            engine.evaluate_merge_queue_rejudgment(&item, &sha).await,
            QueueJudgment::Unavailable(reason) if reason.contains("document")
        ));
        let workflow = events
            .into_iter()
            .find_map(|event| match event.body {
                EventBody::RunCreated {
                    workflow_digest, ..
                } => Some(workflow_digest),
                _ => None,
            })
            .unwrap();
        engine.run_workflows.lock().unwrap().clear();
        engine.blobs.delete(&workflow).unwrap();
        assert!(matches!(
            engine.evaluate_merge_queue_rejudgment(&item, &sha).await,
            QueueJudgment::Unavailable(reason) if reason.contains("parent workflow")
        ));
    }

    fn open_test_engine() -> (TempDir, Engine, Arc<InMemoryForge>) {
        let tmp = TempDir::new().unwrap();
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(proj.join(".yunta")).unwrap();
        std::fs::write(proj.join("README.md"), "base\n").unwrap();
        let git = yunta_workspace::git::HermeticGit::new(
            tmp.path().join("git-init"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        git.run(&proj, &["init", "-b", "main"]).unwrap();
        git.run(&proj, &["add", "."]).unwrap();
        git.run(&proj, &["commit", "-m", "initial"]).unwrap();
        let forge = Arc::new(InMemoryForge::new());
        let engine = Engine::open(
            proj,
            tmp.path().join("person"),
            tmp.path().join("data"),
            forge.clone(),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        (tmp, engine, forge)
    }

    /// Two unconnected repositories can share the same directory name.
    /// Reached by: `crates/domain/src/id.rs`
    #[tokio::test]
    async fn same_named_local_repositories_keep_distinct_run_identities() {
        let source = r#"version: 1
nodes:
  review: {kind: gate, ask: always, options: [{id: ok, label: Continue}]}
"#;
        let mut projects = BTreeSet::new();
        for _ in 0..2 {
            let (_temp, engine, run) = open_approval_case(source).await;
            let events = engine.events_for_run(&run.id).unwrap();
            let EventBody::RunCreated { project, .. } = &events.first().unwrap().body else {
                panic!("missing run origin");
            };
            assert!(
                projects.insert(project.clone()),
                "unrelated projects share {project}"
            );
        }
    }

    /// A repository URL belongs to Git. Views and replay use the destination at launch.
    /// Reached by: `crates/domain/src/config.rs`, `crates/engine/src/target.rs`, `crates/engine/src/projection.rs`
    #[tokio::test]
    async fn run_target_matches_preflight_ingestion_and_replay_after_a_remote_change() {
        use yunta_domain::ingestion::{
            WorkItemEnvelope, WorkItemPayload, WorkItemPriority, WorkItemSource, WorkItemTarget,
        };
        let (_temp, engine, _) = open_test_engine();
        let engine = Arc::new(engine);
        let git = engine.workspace().git();
        let root = engine.project_root();
        git.run(
            root,
            &[
                "remote",
                "add",
                "origin",
                "https://alice:secret@example.test/acme/api.git?signature=private",
            ],
        )
        .unwrap();
        std::fs::write(
            root.join(".yunta/config.yaml"),
            "version: 1\nworkspace: {test_paths: [\"tests/**\"]}\n",
        )
        .unwrap();
        engine
            .workflows()
            .save(
                "ship",
                &WorkflowPlace::Project,
                r#"version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  review: {kind: gate, ask: always, options: [{id: ok, label: Continue}]}
  edit: {kind: command, after: [review], permissions: edit, scope: test_paths, script: "true"}
"#,
                &ExpectedRevision::Absent,
            )
            .unwrap();
        let request = RunRequest {
            workflow: "ship".into(),
            workspace: Some("payments".into()),
            work_item: Some("API-42".into()),
            ..Default::default()
        };
        let target = engine.preflight(&request).unwrap().target.unwrap();
        assert_eq!(target.repository.as_deref(), Some("acme/api"));
        assert_eq!(target.project_id, "default");
        assert_eq!(target.workspace.as_deref(), Some("payments"));
        assert_eq!(target.work_item.as_deref(), Some("API-42"));
        assert_eq!(target.writable_paths, ["tests/**"]);
        assert!(target.changed_paths.is_empty());
        let actor = Actor::person("alice", Surface::Cli);
        let run = engine.start_run(&request, actor.clone()).await.unwrap();
        assert_eq!(run.target.as_ref(), Some(&target));
        let logged = serde_json::to_string(&engine.events_for_run(&run.id).unwrap()).unwrap();
        assert!(!logged.contains("alice:secret") && !logged.contains("signature=private"));
        git.run(
            root,
            &[
                "remote",
                "set-url",
                "origin",
                "git@example.test:acme/api.git",
            ],
        )
        .unwrap();
        let params = IngestionSubmitParams {
            envelope: WorkItemEnvelope {
                source: WorkItemSource::Slack,
                external_id: "thread-42".into(),
                fingerprint: "slack:thread-42".into(),
                idempotency_key: "slack-42".into(),
                target: WorkItemTarget {
                    project_id: "default".into(),
                    workflow: request.workflow.clone(),
                    workspace: request.workspace.clone(),
                    work_item: request.work_item.clone(),
                    priority: WorkItemPriority::Normal,
                },
                trigger_actor: Default::default(),
                content_trust: ContentTrust::Internal,
                payload: WorkItemPayload {
                    title: "Review".into(),
                    ..Default::default()
                },
                callback: None,
            },
            cooldown_ms: None,
        };
        let result = engine.ingest_work_item(&params, None, actor).await.unwrap();
        let ingested = engine.get_run(&result.run_id.unwrap()).unwrap();
        assert_eq!(ingested.target.as_ref(), Some(&target));
        git.run(root, &["remote", "set-url", "origin", "/Users/private"])
            .unwrap();
        let local = engine.preflight(&request).unwrap().target.unwrap();
        assert!(local.repository.is_none());
        assert!(!serde_json::to_string(&local).unwrap().contains("/Users/"));
        assert_ne!(local.repository_id, target.repository_id);
        assert_eq!(
            engine.get_run(&run.id).unwrap().target,
            Some(target.clone())
        );

        git.run(root, &["remote", "remove", "origin"]).unwrap();
        let removed = engine.preflight(&request).unwrap().target.unwrap();
        assert!(removed.repository.is_none());
        assert_eq!(removed.repository_id, local.repository_id);
        assert_eq!(
            engine.get_run(&run.id).unwrap().target,
            Some(target.clone())
        );

        // Exercise live `.git/remotes/<name>` edits and deletion when the local Git binary supports it.
        let remotes_dir = root.join(".git/remotes");
        std::fs::create_dir_all(&remotes_dir).unwrap();
        let remote_file = remotes_dir.join("origin");
        std::fs::write(&remote_file, "URL: https://example.test/acme/before.git\n").unwrap();
        if git
            .run(root, &["remote", "get-url", "--", "origin"])
            .is_ok_and(|out| out.stdout.trim() == "https://example.test/acme/before.git")
        {
            let before = engine.preflight(&request).unwrap().target.unwrap();
            assert_eq!(before.repository.as_deref(), Some("acme/before"));
            assert_ne!(before.repository_id, local.repository_id);
            let before_run = engine
                .start_run(&request, Actor::person("alice", Surface::Cli))
                .await
                .unwrap();
            assert_eq!(before_run.target.as_ref(), Some(&before));

            std::fs::write(&remote_file, "URL: https://example.test/acme/after.git\n").unwrap();
            let after = engine.preflight(&request).unwrap().target.unwrap();
            assert_eq!(after.repository.as_deref(), Some("acme/after"));
            assert_ne!(after.repository_id, before.repository_id);
            assert_eq!(
                engine.get_run(&before_run.id).unwrap().target,
                Some(before.clone())
            );

            std::fs::remove_file(&remote_file).unwrap();
            let deleted = engine.preflight(&request).unwrap().target.unwrap();
            assert!(deleted.repository.is_none());
            assert_eq!(deleted.repository_id, local.repository_id);
            assert_eq!(engine.get_run(&before_run.id).unwrap().target, Some(before));
            assert_eq!(engine.get_run(&run.id).unwrap().target, Some(target));
        }
    }

    /// Project aliases keep separate spend attribution while sharing one stable repository
    /// identity, and preflight/replay/receipt preserve read context, protected scope, and
    /// delivery conditions even after remote or alias changes.
    /// Reached by: `crates/engine/src/target.rs`, `crates/engine/src/projection.rs`, `crates/domain/src/fold.rs`
    #[tokio::test]
    async fn run_target_captures_read_context_protected_scope_delivery_conditions_and_alias_stability(
    ) {
        let (_temp, engine, _) = open_test_engine();
        let git = engine.workspace().git();
        let root = engine.project_root();
        git.run(
            root,
            &[
                "remote",
                "add",
                "origin",
                "https://alice:secret-tok@example.test/acme/ledger.git?sig=hidden",
            ],
        )
        .unwrap();
        std::fs::write(
            root.join(".yunta/config.yaml"),
            r#"version: 1
commands:
  check:
    cmd: "true"
guards: [check]
judges: ["tests/judges/**"]
permissions:
  read:
    mode: allowlist
  paths:
    deny: ["secrets/**"]
"#,
        )
        .unwrap();
        engine
            .workflows()
            .save(
                "release",
                &WorkflowPlace::Project,
                r#"version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  verify:
    kind: command
    invariant: true
    run: check
  review:
    kind: gate
    ask: always
    options: [{ id: ok, label: Approve }]
  edit:
    kind: command
    after: [review]
    permissions: edit
    scope: ["src/**"]
    context:
      - { file: "docs/arch.md", optional: true }
      - { files: "specs/*.md", optional: true }
    script: "true"
  pr:
    kind: pull_request
    after: [edit]
    draft: true
    base: main
"#,
                &ExpectedRevision::Absent,
            )
            .unwrap();

        let payments_req = RunRequest {
            project: Some("payments".into()),
            workflow: "release".into(),
            workspace: Some("finance".into()),
            work_item: Some("FIN-7".into()),
            ..Default::default()
        };
        let preflight_target = engine.preflight(&payments_req).unwrap().target.unwrap();
        assert_eq!(preflight_target.project_id, "payments");
        assert_eq!(preflight_target.repository.as_deref(), Some("acme/ledger"));
        assert_eq!(
            preflight_target.read_mode,
            Some(yunta_domain::config::ReadMode::Allowlist)
        );
        assert_eq!(preflight_target.read_paths, ["docs/arch.md", "specs/*.md"]);
        assert_eq!(preflight_target.writable_paths, ["src/**"]);
        assert!(!preflight_target.dynamic_scope);
        for expected in [
            ".git",
            ".yunta",
            "AGENTS.md",
            "CLAUDE.md",
            "secrets/**",
            "tests/judges/**",
        ] {
            assert!(
                preflight_target
                    .protected_paths
                    .iter()
                    .any(|p| p == expected),
                "missing protected pattern `{expected}` in {:?}",
                preflight_target.protected_paths
            );
        }
        assert_eq!(
            preflight_target.delivery_conditions,
            [
                "guard:check",
                "invariant:verify",
                "gate:review (always)",
                "pull_request (draft -> main)",
            ]
        );

        let actor = Actor::person("alice", Surface::Cli);
        let payments_run = engine
            .start_run_for_project(&payments_req, Some("payments"), actor.clone())
            .await
            .unwrap();
        assert_eq!(payments_run.target.as_ref(), Some(&preflight_target));
        let payments_events = engine.events_for_run(&payments_run.id).unwrap();
        let payments_json = serde_json::to_string(&payments_events).unwrap();
        assert!(!payments_json.contains("secret-tok") && !payments_json.contains("sig=hidden"));
        let EventBody::RunCreated {
            project: payments_repo_id,
            spend_project: payments_spend,
            ..
        } = &payments_events[0].body
        else {
            panic!("expected RunCreated");
        };
        assert_eq!(payments_repo_id, &preflight_target.repository_id);
        assert_eq!(payments_spend.as_deref(), Some("payments"));

        // Switching remote protocol and project alias keeps the same repository_id while
        // separating project_id and spend_project.
        git.run(
            root,
            &[
                "remote",
                "set-url",
                "origin",
                "git@example.test:acme/ledger.git",
            ],
        )
        .unwrap();
        let billing_req = RunRequest {
            project: Some("billing".into()),
            workflow: "release".into(),
            workspace: Some("finance".into()),
            work_item: Some("FIN-8".into()),
            ..Default::default()
        };
        let billing_run = engine
            .start_run_for_project(&billing_req, Some("billing"), actor)
            .await
            .unwrap();
        let billing_target = billing_run.target.as_ref().unwrap();
        assert_eq!(billing_target.project_id, "billing");
        assert_eq!(billing_target.repository_id, preflight_target.repository_id);
        assert_eq!(billing_target.repository.as_deref(), Some("acme/ledger"));
        let billing_events = engine.events_for_run(&billing_run.id).unwrap();
        let EventBody::RunCreated {
            spend_project: billing_spend,
            ..
        } = &billing_events[0].body
        else {
            panic!("expected RunCreated");
        };
        assert_eq!(billing_spend.as_deref(), Some("billing"));

        git.run(
            root,
            &[
                "remote",
                "set-url",
                "origin",
                "https://example.test/acme/other.git",
            ],
        )
        .unwrap();
        let moved = engine.preflight(&billing_req).unwrap().target.unwrap();
        assert_eq!(moved.repository.as_deref(), Some("acme/other"));
        assert_ne!(moved.repository_id, preflight_target.repository_id);
        assert_eq!(
            engine.get_run(&payments_run.id).unwrap().target.as_ref(),
            Some(&preflight_target)
        );
    }

    /// A rejected write against a protected path records observed and rejected paths without
    /// delivering any commit, keeping attempted edits distinct from delivered changes.
    /// Reached by: `crates/domain/src/fold.rs`, `crates/engine/src/target.rs`, `crates/engine/src/projection.rs`
    #[tokio::test]
    async fn protected_scope_rejection_distinguishes_observed_attempts_from_delivered_changes() {
        let (_temp, engine, _) = open_test_engine();
        let root = engine.project_root();
        std::fs::write(
            root.join(".yunta/config.yaml"),
            r#"version: 1
permissions:
  paths:
    deny: ["secrets/**"]
"#,
        )
        .unwrap();
        engine
            .workflows()
            .save(
                "touch-protected",
                &WorkflowPlace::Project,
                r#"version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  edit:
    kind: command
    permissions: edit
    scope: ["**"]
    script: "mkdir -p secrets && echo leaked > secrets/prod.env"
"#,
                &ExpectedRevision::Absent,
            )
            .unwrap();

        let request = RunRequest {
            workflow: "touch-protected".into(),
            ..Default::default()
        };
        let run = engine
            .start_run(&request, Actor::person("alice", Surface::Cli))
            .await
            .unwrap();
        assert_ne!(
            run.outcome,
            Some(yunta_domain::event::RunOutcome::Delivered)
        );
        assert_eq!(run.head_commit, run.base_sha);
        let target = run.target.as_ref().expect("run target");
        assert!(target.protected_paths.iter().any(|p| p == "secrets/**"));
        assert!(target.changed_paths.iter().any(|p| p == "secrets/prod.env"));
        assert!(target
            .rejected_paths
            .iter()
            .any(|p| p == "secrets/prod.env"));
    }

    async fn open_approval_case(source: &str) -> (TempDir, Engine, yunta_protocol::views::RunView) {
        open_approval_workflows(source, &[]).await
    }

    async fn open_approval_workflows(
        source: &str,
        calls: &[(&str, &str)],
    ) -> (TempDir, Engine, yunta_protocol::views::RunView) {
        open_approval_with_provider(
            source,
            calls,
            yunta_testkit::agent_double::ProtocolTestMode::AutoFulfillWithPlanGuard {
                command: "grep -q base README.md".into(),
            },
        )
        .await
    }

    async fn open_approval_with_provider(
        source: &str,
        calls: &[(&str, &str)],
        mode: yunta_testkit::agent_double::ProtocolTestMode,
    ) -> (TempDir, Engine, yunta_protocol::views::RunView) {
        use yunta_testkit::agent_double::{ProtocolTestProvider, TestProviderTrace};
        let (temp, engine, _) = open_test_engine();
        std::fs::write(
            engine.project_root.join(".yunta/config.yaml"),
            "version: 1\nrunners: {builder: {provider: codex}}\n",
        )
        .unwrap();
        engine.set_provider_factory(ProtocolTestProvider::factory(
            mode,
            TestProviderTrace::new(),
        ));
        for (name, body) in calls {
            engine
                .workflows()
                .save(
                    name,
                    &WorkflowPlace::Project,
                    body,
                    &ExpectedRevision::Absent,
                )
                .unwrap();
        }
        engine
            .workflows()
            .save(
                "approval",
                &WorkflowPlace::Project,
                source,
                &ExpectedRevision::Absent,
            )
            .unwrap();
        let run = engine
            .start_run(
                &RunRequest {
                    workflow: "approval".into(),
                    ..Default::default()
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        (temp, engine, run)
    }

    async fn answer_open(
        engine: &Engine,
        run: &yunta_protocol::views::RunView,
        choice: &str,
    ) -> yunta_protocol::views::RunView {
        let gate = run.decisions.iter().find(|d| d.open).unwrap();
        engine
            .resolve_decision(
                &DecisionResolveParams {
                    run_id: run.id.clone(),
                    decision_id: gate.id.clone(),
                    option: OptionId::parse(choice).unwrap(),
                    text: None,
                    answers: BTreeMap::new(),
                    delegated_actor: None,
                    expected_revision: Some(run.revision),
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap()
    }

    /// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/prompt.rs`, `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/tools/session_handler.rs`
    #[tokio::test]
    async fn a_proof_author_can_also_publish_a_plan_revision() {
        use yunta_domain::document::{DocumentKind, TasksDocument};
        use yunta_testkit::agent_double::ProtocolTestMode;
        let root = "version: 1\nnodes:\n  sub: {kind: call, workflow: inner}\n";
        for outputs in ["draft: tasks, tests: spec", "revised: tasks, checks: spec"] {
            let source = format!(
                r#"version: 1
defaults: {{runner: builder, on_failure: {{"*": ask}}}}
nodes:
  plan: {{kind: agent, prompt: Plan, outputs: {{tasks: tasks}}}}
  revise: {{kind: agent, prompt: Revise, context: [nodes.plan.tasks], outputs: {{{outputs}}}}}
  confirm:
    kind: gate
    after: [revise]
    ask: always
    options:
      - {{id: adjust, label: Adjust, to: revise, max: 1}}
      - {{id: ok, label: Approve}}
"#
            );
            for (workflow, calls, path) in [
                (source.as_str(), vec![], "revise"),
                (root, vec![("inner", source.as_str())], "sub/revise"),
            ] {
                let (_tmp, engine, run) =
                    open_approval_with_provider(workflow, &calls, ProtocolTestMode::RevisePlan)
                        .await;
                assert!(
                    run.decisions
                        .iter()
                        .any(|d| d.open && d.node.leaf().as_str() == "confirm"),
                    "{run:?}"
                );
                let revised = answer_open(&engine, &run, "adjust").await;
                let events = engine.events_for_run(&revised.id).unwrap();
                assert_eq!(events.iter().filter(|e| matches!(&e.body, EventBody::NodeFinished { node, outputs, .. } if node.as_str()==path && outputs.len()==2)).count(), 2, "{path} {outputs}: {revised:?}");
                let digest = events
                    .iter()
                    .rev()
                    .find_map(|e| match &e.body {
                        EventBody::DocumentAccepted {
                            node,
                            doc_kind: DocumentKind::Tasks,
                            digest,
                            ..
                        } if node.as_str() == path => Some(digest),
                        _ => None,
                    })
                    .unwrap();
                let plan: TasksDocument =
                    serde_json::from_slice(&engine.blobs().get(digest).unwrap()).unwrap();
                assert_eq!(plan.summary, "Independent revision", "{path} {outputs}");
                assert_eq!(
                    plan.description.as_deref(),
                    Some("Feedback addressed"),
                    "{path} {outputs}"
                );
            }
        }
    }

    /// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/exec_loop/judge.rs`, `crates/domain/src/scheduler.rs`
    #[tokio::test]
    async fn returned_calls_and_local_plans_retain_approval_after_their_edits() {
        let root = r#"version: 1
defaults: {on_failure: {"*": ask}}
nodes:
  sub: {kind: call, workflow: inner, when: 'count(run.changed) == 0'}
  publish: {kind: pull_request, after: [sub], title: Publish}
"#;
        let child = r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  approve: {kind: gate, after: [plan], shows: [nodes.plan.tasks], ask: always, options: [{id: ok, label: Approve}]}
  edit: {kind: command, after: [approve], permissions: edit, scope: tree, script: 'echo broken > README.md'}
"#;
        let local =
            format!("{child}  publish: {{kind: pull_request, after: [edit], title: Publish}}\n");
        for (source, calls) in [
            (root.to_owned(), vec![("inner", child)]),
            (
                local.replace(
                    "prompt: Plan",
                    "prompt: Plan, when: 'count(run.changed) == 0'",
                ),
                vec![],
            ),
            (
                local.replace(
                    "ask: always",
                    "ask: always, when: 'count(run.changed) == 0'",
                ),
                vec![],
            ),
        ] {
            let (_tmp, engine, run) = open_approval_workflows(&source, &calls).await;
            let run = answer_open(&engine, &run, "ok").await;
            let events = engine.events_for_run(&run.id).unwrap();
            assert!(events.iter().any(|e| matches!(&e.body,
                EventBody::DeliveryJudged { results, .. } if results.iter().any(|r|
                  r.name.contains("implement-change:c1") && matches!(r.verdict,yunta_domain::event::CriterionVerdict::Red{..})))), "{source}");
            assert!(run.pull_request.is_none());
        }
    }

    /// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/exec_loop/judge.rs`, `crates/domain/src/scheduler.rs`
    #[tokio::test]
    async fn a_call_cannot_drop_its_checks_by_changing_its_entry_condition() {
        let root = r#"version: 1
defaults: {on_failure: {"*": ask}}
nodes:
  sub: {kind: call, workflow: inner, when: 'count(run.changed) == 0'}
"#;
        let child = r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  approve: {kind: gate, after: [plan], shows: [nodes.plan.tasks], ask: always, options: [{id: ok, label: Approve}]}
  edit: {kind: command, after: [approve], permissions: edit, scope: tree, script: 'echo broken > README.md'}
  publish: {kind: pull_request, after: [edit], title: Publish}
"#;
        let (_tmp, engine, run) = open_approval_workflows(root, &[("inner", child)]).await;
        assert!(
            run.decisions
                .iter()
                .any(|d| d.open && d.kind == DecisionKind::Gate),
            "{run:?}"
        );
        let run = answer_open(&engine, &run, "ok").await;
        let events = engine.events_for_run(&run.id).unwrap();
        assert!(events.iter().any(|e| matches!(&e.body,
            EventBody::DeliveryJudged { results, .. } if results.iter().any(|r|
              r.name.contains("implement-change:c1") && matches!(r.verdict,yunta_domain::event::CriterionVerdict::Red{..})))), "{events:#?}");
        assert!(!events.iter().any(|e| matches!(&e.body, EventBody::NodeStarted {node,..} if node.as_str() == "sub/publish")));
    }

    /// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/exec_loop/judge.rs`
    #[tokio::test]
    async fn a_completed_call_keeps_its_invariant_after_the_parent_edits() {
        let root = r#"version: 1
defaults: {on_failure: {"*": ask}}
nodes:
  sub: {kind: call, workflow: inner, when: 'count(run.changed) == 0'}
  edit: {kind: command, after: [sub], permissions: edit, scope: tree, script: 'echo broken > README.md'}
  publish: {kind: pull_request, after: [edit], title: Publish}
"#;
        let child = r#"version: 1
defaults: {on_failure: {"*": ask}}
nodes:
  prepare: {kind: command, script: 'test -s README.md'}
  intact: {kind: command, invariant: true, script: 'grep -q base README.md'}
"#;
        let (_tmp, engine, run) = open_approval_workflows(root, &[("inner", child)]).await;
        let events = engine.events_for_run(&run.id).unwrap();
        assert!(events.iter().any(
            |e| matches!(&e.body,EventBody::NodeFinished { node, .. } if node.as_str()=="sub")
        ));
        assert!(events.iter().any(|e| matches!(&e.body,
            EventBody::DeliveryJudged { results, .. } if results.iter().any(|r|
              r.name.contains("invariant:sub/intact") && matches!(r.verdict,yunta_domain::event::CriterionVerdict::Red{..})))), "{run:?}");
        assert!(run.pull_request.is_none());
    }

    /// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/exec_loop/judge.rs`
    #[tokio::test]
    async fn a_completed_assignment_is_still_checked_after_its_call_returns() {
        let root = r#"version: 1
defaults: {on_failure: {"*": ask}}
nodes:
  sub: {kind: call, workflow: inner, when: 'count(run.changed) == 0'}
  edit: {kind: command, after: [sub], permissions: edit, scope: tree, script: 'echo broken > README.md'}
  publish: {kind: pull_request, after: [edit], title: Publish}
"#;
        let child = r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  work: {kind: tasks, plan: nodes.plan.tasks, prompt: Implement}
"#;
        let (_tmp, engine, run) = open_approval_workflows(root, &[("inner", child)]).await;
        let events = engine.events_for_run(&run.id).unwrap();
        assert!(events.iter().any(|e| matches!(&e.body, EventBody::TaskClosed {node,passed:true,..} if node.as_str() == "sub/work")), "{events:#?}");
        assert!(events.iter().any(|e| matches!(&e.body,
            EventBody::DeliveryJudged { results, .. } if results.iter().any(|r|
              r.name.contains("implement-change:c1") && matches!(r.verdict,yunta_domain::event::CriterionVerdict::Red{..})))), "{events:#?}");
        assert!(run.pull_request.is_none());
    }

    /// Reached by: `crates/domain/src/check.rs`, `crates/domain/src/scheduler.rs`, `crates/engine/src/exec_loop/judge.rs`
    #[tokio::test]
    async fn a_preview_before_a_nested_edit_cannot_certify_the_final_candidate() {
        let root = r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  seed: {kind: command, after: [plan], permissions: edit, scope: tree, script: 'echo seed > README.md'}
  approve: {kind: gate, after: [seed], shows: [nodes.plan.tasks], ask: always, options: [{id: ok, label: Approve}]}
  confirm: {kind: gate, after: [approve], shows: [changes], ask: always, options: [{id: ok, label: Continue}]}
  apply: {kind: call, after: [confirm], workflow: inner}
  publish: {kind: pull_request, after: [apply], title: Publish}
"#;
        let child = r#"version: 1
defaults: {on_failure: {"*": ask}}
nodes:
  work: {kind: call, workflow: leaf}
"#;
        let leaf = r#"version: 1
defaults: {on_failure: {"*": ask}}
nodes:
  adjust: {kind: command, permissions: edit, scope: tree, script: 'true'}
"#;
        let (_tmp, engine, run) =
            open_approval_workflows(root, &[("leaf", leaf), ("inner", child)]).await;
        let preview = answer_open(&engine, &run, "ok").await;
        assert!(
            preview
                .decisions
                .iter()
                .any(|d| d.open && d.kind == DecisionKind::Gate && d.node.as_str() == "confirm"),
            "{:?}",
            preview.decisions
        );
        let run = answer_open(&engine, &preview, "ok").await;
        assert!(run.pull_request.is_none());
        let events = engine.events_for_run(&run.id).unwrap();
        assert!(events.iter().any(|e| matches!(&e.body, EventBody::NodeFinished{node,..} if node.as_str() == "apply/work/adjust")));
        assert!(events.iter().any(|e| matches!(&e.body, EventBody::DeliveryJudged { results, .. } if results.iter().any(|r|
            r.name.contains("implement-change:c1") && matches!(r.verdict,yunta_domain::event::CriterionVerdict::Red{..})))));
    }

    /// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/domain/src/scheduler.rs`
    #[tokio::test]
    async fn an_omitted_optional_proof_export_does_not_block_the_parent_plan() {
        let root = r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  child: {kind: call, workflow: inner, after: [plan]}
  work:
    kind: tasks
    after: [child]
    plan: nodes.plan.tasks
    spec: nodes.child.checks?
    prompt: Implement
"#;
        let child = r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
outputs: {checks: 'nodes.prove.checks?'}
nodes:
  prepare: {kind: command, script: 'true'}
  prove: {kind: agent, after: [prepare], prompt: Prove, when: 'false', outputs: {checks: spec}}
"#;
        let (_tmp, engine, run) = open_approval_workflows(root, &[("inner", child)]).await;
        let events = engine.events_for_run(&run.id).unwrap();
        assert!(events.iter().any(|e| matches!(&e.body, EventBody::TaskClosed{node, passed:true,..} if node.as_str()=="work")), "{events:#?}");
    }

    /// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/exec_loop/judge.rs`
    #[tokio::test]
    async fn a_child_diff_and_invariant_leave_the_enclosing_plan_for_its_writer() {
        let root = r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  approve: {kind: gate, after: [plan], shows: [nodes.plan.tasks], ask: always, options: [{id: ok, label: Approve}]}
  prep: {kind: call, workflow: inner, after: [approve]}
  apply: {kind: command, after: [prep], permissions: edit, scope: tree, script: 'echo base > README.md'}
"#;
        let child = r#"version: 1
defaults: {on_failure: {"*": ask}}
nodes:
  seed: {kind: command, permissions: edit, scope: tree, script: 'echo seed > README.md'}
  inspect: {kind: gate, after: [seed], shows: [changes], ask: always, options: [{id: ok, label: Continue}]}
  exists: {kind: command, invariant: true, script: 'test -s README.md'}
"#;
        let (_tmp, engine, run) = open_approval_workflows(root, &[("inner", child)]).await;
        let preview = answer_open(&engine, &run, "ok").await;
        assert!(
            preview.decisions.iter().any(|d| d.open
                && d.kind == DecisionKind::Gate
                && d.node.as_str() == "prep/inspect"),
            "{:?}",
            preview.decisions
        );
        let run = answer_open(&engine, &preview, "ok").await;
        let events = engine.events_for_run(&run.id).unwrap();
        assert!(
            events.iter().any(
                |e| matches!(&e.body, EventBody::NodeFinished{node,..} if node.as_str()=="apply")
            ),
            "{events:#?}"
        );
        assert!(events.iter().any(|e| matches!(&e.body, EventBody::DeliveryJudged{results,..} if results.iter().any(|r| r.name.contains("implement-change:c1")))));
    }

    /// Reached by: `crates/engine/src/projection.rs`, `crates/engine/src/exec_loop/mod.rs`
    #[tokio::test]
    async fn a_gate_before_a_call_can_show_its_conditional_proposal() {
        let root = r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
inputs: {consult: {type: bool, default: true}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  approve: {kind: gate, after: [plan], shows: [{read: nodes.plan.tasks, when: 'inputs.consult'}], ask: always, options: [{id: ok, label: Approve}]}
  sub: {kind: call, workflow: inner, after: [approve]}
  apply: {kind: tasks, plan: nodes.sub.tasks, prompt: Apply}
"#;
        let child = r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
outputs: {tasks: nodes.author.tasks}
nodes:
  author: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
"#;
        let (_tmp, engine, run) = open_approval_workflows(root, &[("inner", child)]).await;
        let gate = run.decisions.iter().find(|d| d.open).unwrap();
        let decision = engine.get_decision(&run.id, &gate.id).unwrap();
        assert!(decision.plan.is_some());
    }

    /// Reached by: `crates/engine/src/exec_loop/mod.rs`, `crates/engine/src/projection.rs`, `crates/domain/src/expr.rs`
    #[tokio::test]
    async fn a_skipped_call_has_absent_outputs_when_replaying_an_approval() {
        let root = r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
nodes:
  sub: {kind: call, workflow: inner, when: 'false'}
  plan: {kind: agent, after: [sub], prompt: Plan, outputs: {tasks: tasks}}
  approve: {kind: gate, after: [plan], shows: [{read: nodes.plan.tasks, when: '!present(nodes.sub.tasks?)'}], ask: always, options: [{id: ok, label: Approve}]}
  edit: {kind: command, after: [approve], permissions: edit, scope: tree, script: 'echo broken > README.md'}
"#;
        let child = r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
outputs: {tasks: nodes.author.tasks}
nodes:
  author: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
"#;
        let (_tmp, engine, run) = open_approval_workflows(root, &[("inner", child)]).await;
        let gate = run.decisions.iter().find(|d| d.open).unwrap();
        let decision = engine.get_decision(&run.id, &gate.id).unwrap();
        assert!(decision.plan.is_some());
        let after = answer_open(&engine, &run, "ok").await;
        assert!(after
            .decisions
            .iter()
            .any(|d| d.open && d.kind == DecisionKind::Failure));
    }

    /// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/exec_loop/judge.rs`, `crates/engine/src/exec_loop/closing.rs`
    #[tokio::test]
    async fn an_approved_command_must_demonstrate_its_proof_on_the_base() {
        use yunta_domain::document::{TaskCriterion, TasksDocument};
        use yunta_testkit::agent_double::ProtocolTestMode;
        let workflow = r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  approve: {kind: gate, after: [plan], shows: [nodes.plan.tasks], ask: always, options: [{id: ok, label: Approve}]}
  edit:
    kind: command
    after: [approve]
    permissions: edit
    scope: tree
    script: |
      mkdir -p src tests
      echo correct > src/parse.rs
      echo 'SCRIPT' > tests/parse.rs
  publish: {kind: pull_request, after: [edit], title: Publish}
"#;
        for (script, allowed) in [("exit 0", false), ("grep -q correct src/parse.rs", true)] {
            let mut plan = TasksDocument::example();
            let TaskCriterion::Cmd { cmd, .. } = &mut plan.tasks[0].criteria[0] else {
                panic!("expected shell command")
            };
            *cmd = "test -f tests/parse.rs && sh tests/parse.rs".into();
            let (_tmp, engine, run) = open_approval_with_provider(
                &workflow.replace("SCRIPT", script),
                &[],
                ProtocolTestMode::AutoFulfillWithPlan {
                    plan: Box::new(plan),
                },
            )
            .await;
            assert!(
                run.decisions
                    .iter()
                    .any(|d| d.open && d.kind == DecisionKind::Gate),
                "{:?}",
                run.decisions
            );
            let after = answer_open(&engine, &run, "ok").await;
            assert_eq!(
                after.pull_request.is_some(),
                allowed,
                "{script}: {:?}",
                after.decisions
            );
            if !allowed {
                assert!(engine.events_for_run(&run.id).unwrap().iter().any(|e| matches!(&e.body,
                    EventBody::DeliveryJudged{results,..} if results.iter().any(|v|matches!(&v.verdict,
                        yunta_domain::event::CriterionVerdict::NoResult{cause} if cause.contains("passes on the base"))))));
                continue;
            }
            let sha = engine.fold_run_state(&run.id).unwrap().head_commit;
            let item = engine
                .merge_queue_enqueue(&yunta_protocol::methods::MergeQueueEnqueueParams {
                    project_id: None,
                    pr_number: 1,
                    run_id: run.id.clone(),
                    branch_name: engine.forge.get_pull_request(1).unwrap().head_branch,
                    target_branch: "main".into(),
                    pr_head_sha: sha.clone(),
                })
                .unwrap();
            let check = engine.evaluate_merge_queue_rejudgment(&item, &sha).await;
            match check {
                QueueJudgment::Passed => {}
                QueueJudgment::Unavailable(msg) | QueueJudgment::Failed(msg) => panic!("{msg}"),
            }
            let repo = engine.project_root();
            let git = engine.workspace().git();
            git.run(repo, &["checkout", "-b", "sync-proof", &sha])
                .unwrap();
            std::fs::write(repo.join("tests/parse.rs"), "exit 0\n").unwrap();
            git.run(repo, &["commit", "-am", "Change the proof"])
                .unwrap();
            let sync = git.rev_parse(repo, "HEAD").unwrap();
            let result = engine.evaluate_merge_queue_rejudgment(&item, &sync).await;
            match result {
                QueueJudgment::Unavailable(detail) => {
                    assert!(detail.contains("passes on the base"), "{detail}")
                }
                QueueJudgment::Failed(msg) => panic!("{msg}"),
                QueueJudgment::Passed => panic!("sync replaced the proof"),
            }
        }
    }

    /// Reached by: `crates/domain/src/scheduler.rs`, `crates/engine/src/projection.rs`
    #[tokio::test]
    async fn multiple_visible_plans_keep_distinct_checks_at_delivery() {
        let (_temp, engine, run) = open_approval_case(
            r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
inputs: {also: {type: bool, default: true}}
nodes:
  a: {kind: agent, prompt: A, outputs: {doc: tasks}}
  b: {kind: agent, prompt: B, outputs: {doc: tasks}}
  seed: {kind: command, after: [a, b], permissions: edit, scope: tree, script: "echo seed > README.md"}
  agree:
    after: [seed]
    kind: gate
    shows: [nodes.a.doc, {read: nodes.b.doc, when: 'inputs.also'}]
    ask: always
    options: [{id: ok, label: Approve}]
  ship: {kind: gate, after: [agree], shows: [changes], ask: always, options: [{id: ok, label: Ship}]}
"#,
        )
        .await;
        let id = &run.decisions.iter().find(|d| d.open).unwrap().id;
        let view = engine.get_decision(&run.id, id).unwrap();
        assert_eq!(view.kind, DecisionKind::Gate);
        assert!(view.plan.is_some());
        for index in [1, 2] {
            assert!(
                view.base_criteria
                    .iter()
                    .any(|c| c.criterion_id == format!("shown:{index}/task:implement-change:c1")),
                "{:?}",
                view.base_criteria
            );
        }
        let run = answer_open(&engine, &run, "ok").await;
        let events = engine.events_for_run(&run.id).unwrap();
        assert!(events.iter().any(|e| matches!(&e.body,
            EventBody::DeliveryJudged{results,..} if results.iter().filter(|r| r.name.contains("implement-change:c1")).map(|r|&r.name).collect::<BTreeSet<_>>().len() == 2)), "{events:#?}");
    }

    /// Reached by: `crates/domain/src/scheduler.rs`, `crates/engine/src/exec_loop/judge.rs`
    #[tokio::test]
    async fn an_excluded_writer_cannot_downgrade_a_delivery_gate() {
        let (_tmp, engine, run) = open_approval_case(r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
inputs: {extra: {type: bool, default: false}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  seed: {kind: command, after: [plan], permissions: edit, scope: tree, script: "echo seed > README.md"}
  approve: {kind: gate, after: [seed], shows: [nodes.plan.tasks], ask: always, options: [{id: ok, label: Approve}]}
  ship: {kind: gate, after: [approve], shows: [changes], ask: always, options: [{id: ok, label: Ship}]}
  extra: {kind: command, after: [ship], when: inputs.extra, permissions: edit, scope: tree, script: "true"}
"#).await;
        let run = answer_open(&engine, &run, "ok").await;
        assert!(!run
            .decisions
            .iter()
            .any(|d| d.open && d.kind == DecisionKind::Gate));
        assert!(engine.events_for_run(&run.id).unwrap().iter().any(|e| matches!(&e.body,
            EventBody::DeliveryJudged{results,..} if results.iter().any(|r|r.name=="task:implement-change:c1" &&
                matches!(r.verdict,yunta_domain::event::CriterionVerdict::Red{..})))));
    }

    /// Reached by: `crates/engine/src/exec_loop/judge.rs`, `crates/engine/src/exec_loop/tasks.rs`, `crates/domain/src/scheduler.rs`
    #[tokio::test]
    async fn routed_approval_after_edit_keeps_the_plan_shown_to_the_person() {
        let source = r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, when: 'count(run.changed) == 0', outputs: {tasks: tasks}}
  seed: {kind: command, after: [plan], permissions: edit, scope: tree, script: "echo seed > README.md"}
  confirm:
    kind: gate
    after: [seed]
    ask: always
    options: [{id: check, label: Check, to: approve, max: 1}, {id: ok, label: Continue}]
  approve: {kind: gate, standby: true, shows: [nodes.plan.tasks], ask: always, options: [{id: ok, label: Approve}]}
  publish: {kind: pull_request, after: [confirm]}
"#;
        let (_tmp, engine, first) = open_approval_case(source).await;
        let review = answer_open(&engine, &first, "check").await;
        let gate = review
            .decisions
            .iter()
            .find(|d| d.open && d.node.as_str() == "approve")
            .unwrap();
        assert!(engine
            .get_decision(&review.id, &gate.id)
            .unwrap()
            .plan
            .is_some());
        let approved = answer_open(&engine, &review, "ok").await;
        let run = answer_open(&engine, &approved, "ok").await;
        assert!(run.pull_request.is_none(), "{run:?}");
        assert!(engine.events_for_run(&run.id).unwrap().iter().any(|e| matches!(&e.body,
            EventBody::DeliveryJudged{results,..} if results.iter().any(|r|r.name=="task:implement-change:c1" &&
                matches!(r.verdict,yunta_domain::event::CriterionVerdict::Red{..})))));
    }

    /// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/exec_loop/judge.rs`, `crates/domain/src/scheduler.rs`
    #[tokio::test]
    async fn routed_delivery_preserves_approved_checks() {
        let start = r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  seed: {kind: command, after: [plan], permissions: edit, scope: tree, script: "echo seed > README.md"}
"#;
        for (path, choices) in [
            (
                r#"  approve: {kind: gate, after: [seed], shows: [nodes.plan.tasks], ask: always, options: [{id: ok, label: Approve}]}
  confirm:
    kind: gate
    after: [approve]
    shows: [changes]
    ask: always
    options: [{id: now, label: Publish, to: publish, max: 1}, {id: ok, label: Continue}]
  implement: {kind: command, after: [confirm], permissions: edit, scope: tree, script: "true"}
  publish: {kind: pull_request, standby: true}
"#,
                &["ok", "now"][..],
            ),
            (
                r#"  confirm:
    kind: gate
    after: [seed]
    ask: always
    options: [{id: check, label: Check, to: approve, max: 1}, {id: ok, label: Continue}]
  approve: {kind: gate, standby: true, shows: [nodes.plan.tasks], ask: always, options: [{id: ok, label: Approve}]}
  publish: {kind: pull_request, after: [confirm]}
"#,
                &["check", "ok", "ok"][..],
            ),
        ] {
            let (_tmp, engine, mut run) = open_approval_case(&format!("{start}{path}")).await;
            for choice in choices {
                run = answer_open(&engine, &run, choice).await;
            }
            assert!(run.pull_request.is_none(), "{path}");
            assert!(engine.events_for_run(&run.id).unwrap().iter().any(|e| matches!(&e.body,
                EventBody::DeliveryJudged{results,..} if results.iter().any(|r|r.name=="task:implement-change:c1" &&
                    matches!(r.verdict,yunta_domain::event::CriterionVerdict::Red{..})))), "{path}");
        }
    }

    /// Reached by: `crates/engine/src/exec_loop/judge.rs`, `crates/engine/src/exec_loop/tasks.rs`, `crates/domain/src/scheduler.rs`
    #[tokio::test]
    async fn an_intermediate_diff_cannot_demand_or_certify_future_work() {
        let source = r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  seed: {kind: command, after: [plan], permissions: edit, scope: tree, script: "echo seed > README.md"}
  approve: {kind: gate, after: [seed], shows: [nodes.plan.tasks], ask: always, options: [{id: ok, label: Approve}]}
  confirm: {kind: gate, after: [approve], shows: [changes], ask: always, options: [{id: ok, label: Continue}]}
  implement: {kind: command, after: [confirm], permissions: edit, scope: tree, script: "true"}
  publish: {kind: pull_request, after: [implement]}
"#;
        for tasks in [true, false] {
            let workflow = if tasks {
                source.replace("kind: command, after: [confirm], permissions: edit, scope: tree, script: \"true\"","kind: tasks, after: [confirm], plan: nodes.plan.tasks, prompt: Apply")
            } else {
                source.into()
            };
            let (_tmp, engine, run) = open_approval_case(&workflow).await;
            let confirm = answer_open(&engine, &run, "ok").await;
            let decision = confirm.decisions.iter().find(|d| d.open).unwrap();
            assert_eq!(
                (decision.node.as_str(), decision.kind),
                ("confirm", DecisionKind::Gate),
                "{:?}",
                confirm.decisions
            );
            if !tasks {
                let final_check = answer_open(&engine, &confirm, "ok").await;
                assert!(final_check.pull_request.is_none());
                assert!(engine.events_for_run(&run.id).unwrap().iter().any(|e|matches!(&e.body,
                    EventBody::DeliveryJudged{results,..} if results.iter().any(|r|r.name=="task:implement-change:c1" &&
                        matches!(r.verdict,yunta_domain::event::CriterionVerdict::Red{..})))));
            }
        }
    }

    /// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/exec_loop/judge.rs`, `crates/domain/src/scheduler.rs`
    #[tokio::test]
    async fn a_revised_plan_can_be_approved_before_its_implementation_restarts() {
        use yunta_testkit::agent_double::{
            ProtocolTestMode, ProtocolTestProvider, TestProviderTrace,
        };
        let (_temp, engine, _) = open_test_engine();
        std::fs::write(
            engine.project_root.join(".yunta/config.yaml"),
            "version: 1\nrunners: {builder: {provider: codex}}\n",
        )
        .unwrap();
        engine.set_provider_factory(ProtocolTestProvider::factory(
            ProtocolTestMode::AutoFulfill,
            TestProviderTrace::new(),
        ));
        engine
            .workflows()
            .save(
                "adjust-plan",
                &WorkflowPlace::Project,
                r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  approve:
    kind: gate
    shows: [nodes.plan.tasks, changes]
    ask: always
    options: [{id: approve, label: Approve}]
  implement:
    kind: tasks
    plan: nodes.plan.tasks
    after: [approve]
    prompt: Implement
  apply:
    kind: command
    after: [implement]
    permissions: edit
    scope: tree
    script: "echo updated >> README.md"
  ship:
    kind: gate
    after: [apply]
    ask: always
    shows: [changes]
    options:
      - {id: adjust, label: Revise, to: plan, max: 2}
      - {id: local, label: Keep locally}
"#,
                &ExpectedRevision::Absent,
            )
            .unwrap();
        let actor = Actor::person("alice", Surface::Cli);
        let mut run = engine
            .start_run(
                &RunRequest {
                    workflow: "adjust-plan".into(),
                    ..Default::default()
                },
                actor.clone(),
            )
            .await
            .unwrap();
        for (node, option) in [
            ("approve", "approve"),
            ("ship", "adjust"),
            ("approve", "approve"),
            ("ship", "local"),
        ] {
            let gate = run.decisions.iter().find(|d| d.open).unwrap();
            assert_eq!(
                (gate.node.as_str(), gate.kind),
                (node, DecisionKind::Gate),
                "{:?}",
                run.decisions
            );
            run = engine
                .resolve_decision(
                    &DecisionResolveParams {
                        run_id: run.id.clone(),
                        decision_id: gate.id.clone(),
                        option: OptionId::parse(option).unwrap(),
                        text: None,
                        answers: BTreeMap::new(),
                        delegated_actor: None,
                        expected_revision: Some(run.revision),
                    },
                    actor.clone(),
                )
                .await
                .unwrap();
        }
        assert_eq!(run.status, RunStatus::Finished);
        let events = engine.events_for_run(&run.id).unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e.body, EventBody::TaskClosed { passed: true, .. }))
                .count(),
            2
        );
        assert!(events
            .iter()
            .rev()
            .find_map(|e| match &e.body {
                EventBody::DeliveryJudged { results, .. } =>
                    Some(results.iter().any(|r| r.name == "task:implement-change:c1")),
                _ => None,
            })
            .unwrap());
    }

    /// An approval can bind a new check without changing the candidate commit.
    /// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/domain/src/scheduler.rs`, `crates/domain/src/fold.rs`, `crates/engine/src/projection.rs`
    #[tokio::test]
    async fn a_conditional_plan_approval_rechecks_the_same_commit_only_when_shown() {
        use yunta_testkit::agent_double::{
            ProtocolTestMode, ProtocolTestProvider, TestProviderTrace,
        };
        for required in [false, true] {
            let (_temp, engine, _) = open_test_engine();
            std::fs::write(
                engine.project_root.join(".yunta/config.yaml"),
                "version: 1\nrunners: {builder: {provider: codex}}\n",
            )
            .unwrap();
            engine.set_provider_factory(ProtocolTestProvider::factory(
                ProtocolTestMode::AutoFulfillWithPlanGuard {
                    command: "grep -q base README.md".into(),
                },
                TestProviderTrace::new(),
            ));
            engine
                .workflows()
                .save(
                    "check-plan",
                    &WorkflowPlace::Project,
                    r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
inputs: {consult: {type: bool, default: false}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  apply:
    kind: command
    after: [plan]
    permissions: edit
    scope: tree
    script: "echo updated > README.md"
  approve:
    kind: gate
    after: [apply]
    shows: [{read: nodes.plan.tasks, when: 'inputs.consult'}, changes]
    ask: always
    options: [{id: approve, label: Approve}]
  publish: {kind: pull_request, after: [approve]}
"#,
                    &ExpectedRevision::Absent,
                )
                .unwrap();
            let actor = Actor::person("alice", Surface::Cli);
            let before = engine
                .start_run(
                    &RunRequest {
                        workflow: "check-plan".into(),
                        inputs: BTreeMap::from([("consult".into(), required.to_string())]),
                        ..Default::default()
                    },
                    actor.clone(),
                )
                .await
                .unwrap();
            let gate = before
                .decisions
                .iter()
                .find(|d| d.open && d.node.as_str() == "approve")
                .unwrap();
            let shown = engine.get_decision(&before.id, &gate.id).unwrap();
            assert_eq!(shown.plan.is_some(), required);
            let after = engine
                .resolve_decision(
                    &DecisionResolveParams {
                        run_id: before.id.clone(),
                        decision_id: gate.id.clone(),
                        option: OptionId::parse("approve").unwrap(),
                        text: None,
                        answers: BTreeMap::new(),
                        delegated_actor: None,
                        expected_revision: None,
                    },
                    actor,
                )
                .await
                .unwrap();
            assert_eq!(
                after.pull_request.is_some(),
                !required,
                "consult={required}"
            );
            let events = engine.events_for_run(&before.id).unwrap();
            let results: Vec<_> = events
                .iter()
                .filter_map(|e| match &e.body {
                    EventBody::DeliveryJudged {
                        commit, results, ..
                    } => Some((commit, results)),
                    _ => None,
                })
                .collect();
            if required {
                assert_eq!(results.len(), 2);
                assert_eq!(results[0].0, results[1].0);
                assert!(results[1]
                    .1
                    .iter()
                    .any(|c| c.name == "task:implement-change:c1"
                        && matches!(c.verdict, yunta_domain::event::CriterionVerdict::Red { .. })));
            }
        }
    }

    #[test]
    fn frozen_runner_choices_replay_but_cannot_replace_new_review_groups() {
        let config = yunta_domain::config::parse_single_config(
            "version: 1\nrunners:\n  one: {provider: claude}\n  two: {provider: codex}\n",
        )
        .unwrap();
        let mut workflow = parse_workflow(
            "version: 1\nnodes:\n  review: {kind: agent, runners: [one, two], permissions: read, prompt: Review}\n"
        ).unwrap();
        let request = RunRequest {
            workflow: "review".into(),
            runners: BTreeMap::from([(
                "review".into(),
                yunta_domain::id::RunnerName::parse("one").unwrap(),
            )]),
            ..Default::default()
        };
        let err =
            apply_run_request_overrides(&mut workflow, &mut BTreeMap::new(), &request, &config)
                .unwrap_err();
        assert_eq!(err.rule.as_deref(), Some("review_roles_required"));
        apply_run_request_overrides_raw(
            &mut workflow,
            &mut BTreeMap::new(),
            false,
            &request.runners,
            &config.run,
        )
        .unwrap();
        assert!(
            matches!(&workflow.nodes.values().next().unwrap().kind, NodeKind::Agent(a) if a.runners.is_empty() && a.runner.as_ref().is_some_and(|r| r.as_str() == "one"))
        );
    }

    #[tokio::test]
    async fn committed_answer_with_missing_workflow_stops_before_continuation() {
        let (_tmp, engine, _) = open_test_engine();
        std::fs::write(
            engine.project_root().join(".yunta/config.yaml"),
            "version: 1\n",
        )
        .unwrap();
        engine.workflows().save(
            "gate", &WorkflowPlace::Project,
            "version: 1\nnodes:\n  review:\n    kind: gate\n    ask: always\n    options: [{id: accept, label: Accept}]\n",
            &ExpectedRevision::Absent,
        ).unwrap();
        let actor = Actor::person("alice", Surface::Web);
        let run = engine
            .start_run(
                &RunRequest {
                    workflow: "gate".into(),
                    ..Default::default()
                },
                actor.clone(),
            )
            .await
            .unwrap();
        let params = DecisionResolveParams {
            run_id: run.id.clone(),
            decision_id: run.decisions.iter().find(|d| d.open).unwrap().id.clone(),
            option: OptionId::parse("accept").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            delegated_actor: None,
            expected_revision: Some(run.revision),
        };
        assert!(engine
            .commit_decision(
                &DecisionSubmission::scoped(params.clone()),
                actor.clone(),
                &[],
                None,
                false
            )
            .unwrap());
        let source = engine
            .events_for_run(&run.id)
            .unwrap()
            .into_iter()
            .find_map(|event| match event.body {
                EventBody::RunCreated {
                    workflow_digest, ..
                } => Some(workflow_digest),
                _ => None,
            })
            .unwrap();
        engine.run_workflows.lock().unwrap().clear();
        assert!(engine.blobs.delete(&source).unwrap());
        let err = engine.drive_run(&run.id, actor).await.unwrap_err();
        assert_eq!(err.rule.as_deref(), Some("workflow_rehydration"));
        let stopped = engine.fold_run_state(&run.id).unwrap();
        assert_eq!(stopped.status, RunStatus::Stopped);
        assert!(stopped.open_decisions.is_empty());
        assert!(matches!(
            stopped.stop_reason,
            Some(StopReason::EngineFault { .. })
        ));
    }

    async fn start_parent_without_checks(engine: &Engine) -> RunId {
        std::fs::write(
            engine.project_root().join(".yunta/config.yaml"),
            "version: 1\n",
        )
        .unwrap();
        engine
            .workflows()
            .save(
                "noop",
                &WorkflowPlace::Project,
                r#"version: 1
description: No checks
defaults:
  on_failure: { "*": ask }
nodes:
  task:
    kind: command
    script: "true"
"#,
                &ExpectedRevision::Absent,
            )
            .unwrap();
        engine
            .start_run(
                &RunRequest {
                    workflow: "noop".into(),
                    ..Default::default()
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap()
            .id
    }

    /// A peer can delete a foreign run after the pruning pod lists it.
    /// Reached by: `crates/server/src/dispatch.rs`
    #[tokio::test]
    async fn scoped_prune_skips_deleted_runs_but_fails_closed_on_unknown_owners() {
        let (_dir, engine, _) = open_test_engine();
        let run = start_parent_without_checks(&engine).await;
        let params = RunPruneParams {
            include_finished: true,
            dry_run: true,
        };
        let err = engine
            .prune_runs_with_resolver(
                &params,
                Some("other"),
                |_| Ok(None),
                None,
                |_, _| unreachable!(),
            )
            .unwrap_err();
        assert_eq!(err.rule.as_deref(), Some("prune_owner_unavailable"));
        assert!(!err.fix.contains(run.as_str()));
        let result = engine
            .prune_runs_with_resolver(
                &params,
                Some("other"),
                |rid| {
                    assert_eq!(rid, &run);
                    let (deleted, _) = engine
                        .store
                        .delete_runs_records_with_public_event(
                            std::slice::from_ref(rid),
                            false,
                            None,
                        )
                        .unwrap();
                    assert_eq!(deleted.as_slice(), std::slice::from_ref(&run));
                    Ok(None)
                },
                None,
                |_, _| unreachable!(),
            )
            .unwrap();
        assert!(result.deleted_runs.is_empty());
        assert!(engine.list_runs().unwrap().is_empty());
    }

    /// A queue item with no checks still needs a real commit, even when the
    /// forge supplies a full object ID that Git accepts without a lookup.
    /// Reached by: `crates/workspace/src/git.rs`
    #[tokio::test]
    async fn queue_requires_the_exact_synced_commit_even_without_checks() {
        let (dir, engine, _) = open_test_engine();
        let run = start_parent_without_checks(&engine).await;
        let git = engine.workspace.git();
        let repo = engine.project_root();
        let remote = dir.path().join("remote");
        std::fs::create_dir(&remote).unwrap();
        git.run(&remote, &["init", "-b", "feature"]).unwrap();
        git.run(&remote, &["commit", "--allow-empty", "-m", "base"])
            .unwrap();
        git.run(&remote, &["branch", "main"]).unwrap();
        git.run(&remote, &["commit", "--allow-empty", "-m", "synced"])
            .unwrap();
        let synced = git.rev_parse(&remote, "HEAD").unwrap();
        engine
            .forge
            .open_pull_request(
                &yunta_forge::port::PullRequestSpec {
                    head_branch: "feature".into(),
                    base_branch: "main".into(),
                    title: "Feature".into(),
                    body: String::new(),
                    draft: false,
                },
                &synced,
            )
            .unwrap();
        let item = engine
            .merge_queue_enqueue(&yunta_protocol::methods::MergeQueueEnqueueParams {
                project_id: None,
                pr_number: 1,
                run_id: run,
                branch_name: "feature".into(),
                target_branch: "main".into(),
                pr_head_sha: git.rev_parse(repo, "HEAD").unwrap(),
            })
            .unwrap();
        assert!(matches!(
            engine.evaluate_merge_queue_rejudgment(&item, &synced).await,
            QueueJudgment::Unavailable(_)
        ));

        git.run(repo, &["remote", "add", "origin", remote.to_str().unwrap()])
            .unwrap();
        let mut invalid = item.clone();
        invalid.branch_name = "main:refs/heads/unrelated".into();
        assert!(matches!(
            engine
                .evaluate_merge_queue_rejudgment(&invalid, &synced)
                .await,
            QueueJudgment::Unavailable(_)
        ));
        assert!(git.rev_parse(repo, "refs/heads/unrelated").is_err());
        assert!(matches!(
            engine.evaluate_merge_queue_rejudgment(&item, &synced).await,
            QueueJudgment::Passed
        ));
        assert_eq!(git.rev_parse(repo, "FETCH_HEAD").unwrap(), synced);
        assert!(matches!(
            engine
                .evaluate_merge_queue_rejudgment(&item, &"f".repeat(synced.len()))
                .await,
            QueueJudgment::Unavailable(_)
        ));
    }

    #[test]
    fn config_cache_detects_same_millisecond_edits_and_policy_clamping() {
        let (_dir, engine, _forge) = open_test_engine();
        let cfg_path = engine.project_root().join(".yunta/config.yaml");
        std::fs::write(
            &cfg_path,
            "version: 1\ncommands:\n  first:\n    cmd: \"echo first\"\n",
        )
        .unwrap();
        let first = engine.load_config();
        assert!(first.run.commands.keys().any(|k| k.as_str() == "first"));

        // Overwrite immediately without sleeping: byte-exact cache must invalidate.
        std::fs::write(
            &cfg_path,
            "version: 1\ncommands:\n  second:\n    cmd: \"echo second\"\n",
        )
        .unwrap();
        let second = engine.load_config();
        assert!(!second.run.commands.keys().any(|k| k.as_str() == "first"));
        assert!(second.run.commands.keys().any(|k| k.as_str() == "second"));

        // Updating active_policy must take effect immediately even while file bytes are unchanged.
        let pol = OrgPolicy {
            permissions_paths_deny: vec!["secrets/**".to_string()],
            ..OrgPolicy::default()
        };
        engine.set_active_policy(Some(pol));
        let clamped = engine.load_config();
        assert!(
            clamped
                .run
                .permissions
                .paths_deny
                .iter()
                .any(|p| p == "secrets/**"),
            "active policy clamping must reflect immediately on cached config"
        );
    }

    #[test]
    fn adoption_cache_stays_consistent_across_promote_and_rollback_demotion() {
        let (_dir, engine, _forge) = open_test_engine();
        engine
            .record_deployment_status(&yunta_protocol::methods::DeploymentStatusParams {
                project_id: Some("default".into()),
                environment: "prod".into(),
                merge_sha: "abc123".into(),
                outcome: yunta_domain::cluster::DeploymentOutcome::Deployed,
            })
            .unwrap();
        engine
            .set_clean_pr_streak("default", "project/fast", 30)
            .unwrap();

        let promoted = engine
            .adoption_promote(
                &AdoptionPromoteParams {
                    project_id: Some("default".into()),
                    pack_ref: "project/fast".into(),
                    target_level: 3,
                },
                None,
            )
            .unwrap();
        assert_eq!(promoted.current_level, AdoptionLevel::SelectiveAutoMerge);

        let rolled_back = engine
            .record_deployment_status(&yunta_protocol::methods::DeploymentStatusParams {
                project_id: Some("default".into()),
                environment: "prod".into(),
                merge_sha: "def456".into(),
                outcome: yunta_domain::cluster::DeploymentOutcome::RolledBack,
            })
            .unwrap();
        assert_eq!(rolled_back.demoted_packs, 1);

        let after = engine
            .adoption_status(
                &AdoptionStatusParams {
                    project_id: Some("default".into()),
                    pack_ref: Some("project/fast".into()),
                },
                None,
            )
            .unwrap();
        assert_eq!(
            after.current_level,
            AdoptionLevel::FullEvidence,
            "rollback demotion must immediately invalidate cached Level 3"
        );
    }

    #[tokio::test]
    async fn checked_wf_cache_invalidates_on_workflow_config_policy_and_gc() {
        use yunta_domain::ingestion::{
            ContentTrust, WorkItemEnvelope, WorkItemPayload, WorkItemPriority, WorkItemSource,
            WorkItemTarget, WorkItemTriggerActor,
        };

        let (_dir, engine, _forge) = open_test_engine();
        let engine = Arc::new(engine);
        let cfg_path = engine.project_root().join(".yunta/config.yaml");
        let wf_path = engine.project_root().join(".yunta/workflows/cached.yaml");
        std::fs::create_dir_all(wf_path.parent().unwrap()).unwrap();
        std::fs::write(
            &cfg_path,
            "version: 1\ncommands:\n  check-a:\n    cmd: \"true\"\n",
        )
        .unwrap();
        std::fs::write(
            &wf_path,
            "version: 1\ndescription: cached wf\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  g:\n    kind: gate\n    ask: always\n    options:\n      - { id: ok, label: Ok }\n",
        )
        .unwrap();

        let make_params = |key: &str| IngestionSubmitParams {
            envelope: WorkItemEnvelope {
                source: WorkItemSource::Github,
                external_id: format!("acme/app#{key}"),
                fingerprint: format!("fp-{key}"),
                idempotency_key: key.to_string(),
                target: WorkItemTarget {
                    workspace: None,
                    work_item: None,
                    project_id: "default".into(),
                    workflow: "cached".into(),
                    priority: WorkItemPriority::Normal,
                },
                trigger_actor: WorkItemTriggerActor {
                    external_account_id: "alice".into(),
                },
                content_trust: ContentTrust::Internal,
                payload: WorkItemPayload {
                    title: key.to_string(),
                    body_markdown: "body".into(),
                    issue_type: None,
                    labels: Vec::new(),
                    acceptance_criteria: Vec::new(),
                    artifacts: Vec::new(),
                },
                callback: None,
            },
            cooldown_ms: None,
        };
        let actor = Actor {
            kind: yunta_domain::event::ActorKind::Person,
            id: "alice".into(),
            via: Surface::Bridge,
            relayed_by: None,
        };

        // First ingest populates checked_wf_cache; second hits it.
        let r1 = engine
            .ingest_work_item(&make_params("k1"), None, actor.clone())
            .await
            .unwrap();
        assert!(r1.accepted);
        assert_eq!(engine.checked_wf_cache.lock().unwrap().entries.len(), 1);
        let r2 = engine
            .ingest_work_item(&make_params("k2"), None, actor.clone())
            .await
            .unwrap();
        assert!(r2.accepted);

        // Deleting the workflow blob on disk while cached must re-persist the blob on cache hit.
        let cached_digest = engine
            .checked_wf_cache
            .lock()
            .unwrap()
            .entries
            .values()
            .next()
            .unwrap()
            .1
            .clone();
        engine.blobs.delete(&cached_digest).unwrap();
        assert!(!engine.blobs.exists(&cached_digest));
        let r2b = engine
            .ingest_work_item(&make_params("k2b"), None, actor.clone())
            .await
            .unwrap();
        assert!(r2b.accepted);
        assert!(
            engine.blobs.exists(&cached_digest),
            "cache hit must re-persist missing workflow blob"
        );

        // Editing workflow to an invalid command reference must immediately fail (not serve stale cache).
        std::fs::write(
            &wf_path,
            "version: 1\ndescription: broken wf\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  g:\n    kind: gate\n    ask: always\n    options:\n      - { id: ok, label: Ok }\n  run-bad:\n    kind: command\n    after: [g]\n    run: missing-cmd\n",
        )
        .unwrap();
        let bad = engine
            .ingest_work_item(&make_params("k3"), None, actor.clone())
            .await;
        assert!(
            bad.is_err(),
            "edited invalid workflow must not hit stale cache"
        );

        // Adding `missing-cmd` to config.yaml bumps config_rev so re-checking succeeds and prunes older revisions.
        std::fs::write(
            &cfg_path,
            "version: 1\ncommands:\n  missing-cmd:\n    cmd: \"true\"\n",
        )
        .unwrap();
        let ok_after_cfg = engine
            .ingest_work_item(&make_params("k4"), None, actor.clone())
            .await;
        assert!(ok_after_cfg.is_ok(), "got {ok_after_cfg:?}");
        assert_eq!(engine.checked_wf_cache.lock().unwrap().entries.len(), 1);

        // `set_active_policy` and non-dry-run `gc` must clear checked_wf_cache and bump its epoch.
        let epoch_before = engine.checked_wf_cache.lock().unwrap().epoch;
        assert!(!engine.checked_wf_cache.lock().unwrap().entries.is_empty());
        engine.set_active_policy(Some(OrgPolicy::default()));
        {
            let guard = engine.checked_wf_cache.lock().unwrap();
            assert!(guard.entries.is_empty());
            assert_ne!(guard.epoch, epoch_before);
        }
        engine.set_active_policy(None);
        engine
            .ingest_work_item(&make_params("k5"), None, actor.clone())
            .await
            .unwrap();
        assert!(!engine.checked_wf_cache.lock().unwrap().entries.is_empty());
        let epoch_before_gc = engine.checked_wf_cache.lock().unwrap().epoch;
        engine.gc(false).unwrap();
        {
            let guard = engine.checked_wf_cache.lock().unwrap();
            assert!(guard.entries.is_empty());
            assert_ne!(guard.epoch, epoch_before_gc);
        }

        // Workflows referencing `call` targets succeed and bypass `checked_wf_cache` so edits
        // to called workflows take effect immediately without stale cache hits.
        let callee_path = engine.project_root().join(".yunta/workflows/callee.yaml");
        std::fs::write(
            &callee_path,
            "version: 1\ndescription: callee\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  g:\n    kind: gate\n    ask: always\n    options:\n      - { id: ok, label: Ok }\n",
        )
        .unwrap();
        std::fs::write(
            &wf_path,
            "version: 1\ndescription: caller\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  c:\n    kind: call\n    workflow: callee\n",
        )
        .unwrap();
        let caller_wf = parse_workflow(&std::fs::read_to_string(&wf_path).unwrap()).unwrap();
        assert!(workflow_has_external_check_refs(&caller_wf));
        let call_res = engine
            .ingest_work_item(&make_params("k6"), None, actor.clone())
            .await
            .expect("valid call workflow must ingest cleanly");
        assert!(call_res.run_id.is_some());
        assert!(
            engine.checked_wf_cache.lock().unwrap().entries.is_empty(),
            "call workflows must bypass checked_wf_cache"
        );

        // Workflows referencing prompt files also bypass `checked_wf_cache` at runtime.
        std::fs::write(
            &cfg_path,
            "version: 1\nrunners:\n  coder:\n    provider: claude\n    model: sonnet\ncommands:\n  check-a:\n    cmd: \"true\"\n",
        )
        .unwrap();
        let prompt_dir = engine.project_root().join(".yunta/prompts");
        std::fs::create_dir_all(&prompt_dir).unwrap();
        std::fs::write(prompt_dir.join("ext.md"), "Do ${inputs.request}").unwrap();
        std::fs::write(
            &wf_path,
            "version: 1\ndescription: prompt-file\ninputs:\n  request:\n    type: text\n    default: ok\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  g:\n    kind: gate\n    ask: always\n    options:\n      - { id: ok, label: Ok }\n  a:\n    kind: agent\n    after: [g]\n    runner: coder\n    permissions: read\n    prompt: { file: prompts/ext.md }\n  settle:\n    kind: gate\n    after: [a]\n    ask: always\n    shows: [findings]\n    options:\n      - { id: ok, label: Ok }\n",
        )
        .unwrap();
        let pf_wf = parse_workflow(&std::fs::read_to_string(&wf_path).unwrap()).unwrap();
        assert!(workflow_has_external_check_refs(&pf_wf));
        let r7 = engine
            .ingest_work_item(&make_params("k7"), None, actor)
            .await
            .unwrap();
        assert!(r7.accepted);
        assert!(
            engine.checked_wf_cache.lock().unwrap().entries.is_empty(),
            "workflows with external prompt file references must never populate checked_wf_cache"
        );
    }

    #[test]
    fn active_redactor_includes_config_secrets_forge_token_cached_exec_and_extra_hook() {
        let tmp = TempDir::new().unwrap();
        let proj = tmp.path().join("repo");
        let person = tmp.path().join("person");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(proj.join(".yunta")).unwrap();
        std::fs::create_dir_all(&person).unwrap();

        let sec_file = tmp.path().join("api-secret.txt");
        let forge_file = tmp.path().join("forge-token.txt");
        std::fs::write(&sec_file, "cfg-secret-999\n").unwrap();
        std::fs::write(&forge_file, "ghp_forgeSecret777\n").unwrap();

        std::fs::write(
            person.join("config.yaml"),
            format!(
                "version: 1\nsecrets:\n  API_KEY:\n    file: \"{}\"\nforge:\n  token:\n    file: \"{}\"\n",
                sec_file.display(),
                forge_file.display()
            ),
        )
        .unwrap();

        let engine = Engine::open(
            proj,
            person,
            data,
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        engine.remember_redaction_secrets(["exec-helper-secret-555".to_string()]);
        engine.set_extra_redaction_secrets_hook(Arc::new(|| {
            vec!["gateway-provider-key-333".to_string()]
        }));

        let sample = "a=cfg-secret-999 b=ghp_forgeSecret777 c=exec-helper-secret-555 d=gateway-provider-key-333 ok=1";
        let clean = engine.active_redactor().redact(sample);
        assert_eq!(
            clean,
            "a=[REDACTED] b=[REDACTED] c=[REDACTED] d=[REDACTED] ok=1"
        );

        let handle_clean = engine.runtime_handle().active_redactor().redact(sample);
        assert_eq!(handle_clean, clean);
    }

    /// Two concurrent admissions sharing one reserved run id serialize on that id:
    /// the second waits while the first evaluates its launch report, then gets back
    /// the committed run without evaluating its own report or hitting `limits.parallel_runs`.
    /// Reached by: `crates/server/src/dispatch/work.rs`, `crates/server/src/dispatch.rs`
    #[tokio::test]
    async fn concurrent_reserved_run_admissions_serialize_and_skip_second_launch_report() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::task::{Context, Poll, Waker};

        let (_tmp, engine, _) = open_test_engine();
        std::fs::write(
            engine.project_root().join(".yunta/config.yaml"),
            "version: 1\nlimits:\n  parallel_runs: 1\n",
        )
        .unwrap();
        engine
            .workflows()
            .save(
                "noop",
                &WorkflowPlace::Project,
                "version: 1\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  step:\n    kind: command\n    script: \"true\"\n",
                &ExpectedRevision::Absent,
            )
            .unwrap();

        let reserved = engine.allocate_run_id();
        let req = RunRequest {
            workflow: "noop".into(),
            request: Some("reserved workspace start".into()),
            ..Default::default()
        };
        let actor = Actor::person("alice", Surface::Cli);

        let first_entered = Arc::new(AtomicBool::new(false));
        let first_entered_flag = Arc::clone(&first_entered);
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<Result<(), ProtocolError>>();

        let second_checked = Arc::new(AtomicBool::new(false));
        let second_checked_flag = Arc::clone(&second_checked);

        let params = RunStartParams {
            run: req,
            ..Default::default()
        };
        let first = engine.admit_run_for_project_scoped(
            &params,
            Some("default"),
            actor.clone(),
            true,
            Some(reserved.clone()),
            async move {
                first_entered_flag.store(true, Ordering::SeqCst);
                release_rx.await.unwrap()
            },
        );
        let second = engine.admit_run_for_project_scoped(
            &params,
            Some("default"),
            actor.clone(),
            true,
            Some(reserved.clone()),
            async move {
                second_checked_flag.store(true, Ordering::SeqCst);
                Err(ProtocolError::refused(
                    "launch_report_conflict",
                    "conflicting launch report must not run for an already-started reserved run",
                ))
            },
        );
        tokio::pin!(first);
        tokio::pin!(second);

        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(first.as_mut().poll(&mut cx), Poll::Pending));
        assert!(first_entered.load(Ordering::SeqCst));

        assert!(matches!(second.as_mut().poll(&mut cx), Poll::Pending));
        assert!(!second_checked.load(Ordering::SeqCst));

        release_tx.send(Ok(())).unwrap();
        let first_admission = first.await.unwrap();
        assert!(matches!(first_admission, Admission::Created(ref id) if id == &reserved));

        let second_admission = second.await.unwrap();
        assert!(matches!(
            second_admission,
            Admission::AlreadyStarted(ref run) if run.id == reserved
        ));
        assert!(!second_checked.load(Ordering::SeqCst));
        assert_eq!(engine.list_runs().unwrap().len(), 1);

        let ordinary_req = RunRequest {
            workflow: "noop".into(),
            idempotency_key: Some(reserved.as_str().to_string()),
            ..Default::default()
        };
        let err = engine
            .admit_run_for_project_scoped(
                &RunStartParams {
                    run: ordinary_req,
                    ..Default::default()
                },
                Some("default"),
                actor,
                true,
                None,
                std::future::ready(Err(ProtocolError::refused(
                    "ordinary_key_checked",
                    "reserved admission must not populate ordinary idempotency keys",
                ))),
            )
            .await
            .unwrap_err();
        assert_eq!(err.rule.as_deref(), Some("ordinary_key_checked"));
    }
}
