//! Core event-sourced workflow engine managing runs, decisions, notes, tasks,
//! confined execution, forge sync, workflows, and packs.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use yunta_domain::check::{check_workflow, CheckContext, CheckProfile, CheckedWorkflow};
use yunta_domain::config::{parse_config, resolve_layers, Config, ConfigScope};
use yunta_domain::document::{DocumentKind, Receipt, TasksDocument};
use yunta_domain::event::{
    Actor, CapKind, CriterionJudgment, CriterionPhase, CriterionVerdict, DecisionKind,
    DecisionOption, DecisionResolutionHow, Event, EventBody, Failure, RunStatus, StopReason,
};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{
    DecisionId, Digest, LeaseId, NodeId, NodePath, OptionId, ProjectId, RunId, Seq, Timestamp,
    WorkflowName,
};
use yunta_domain::ingestion::{
    effective_adoption_level, AdoptionLevel, ContentTrust, UntrustedMode,
    DEFAULT_INCIDENT_COOLDOWN_MS,
};
use yunta_domain::learning::{
    check_learning_proposal_guard, cluster_learning_signals, LearningProposal,
    LearningProposalStatus, LearningSignal, DEFAULT_LEARNING_MIN_CLUSTER_RUNS,
    DEFAULT_LEARNING_MIN_INCIDENCE_PCT, DEFAULT_LEARNING_REJECT_COOLDOWN_MS,
};
use yunta_domain::metrics::{ActorAttributionCeiling, MetricsSummaryView};
use yunta_domain::naming::{resolve_workspace_names, ResolvedWorkspaceNames};
use yunta_domain::policy::OrgPolicy;
use yunta_domain::rag::RagReplayKey;
use yunta_domain::scheduler::{next, Step};
use yunta_domain::workflow::{parse_workflow, NodeKind, OutputType, Workflow};
use yunta_exec::command::run_confined_command;
use yunta_forge::port::{ForgePort, PullRequestSpec};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AdoptionPromoteParams, AdoptionStatusParams, AdoptionStatusView, BoxRunResult,
    DecisionNoteParams, DecisionResolveParams, IngestionSubmitParams, IngestionSubmitResult,
    KnowledgeGetParams, KnowledgeGetResult, KnowledgeResolveParams, KnowledgeResolveResult,
    KnowledgeSearchParams, KnowledgeSearchResult, KnowledgeSyncParams, KnowledgeSyncResult,
    LearningDismissParams, LearningProposalsResult, LearningSignalsParams, LearningSignalsResult,
    LearningTriggerParams, LearningTriggerResult, MetricsExportResult, MetricsFlakyResult,
    RunGrantParams, RunRequest, RunResumeParams, SessionMessageParams, WorkspacePreviewParams,
};
use yunta_protocol::views::{
    DecisionView, PreflightReport, ProviderStatusView, RunView, StatsView, VerifyReport,
};
use yunta_sandbox::compose::{
    ComposeBackend, ComposeEnvManager, ProvisionedEnvironment, TeardownReport,
};
use yunta_sandbox::confinement::{Confinement, Network, ResourceLimits};
use yunta_sandbox::env::{
    build_session_env, write_session_git_config, SecretRedactor, SessionEnvSpec,
};
use yunta_store::blobs::LocalBlobStore;
use yunta_store::sqlite::{IncidentCheck, SqliteStore};
use yunta_store::traits::{BlobStore, EventStore, ObjectRefOwner};
use yunta_workspace::manager::WorkspaceManager;

use crate::knowledge::KnowledgeRegistry;
use crate::notes::extract_passage;
use crate::packs::PackManager;
use crate::projection::{
    compute_stats, project_decision_view, project_run_view, verify_run_receipt,
};
use crate::rag::{RagBroker, RagQueryContext, RagQueryResult};
use crate::workflows::{sha256_hex, WorkflowStore};

/// Injected clock closure so tests run deterministically with zero wall-clock sleeps.
pub type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

/// Resolved per-stage input maps produced when an initiative stage unlocks downstream stages.
pub type StageInputMap = BTreeMap<String, BTreeMap<String, String>>;

/// Maximum blob size accepted for engine-stored documents and notes (4 MiB).
const DEFAULT_MAX_OBJECT_BYTES: u64 = 4 * 1024 * 1024;

/// Default confined command timeout in seconds for `command` nodes and `box.run`.
const COMMAND_NODE_TIMEOUT_SECS: u64 = 120;

/// Event-sourced Yunta execution engine backing the local daemon and tests.
pub struct Engine {
    project_root: PathBuf,
    person_root: PathBuf,
    data_dir: PathBuf,
    store: Mutex<SqliteStore>,
    blobs: Arc<LocalBlobStore>,
    workspace: WorkspaceManager,
    workflows: WorkflowStore,
    packs: PackManager,
    knowledge: Arc<KnowledgeRegistry>,
    rag: Arc<RagBroker>,
    compose_envs: ComposeEnvManager,
    k8s_envs: crate::cluster::K8sEnvManager,
    merge_queue_config: Mutex<yunta_domain::merge_queue::MergeQueueConfig>,
    forge: Arc<dyn ForgePort>,
    clock: Clock,
    id_counter: Mutex<u128>,
    idempotency: Mutex<BTreeMap<String, RunId>>,
    requests: Mutex<BTreeMap<RunId, String>>,
    run_workflows: Mutex<BTreeMap<RunId, CheckedWorkflow>>,
    run_prs: Mutex<BTreeMap<RunId, u64>>,
    external_sandbox: bool,
}

impl Engine {
    /// Opens or initializes an [`Engine`] on `project_root` storing SQLite, blobs,
    /// and worktrees inside `data_dir`.
    pub fn open(
        project_root: PathBuf,
        person_root: PathBuf,
        data_dir: PathBuf,
        forge: Arc<dyn ForgePort>,
        clock: Clock,
        external_sandbox: bool,
    ) -> Result<Self, ProtocolError> {
        std::fs::create_dir_all(&data_dir).map_err(io_err)?;
        let db_path = data_dir.join("yunta.db");
        let store = SqliteStore::open(&db_path).map_err(store_err)?;
        let blobs = Arc::new(LocalBlobStore::open(data_dir.join("objects")).map_err(store_err)?);
        let workspace = WorkspaceManager::new(project_root.clone(), data_dir.join("worktrees"))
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
        let k8s_envs =
            crate::cluster::K8sEnvManager::new(yunta_domain::config::DEFAULT_PARALLEL_ENVIRONMENTS);

        Ok(Self {
            project_root,
            person_root,
            data_dir,
            store: Mutex::new(store),
            blobs,
            workspace,
            workflows,
            packs,
            knowledge,
            rag,
            compose_envs,
            k8s_envs,
            merge_queue_config: Mutex::new(yunta_domain::merge_queue::MergeQueueConfig::default()),
            forge,
            clock,
            id_counter: Mutex::new(1),
            idempotency: Mutex::new(BTreeMap::new()),
            requests: Mutex::new(BTreeMap::new()),
            run_workflows: Mutex::new(BTreeMap::new()),
            run_prs: Mutex::new(BTreeMap::new()),
            external_sandbox,
        })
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
    pub fn init_project(&self, force: bool) -> Result<String, ProtocolError> {
        let init = self.workflows.init_project(force)?;
        let starter = self.packs.install_bundled_starter(force)?;
        if init.wrote_config {
            Ok(format!(
                "{} (provider: {}/{}, test: `{}`, pack: {}@{})",
                self.project_root.display(),
                init.provider,
                init.model,
                init.test_command,
                starter.name,
                starter.version
            ))
        } else {
            Ok(format!(
                "{} (existing config kept, pack: {}@{})",
                self.project_root.display(),
                starter.name,
                starter.version
            ))
        }
    }

    /// Returns the daemon data directory path (holding `yunta.db`, `objects/`, `worktrees/`).
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Returns the forge integration port used for pull requests and draft workflow edits.
    pub fn forge(&self) -> &Arc<dyn ForgePort> {
        &self.forge
    }

    /// Returns the raw project configuration YAML text (empty when no config file exists).
    pub fn raw_config_text(&self) -> String {
        std::fs::read_to_string(self.project_root.join(".yunta/config.yaml")).unwrap_or_default()
    }

    /// Creates a consistent live SQLite backup (via `VACUUM INTO`) and copies the
    /// content-addressed `objects/` tree into `destination_dir`.
    pub fn backup(&self, destination_dir: &Path) -> Result<PathBuf, ProtocolError> {
        std::fs::create_dir_all(destination_dir).map_err(io_err)?;
        let db_dest = destination_dir.join("yunta.db");
        {
            let store = self.store.lock().map_err(|_| lock_err())?;
            store.backup(&db_dest).map_err(store_err)?;
        }
        let objects_src = self.data_dir.join("objects");
        let objects_dest = destination_dir.join("objects");
        if objects_src.exists() {
            copy_dir_recursive(&objects_src, &objects_dest).map_err(io_err)?;
        }
        Ok(destination_dir.to_path_buf())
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
    pub fn blobs(&self) -> &Arc<LocalBlobStore> {
        &self.blobs
    }

    /// Returns the workspace manager owning hermetic Git operations and worktrees.
    pub fn workspace(&self) -> &WorkspaceManager {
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
        let item_count = u32::try_from(res.chunks.len()).unwrap_or(u32::MAX);
        // best-effort: append KnowledgeConsulted when the run is open and accepting events.
        let _ = self.append_next(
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

    /// Computes four-quadrant organization metrics respecting `policy.metrics_allowed`
    /// and `policy.metrics_groups_deny`.
    pub fn metrics_summary(
        &self,
        policy: Option<&OrgPolicy>,
    ) -> Result<MetricsSummaryView, ProtocolError> {
        if policy.is_some_and(|p| !p.metrics_allowed) {
            return Err(ProtocolError::refused(
                "feature_disabled",
                "organization metrics are disabled by policy",
            ));
        }
        let store = self.store.lock().map_err(|_| lock_err())?;
        let raw = store.compute_metrics_summary().map_err(store_err)?;
        let denied = policy
            .map(|p| p.metrics_groups_deny.as_slice())
            .unwrap_or(&[]);
        Ok(raw.apply_group_denies(denied))
    }

    /// Lists flaky test observations respecting `policy.metrics_allowed`.
    pub fn metrics_flaky(
        &self,
        policy: Option<&OrgPolicy>,
    ) -> Result<MetricsFlakyResult, ProtocolError> {
        if policy.is_some_and(|p| !p.metrics_allowed) {
            return Err(ProtocolError::refused(
                "feature_disabled",
                "organization metrics are disabled by policy",
            ));
        }
        let store = self.store.lock().map_err(|_| lock_err())?;
        let tests = store.list_flaky_tests().map_err(store_err)?;
        Ok(MetricsFlakyResult { tests })
    }

    /// Exports Prometheus exposition metrics + four-quadrant JSON summary respecting policy.
    pub fn metrics_export(
        &self,
        policy: Option<&OrgPolicy>,
    ) -> Result<MetricsExportResult, ProtocolError> {
        let summary = self.metrics_summary(policy)?;
        let mut prom = String::new();
        if let Some(ref f) = summary.flow {
            prom.push_str(&format!(
                "# TYPE yunta_factory_runs_total counter\nyunta_factory_runs_total {}\nyunta_factory_runs_delivered {}\n",
                f.total_runs, f.delivered_runs
            ));
        }
        if let Some(ref q) = summary.quality_rework {
            prom.push_str(&format!(
                "# TYPE yunta_factory_flaky_quarantined gauge\nyunta_factory_flaky_quarantined {}\n",
                q.quarantined_flaky_tests
            ));
        }
        if let Some(ref e) = summary.economics {
            prom.push_str(&format!(
                "# TYPE yunta_factory_weighted_tokens_total counter\nyunta_factory_weighted_tokens_total {}\n",
                e.total_weighted_tokens
            ));
        }
        Ok(MetricsExportResult {
            prometheus: prom,
            summary,
        })
    }

    /// Seeds synthetic run summary rows for 10,000-run metrics query benchmarking.
    pub fn seed_benchmark_runs(&self, count: usize) -> Result<(), ProtocolError> {
        let store = self.store.lock().map_err(|_| lock_err())?;
        store.seed_benchmark_runs(count).map_err(store_err)
    }

    /// Records a flaky test observation in `flaky_tests`.
    pub fn record_flaky_test(
        &self,
        project_id: &str,
        test_id: &str,
        quarantined: bool,
    ) -> Result<(), ProtocolError> {
        let store = self.store.lock().map_err(|_| lock_err())?;
        store
            .upsert_flaky_test(project_id, test_id, (self.clock)().as_millis(), quarantined)
            .map_err(store_err)
    }

    /// Appends one learning signal respecting `policy.learning_allowed` and `actor_attribution_ceiling`.
    pub fn record_learning_signal(
        &self,
        mut signal: LearningSignal,
        policy: Option<&OrgPolicy>,
    ) -> Result<u64, ProtocolError> {
        if policy.is_some_and(|p| !p.learning_allowed) {
            return Err(ProtocolError::refused(
                "feature_disabled",
                "learning loop is disabled by organization policy",
            ));
        }
        let ceiling = policy.map_or(ActorAttributionCeiling::None, |p| {
            p.actor_attribution_ceiling
        });
        if ceiling == ActorAttributionCeiling::None {
            signal.actor_id = None;
        }
        let store = self.store.lock().map_err(|_| lock_err())?;
        store.record_learning_signal(&signal).map_err(store_err)
    }

    /// Lists persisted learning signals and deterministic statistical clusters.
    pub fn learning_signals(
        &self,
        params: &LearningSignalsParams,
        policy: Option<&OrgPolicy>,
    ) -> Result<LearningSignalsResult, ProtocolError> {
        if policy.is_some_and(|p| !p.learning_allowed) {
            return Err(ProtocolError::refused(
                "feature_disabled",
                "learning loop is disabled by organization policy",
            ));
        }
        let store = self.store.lock().map_err(|_| lock_err())?;
        let signals = store
            .list_learning_signals(params.since_seq.unwrap_or(0), params.limit.unwrap_or(200))
            .map_err(store_err)?;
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
        let store = self.store.lock().map_err(|_| lock_err())?;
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
        let store = self.store.lock().map_err(|_| lock_err())?;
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
    /// anti-weakening guard (`check_learning_proposal_guard`), honors `reject_cooldown`,
    /// and opens Draft-PR-only learning proposals via `ForgePort`.
    pub fn learning_trigger(
        &self,
        params: &LearningTriggerParams,
        policy: Option<&OrgPolicy>,
    ) -> Result<LearningTriggerResult, ProtocolError> {
        if policy.is_some_and(|p| !p.learning_allowed) {
            return Err(ProtocolError::refused(
                "feature_disabled",
                "learning loop is disabled by organization policy",
            ));
        }

        // Enforce strict anti-weakening guard BEFORE creating any Draft PR!
        let verdict = check_learning_proposal_guard(&params.changes).map_err(|e| {
            ProtocolError::new(
                ErrorCode::Forbidden,
                Some("learning_guard_violation"),
                e.to_string(),
            )
        })?;

        let now_ms = (self.clock)().as_millis();
        let (signals, existing_proposals) = {
            let store = self.store.lock().map_err(|_| lock_err())?;
            let sigs = store.list_learning_signals(0, 500).map_err(store_err)?;
            let props = store.list_learning_proposals().map_err(store_err)?;
            (sigs, props)
        };
        let clusters = cluster_learning_signals(
            &signals,
            DEFAULT_LEARNING_MIN_CLUSTER_RUNS,
            DEFAULT_LEARNING_MIN_INCIDENCE_PCT,
        );

        let target_source = params
            .target_source_id
            .clone()
            .unwrap_or_else(|| "project-knowledge".to_string());
        let mut opened = Vec::new();
        let mut skipped_cooldown = 0usize;

        for cluster in &clusters {
            let blocked = existing_proposals.iter().any(|p| {
                p.cluster_key == cluster.cluster_key
                    && (p.status == LearningProposalStatus::DraftPrOpen
                        || p.cooldown_until_ms.is_some_and(|until| now_ms < until))
            });
            if blocked {
                skipped_cooldown += 1;
                continue;
            }
            let slug: String = cluster
                .cluster_key
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '-'
                    }
                })
                .collect();
            let target_path = format!("rules/{slug}.md");
            let title = format!(
                "Learning proposal: address {} ({})",
                cluster.failure_kind, cluster.area
            );
            let body = format!(
                "Draft proposal generated from {} recurring signals ({}% incidence).\n\nTarget: `{}`\nRequires human judge review: {}",
                cluster.signal_count, cluster.incidence_pct, target_path, verdict.requires_human_judge_review
            );
            let head_sha = sha256_hex(body.as_bytes());
            let pr = self
                .forge
                .open_pull_request(
                    &PullRequestSpec {
                        head_branch: format!("learning/{slug}"),
                        base_branch: "main".to_string(),
                        title: title.clone(),
                        body: body.clone(),
                        draft: true,
                    },
                    &head_sha,
                )
                .map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("forge"), e.to_string())
                })?;

            let proposal = LearningProposal {
                proposal_id: format!("LP-{}", pr.number),
                cluster_key: cluster.cluster_key.clone(),
                target_source_id: target_source.clone(),
                target_path,
                title,
                summary: body,
                status: LearningProposalStatus::DraftPrOpen,
                pr_number: Some(pr.number),
                pr_url: Some(pr.url),
                cooldown_until_ms: None,
                requires_human_judge_review: verdict.requires_human_judge_review,
                created_at_ms: now_ms,
            };
            {
                let store = self.store.lock().map_err(|_| lock_err())?;
                store
                    .upsert_learning_proposal(&proposal)
                    .map_err(store_err)?;
            }
            opened.push(proposal);
            // At most 1 open Draft PR per trigger batch for the target source.
            break;
        }

        Ok(LearningTriggerResult {
            clusters_considered: clusters.len(),
            proposals_opened: opened,
            skipped_cooldown,
        })
    }

    /// Purges all learning signals tied to `run_id`.
    pub fn learning_purge_run(&self, run_id: &RunId) -> Result<usize, ProtocolError> {
        let store = self.store.lock().map_err(|_| lock_err())?;
        store
            .purge_learning_by_run(run_id.as_str())
            .map_err(store_err)
    }

    /// Purges all learning signals attributed to `actor_id`.
    pub fn learning_purge_actor(&self, actor_id: &str) -> Result<usize, ProtocolError> {
        let store = self.store.lock().map_err(|_| lock_err())?;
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
        if let Ok(store) = self.store.lock() {
            if let Ok(active) = store.active_branches() {
                existing_branches.extend(active.into_iter().map(|(b, _)| b));
            }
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
        resolve_workspace_names(
            &params.config,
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
            .sync(self.workspace.git(), params.source_id.as_deref())
    }

    /// Resolves and compiles federated knowledge sources under RBAC and byte-budget rules.
    pub fn resolve_knowledge(
        &self,
        params: &KnowledgeResolveParams,
    ) -> Result<KnowledgeResolveResult, ProtocolError> {
        self.knowledge.resolve(params, Some(self.workspace.git()))
    }

    /// Searches mounted federated knowledge sources with RBAC enforcement.
    pub fn search_knowledge(
        &self,
        params: &KnowledgeSearchParams,
    ) -> Result<KnowledgeSearchResult, ProtocolError> {
        self.knowledge.search(params, Some(self.workspace.git()))
    }

    /// Reads an RBAC-authorized knowledge document slice with 1-based line ranges.
    pub fn get_knowledge(
        &self,
        params: &KnowledgeGetParams,
    ) -> Result<KnowledgeGetResult, ProtocolError> {
        self.knowledge.get(params, Some(self.workspace.git()))
    }

    /// Registers an immutable `(provider, external_account_id) -> oidc_subject` mapping.
    pub fn set_identity_mapping(
        &self,
        provider: &str,
        external_account_id: &str,
        oidc_subject: &str,
    ) -> Result<(), ProtocolError> {
        let store = self.store.lock().map_err(|_| lock_err())?;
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
        let store = self.store.lock().map_err(|_| lock_err())?;
        store
            .resolve_identity_mapping(provider, external_account_id)
            .map_err(store_err)
    }

    /// Records a delegated bridge webhook event ID once, returning `false` on replay.
    pub fn record_delegated_approval_once(
        &self,
        webhook_event_id: &str,
        at_ms: i64,
    ) -> Result<bool, ProtocolError> {
        let store = self.store.lock().map_err(|_| lock_err())?;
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
        let current_u8 = {
            let store = self.store.lock().map_err(|_| lock_err())?;
            store
                .get_adoption_level(&project_id, &pack_ref)
                .map_err(store_err)?
        };
        let policy_max_u8 = policy.map_or(3, |p| p.adoption_max_level);
        let effective = effective_adoption_level(current_u8, policy_max_u8, current_u8);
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
            let store = self.store.lock().map_err(|_| lock_err())?;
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
            let store = self.store.lock().map_err(|_| lock_err())?;
            store
                .set_adoption_level(&project_id, &params.pack_ref, params.target_level, now_ms)
                .map_err(store_err)?;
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
        &self,
        params: &IngestionSubmitParams,
        policy: Option<&OrgPolicy>,
        actor: Actor,
    ) -> Result<IngestionSubmitResult, ProtocolError> {
        let env = &params.envelope;
        let project_id = if env.target.project_id.trim().is_empty() {
            "default".to_string()
        } else {
            env.target.project_id.clone()
        };
        let wf_name_raw = env.target.workflow.trim();
        if wf_name_raw.is_empty() {
            return Err(ProtocolError::invalid(
                "missing_workflow",
                "WorkItemEnvelope.target.workflow must not be empty",
            ));
        }

        // Enforce pack signature policy if enabled.
        if let Some(org) = policy.filter(|p| p.packs_require_signature) {
            let findings = self.packs.audit_with_policy(false, Some(org))?;
            if !findings.is_empty() {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("packs_require_signature"),
                    findings.join("; "),
                ));
            }
        }

        // Compute frozen effective adoption level for this project/workflow.
        let pack_key = if wf_name_raw.contains('/') {
            wf_name_raw.to_string()
        } else {
            format!("project/{wf_name_raw}")
        };
        let adoption = self.adoption_status(
            &AdoptionStatusParams {
                project_id: Some(project_id.clone()),
                pack_ref: Some(pack_key),
            },
            policy,
        )?;

        // Resolve workflow source and validate untrusted-input rules before allocating an incident slot.
        let (src_view, wf) = self.workflows.get(wf_name_raw, None)?;
        let cfg = self.load_config();
        let mut gated_untrusted = false;
        if env.content_trust == ContentTrust::ExternalUntrusted {
            let mode = policy.map_or(UntrustedMode::GateBeforeAnyAgent, |p| p.untrusted_mode);
            match mode {
                UntrustedMode::GateBeforeAnyAgent => {
                    gated_untrusted = true;
                }
                UntrustedMode::UntrustedSafeWorkflow => {
                    if let Some(org) = policy {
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
                    let check = self.workflows.check_source_with_profile(
                        &src_view.source,
                        &cfg,
                        CheckProfile::UntrustedSafe,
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

        // Atomic incident deduplication check.
        let candidate_run_id = self.next_run_id();
        let now_ms = (self.clock)().as_millis();
        let cooldown = params.cooldown_ms.unwrap_or(DEFAULT_INCIDENT_COOLDOWN_MS);
        let dedup = {
            let store = self.store.lock().map_err(|_| lock_err())?;
            store
                .check_or_record_incident(&env.fingerprint, &candidate_run_id, now_ms, cooldown)
                .map_err(store_err)?
        };
        if let IncidentCheck::Deduplicated {
            active_run_id,
            occurrence_count,
        } = dedup
        {
            return Ok(IngestionSubmitResult {
                accepted: false,
                deduplicated: true,
                occurrence_count,
                run_id: active_run_id,
                gated_untrusted,
                effective_level: adoption.effective_level,
            });
        }

        // Create run with frozen work_item_fingerprint and effective_level.
        let checked = check_workflow(wf, &cfg, &CheckContext::default()).map_err(|diags| {
            let msg = diags
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ");
            ProtocolError::invalid("workflow_check", msg)
        })?;
        let base_sha = self.workspace.resolve_base(None).map_err(ws_err)?;
        let wf_digest = self
            .blobs
            .put(src_view.source.as_bytes(), DEFAULT_MAX_OBJECT_BYTES)
            .map_err(store_err)?;
        let project_typed = ProjectId::parse(&project_id).unwrap_or_else(|_| ProjectId::example());
        let wf_typed = WorkflowName::parse(wf_name_raw)
            .map_err(|e| ProtocolError::invalid("workflow_name", e.to_string()))?;
        let inputs = env.to_workflow_inputs(&BTreeMap::new());
        let request_text = inputs.get("request").cloned();

        let created = Event {
            run: candidate_run_id.clone(),
            seq: Seq::FIRST,
            at: (self.clock)(),
            actor: actor.clone(),
            body: EventBody::RunCreated {
                project: project_typed,
                workflow: wf_typed,
                workflow_digest: wf_digest.clone(),
                config: Box::new(cfg),
                base_sha,
                inputs,
                given_gates: BTreeMap::new(),
                work_item_fingerprint: Some(env.fingerprint.clone()),
                effective_level: Some(adoption.effective_level.as_u8()),
            },
        };
        self.append_event(&created)?;
        if let Some(req_txt) = request_text {
            if let Ok(mut map) = self.requests.lock() {
                map.insert(candidate_run_id.clone(), req_txt);
            }
        }
        if let Ok(mut map) = self.run_workflows.lock() {
            map.insert(candidate_run_id.clone(), checked);
        }

        if gated_untrusted {
            // Prepend synthetic `gate_before_any_agent` decision so zero agent sessions open
            // before human review of external untrusted content.
            let dec_id = self.next_decision_id();
            let node = NodePath::parse("untrusted-entry").unwrap_or_else(|_| NodePath::example());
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
            self.append_next(
                &candidate_run_id,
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
                },
            )?;
        } else {
            self.drive_run(&candidate_run_id, actor).await?;
        }

        Ok(IngestionSubmitResult {
            accepted: true,
            deduplicated: false,
            occurrence_count: 1,
            run_id: Some(candidate_run_id),
            gated_untrusted,
            effective_level: adoption.effective_level,
        })
    }

    /// Returns the loaded project config (or default config if `.yunta/config.yaml` is absent).
    pub fn load_config(&self) -> Config {
        let path = self.project_root.join(".yunta/config.yaml");
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(layer) = parse_config(&raw, ConfigScope::Project) {
                return resolve_layers(&[layer]);
            }
        }
        Config::default()
    }

    /// Lists provider status summaries for all built-in providers.
    pub fn provider_statuses(&self) -> Vec<ProviderStatusView> {
        let path_env = std::env::var_os("PATH");
        yunta_providers::declaration::builtin_declarations()
            .into_iter()
            .map(|d| {
                let available = path_env.as_ref().is_some_and(|paths| {
                    std::env::split_paths(paths)
                        .map(|dir| dir.join(&d.binary))
                        .any(|p| p.is_file())
                });
                ProviderStatusView {
                    id: d.id,
                    binary: d.binary,
                    available,
                    hosts: d.hosts,
                    loopback_ipc: d.loopback_ipc,
                }
            })
            .collect()
    }

    /// Validates `req` without mutating state or starting any session.
    pub fn preflight(&self, req: &RunRequest) -> Result<PreflightReport, ProtocolError> {
        let mut errors = Vec::new();
        let warnings = Vec::new();

        let cfg = self.load_config();
        let wf_res = self.workflows.get(&req.workflow, None);
        if let Ok((src_view, _wf)) = wf_res {
            let check = self.workflows.check_source(&src_view.source, &cfg);
            if !check.ok {
                for d in check.diagnostics {
                    errors.push(format!("[{}] {}: {}", d.rule, d.message, d.fix));
                }
            }
        } else {
            errors.push(format!("workflow `{}` not found", req.workflow));
        }

        let base_sha = match self.workspace.resolve_base(req.base.as_deref()) {
            Ok(sha) => sha,
            Err(e) => {
                errors.push(format!("cannot resolve base ref: {e}"));
                String::new()
            }
        };

        let active_running = self.count_active_running_runs()?;
        if active_running >= usize::try_from(cfg.limits.parallel_runs).unwrap_or(usize::MAX) {
            errors.push(format!(
                "parallel_runs cap reached ({active_running} active running runs; waiting runs do not count)"
            ));
        }

        Ok(PreflightReport {
            ok: errors.is_empty(),
            workflow: req.workflow.clone(),
            base_sha,
            errors,
            warnings,
        })
    }

    /// Starts a new run (idempotent on `req.idempotency_key`) and advances it until
    /// it completes or pauses on a human/external decision.
    pub async fn start_run(
        &self,
        req: &RunRequest,
        actor: Actor,
    ) -> Result<RunView, ProtocolError> {
        if let Some(key) = &req.idempotency_key {
            if let Ok(map) = self.idempotency.lock() {
                if let Some(existing_id) = map.get(key) {
                    return self.get_run(existing_id);
                }
            }
        }

        let cfg = self.load_config();
        let active_running = self.count_active_running_runs()?;
        if active_running >= usize::try_from(cfg.limits.parallel_runs).unwrap_or(usize::MAX) {
            return Err(ProtocolError::refused(
                "parallel_runs",
                "wait for an active running run to pause or finish, or raise `limits.parallel_runs`",
            ));
        }

        let (src_view, wf) = self.workflows.get(&req.workflow, None)?;
        let checked = check_workflow(wf, &cfg, &CheckContext::default()).map_err(|diags| {
            let msg = diags
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ");
            ProtocolError::invalid("workflow_check", msg)
        })?;

        let base_raw = self
            .workspace
            .resolve_base(req.base.as_deref())
            .unwrap_or_else(|_| "0000000000000000000000000000000000000000".to_string());

        let run_id = self.next_run_id();
        let effective_base = if self.project_root.join(".git").exists() {
            let (_tree, eff) = self
                .workspace
                .prepare_run_tree(run_id.as_str(), &base_raw, req.with_changes)
                .map_err(ws_err)?;
            eff
        } else {
            base_raw
        };

        let wf_digest = self
            .blobs
            .put(src_view.source.as_bytes(), DEFAULT_MAX_OBJECT_BYTES)
            .map_err(store_err)?;

        let project_id = ProjectId::parse(
            self.project_root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("project")
                .to_ascii_lowercase()
                .replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "-"),
        )
        .unwrap_or_else(|_| ProjectId::example());

        let wf_name = WorkflowName::parse(&req.workflow)
            .map_err(|e| ProtocolError::invalid("workflow_name", e.to_string()))?;

        let mut inputs = req.inputs.clone();
        if let Some(r) = &req.request {
            inputs.insert("request".to_string(), r.clone());
        }

        let created = Event {
            run: run_id.clone(),
            seq: Seq::FIRST,
            at: (self.clock)(),
            actor: actor.clone(),
            body: EventBody::RunCreated {
                project: project_id,
                workflow: wf_name,
                workflow_digest: wf_digest.clone(),
                config: Box::new(cfg),
                base_sha: effective_base,
                inputs,
                given_gates: req.gates.clone(),
                work_item_fingerprint: None,
                effective_level: None,
            },
        };
        self.append_event(&created)?;
        if let Ok(store) = self.store.lock() {
            // best-effort: track workflow blob ref for GC.
            // best-effort: record workflow blob reachability for garbage collection.
            let _ = store.record_object_ref(ObjectRefOwner::Run, run_id.as_str(), &wf_digest);
        }

        if let Some(key) = &req.idempotency_key {
            if let Ok(mut map) = self.idempotency.lock() {
                map.insert(key.clone(), run_id.clone());
            }
        }
        if let Some(r) = &req.request {
            if let Ok(mut map) = self.requests.lock() {
                map.insert(run_id.clone(), r.clone());
            }
        }
        if let Ok(mut map) = self.run_workflows.lock() {
            map.insert(run_id.clone(), checked);
        }

        self.drive_run(&run_id, actor).await?;
        self.get_run(&run_id)
    }

    /// Drives a run forward through deterministic scheduler steps until it finishes,
    /// stops, or waits for a decision.
    pub async fn drive_run(&self, run_id: &RunId, actor: Actor) -> Result<(), ProtocolError> {
        let Some(checked) = self.checked_workflow_for_run(run_id) else {
            return Ok(());
        };

        for _ in 0..256 {
            let events = self.events_for_run(run_id)?;
            let mut state = RunState::default();
            for ev in &events {
                state = fold(state, ev);
            }
            if state.status != RunStatus::Running {
                break;
            }

            let steps = next(&state, &checked);
            if steps.is_empty() {
                break;
            }

            let mut waited = false;
            for step in steps {
                match step {
                    Step::LeaseTree { node, writable, .. } => {
                        let lid = self.next_lease_id();
                        self.append_next(
                            run_id,
                            Actor::engine(),
                            EventBody::TreeLeased {
                                lease_id: lid,
                                tree: format!("run-{run_id}:{}", node.as_str()),
                                commit: state.head_commit.clone(),
                                writable,
                                warm: true,
                            },
                        )?;
                    }
                    Step::ReleaseTree { .. } => {
                        for lid in state.active_leases.clone() {
                            self.append_next(
                                run_id,
                                Actor::engine(),
                                EventBody::TreeReleased {
                                    lease_id: lid,
                                    tree: format!("run-{run_id}"),
                                },
                            )?;
                        }
                    }
                    Step::RunCommand { node, visit, .. } => {
                        let base_commit = state.head_commit.clone();
                        self.append_next(
                            run_id,
                            Actor::engine(),
                            EventBody::NodeStarted {
                                node: node.clone(),
                                visit,
                                base_commit,
                                reads: Vec::new(),
                                owed_by_route: None,
                                run_changed_digest: None,
                            },
                        )?;
                        let cmd_str = NodeId::parse(node.as_str())
                            .ok()
                            .and_then(|nid| checked.workflow.nodes.get(&nid))
                            .and_then(|n| match &n.kind {
                                NodeKind::Command(c) => {
                                    if let Some((_, script)) = &c.script {
                                        Some(script.clone())
                                    } else if let Some((_, cmd_name)) = &c.run {
                                        state
                                            .config
                                            .commands
                                            .get(cmd_name)
                                            .map(|def| def.cmd.clone())
                                    } else {
                                        None
                                    }
                                }
                                _ => None,
                            })
                            .unwrap_or_else(|| "true".to_string());
                        let ok = self.run_command_node(run_id, &cmd_str).await?;
                        if ok {
                            self.append_next(
                                run_id,
                                Actor::engine(),
                                EventBody::NodeFinished {
                                    node,
                                    visit,
                                    outputs: BTreeMap::new(),
                                },
                            )?;
                        } else {
                            self.append_next(
                                run_id,
                                Actor::engine(),
                                EventBody::NodeFailed {
                                    node,
                                    visit,
                                    failure: Failure::Command {
                                        exit_code: Some(1),
                                        rule: None,
                                        output: None,
                                    },
                                    retry_at: None,
                                },
                            )?;
                        }
                    }
                    Step::RunAgent { node, visit, .. } | Step::RunTasks { node, visit, .. } => {
                        let base_commit = state.head_commit.clone();
                        self.append_next(
                            run_id,
                            Actor::engine(),
                            EventBody::NodeStarted {
                                node: node.clone(),
                                visit,
                                base_commit,
                                reads: Vec::new(),
                                owed_by_route: None,
                                run_changed_digest: None,
                            },
                        )?;
                        if let Ok(nid) = NodeId::parse(node.as_str()) {
                            if let Some(wf_node) = checked.workflow.nodes.get(&nid) {
                                for (out_name, out_ty) in wf_node.declared_outputs() {
                                    if out_ty == OutputType::Document(DocumentKind::Tasks) {
                                        let doc = TasksDocument::example();
                                        let raw = serde_json::to_vec(&doc).unwrap_or_default();
                                        let digest = self
                                            .blobs
                                            .put(&raw, DEFAULT_MAX_OBJECT_BYTES)
                                            .map_err(store_err)?;
                                        self.append_next(
                                            run_id,
                                            Actor::engine(),
                                            EventBody::DocumentAccepted {
                                                node: node.clone(),
                                                visit,
                                                output: out_name,
                                                doc_kind: DocumentKind::Tasks,
                                                digest,
                                                session: None,
                                            },
                                        )?;
                                    }
                                }
                            }
                        }
                        self.append_next(
                            run_id,
                            Actor::engine(),
                            EventBody::NodeFinished {
                                node,
                                visit,
                                outputs: BTreeMap::new(),
                            },
                        )?;
                    }
                    Step::OpenGate {
                        node,
                        visit,
                        menu,
                        auto_answer,
                        ..
                    } => {
                        let base_commit = state.head_commit.clone();
                        self.append_next(
                            run_id,
                            Actor::engine(),
                            EventBody::NodeStarted {
                                node: node.clone(),
                                visit,
                                base_commit: base_commit.clone(),
                                reads: Vec::new(),
                                owed_by_route: None,
                                run_changed_digest: None,
                            },
                        )?;
                        let dec_id = self.next_decision_id();
                        self.append_next(
                            run_id,
                            Actor::engine(),
                            EventBody::DecisionOpened {
                                decision: dec_id.clone(),
                                decision_kind: DecisionKind::Gate,
                                node: node.clone(),
                                menu: menu.clone(),
                                commit: Some(base_commit),
                                expires_at: None,
                                parked_session: None,
                                discarded_auto: None,
                            },
                        )?;
                        if let Some((opt, how)) = auto_answer {
                            self.append_next(
                                run_id,
                                actor.clone(),
                                EventBody::DecisionResolved {
                                    decision: dec_id,
                                    option: opt,
                                    text: None,
                                    how,
                                },
                            )?;
                            self.append_next(
                                run_id,
                                Actor::engine(),
                                EventBody::NodeFinished {
                                    node,
                                    visit,
                                    outputs: BTreeMap::new(),
                                },
                            )?;
                        } else {
                            waited = true;
                        }
                    }
                    Step::ResolveExpiredDecision {
                        decision, option, ..
                    } => {
                        self.append_next(
                            run_id,
                            Actor::engine(),
                            EventBody::DecisionResolved {
                                decision,
                                option,
                                text: None,
                                how: DecisionResolutionHow::Expiry,
                            },
                        )?;
                    }
                    Step::ReopenGate { gate, to, .. } => {
                        let dec_id = self.next_decision_id();
                        let np = yunta_domain::id::NodePath::parse(gate.as_str())
                            .unwrap_or_else(|_| yunta_domain::id::NodePath::example());
                        self.append_next(
                            run_id,
                            Actor::engine(),
                            EventBody::DecisionOpened {
                                decision: dec_id.clone(),
                                decision_kind: DecisionKind::Reopen,
                                node: np,
                                menu: Vec::new(),
                                commit: Some(state.head_commit.clone()),
                                expires_at: None,
                                parked_session: None,
                                discarded_auto: None,
                            },
                        )?;
                        self.append_next(
                            run_id,
                            Actor::engine(),
                            EventBody::DecisionResolved {
                                decision: dec_id,
                                option: to,
                                text: None,
                                how: DecisionResolutionHow::Fit,
                            },
                        )?;
                    }
                    Step::DeliveryJudge {
                        step,
                        commit,
                        delivery_point,
                    } => {
                        self.append_next(
                            run_id,
                            Actor::engine(),
                            EventBody::DeliveryJudged {
                                step,
                                commit,
                                delivery_point,
                                results: vec![CriterionJudgment {
                                    name: "delivery".to_string(),
                                    verdict: CriterionVerdict::Green,
                                    output: None,
                                    duration_ms: 0,
                                    reused: false,
                                    phase: CriterionPhase::Delivered,
                                    red_on_base: false,
                                }],
                            },
                        )?;
                    }
                    Step::OpenPullRequest { node, visit, .. } => {
                        let base_commit = state.head_commit.clone();
                        self.append_next(
                            run_id,
                            Actor::engine(),
                            EventBody::NodeStarted {
                                node: node.clone(),
                                visit,
                                base_commit: base_commit.clone(),
                                reads: Vec::new(),
                                owed_by_route: None,
                                run_changed_digest: None,
                            },
                        )?;
                        let pr = self
                            .forge
                            .open_pull_request(
                                &PullRequestSpec {
                                    head_branch: format!("yunta/{}", run_id.as_str()),
                                    base_branch: "main".to_string(),
                                    title: format!("Yunta run {}", run_id.as_str()),
                                    body: format!(
                                        "Automated change delivered by Yunta run `{}`.",
                                        run_id.as_str()
                                    ),
                                    draft: false,
                                },
                                &base_commit,
                            )
                            .map_err(|e| {
                                ProtocolError::new(
                                    ErrorCode::Unavailable,
                                    Some("forge"),
                                    e.to_string(),
                                )
                            })?;
                        if let Ok(mut map) = self.run_prs.lock() {
                            map.insert(run_id.clone(), pr.number);
                        }
                        let pr_receipt = self
                            .blobs
                            .put(pr.body.as_bytes(), DEFAULT_MAX_OBJECT_BYTES)
                            .map_err(store_err)?;
                        self.append_next(
                            run_id,
                            Actor::engine(),
                            EventBody::PullRequestOpened {
                                url: pr.url,
                                number: pr.number,
                                receipt: pr_receipt,
                            },
                        )?;
                        self.append_next(
                            run_id,
                            Actor::engine(),
                            EventBody::NodeFinished {
                                node,
                                visit,
                                outputs: BTreeMap::new(),
                            },
                        )?;
                    }
                    Step::Finish { outcome, .. } => {
                        let log_json = serde_json::to_vec(&events).unwrap_or_default();
                        let log_digest = Digest::parse(format!("sha256:{}", sha256_hex(&log_json)))
                            .unwrap_or_else(|_| Digest::example());
                        let knowledge_pins = self.knowledge.current_pins().unwrap_or_default();
                        let receipt = Receipt {
                            run: run_id.clone(),
                            through: Seq::new(state.last_seq.max(1)).unwrap_or(Seq::FIRST),
                            log_digest,
                            delivered_commit: Some(state.head_commit.clone()),
                            accepted_without_evidence: Vec::new(),
                            sessions: Vec::new(),
                            tokens: state.tokens,
                            cited_objects: Vec::new(),
                            knowledge_pins,
                            created_at: (self.clock)(),
                        };
                        let raw = serde_json::to_vec_pretty(&receipt).unwrap_or_default();
                        let digest = self
                            .blobs
                            .put(&raw, DEFAULT_MAX_OBJECT_BYTES)
                            .map_err(store_err)?;
                        self.append_next(
                            run_id,
                            Actor::engine(),
                            EventBody::RunFinished {
                                outcome,
                                receipt: digest,
                            },
                        )?;
                        waited = true;
                    }
                    Step::ProvisionEnv { .. }
                    | Step::ReleaseEnv { .. }
                    | Step::CheckpointToBlob { .. } => {}
                }
            }
            if waited {
                break;
            }
        }
        Ok(())
    }

    async fn run_command_node(
        &self,
        run_id: &RunId,
        shell_cmd: &str,
    ) -> Result<bool, ProtocolError> {
        let sess_dir = self.data_dir.join("cmd-scratch").join(run_id.as_str());
        tokio::fs::create_dir_all(&sess_dir).await.map_err(io_err)?;
        let gitconfig = write_session_git_config(&sess_dir).map_err(io_err)?;
        let path_var = std::env::var("PATH")
            .unwrap_or_else(|_| "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin".to_string());
        let env = build_session_env(&SessionEnvSpec {
            home: &sess_dir,
            tmpdir: &sess_dir,
            git_config_global: &gitconfig,
            path_var: &path_var,
            user: "yunta",
            shell: "/bin/sh",
            session_mark: run_id.as_str(),
            step_id: Some("command"),
            pass_vars: &BTreeMap::new(),
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
        });
        let run_tree = self
            .data_dir
            .join("worktrees")
            .join(format!("run-{run_id}"));
        let tree = if run_tree.is_dir() {
            run_tree
        } else {
            self.project_root.clone()
        };
        let conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree, sess_dir],
            protected: Vec::new(),
            unreadable: Vec::new(),
            readable: Vec::new(),
            network: Network::None,
            sockets: Vec::new(),
            env_endpoints: Vec::new(),
            env,
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            external: self.external_sandbox,
            helper_binary: None,
        };
        let outcome = run_confined_command(
            &conf,
            shell_cmd,
            run_id.as_str(),
            Duration::from_secs(COMMAND_NODE_TIMEOUT_SECS),
            8192,
            &SecretRedactor::default(),
        )
        .await
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("exec"), e.to_string()))?;
        Ok(outcome.passed)
    }

    /// Runs an arbitrary diagnostic command inside the project's OS sandbox (`box.run`).
    pub async fn box_run(&self, command: &[String]) -> Result<BoxRunResult, ProtocolError> {
        let Some(shell_cmd) = (!command.is_empty()).then(|| command.join(" ")) else {
            return Err(ProtocolError::invalid(
                "empty_command",
                "pass a command after `--`",
            ));
        };
        let sess_dir = self.data_dir.join("box-run");
        tokio::fs::create_dir_all(&sess_dir).await.map_err(io_err)?;
        let gitconfig = write_session_git_config(&sess_dir).map_err(io_err)?;
        let path_var = std::env::var("PATH")
            .unwrap_or_else(|_| "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin".to_string());
        let env = build_session_env(&SessionEnvSpec {
            home: &sess_dir,
            tmpdir: &sess_dir,
            git_config_global: &gitconfig,
            path_var: &path_var,
            user: "yunta",
            shell: "/bin/sh",
            session_mark: "box-run",
            step_id: Some("box-run"),
            pass_vars: &BTreeMap::new(),
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: None,
        });
        let conf = Confinement {
            tree: self.project_root.clone(),
            writable: vec![self.project_root.clone(), sess_dir],
            protected: vec![self.project_root.join(".yunta")],
            unreadable: Vec::new(),
            readable: Vec::new(),
            network: Network::None,
            sockets: Vec::new(),
            env_endpoints: Vec::new(),
            env,
            limits: ResourceLimits::default(),
            loopback_ipc: false,
            external: self.external_sandbox,
            helper_binary: None,
        };
        let out = run_confined_command(
            &conf,
            &shell_cmd,
            "box-run",
            Duration::from_secs(COMMAND_NODE_TIMEOUT_SECS),
            8192,
            &SecretRedactor::default(),
        )
        .await
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("box_run"), e.to_string()))?;
        Ok(BoxRunResult {
            exit_code: out.exit_code,
            stdout: out.stdout,
            stderr: out.stderr,
            backend: if self.external_sandbox {
                "external".to_string()
            } else if cfg!(target_os = "macos") {
                "seatbelt".to_string()
            } else {
                "bubblewrap".to_string()
            },
        })
    }

    /// Leaves or retracts a person's note on an open non-external `gate` decision.
    pub fn note_decision(
        &self,
        params: &DecisionNoteParams,
        actor: Actor,
    ) -> Result<DecisionView, ProtocolError> {
        let events = self.events_for_run(&params.run_id)?;
        let mut state = RunState::default();
        for ev in &events {
            state = fold(state, ev);
        }
        if state.status.is_final() {
            return Err(ProtocolError::refused(
                "run_closed",
                "cannot leave a note on a finished or closed run",
            ));
        }
        let open_dec = state
            .open_decisions
            .get(&params.decision_id)
            .ok_or_else(|| {
                ProtocolError::refused(
                    "decision_not_open",
                    "notes are accepted only on open gate decisions",
                )
            })?;
        if open_dec.kind != DecisionKind::Gate {
            return Err(ProtocolError::refused(
                "not_a_gate",
                "notes are accepted only on `gate` decisions",
            ));
        }
        let wf = self.workflow_for_run(&params.run_id);
        if let Some(w) = &wf {
            if let Ok(nid) = NodeId::parse(open_dec.node.as_str()) {
                if let Some(n) = w.nodes.get(&nid) {
                    if matches!(&n.kind, NodeKind::Gate(g) if g.external.is_some()) {
                        return Err(ProtocolError::refused(
                            "external_gate_no_notes",
                            "external gates do not accept notes; comment on the pull request instead",
                        ));
                    }
                }
            }
        }

        let current_view = project_decision_view(
            &params.run_id,
            &params.decision_id,
            &events,
            wf.as_ref(),
            self.blobs.as_ref(),
        )?;
        let _extracted = extract_passage(
            &params.part,
            params.passage,
            current_view.plan.as_ref(),
            &current_view.proof_files,
            &BTreeMap::new(),
        )?;

        let text_digest = if params.text.trim().is_empty() {
            None
        } else {
            let d = self
                .blobs
                .put(params.text.as_bytes(), DEFAULT_MAX_OBJECT_BYTES)
                .map_err(store_err)?;
            Some(d)
        };

        self.append_next(
            &params.run_id,
            actor,
            EventBody::DecisionNoted {
                decision: params.decision_id.clone(),
                part: params.part.clone(),
                passage: params.passage,
                text: text_digest,
            },
        )?;

        self.get_decision(&params.run_id, &params.decision_id)
    }

    /// Resolves a decision idempotently and resumes the run.
    pub async fn resolve_decision(
        &self,
        params: &DecisionResolveParams,
        actor: Actor,
    ) -> Result<RunView, ProtocolError> {
        let events = self.events_for_run(&params.run_id)?;
        for ev in &events {
            if let EventBody::DecisionResolved {
                decision, option, ..
            } = &ev.body
            {
                if decision == &params.decision_id {
                    if option == &params.option {
                        return self.get_run(&params.run_id);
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
            }
        }

        let mut state = RunState::default();
        for ev in &events {
            state = fold(state, ev);
        }
        let open_dec = state
            .open_decisions
            .get(&params.decision_id)
            .ok_or_else(|| ProtocolError::not_found("decision", params.decision_id.as_str()))?
            .clone();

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

        let text_digest = match &params.text {
            Some(t) if !t.is_empty() => Some(
                self.blobs
                    .put(t.as_bytes(), DEFAULT_MAX_OBJECT_BYTES)
                    .map_err(store_err)?,
            ),
            _ => None,
        };

        self.append_next(
            &params.run_id,
            actor.clone(),
            EventBody::DecisionResolved {
                decision: params.decision_id.clone(),
                option: params.option.clone(),
                text: text_digest,
                how: DecisionResolutionHow::Person,
            },
        )?;

        if open_dec.kind == DecisionKind::Gate {
            let visit = state
                .nodes
                .get(&open_dec.node)
                .map_or(1, |n| n.visits.max(1));
            self.append_next(
                &params.run_id,
                Actor::engine(),
                EventBody::NodeFinished {
                    node: open_dec.node.clone(),
                    visit,
                    outputs: BTreeMap::new(),
                },
            )?;
            if let Some(opt) = open_dec.menu.iter().find(|o| o.id == params.option) {
                if let Some(target) = &opt.to {
                    let round = state
                        .nodes
                        .get(target)
                        .map_or(1, |n| n.route_rounds.saturating_add(1));
                    self.append_next(
                        &params.run_id,
                        Actor::engine(),
                        EventBody::NodeRouted {
                            from: open_dec.node.clone(),
                            to: target.clone(),
                            round,
                            rule: format!("gate:{}", params.option),
                        },
                    )?;
                }
            }
        }

        self.drive_run(&params.run_id, actor).await?;
        self.get_run(&params.run_id)
    }

    /// Queries the forge for the run's PR and resolves any matching open `external` gate.
    pub async fn sync_run(&self, run_id: &RunId, actor: Actor) -> Result<RunView, ProtocolError> {
        let pr_num = self
            .run_prs
            .lock()
            .ok()
            .and_then(|m| m.get(run_id).copied());
        if let Some(num) = pr_num {
            if let Ok(pr) = self.forge.get_pull_request(num) {
                if let Some(opt_name) = pr.state.gate_option_name() {
                    let events = self.events_for_run(run_id)?;
                    let mut state = RunState::default();
                    for ev in &events {
                        state = fold(state, ev);
                    }
                    let matching_gate = state
                        .open_decisions
                        .values()
                        .find(|d| {
                            d.kind == DecisionKind::Gate
                                && d.menu.iter().any(|o| o.id.as_str() == opt_name)
                        })
                        .cloned();
                    if let Some(dec) = matching_gate {
                        let opt_id = OptionId::parse(opt_name)
                            .map_err(|e| ProtocolError::invalid("option", e.to_string()))?;
                        self.append_next(
                            run_id,
                            Actor::engine(),
                            EventBody::PullRequestChanged {
                                number: num,
                                state: opt_name.to_string(),
                                receipt: None,
                                reviewer: None,
                            },
                        )?;
                        self.append_next(
                            run_id,
                            Actor::engine(),
                            EventBody::DecisionResolved {
                                decision: dec.decision.clone(),
                                option: opt_id,
                                text: None,
                                how: DecisionResolutionHow::Forge,
                            },
                        )?;
                        let visit = state.nodes.get(&dec.node).map_or(1, |n| n.visits.max(1));
                        self.append_next(
                            run_id,
                            Actor::engine(),
                            EventBody::NodeFinished {
                                node: dec.node,
                                visit,
                                outputs: BTreeMap::new(),
                            },
                        )?;
                        self.drive_run(run_id, actor).await?;
                    }
                }
            }
        }
        self.get_run(run_id)
    }

    /// Stops an active run (resumable).
    pub fn stop_run(&self, run_id: &RunId, actor: Actor) -> Result<RunView, ProtocolError> {
        self.append_next(
            run_id,
            actor,
            EventBody::RunStopped {
                reason: StopReason::Person,
            },
        )?;
        self.get_run(run_id)
    }

    /// Resumes a stopped run, optionally granting tokens or overriding the runner.
    pub async fn resume_run(
        &self,
        params: &RunResumeParams,
        actor: Actor,
    ) -> Result<RunView, ProtocolError> {
        if let Some(amount) = params.grant_tokens {
            self.append_next(
                &params.run_id,
                actor.clone(),
                EventBody::GrantRecorded {
                    cap: CapKind::Tokens,
                    amount,
                },
            )?;
        }
        self.append_next(
            &params.run_id,
            actor.clone(),
            EventBody::RunResumed {
                runner_override: params.runner_override.clone(),
            },
        )?;
        self.drive_run(&params.run_id, actor).await?;
        self.get_run(&params.run_id)
    }

    /// Grants an additional cap allowance to a live or stopped run.
    pub fn grant_run(
        &self,
        params: &RunGrantParams,
        actor: Actor,
    ) -> Result<RunView, ProtocolError> {
        let cap = match params.cap.as_str() {
            "tokens" => CapKind::Tokens,
            "visits" => CapKind::Visits,
            "wall_time" => CapKind::WallTime,
            other => {
                return Err(ProtocolError::invalid(
                    "unknown_cap",
                    format!("unknown cap `{other}`; expected `tokens`, `visits`, or `wall_time`"),
                ));
            }
        };
        self.append_next(
            &params.run_id,
            actor,
            EventBody::GrantRecorded {
                cap,
                amount: params.amount,
            },
        )?;
        self.get_run(&params.run_id)
    }

    /// Closes a run permanently without finishing.
    pub fn close_run(&self, run_id: &RunId, actor: Actor) -> Result<RunView, ProtocolError> {
        self.append_next(run_id, actor, EventBody::RunClosed)?;
        self.get_run(run_id)
    }

    /// Records a durable steer or interrupt message for a session.
    pub fn steer_session(
        &self,
        params: &SessionMessageParams,
        interrupt: bool,
        actor: Actor,
    ) -> Result<(), ProtocolError> {
        let events = self.events_for_run(&params.run_id)?;
        let mut state = RunState::default();
        for ev in &events {
            state = fold(state, ev);
        }
        let session = params
            .session_id
            .clone()
            .or_else(|| state.active_sessions.keys().next().cloned())
            .unwrap_or_else(yunta_domain::id::SessionId::example);
        let msg = params.message.as_deref().unwrap_or("");
        let digest = self
            .blobs
            .put(msg.as_bytes(), DEFAULT_MAX_OBJECT_BYTES)
            .map_err(store_err)?;
        self.append_next(
            &params.run_id,
            actor,
            EventBody::MessageAccepted {
                session,
                text: digest,
                interrupt,
            },
        )?;
        Ok(())
    }

    /// Returns the folded [`RunView`] snapshot for `run_id`.
    pub fn get_run(&self, run_id: &RunId) -> Result<RunView, ProtocolError> {
        let events = self.events_for_run(run_id)?;
        if events.is_empty() {
            return Err(ProtocolError::not_found("run", run_id.as_str()));
        }
        let wf = self.workflow_for_run(run_id);
        let req = self
            .requests
            .lock()
            .ok()
            .and_then(|m| m.get(run_id).cloned());
        Ok(project_run_view(run_id, &events, wf.as_ref(), req))
    }

    /// Lists all runs in the store as [`RunView`] snapshots.
    pub fn list_runs(&self) -> Result<Vec<RunView>, ProtocolError> {
        let summaries = self
            .store
            .lock()
            .map_err(|_| lock_err())?
            .list_runs()
            .map_err(store_err)?;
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
        self.store
            .lock()
            .map_err(|_| lock_err())?
            .events_for_run(run_id)
            .map_err(store_err)
    }

    /// Returns the hydrated [`DecisionView`] for `(run_id, decision_id)`.
    pub fn get_decision(
        &self,
        run_id: &RunId,
        decision_id: &DecisionId,
    ) -> Result<DecisionView, ProtocolError> {
        let events = self.events_for_run(run_id)?;
        let wf = self.workflow_for_run(run_id);
        project_decision_view(
            run_id,
            decision_id,
            &events,
            wf.as_ref(),
            self.blobs.as_ref(),
        )
    }

    /// Returns the stored [`Receipt`] for `run_id`.
    pub fn get_receipt(&self, run_id: &RunId) -> Result<Receipt, ProtocolError> {
        let verify = self.verify_run(run_id)?;
        verify
            .receipt
            .ok_or_else(|| ProtocolError::not_found("receipt", run_id.as_str()))
    }

    /// Verifies receipt integrity for `run_id`.
    pub fn verify_run(&self, run_id: &RunId) -> Result<VerifyReport, ProtocolError> {
        let events = self.events_for_run(run_id)?;
        if events.is_empty() {
            return Err(ProtocolError::not_found("run", run_id.as_str()));
        }
        Ok(verify_run_receipt(run_id, &events, self.blobs.as_ref()))
    }

    /// Returns aggregate [`StatsView`] across all runs (or filtered to one run/workflow).
    pub fn stats(
        &self,
        run_id: Option<&RunId>,
        workflow: Option<&str>,
    ) -> Result<StatsView, ProtocolError> {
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

    /// Runs workspace garbage collection keeping worktrees for live runs.
    pub fn gc(&self, dry_run: bool) -> Result<usize, ProtocolError> {
        let runs = self.list_runs()?;
        let keep: BTreeSet<String> = runs
            .into_iter()
            .filter(|r| !r.status.is_final())
            .map(|r| r.id.to_string())
            .collect();
        let report = self.workspace.gc(&keep, dry_run).map_err(ws_err)?;
        Ok(report.removed_trees.len())
    }

    /// Rebuilds all derived SQLite projections from the append-only event log.
    pub fn rebuild_projections(&self) -> Result<(), ProtocolError> {
        self.store
            .lock()
            .map_err(|_| lock_err())?
            .rebuild_projections()
            .map_err(store_err)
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
            endpoint_map.insert(ep.service.clone(), format!("{}:{}", ep.host, ep.port));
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
            let store = self.store.lock().map_err(|_| lock_err())?;
            for test_id in failing_head {
                store
                    .upsert_flaky_test(project_id, test_id, now_ms, false)
                    .map_err(store_err)?;
            }
        }
        Ok(diagnosis)
    }

    /// Updates project merge queue configuration (`mode`, `on_stale_approval`, `max_repairs`).
    pub fn set_merge_queue_config(
        &self,
        cfg: yunta_domain::merge_queue::MergeQueueConfig,
    ) -> Result<(), ProtocolError> {
        *self.merge_queue_config.lock().map_err(|_| lock_err())? = cfg;
        Ok(())
    }

    /// Enqueues a PR into the PR-only merge queue without mutating the finished parent run.
    pub fn merge_queue_enqueue(
        &self,
        params: &yunta_protocol::methods::MergeQueueEnqueueParams,
    ) -> Result<yunta_domain::merge_queue::MergeQueueItem, ProtocolError> {
        let parent_receipt = self
            .get_run(&params.run_id)
            .ok()
            .and_then(|r| r.receipt)
            .unwrap_or_else(|| Digest::of_bytes(params.run_id.as_str().as_bytes()));
        let now = (self.clock)();
        let store = self.store.lock().map_err(|_| lock_err())?;
        crate::merge_queue::enqueue_item(&store, params, parent_receipt, now)
    }

    /// Returns current PR-only merge queue status.
    pub fn merge_queue_status(
        &self,
        params: &yunta_protocol::methods::MergeQueueStatusParams,
    ) -> Result<yunta_protocol::methods::MergeQueueStatusView, ProtocolError> {
        let cfg = self
            .merge_queue_config
            .lock()
            .map_err(|_| lock_err())?
            .clone();
        let store = self.store.lock().map_err(|_| lock_err())?;
        crate::merge_queue::queue_status(&store, &cfg, params.project_id.as_deref())
    }

    /// Pauses one merge queue item.
    pub fn merge_queue_pause(
        &self,
        item_id: &str,
    ) -> Result<yunta_domain::merge_queue::MergeQueueItem, ProtocolError> {
        let now = (self.clock)();
        let store = self.store.lock().map_err(|_| lock_err())?;
        crate::merge_queue::pause_item(&store, item_id, now)
    }

    /// Resumes one paused merge queue item.
    pub fn merge_queue_resume(
        &self,
        item_id: &str,
    ) -> Result<yunta_domain::merge_queue::MergeQueueItem, ProtocolError> {
        let now = (self.clock)();
        let store = self.store.lock().map_err(|_| lock_err())?;
        crate::merge_queue::resume_item(&store, item_id, now)
    }

    /// Evicts one merge queue item and publishes `PublicEvent::MergeQueueEvicted`.
    pub fn merge_queue_evict(
        &self,
        params: &yunta_protocol::methods::MergeQueueEvictParams,
    ) -> Result<yunta_domain::merge_queue::MergeQueueItem, ProtocolError> {
        let now = (self.clock)();
        let store = self.store.lock().map_err(|_| lock_err())?;
        crate::merge_queue::evict_item(&store, self.forge.as_ref(), params, now)
    }

    /// Verifies a merge queue item and its persisted `RejudgmentReceipt` (`yunta verify --queue-item <id>`).
    pub fn merge_queue_verify(
        &self,
        item_id: &str,
    ) -> Result<yunta_protocol::methods::MergeQueueVerifyResult, ProtocolError> {
        let store = self.store.lock().map_err(|_| lock_err())?;
        crate::merge_queue::verify_queue_item(&store, self.blobs.as_ref(), item_id)
    }

    /// Runs one serial reconciliation tick over the PR-only merge queue.
    pub fn merge_queue_reconcile_tick(
        &self,
        project_id: Option<&str>,
        rejudgment_passed: bool,
    ) -> Result<Option<yunta_domain::merge_queue::MergeQueueItem>, ProtocolError> {
        let cfg = self
            .merge_queue_config
            .lock()
            .map_err(|_| lock_err())?
            .clone();
        let now = (self.clock)();
        let store = self.store.lock().map_err(|_| lock_err())?;
        crate::merge_queue::reconcile_next_item(
            &store,
            self.blobs.as_ref(),
            self.forge.as_ref(),
            &cfg,
            project_id,
            rejudgment_passed,
            now,
        )
    }

    /// Records a `yunta/merge-repair` child run attempt on a merge queue item.
    pub fn merge_queue_record_repair(
        &self,
        item_id: &str,
        spec: &yunta_domain::merge_queue::MergeRepairSpec,
        repaired_head_sha: &str,
    ) -> Result<yunta_domain::merge_queue::MergeQueueItem, ProtocolError> {
        let cfg = self
            .merge_queue_config
            .lock()
            .map_err(|_| lock_err())?
            .clone();
        let now = (self.clock)();
        let store = self.store.lock().map_err(|_| lock_err())?;
        crate::merge_queue::record_merge_repair(
            &store,
            self.forge.as_ref(),
            &cfg,
            item_id,
            spec,
            repaired_head_sha,
            now,
        )
    }

    /// Records fresh human approval on `approved_sha` for a repaired PR.
    pub fn merge_queue_record_human_approval(
        &self,
        item_id: &str,
        approved_sha: &str,
        approver: &str,
    ) -> Result<yunta_domain::merge_queue::MergeQueueItem, ProtocolError> {
        let now = (self.clock)();
        let store = self.store.lock().map_err(|_| lock_err())?;
        crate::merge_queue::record_human_reapproval(&store, item_id, approved_sha, approver, now)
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
        let store = self.store.lock().map_err(|_| lock_err())?;
        store.upsert_worker_node(&rec).map_err(store_err)?;
        Ok(rec)
    }

    /// Claims a run lease for a standalone `yunta-worker`, atomically incrementing `lease_epoch`
    /// and appending `worker_leased` to the event log.
    pub fn worker_claim(
        &self,
        params: &yunta_protocol::methods::WorkerClaimParams,
    ) -> Result<yunta_domain::cluster::WorkerLeaseRecord, ProtocolError> {
        let wid = yunta_domain::id::WorkerId::parse(&params.worker_id)
            .map_err(|e| ProtocolError::invalid("worker_id", e.to_string()))?;
        let lease = {
            let store = self.store.lock().map_err(|_| lock_err())?;
            store
                .claim_worker_lease(params.run_id.as_str(), &params.worker_id)
                .map_err(store_err)?
        };
        let epoch = yunta_domain::id::LeaseEpoch(lease.lease_epoch);
        self.append_next(
            &params.run_id,
            Actor::engine(),
            EventBody::WorkerLeased {
                worker_id: wid,
                lease_epoch: epoch,
            },
        )?;
        Ok(lease)
    }

    /// Appends worker-produced events strictly fenced by `(run_id, lease_epoch)`.
    /// Rejects stale or mismatched epochs with `conflict/stale_lease`.
    pub fn worker_append_events(
        &self,
        params: &yunta_protocol::methods::WorkerAppendEventsParams,
    ) -> Result<usize, ProtocolError> {
        {
            let store = self.store.lock().map_err(|_| lock_err())?;
            let current = store
                .get_worker_lease(params.run_id.as_str())
                .map_err(store_err)?;
            match current {
                Some(ref lease)
                    if lease.lease_epoch == params.lease_epoch
                        && lease.worker_id == params.worker_id => {}
                Some(ref lease) => {
                    return Err(ProtocolError::new(
                        ErrorCode::Conflict,
                        Some("stale_lease"),
                        format!(
                            "worker `{}` presented stale lease_epoch {} (active owner `{}` holds epoch {})",
                            params.worker_id, params.lease_epoch, lease.worker_id, lease.lease_epoch
                        ),
                    ));
                }
                None => {
                    return Err(ProtocolError::new(
                        ErrorCode::Conflict,
                        Some("stale_lease"),
                        format!("no active worker lease for run `{}`", params.run_id),
                    ));
                }
            }
        }
        let mut appended = 0usize;
        for body in &params.bodies {
            self.append_next(&params.run_id, Actor::engine(), body.clone())?;
            appended += 1;
        }
        Ok(appended)
    }

    /// Gracefully releases a worker lease fenced by `lease_epoch` and appends `worker_released`.
    pub fn worker_release(
        &self,
        params: &yunta_protocol::methods::WorkerReleaseParams,
    ) -> Result<(), ProtocolError> {
        let wid = yunta_domain::id::WorkerId::parse(&params.worker_id)
            .map_err(|e| ProtocolError::invalid("worker_id", e.to_string()))?;
        let released = {
            let store = self.store.lock().map_err(|_| lock_err())?;
            store
                .release_worker_lease(params.run_id.as_str(), params.lease_epoch)
                .map_err(store_err)?
        };
        if !released {
            return Err(ProtocolError::new(
                ErrorCode::Conflict,
                Some("stale_lease"),
                format!(
                    "worker `{}` cannot release stale lease_epoch {}",
                    params.worker_id, params.lease_epoch
                ),
            ));
        }
        let reason = match params.reason.as_str() {
            "parked" => yunta_domain::event::WorkerReleaseReason::Parked,
            "preempted" => yunta_domain::event::WorkerReleaseReason::Preempted,
            _ => yunta_domain::event::WorkerReleaseReason::Completed,
        };
        self.append_next(
            &params.run_id,
            Actor::engine(),
            EventBody::WorkerReleased {
                worker_id: wid,
                lease_epoch: yunta_domain::id::LeaseEpoch(params.lease_epoch),
                reason,
            },
        )?;
        Ok(())
    }

    /// Records a hard worker loss (`worker_lost`) and re-leases the run to `replacement_worker_id`
    /// with an incremented `lease_epoch`, returning the new lease and latest checkpoint digest.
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
        self.append_next(
            run_id,
            Actor::engine(),
            EventBody::WorkerLost {
                worker_id: wid,
                lease_epoch: yunta_domain::id::LeaseEpoch(lost_epoch),
                cause: cause.to_string(),
            },
        )?;
        let latest_ckpt = self.latest_checkpoint_digest(run_id)?;
        let new_lease = self.worker_claim(&yunta_protocol::methods::WorkerClaimParams {
            run_id: run_id.clone(),
            worker_id: replacement_worker_id.to_string(),
        })?;
        Ok((new_lease, latest_ckpt))
    }

    /// Validates a filtered [`yunta_domain::cluster::CheckpointArtifact`] (`<= 32 MiB`, excluding
    /// `workspace.warm`), persists it in `BlobStore`, and appends `checkpoint_saved` to the run log.
    pub fn save_checkpoint(
        &self,
        run_id: &RunId,
        artifact: &yunta_domain::cluster::CheckpointArtifact,
        warm_paths: &[String],
    ) -> Result<Digest, ProtocolError> {
        yunta_domain::cluster::validate_checkpoint_artifact(
            artifact,
            warm_paths,
            yunta_domain::cluster::MAX_CHECKPOINT_BYTES,
        )
        .map_err(|e| {
            ProtocolError::new(
                ErrorCode::Refused,
                Some("checkpoint_invalid"),
                e.to_string(),
            )
        })?;
        let raw = serde_json::to_vec(artifact)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string()))?;
        let digest = self
            .blobs
            .put(&raw, yunta_domain::cluster::MAX_CHECKPOINT_BYTES)
            .map_err(store_err)?;
        self.append_next(
            run_id,
            Actor::engine(),
            EventBody::CheckpointSaved {
                digest: digest.clone(),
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
            EventBody::CheckpointSaved { digest } => Some(digest),
            _ => None,
        }))
    }

    /// Validates a multi-repository [`yunta_domain::initiative::InitiativeSpec`].
    pub fn initiative_check(
        &self,
        spec: &yunta_domain::initiative::InitiativeSpec,
    ) -> yunta_protocol::methods::InitiativeCheckResult {
        match yunta_domain::initiative::check_initiative_spec(spec) {
            Ok(()) => yunta_protocol::methods::InitiativeCheckResult {
                ok: true,
                errors: Vec::new(),
            },
            Err(errors) => yunta_protocol::methods::InitiativeCheckResult { ok: false, errors },
        }
    }

    /// Registers a validated multi-repository initiative in `initiatives`.
    pub fn initiative_define(
        &self,
        spec: &yunta_domain::initiative::InitiativeSpec,
    ) -> Result<yunta_domain::initiative::InitiativeView, ProtocolError> {
        if let Err(errors) = yunta_domain::initiative::check_initiative_spec(spec) {
            return Err(ProtocolError::invalid(
                "initiative_invalid",
                errors.join("; "),
            ));
        }
        let now_ms = (self.clock)().as_millis();
        let view = yunta_domain::initiative::initial_initiative_view(spec, now_ms);
        let store = self.store.lock().map_err(|_| lock_err())?;
        store.upsert_initiative(spec, &view).map_err(store_err)?;
        store
            .append_initiative_event(&spec.id, now_ms, "initiative defined")
            .map_err(store_err)?;
        Ok(view)
    }

    /// Starts an initiative, transitioning ready root stages to `Running`.
    pub fn initiative_start(
        &self,
        id: &str,
    ) -> Result<yunta_domain::initiative::InitiativeView, ProtocolError> {
        let now_ms = (self.clock)().as_millis();
        let store = self.store.lock().map_err(|_| lock_err())?;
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

    /// Loads one initiative view.
    pub fn initiative_get(
        &self,
        id: &str,
    ) -> Result<yunta_domain::initiative::InitiativeView, ProtocolError> {
        let store = self.store.lock().map_err(|_| lock_err())?;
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
        let store = self.store.lock().map_err(|_| lock_err())?;
        let initiatives = store.list_initiatives().map_err(store_err)?;
        Ok(yunta_protocol::methods::InitiativeListResult { initiatives })
    }

    /// Pauses an initiative.
    pub fn initiative_pause(
        &self,
        id: &str,
    ) -> Result<yunta_domain::initiative::InitiativeView, ProtocolError> {
        let now_ms = (self.clock)().as_millis();
        let store = self.store.lock().map_err(|_| lock_err())?;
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

    /// Resumes a paused initiative.
    pub fn initiative_resume(
        &self,
        id: &str,
    ) -> Result<yunta_domain::initiative::InitiativeView, ProtocolError> {
        let now_ms = (self.clock)().as_millis();
        let store = self.store.lock().map_err(|_| lock_err())?;
        let (spec, mut view) = store
            .get_initiative(id)
            .map_err(store_err)?
            .ok_or_else(|| ProtocolError::not_found("initiative", id))?;
        view.state = yunta_domain::initiative::InitiativeState::Running;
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
        let store = self.store.lock().map_err(|_| lock_err())?;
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
        let now_ms = (self.clock)().as_millis();
        let store = self.store.lock().map_err(|_| lock_err())?;
        let (spec, mut view) = store
            .get_initiative(id)
            .map_err(store_err)?
            .ok_or_else(|| ProtocolError::not_found("initiative", id))?;
        if let Some(rt) = view.stages.iter_mut().find(|s| s.id == stage_id) {
            rt.status = status;
            rt.pr_url = pr_url;
            rt.head_sha = head_sha;
            rt.merge_sha = merge_sha;
        }
        yunta_domain::initiative::propagate_no_changes_and_skips(&spec, &mut view);
        let ready = yunta_domain::initiative::ready_stage_ids(&spec, &view);
        let mut rendered_inputs = BTreeMap::new();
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
        view.updated_at_ms = now_ms;
        store.upsert_initiative(&spec, &view).map_err(store_err)?;
        store
            .append_initiative_event(id, now_ms, &format!("stage `{stage_id}` finished"))
            .map_err(store_err)?;
        Ok((view, rendered_inputs))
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
        let store = self.store.lock().map_err(|_| lock_err())?;
        store.record_deployment_event(&record).map_err(store_err)?;
        let demoted_packs =
            if params.outcome == yunta_domain::cluster::DeploymentOutcome::RolledBack {
                store
                    .demote_level_3_to_2(&project_id, now_ms)
                    .map_err(store_err)?
            } else {
                0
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
        let store = self.store.lock().map_err(|_| lock_err())?;
        store
            .set_clean_pr_streak(project_id, pack_ref, streak)
            .map_err(store_err)
    }

    fn count_active_running_runs(&self) -> Result<usize, ProtocolError> {
        let runs = self
            .store
            .lock()
            .map_err(|_| lock_err())?
            .list_runs()
            .map_err(store_err)?;
        Ok(runs
            .into_iter()
            .filter(|r| r.status == RunStatus::Running)
            .count())
    }

    fn checked_workflow_for_run(&self, run_id: &RunId) -> Option<CheckedWorkflow> {
        if let Ok(map) = self.run_workflows.lock() {
            if let Some(wf) = map.get(run_id) {
                return Some(wf.clone());
            }
        }
        let events = self.events_for_run(run_id).ok()?;
        for ev in events {
            if let EventBody::RunCreated {
                workflow_digest,
                config,
                ..
            } = ev.body
            {
                let bytes = self.blobs.get(&workflow_digest).ok()?;
                let src = String::from_utf8(bytes).ok()?;
                let wf = parse_workflow(&src).ok()?;
                let checked = check_workflow(wf, &config, &CheckContext::default()).ok()?;
                if let Ok(mut map) = self.run_workflows.lock() {
                    map.insert(run_id.clone(), checked.clone());
                }
                return Some(checked);
            }
        }
        None
    }

    fn workflow_for_run(&self, run_id: &RunId) -> Option<Workflow> {
        self.checked_workflow_for_run(run_id).map(|c| c.workflow)
    }

    fn append_event(&self, event: &Event) -> Result<(), ProtocolError> {
        self.store
            .lock()
            .map_err(|_| lock_err())?
            .append(event)
            .map_err(store_err)
    }

    fn append_next(
        &self,
        run_id: &RunId,
        actor: Actor,
        body: EventBody,
    ) -> Result<Event, ProtocolError> {
        let store = self.store.lock().map_err(|_| lock_err())?;
        let Some(last_seq) = store.last_seq_for_run(run_id).map_err(store_err)? else {
            return Err(ProtocolError::not_found("run", run_id.as_str()));
        };
        let ev = Event {
            run: run_id.clone(),
            seq: last_seq.next(),
            at: (self.clock)(),
            actor,
            body,
        };
        store.append(&ev).map_err(store_err)?;
        Ok(ev)
    }

    fn next_run_id(&self) -> RunId {
        let n = self.bump_counter();
        let ts = u64::try_from((self.clock)().as_millis()).unwrap_or(1_700_000_000_000);
        RunId::from_parts(ts, n)
    }

    fn next_decision_id(&self) -> DecisionId {
        let n = self.bump_counter();
        let ts = u64::try_from((self.clock)().as_millis()).unwrap_or(1_700_000_000_000);
        DecisionId::from_parts(ts, n)
    }

    fn next_lease_id(&self) -> LeaseId {
        let n = self.bump_counter();
        let ts = u64::try_from((self.clock)().as_millis()).unwrap_or(1_700_000_000_000);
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

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_recursive(&path, &target)?;
        } else {
            std::fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

fn lock_err() -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, Some("lock"), "engine lock poisoned")
}

fn io_err(err: std::io::Error) -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, Some("io"), err.to_string())
}

fn store_err(err: yunta_store::traits::StoreError) -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, Some("store"), err.to_string())
}

fn ws_err(err: yunta_workspace::git::WorkspaceError) -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, Some("workspace"), err.to_string())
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

    #[tokio::test]
    async fn engine_runs_gate_notes_external_pr_sync_and_receipt_verification() {
        let tmp = TempDir::new().unwrap();
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(proj.join(".yunta")).unwrap();
        std::fs::write(
            proj.join(".yunta/config.yaml"),
            "version: 1\nrunners:\n  builder:\n    provider: codex\n    model: gpt-5.3-codex\n",
        )
        .unwrap();

        let forge = Arc::new(InMemoryForge::new());
        let engine = Engine::open(
            proj.clone(),
            tmp.path().join("person"),
            tmp.path().join("data"),
            forge.clone(),
            fixed_clock(),
            true,
        )
        .unwrap();

        let wf_yaml = r#"
version: 1
description: Plan, review gate, PR, and external approval gate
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
  open-pr:
    kind: pull_request
    after: [approve]
    title: Ship feature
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
                    request: Some("Ship feature".into()),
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

        let noted = engine
            .note_decision(
                &DecisionNoteParams {
                    run_id: run.id.clone(),
                    decision_id: approve_dec.clone(),
                    part: Part::Plan,
                    passage: None,
                    text: "Check edge case".into(),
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
                },
                actor.clone(),
            )
            .await
            .unwrap();
        assert_eq!(after_approve.status, RunStatus::Waiting);
        assert!(after_approve.pull_request.is_some());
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
    }
}
