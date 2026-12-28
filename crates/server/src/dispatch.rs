//! Protocol method dispatcher wiring every [`yunta_protocol::methods::Method`]
//! to [`yunta_engine::engine::Engine`], role-based authorization, persistent
//! schedules, outward public events, and subscription broadcast.
//!
//! ## Local multi-repository routing
//!
//! Local Unix-socket clients may advertise an absolute `InitializeParams.project_root`
//! during `initialize` (rejected with `forbidden` on HTTP/WebSocket and remote transports).
//! Valid git toplevels and registered project paths bind as [`LocalProjectContext::Bound`];
//! non-git unregistered directories and paths colliding with `/` or `person_root` (including
//! `$HOME/.git` dotfiles repositories) stay [`LocalProjectContext::Unregistered`].
//! Project-scoped RPCs refuse unsafe roots (`unsafe_project_root`) and unregistered non-git
//! directories (`unregistered_project_root`), auto-register bound local git repositories under
//! stable non-`default` slugs in `ControlStore` so runs remain pinned across daemon restarts,
//! and fall back to `"default"` only when no `project_root` was supplied (while global and
//! person-scoped RPCs fall back to `"default"` for unregistered or removed local contexts).
//! Explicit non-default project lookups fail closed with `not_found`, while store-backed
//! historical run reads and cleanup (`run.get`, `run.events`, `run.stop`, `run.close`,
//! `run.delete`) remain available without touching local git branches when a run's repository
//! directory has been removed.

mod access;
mod initiative_ops;
mod organizations;
mod prices;
mod routing;
mod work;
mod workspaces;

use self::prices::{to_val, Answer, ReadBy as _, Reader, Shape};

use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::future::Future;
use std::hash::{BuildHasher, Hasher};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::broadcast;
use yunta_domain::check::CheckProfile;
use yunta_domain::cluster::{LeaderRole, WorkerControlSignal};
use yunta_domain::event::{Actor, ActorKind, EventBody, RunStatus, Surface};
use yunta_domain::id::{DecisionId, Digest, RunId, RunRef};
use yunta_domain::spend::{Prices, Used, WrittenLimit};
use yunta_engine::engine::Admission;
use yunta_engine::follow::FollowedRun;
use yunta_forge::port::{CommitCheckSpec, PullRequestSpec};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AckResult, AdoptionPromoteParams, AdoptionStatusParams, AuditExportParams, BackupParams,
    BlobPresignGetParams, BlobPresignPutParams, BlobPresignResult, BoxRunParams, Capability,
    ConfigCheckParams, ConfigGetParams, ConfigSaveParams, DaemonStopParams, DecisionGetParams,
    DecisionListParams, DecisionMarkOpenedParams, DecisionNoteRequest, DelegatedActor,
    DeploymentStatusParams, DiagnoseBundle, DiagnoseParams, DocumentShapeParams, EventsAckParams,
    EventsSinceParams, GcParams, IngestionSubmitParams, InitializeParams, InitializeResult,
    InitiativeDefineParams, InitiativeIdParams, KnowledgeGetParams, KnowledgeResolveParams,
    KnowledgeSearchParams, KnowledgeSourcesResult, KnowledgeSyncParams, LearningDismissParams,
    LearningPurgeActorParams, LearningPurgeRunParams, LearningSignalsParams, LearningTriggerParams,
    MergeQueueEnqueueParams, MergeQueueEvictParams, MergeQueueItemIdParams, MergeQueueStatusParams,
    MetricsSummaryParams, PackParams, PolicySaveParams, PolicyStatusView, PreflightMode,
    ProjectInitParams, ProjectParams, ResumeSubmission, RunActionParams, RunChangesParams,
    RunDeleteParams, RunEventsParams, RunGrantParams, RunGrantPreviewParams, RunIdParams,
    RunListParams, RunPlanParams, RunPreflightParams, RunPruneParams, RunRequest, RunStartParams,
    RunStartResult, RunStatsParams, RunSyncParams, RunVoiceParams, ScheduleCatchup,
    ScheduleFireParams, ScheduleFireResult, ScheduleListParams, ScheduleNameParams,
    ScheduleSetParams, SessionMessageParams, SideChatAskParams, SideChatGetParams, SubscribeParams,
    SubscribeResult, TokenCreateParams, TokenRevokeParams, WebhookNameParams, WebhookSetParams,
    WorkerAppendEventsParams, WorkerClaimParams, WorkerControlStreamParams, WorkerHeartbeatParams,
    WorkerRegisterParams, WorkerReleaseParams, WorkerVoiceStreamParams, WorkflowCheckParams,
    WorkflowGetParams, WorkflowGraphParams, WorkflowListParams, WorkflowSaveParams,
    WorkflowSaveResult, WorkspacePreviewParams, PROTOCOL_VERSION,
};
use yunta_protocol::rpc::{RpcNotification, RpcRequest, RpcResponse};
use yunta_protocol::views::{
    daemon_notices, AppliedMigrationView, ConfigGetResult, ConfigSourceView, DaemonStatusView,
    ExpectedRevision, MigrationApplyParams, MigrationApplyResult, MigrationDomain,
    MigrationPlanParams, MigrationPlanView, MigrationRisk, MigrationSeverity, Page,
    PendingMigrationView, PreflightIssue, PreflightIssueKind, PreflightReport, RunChange,
    VoiceMessage, WorkflowCheckView, WorkflowDiagnosticView, WorkflowPlace,
};
use yunta_sandbox::env::SecretRedactor;
use yunta_store::postgres::pubsub::PG_CHANNEL_CONTROL_SYNC;
use yunta_store::postgres::{PG_CHANNEL_VOICE, PG_CHANNEL_WORKER_CONTROL};
use yunta_store::traits::RunSummary;

use crate::audit::AuditLog;
use crate::auth::{
    AuthContext, TokenStore, WebSessionStore, GATE_LINK_TOKEN_TTL_MS, WEB_TOKEN_TTL_MS,
};
use crate::cluster_runtime::{
    pg_dump_executor, serialize_bounded_voice_notify, serialize_bounded_worker_control_notify,
    sign_local_blob_url, ClusterStatusSnapshot, ControlSyncKind, ControlSyncNotify, LocalBlobOp,
    DEFAULT_BLOB_PRESIGN_TTL_SECS, MAX_BLOB_PRESIGN_TTL_SECS, MAX_LOCAL_BLOB_UPLOAD_BYTES,
};
use crate::cron::{CronSchedule, MILLIS_PER_MINUTE};
use crate::gateway::GatewayState;
use crate::maintenance::{
    sanitize_items_for_remote, sanitize_plan_for_remote, DaemonService, SharedDaemonState,
};
use crate::oidc::OidcVerifier;
use crate::outbox::{redact_json_value, OutboxHub, WebhookWorkerConfig};
use crate::policy::{PolicyManager, PROJECT_LIMIT};
use crate::project_names::name_of_folder;
use crate::schedules::ScheduleStore;
use crate::topic::Topic;
use crate::voice::VoiceRing;

/// Default poll interval in seconds for the background cron scheduler worker.
pub const DEFAULT_SCHEDULE_POLL_SECS: u64 = 15;

/// Maximum daemon log lines kept in the in-memory diagnostic ring.
const MAX_DIAGNOSE_LOG_LINES: usize = 200;

/// Default POSIX mode (`0644`) for newly written project-tracked YAML files on Unix.
#[cfg(unix)]
const PROJECT_CONFIG_FILE_MODE: u32 = 0o644;

/// Restrictive POSIX mode (`0600`) for personal configuration files containing host secrets on Unix.
#[cfg(unix)]
const PERSON_CONFIG_FILE_MODE: u32 = 0o600;

/// Maximum ephemeral minted token secrets retained in the active redactor ring before FIFO eviction.
const MAX_EPHEMERAL_REDACTION_SECRETS: usize = 1_024;

/// Fallback TTL in milliseconds (`24` hours) for ephemeral redaction secrets without explicit expiry.
const DEFAULT_EPHEMERAL_SECRET_TTL_MS: i64 = 24 * 60 * 60 * 1_000;

/// Maximum finished runs remembered in `last_published_rev`, and in `checks_put`, before
/// oldest-first eviction.
const MAX_FINISHED_PUBLISHED_RUNS: usize = 256;

/// The receipts whose check was put on a pull request, one for each run, the last put at the end.
#[derive(Debug, Default)]
struct ChecksPut(VecDeque<(RunId, Digest)>);

impl ChecksPut {
    /// Whether the check of `receipt` is yet to be put for `run`. It counts as put from here on.
    fn is_new(&mut self, run: &RunId, receipt: &Digest) -> bool {
        if self.0.iter().any(|(of, put)| of == run && put == receipt) {
            return false;
        }
        self.forget(run);
        self.0.push_back((run.clone(), receipt.clone()));
        if self.0.len() > MAX_FINISHED_PUBLISHED_RUNS {
            self.0.pop_front();
        }
        true
    }

    fn forget(&mut self, run: &RunId) {
        self.0.retain(|(of, _)| of != run);
    }
}

#[derive(Debug, Clone)]
struct PublishedRunEntry {
    run_rev: u64,
    /// The only part of a view that can change at the revision told: the forge goes on answering
    /// about the pull request of a run whose log is closed.
    pull_request: Option<yunta_protocol::views::PullRequestView>,
    decisions_rev: Option<u64>,
    open_decisions: Vec<yunta_protocol::views::DecisionSummaryView>,
    is_final: bool,
    order_seq: u64,
}

impl PublishedRunEntry {
    /// Whether `run` was read before what was told.
    fn is_newer_than(&self, run: &yunta_protocol::views::RunView) -> bool {
        yunta_protocol::views::RunProgress::of(self.run_rev, self.pull_request.as_ref())
            > run.progress()
    }
}

#[derive(Debug, Default)]
struct PublishedRunState {
    entries: BTreeMap<RunId, PublishedRunEntry>,
    /// The runs that were deleted, for as long as the daemon lives. Whoever read one before may
    /// still come with that view, and a subscriber would put the run back on their list.
    deleted: BTreeSet<RunId>,
    next_seq: u64,
}

impl PublishedRunState {
    fn remove(&mut self, run_id: &RunId) {
        self.entries.remove(run_id);
    }

    /// Lets nothing more be told of a run that was deleted.
    fn bury(&mut self, run_id: &RunId) {
        self.entries.remove(run_id);
        self.deleted.insert(run_id.clone());
    }

    fn evict_finished_if_over_cap(&mut self) {
        let finished_count = self.entries.values().filter(|e| e.is_final).count();
        if finished_count <= MAX_FINISHED_PUBLISHED_RUNS {
            return;
        }
        let excess = finished_count - MAX_FINISHED_PUBLISHED_RUNS;
        let mut finished: Vec<(u64, RunId)> = self
            .entries
            .iter()
            .filter(|(_, e)| e.is_final)
            .map(|(id, e)| (e.order_seq, id.clone()))
            .collect();
        finished.sort_by_key(|(seq, _)| *seq);
        for (_, id) in finished.into_iter().take(excess) {
            self.entries.remove(&id);
        }
    }
}

struct SecretRedactorCache {
    persistent: Vec<String>,
    webhook_secrets: BTreeMap<String, String>,
    ephemeral: VecDeque<(String, i64)>,
    cached_patterns: Vec<String>,
    cached: Option<Arc<SecretRedactor>>,
}

impl SecretRedactorCache {
    fn new(initial_webhook_secrets: BTreeMap<String, String>) -> Self {
        Self {
            persistent: Vec::new(),
            webhook_secrets: initial_webhook_secrets,
            ephemeral: VecDeque::new(),
            cached_patterns: Vec::new(),
            cached: None,
        }
    }

    fn push_persistent(&mut self, secret: String) {
        if secret.is_empty() || self.persistent.iter().any(|s| s == &secret) {
            return;
        }
        self.persistent.push(secret);
        self.cached = None;
    }

    fn set_webhook_secret(&mut self, name: String, secret: String) {
        if secret.is_empty() {
            if self.webhook_secrets.remove(&name).is_some() {
                self.cached = None;
            }
            return;
        }
        self.webhook_secrets.insert(name, secret);
        self.cached = None;
    }

    fn remove_webhook_secret(&mut self, name: &str) {
        if self.webhook_secrets.remove(name).is_some() {
            self.cached = None;
        }
    }

    fn push_ephemeral(&mut self, secret: String, expires_at_ms: i64, now_ms: i64) {
        if secret.is_empty() {
            return;
        }
        self.prune_expired(now_ms);
        while self.ephemeral.len() >= MAX_EPHEMERAL_REDACTION_SECRETS {
            self.ephemeral.pop_front();
        }
        self.ephemeral.push_back((secret, expires_at_ms));
        self.cached = None;
    }

    fn prune_expired(&mut self, now_ms: i64) -> bool {
        let before = self.ephemeral.len();
        self.ephemeral.retain(|(_, exp)| *exp > now_ms);
        let removed = self.ephemeral.len() != before;
        if removed {
            self.cached = None;
        }
        removed
    }

    fn snapshot_values(&mut self, now_ms: i64) -> Vec<String> {
        self.prune_expired(now_ms);
        let mut vals = Vec::with_capacity(
            self.persistent.len() + self.webhook_secrets.len() + self.ephemeral.len(),
        );
        vals.extend(self.persistent.iter().cloned());
        vals.extend(self.webhook_secrets.values().cloned());
        vals.extend(self.ephemeral.iter().map(|(s, _)| s.clone()));
        vals
    }

    fn get_or_compile(&mut self, patterns: &[String], now_ms: i64) -> Arc<SecretRedactor> {
        self.prune_expired(now_ms);
        if let Some(ref existing) = self.cached {
            if self.cached_patterns.as_slice() == patterns {
                return Arc::clone(existing);
            }
        }
        let vals = self.snapshot_values(now_ms);
        let compiled = Arc::new(SecretRedactor::with_patterns(vals, patterns));
        self.cached_patterns = patterns.to_vec();
        self.cached = Some(Arc::clone(&compiled));
        compiled
    }
}

#[derive(Debug, Clone)]
struct DelegatedReplay {
    provider: String,
    webhook_event_id: String,
    replay_key: String,
}

/// RAII guard tracking one live connected client session (Unix socket or HTTP/WebSocket).
pub struct ActiveClientGuard {
    counter: Arc<AtomicUsize>,
}

impl ActiveClientGuard {
    pub(crate) const fn new(counter: Arc<AtomicUsize>) -> Self {
        Self { counter }
    }
}

impl Drop for ActiveClientGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Connection-scoped local project directory context negotiated during `initialize`
/// strictly over local Unix domain sockets (`!auth.remote`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalProjectContext {
    /// Canonicalized git toplevel or registered project root authorized for local routing.
    Bound(PathBuf),
    /// Canonicalized non-git unregistered directory supplied during local `initialize`.
    /// Never instantiates a project engine and refuses implicit `project.init`.
    Unregistered(PathBuf),
}

type WorkflowDraftLocks = Mutex<BTreeMap<(String, String), Arc<tokio::sync::Mutex<()>>>>;

/// Stateless-per-request dispatcher backed by a shared [`yunta_engine::engine::Engine`].
pub struct Dispatcher {
    engine: Arc<yunta_engine::engine::Engine>,
    voice: VoiceRing,
    tokens: Arc<TokenStore>,
    shared: Arc<SharedDaemonState>,
    self_weak: Mutex<Option<Weak<Self>>>,
    schedules: Arc<ScheduleStore>,
    outbox: Arc<OutboxHub>,
    policy: Arc<PolicyManager>,
    gateway: Arc<GatewayState>,
    audit: Arc<AuditLog>,
    oidc: Mutex<Option<Arc<OidcVerifier>>>,
    instance_id: String,
    cluster_status: Mutex<Option<Arc<std::sync::RwLock<ClusterStatusSnapshot>>>>,
    public_base_url: Mutex<Option<String>>,
    other_project_stores: Mutex<BTreeMap<String, Arc<yunta_engine::workflows::WorkflowStore>>>,
    project_engines: Arc<Mutex<BTreeMap<String, Arc<yunta_engine::engine::Engine>>>>,
    local_root_engines: Arc<Mutex<BTreeMap<PathBuf, Arc<yunta_engine::engine::Engine>>>>,
    project_register_lock: yunta_blocking::Mutex<()>,
    has_non_default_projects: AtomicBool,
    default_engine_stale: AtomicBool,
    last_forge_poll_ms: Mutex<BTreeMap<String, i64>>,
    daemon_log: Mutex<Vec<String>>,
    /// The trust store the daemon's own clients use, recorded when its background workers start
    /// with it; the system's roots alone until then.
    daemon_trust: Mutex<yunta_engine::trust::DaemonCaBundle>,
    secrets: Arc<Mutex<SecretRedactorCache>>,
    config_write_locks: Mutex<BTreeMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
    workflow_draft_locks: WorkflowDraftLocks,
    merge_queue_rr_cursor: AtomicUsize,
    is_remote_server: AtomicBool,
    build_id: Mutex<Option<String>>,
    exe_path: Mutex<Option<String>>,
    exe_fingerprint: Mutex<Option<String>>,
    started_at: Instant,
    socket_path: PathBuf,
    actor_id: String,
    last_published_rev: Arc<Mutex<PublishedRunState>>,
    checks_put: Arc<Mutex<ChecksPut>>,
    /// Held from the reading of a merge queue until it is told, so none told later was read before.
    tells_of_a_queue: yunta_blocking::Mutex<()>,
}

impl Dispatcher {
    /// Creates a new [`Dispatcher`] around `engine`, loading or persisting an OS-random
    /// Ed25519 signing key under `engine.data_dir()`.
    ///
    /// Fails closed if `YUNTA_SIGNING_KEY`, `YUNTA_SIGNING_KEY_FILE`, or `<data_dir>/signing.key`
    /// is invalid or unreadable, or if OS cryptographic entropy is unavailable.
    pub fn new(
        engine: Arc<yunta_engine::engine::Engine>,
        socket_path: PathBuf,
        actor_id: String,
    ) -> Result<Self, ProtocolError> {
        let policy = PolicyManager::load_or_create(engine.data_dir())?;
        Self::with_policy_manager(engine, socket_path, actor_id, Arc::new(policy))
    }

    /// Creates a new [`Dispatcher`] with an explicitly loaded [`PolicyManager`],
    /// attaching durable control-store persistence for tokens, audit logs, projects,
    /// schedules, webhooks, public events, run starters, spend ceilings, and organization policy.
    pub fn with_policy_manager(
        engine: Arc<yunta_engine::engine::Engine>,
        socket_path: PathBuf,
        actor_id: String,
        policy: Arc<PolicyManager>,
    ) -> Result<Self, ProtocolError> {
        Self::with_policy_manager_and_shared_state(
            engine,
            socket_path,
            actor_id,
            policy,
            Arc::new(SharedDaemonState::new()),
        )
    }

    /// Creates a new [`Dispatcher`] sharing cross-transition [`SharedDaemonState`] with an
    /// outer [`DaemonService`] so active subscribers, browser sessions, and the single loopback
    /// web listener persist seamlessly across `Maintenance -> Ready`.
    pub fn with_policy_manager_and_shared_state(
        engine: Arc<yunta_engine::engine::Engine>,
        socket_path: PathBuf,
        actor_id: String,
        policy: Arc<PolicyManager>,
        shared: Arc<SharedDaemonState>,
    ) -> Result<Self, ProtocolError> {
        let disp = Self::prepare_with_shared_state(engine, socket_path, actor_id, policy, shared)?;
        disp.web_sessions().attach_store(disp.engine.store_arc())?;
        Ok(disp)
    }

    pub(crate) fn prepare_with_shared_state(
        engine: Arc<yunta_engine::engine::Engine>,
        socket_path: PathBuf,
        actor_id: String,
        policy: Arc<PolicyManager>,
        shared: Arc<SharedDaemonState>,
    ) -> Result<Self, ProtocolError> {
        let store = engine.store_arc();
        store.set_pg_dump_executor(pg_dump_executor(engine.host_paths().path_var.clone()));
        policy.attach_store(Arc::clone(&store), engine.project_root())?;
        engine.set_active_policy(policy.active_policy());

        let tokens = Arc::new(TokenStore::with_store(Arc::clone(&store))?);
        let audit = Arc::new(AuditLog::with_store(Arc::clone(&store)));
        let outbox = Arc::new(OutboxHub::with_store(Arc::clone(&store)));
        let schedules = Arc::new(ScheduleStore::with_store(Arc::clone(&store)));

        // Seed the `default` project entry if not already present and reload
        // persisted webhook signing secrets into the active redactor keyed by webhook name.
        let mut initial_webhook_secrets = BTreeMap::new();
        let has_non_default_projects;
        {
            let existing_projects = store.list_projects().map_err(store_err)?;
            let has_default = existing_projects.iter().any(|(id, _)| id == "default");
            has_non_default_projects =
                store.is_postgres() || existing_projects.iter().any(|(id, _)| id != "default");
            if !has_default {
                store
                    .upsert_project("default", &engine.project_root().display().to_string())
                    .map_err(store_err)?;
            }
            for wh in store.list_webhooks().map_err(store_err)? {
                if !wh.secret.is_empty() {
                    initial_webhook_secrets.insert(wh.name, wh.secret);
                }
            }
        }
        if let Err(err) = schedules.load_project_schedules_yaml(engine.project_root()) {
            if err.rule.as_deref() == Some("path_symlink") {
                tracing::warn!(
                    project_root = %engine.project_root().display(),
                    error = %err,
                    "ignoring symlinked startup `.yunta/schedules.yaml`"
                );
            } else {
                return Err(err);
            }
        }

        let project_engines: Arc<Mutex<BTreeMap<String, Arc<yunta_engine::engine::Engine>>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let local_root_engines: Arc<Mutex<BTreeMap<PathBuf, Arc<yunta_engine::engine::Engine>>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let secrets = Arc::new(Mutex::new(SecretRedactorCache::new(
            initial_webhook_secrets,
        )));
        {
            let redactor_secrets = Arc::clone(&secrets);
            let redactor_policy = Arc::clone(&policy);
            let redactor_engine = Arc::downgrade(&engine);
            let redactor_project_engines = Arc::clone(&project_engines);
            let redactor_local_engines = Arc::clone(&local_root_engines);
            struct OutboxRedactorCache {
                patterns: Vec<String>,
                values: Vec<String>,
                redactor: Arc<SecretRedactor>,
            }
            let compiled_cache: Mutex<Option<OutboxRedactorCache>> = Mutex::new(None);
            let prices_policy = Arc::clone(&policy);
            outbox.set_prices_fn(Arc::new(move || prices_policy.prices()));
            outbox.set_redactor_fn(Arc::new(move || {
                let patterns = redactor_policy
                    .active_policy()
                    .map(|p| p.redaction_patterns)
                    .unwrap_or_default();
                let mut vals = redactor_secrets
                    .lock()
                    .map(|mut cache| cache.snapshot_values(now_epoch_ms()))
                    .unwrap_or_default();
                // Snapshot engine `Arc`s out of the dispatcher maps before collecting each
                // engine's config/cached secrets so no dispatcher map lock nests with engine locks.
                let mut engines: Vec<Arc<yunta_engine::engine::Engine>> = Vec::new();
                if let Some(eng) = redactor_engine.upgrade() {
                    engines.push(eng);
                }
                if let Ok(guard) = redactor_project_engines.lock() {
                    for eng in guard.values() {
                        if !engines.iter().any(|existing| Arc::ptr_eq(existing, eng)) {
                            engines.push(Arc::clone(eng));
                        }
                    }
                }
                if let Ok(guard) = redactor_local_engines.lock() {
                    for eng in guard.values() {
                        if !engines.iter().any(|existing| Arc::ptr_eq(existing, eng)) {
                            engines.push(Arc::clone(eng));
                        }
                    }
                }
                for eng in engines {
                    vals.extend(eng.collect_config_and_cached_secrets());
                }
                vals.sort();
                vals.dedup();
                if let Ok(mut guard) = compiled_cache.lock() {
                    if let Some(ref entry) = *guard {
                        if entry.patterns == patterns && entry.values == vals {
                            return Arc::clone(&entry.redactor);
                        }
                    }
                    let compiled = Arc::new(SecretRedactor::with_patterns(vals.clone(), &patterns));
                    *guard = Some(OutboxRedactorCache {
                        patterns,
                        values: vals,
                        redactor: Arc::clone(&compiled),
                    });
                    return compiled;
                }
                Arc::new(SecretRedactor::with_patterns(vals, &patterns))
            }));
        }
        {
            let engine_secrets = Arc::clone(&secrets);
            engine.set_extra_redaction_secrets_hook(Arc::new(move || {
                engine_secrets
                    .lock()
                    .map(|mut cache| cache.snapshot_values(now_epoch_ms()))
                    .unwrap_or_default()
            }));
        }
        {
            let spend_policy = Arc::clone(&policy);
            engine.set_spend_hook(Arc::new(move |project, used| {
                spend_policy.record_spend(canonical_spend_project(project), &used, now_epoch_ms())
            }));
        }
        {
            let limit_policy = Arc::clone(&policy);
            engine.set_spend_limit_hook(Arc::new(move |project| {
                limit_policy.project_limit_reached(canonical_spend_project(project), now_epoch_ms())
            }));
        }

        let gateway = Arc::new(GatewayState::new());
        gateway.attach_store(engine.store_arc());
        let last_published_rev: Arc<Mutex<PublishedRunState>> =
            Arc::new(Mutex::new(PublishedRunState::default()));
        let voice = VoiceRing::new();
        let voice_cb = voice.clone();
        let voice_tx_cb = shared.voice_tx.clone();
        let voice_secrets = Arc::clone(&secrets);
        let voice_policy = Arc::clone(&policy);
        engine.set_voice_sink(Arc::new(move |msg| {
            let patterns = voice_policy
                .active_policy()
                .map(|p| p.redaction_patterns)
                .unwrap_or_default();
            let redactor = if let Ok(mut cache) = voice_secrets.lock() {
                cache.get_or_compile(&patterns, now_epoch_ms())
            } else {
                Arc::new(SecretRedactor::with_patterns(Vec::new(), &patterns))
            };
            publish_voice_frame(&voice_cb, &voice_tx_cb, &redactor, msg);
        }));
        let engine_weak = Arc::downgrade(&engine);
        let run_events_tx = shared.events_tx.clone();
        let run_rev_tracker = Arc::clone(&last_published_rev);
        let outbox_cb = Arc::clone(&outbox);
        let gateway_cb = Arc::clone(&gateway);
        let policy_cb = Arc::clone(&policy);
        engine.set_run_event_sink(Arc::new(move |run_id| {
            outbox_cb.notify_deliveries();
            if run_events_tx.receiver_count() == 0 {
                if let Ok(mut tracker) = run_rev_tracker.lock() {
                    tracker.remove(run_id);
                }
                if let Some(eng) = engine_weak.upgrade() {
                    if let Ok(Some(status)) = eng.store_arc().get_run_status(run_id.as_str()) {
                        if matches!(status.as_str(), "finished" | "closed") {
                            gateway_cb.evict_run(run_id.as_str());
                        }
                    }
                }
                return;
            }
            if let Some(eng) = engine_weak.upgrade() {
                if let Ok(run) = eng.get_run(run_id) {
                    if run.status.is_final() {
                        gateway_cb.evict_run(run.id.as_str());
                    }
                    broadcast_run_change(
                        &run_events_tx,
                        &run_rev_tracker,
                        &run,
                        false,
                        policy_cb.prices(),
                    );
                }
            }
        }));
        // Sweep any stale Linux `bwrap` absent-path marker manifests left under
        // `<data_dir>/bwrap-markers` by an earlier crashed daemon before opening new sessions.
        #[cfg(target_os = "linux")]
        {
            // best-effort: stale crash-recovery sweep ignores unreadable entries.
            let _ = yunta_sandbox::bwrap::sweep_stale_markers(engine.data_dir());
        }
        yunta_providers::launch::remove_private_files_left_by_a_crash(engine.data_dir());
        engine.workspace().git().remove_tokens_left_by_a_crash();
        // Warm the process-wide sandbox backend probe once at dispatcher startup so the
        // first `daemon.status` RPC never blocks an async worker spawning OS probe commands.
        // best-effort: report unavailability lazily on preflight/status if the host cannot sandbox.
        let _ = yunta_sandbox::probe::probe_sandbox(engine.is_external_sandbox());

        let inst_hi = RandomState::new().build_hasher().finish();
        let inst_lo = RandomState::new().build_hasher().finish();
        let instance_id = format!("pod-{inst_hi:016x}{inst_lo:016x}");
        Ok(Self {
            engine,
            voice,
            tokens,
            shared,
            self_weak: Mutex::new(None),
            schedules,
            outbox,
            policy,
            gateway,
            audit,
            oidc: Mutex::new(None),
            instance_id,
            cluster_status: Mutex::new(None),
            public_base_url: Mutex::new(None),
            other_project_stores: Mutex::new(BTreeMap::new()),
            project_engines,
            local_root_engines,
            project_register_lock: yunta_blocking::Mutex::new(()),
            has_non_default_projects: AtomicBool::new(has_non_default_projects),
            default_engine_stale: AtomicBool::new(false),
            last_forge_poll_ms: Mutex::new(BTreeMap::new()),
            daemon_log: Mutex::new(Vec::new()),
            daemon_trust: Mutex::new(yunta_engine::trust::DaemonCaBundle::default()),
            secrets,
            config_write_locks: Mutex::new(BTreeMap::new()),
            workflow_draft_locks: Mutex::new(BTreeMap::new()),
            merge_queue_rr_cursor: AtomicUsize::new(0),
            is_remote_server: AtomicBool::new(false),
            build_id: Mutex::new(None),
            exe_path: Mutex::new(None),
            exe_fingerprint: Mutex::new(None),
            started_at: Instant::now(),
            socket_path,
            actor_id,
            last_published_rev,
            checks_put: Arc::default(),
            tells_of_a_queue: yunta_blocking::Mutex::default(),
        })
    }

    /// Returns the shared cross-transition daemon state owned by this dispatcher.
    #[must_use]
    pub fn shared_state(&self) -> &Arc<SharedDaemonState> {
        &self.shared
    }

    /// Configures an external OIDC JWT verifier for remote bearer authentication.
    pub fn set_oidc_verifier(&self, verifier: Arc<OidcVerifier>) {
        if let Ok(mut guard) = self.oidc.lock() {
            *guard = Some(verifier);
        }
    }

    /// Marks this dispatcher as serving a remote HTTP/HTTPS listener so background
    /// schedules satisfy `execution: remote_only` organization policy checks and
    /// post-restart workflow path lookups exclude host personal workflows.
    pub fn set_remote_mode(&self, enabled: bool) {
        self.is_remote_server.store(enabled, Ordering::Release);
        self.engine.set_remote_mode(enabled);
    }

    /// Returns `true` when this dispatcher serves a remote HTTP/HTTPS listener.
    #[must_use]
    pub fn is_remote_mode(&self) -> bool {
        self.is_remote_server.load(Ordering::Acquire)
    }

    /// Every engine this dispatcher built, each once: the default one, and one for each project
    /// and each local repository somebody asked about.
    fn engines(&self) -> Vec<Arc<yunta_engine::engine::Engine>> {
        let mut engines = BTreeMap::new();
        let mut add = |engine: &Arc<yunta_engine::engine::Engine>| {
            engines.insert(Arc::as_ptr(engine) as usize, Arc::clone(engine));
        };
        add(&self.engine);
        if let Ok(of_projects) = self.project_engines.lock() {
            of_projects.values().for_each(&mut add);
        }
        if let Ok(of_roots) = self.local_root_engines.lock() {
            of_roots.values().for_each(&mut add);
        }
        engines.into_values().collect()
    }

    /// Lets go of the runs of every engine at the same time, so whoever waits for one is answered.
    pub async fn let_go_of_the_runs(&self) {
        let engines = self.engines();
        join_all(engines.iter().map(|engine| engine.let_go_of_the_runs())).await;
    }

    /// Takes down what every engine holds outside this process, at the same time. The runs are
    /// let go before ([`Self::let_go_of_the_runs`]).
    pub async fn tear_down(&self) {
        let engines = self.engines();
        join_all(engines.iter().map(|engine| engine.tear_down())).await;
    }

    /// Attaches the live model-gateway session token hook to the engine using `server_base_url`
    /// (for example `https://yunta.internal:8443`). When the included model gateway is enabled,
    /// the engine learns its URL and the model API its upstream speaks, and the launch value
    /// decides from the provider catalog which CLIs it serves; every session it serves receives a
    /// short-lived RFC 7515 EdDSA JWT run token scoped to the run.
    pub fn attach_gateway_session_hook(&self, server_base_url: String) {
        /// Minimum gateway session JWT lifetime (1 hour in milliseconds).
        const MIN_GATEWAY_SESSION_TOKEN_TTL_MS: i64 = 60 * 60 * 1_000;
        /// Maximum gateway session JWT lifetime (24 hours in milliseconds).
        const MAX_GATEWAY_SESSION_TOKEN_TTL_MS: i64 = 24 * 60 * 60 * 1_000;

        let gateway = Arc::clone(&self.gateway);
        let policy = Arc::clone(&self.policy);
        let gw_base = format!("{}/gateway", server_base_url.trim_end_matches('/'));
        let gateway_info = Arc::clone(&self.gateway);
        let gw_base_info = gw_base.clone();
        self.engine.set_builtin_gateway_info_hook(Arc::new(move || {
            let cfg = gateway_info.snapshot();
            if !cfg.enabled {
                return None;
            }
            Some(yunta_providers::launch::BuiltinGateway {
                url: gw_base_info.clone(),
                api: cfg.api()?,
            })
        }));
        self.engine.set_gateway_token_hook(Arc::new(
            move |asked: &yunta_engine::engine::GatewayTokenRequest<'_>| {
                let cfg = gateway.snapshot();
                if !cfg.enabled {
                    return None;
                }
                let allowed_models = policy
                    .active_policy()
                    .map(|policy| policy.models_allowed_on(asked.provider.as_str(), asked.cli))
                    .unwrap_or_default();
                let keypair = policy.keypair();
                let clamped_ttl_ms = asked.ttl_ms.clamp(
                    MIN_GATEWAY_SESSION_TOKEN_TTL_MS,
                    MAX_GATEWAY_SESSION_TOKEN_TTL_MS,
                );
                let claims = crate::gateway::RunTokenClaims {
                    run_id: asked.run.as_str().to_string(),
                    actor_id: asked.actor.to_string(),
                    project: asked.project.to_string(),
                    allowed_models,
                    max_tokens: asked.max_tokens,
                    expires_at_ms: now_epoch_ms().saturating_add(clamped_ttl_ms),
                    key_id: keypair.key_id().to_string(),
                };
                let jwt = crate::gateway::GatewayState::issue_run_token(keypair, &claims);
                if jwt.is_empty() {
                    return None;
                }
                // Report the gateway's own authentication header (`Authorization`) rather than
                // the server-to-upstream provider key header.
                Some((gw_base.clone(), "Authorization".to_string(), jwt))
            },
        ));
    }

    /// Recover interrupted processes after a restart without advancing waiting decisions,
    /// dispatching each run strictly to its owning project's engine and forge with
    /// bounded concurrency across projects and within each repository.
    pub async fn resume_interrupted_runs(&self) -> Vec<RunId> {
        let Ok(runs) = self.engine.list_runs() else {
            return Vec::new();
        };
        let mut join_set = tokio::task::JoinSet::new();
        let global = Arc::new(tokio::sync::Semaphore::new(
            self.engine.load_config().run.limits.parallel_runs.max(1) as usize,
        ));
        let mut project_slots = BTreeMap::new();
        for run in runs {
            if run.status != RunStatus::Running
                && !(run.status == RunStatus::Waiting && run.sessions.iter().any(|s| s.active))
            {
                continue;
            }
            let target_engine = match self.engine_for_run(&run.id) {
                Ok(eng) => eng,
                Err(err) => {
                    tracing::warn!(
                        run_id = %run.id,
                        error = %err,
                        "skipping interrupted run resume because owning project engine is unavailable"
                    );
                    continue;
                }
            };
            let key = self
                .resolve_run_spend_project(&run.id)
                .unwrap_or_else(|| "default".to_string());
            let project = Arc::clone(project_slots.entry(key).or_insert_with(|| {
                Arc::new(tokio::sync::Semaphore::new(
                    target_engine
                        .load_config()
                        .run
                        .limits
                        .max_concurrent_runs_per_repo
                        .max(1) as usize,
                ))
            }));
            let global = Arc::clone(&global);
            join_set.spawn(async move {
                let _project = project.acquire().await.ok()?;
                let _global = global.acquire().await.ok()?;
                target_engine
                    .resume_interrupted_run(&run.id, Actor::engine())
                    .await
                    .ok()?;
                let view = target_engine.get_run(&run.id).ok();
                Some((run.id, view))
            });
        }
        let mut resumed = Vec::new();
        while let Some(joined) = join_set.join_next().await {
            if let Ok(Some((run_id, updated))) = joined {
                resumed.push(run_id);
                if let Some(view) = updated {
                    self.publish_run_change(&view);
                }
            }
        }
        if !resumed.is_empty() {
            self.outbox.notify_deliveries();
        }
        resumed
    }

    /// Returns the configured external OIDC JWT verifier, if enabled.
    #[must_use]
    pub fn oidc_verifier(&self) -> Option<Arc<OidcVerifier>> {
        self.oidc.lock().ok().and_then(|g| g.clone())
    }

    /// Configures the local daemon's compile-time build identity, canonical executable path,
    /// and runtime executable fingerprint captured at startup.
    pub fn set_build_info(
        &self,
        build_id: Option<String>,
        exe_path: Option<String>,
        exe_fingerprint: Option<String>,
    ) {
        if let Ok(mut g) = self.build_id.lock() {
            *g = build_id;
        }
        if let Ok(mut g) = self.exe_path.lock() {
            *g = exe_path;
        }
        if let Ok(mut g) = self.exe_fingerprint.lock() {
            *g = exe_fingerprint;
        }
    }

    /// Returns the configured local daemon build fingerprint, if set.
    #[must_use]
    pub fn build_id(&self) -> Option<String> {
        self.build_id.lock().ok().and_then(|g| g.clone())
    }

    /// Returns the configured canonical executable path of this daemon, if set.
    #[must_use]
    pub fn exe_path(&self) -> Option<String> {
        self.exe_path.lock().ok().and_then(|g| g.clone())
    }

    /// Returns the runtime executable fingerprint captured at daemon startup, if set.
    #[must_use]
    pub fn exe_fingerprint(&self) -> Option<String> {
        self.exe_fingerprint.lock().ok().and_then(|g| g.clone())
    }

    /// Registers one active client connection until the returned guard drops.
    #[must_use]
    pub fn track_client(&self) -> ActiveClientGuard {
        self.shared.track_client()
    }

    /// Returns the current number of active connected clients across local and HTTP transports.
    #[must_use]
    pub fn active_clients(&self) -> usize {
        self.shared.active_clients()
    }

    /// Returns the monotonic count of handled JSON-RPC requests.
    #[must_use]
    pub fn requests_total(&self) -> u64 {
        self.shared.requests_total()
    }

    /// Returns the count of currently executing (`RunStatus::Running`) runs,
    /// failing closed (`usize::MAX`) if the store cannot be queried.
    #[must_use]
    pub fn live_running_count(&self) -> usize {
        self.engine
            .count_active_running_runs()
            .unwrap_or(usize::MAX)
    }

    /// Returns `true` when any schedule is registered and active on this daemon.
    #[must_use]
    pub fn has_active_schedules(&self) -> bool {
        self.schedules
            .list()
            .map(|items| !items.is_empty())
            .unwrap_or(false)
    }

    /// Signals graceful shutdown to every listener and background task watching this dispatcher.
    pub fn request_shutdown(&self) {
        self.shared.request_shutdown();
    }

    /// Returns `true` once graceful shutdown has been initiated on this dispatcher.
    #[must_use]
    pub fn is_shutting_down(&self) -> bool {
        self.shared.is_shutting_down()
    }

    /// Registers the owning `Arc<Dispatcher>` weak handle so on-demand subsystems
    /// (such as the loopback web listener started by `yunta open`) can attach cleanly.
    pub fn attach_self(&self, me: &Arc<Self>) {
        if let Ok(mut g) = self.self_weak.lock() {
            *g = Some(Arc::downgrade(me));
        }
    }

    /// Returns the browser session cookie store used by local and remote web listeners.
    #[must_use]
    pub fn web_sessions(&self) -> &Arc<WebSessionStore> {
        &self.shared.web_sessions
    }

    /// Returns the currently bound on-demand loopback web listener address, if active.
    #[must_use]
    pub fn local_web_addr(&self) -> Option<SocketAddr> {
        self.shared.local_web_addr()
    }

    /// Returns `true` while any browser session or unredeemed single-use `web` token is active.
    #[must_use]
    pub fn has_active_web_sessions(&self) -> bool {
        let now_ms = now_epoch_ms();
        self.shared.web_sessions.prune_and_count(now_ms) > 0
            || self.tokens.has_pending_web_tokens(now_ms)
    }

    /// Starts (or reuses) the on-demand loopback HTTP/WebSocket web listener on `127.0.0.1:0`
    /// owned by the outer [`DaemonService`] and reaped via `Weak<DaemonService>`.
    async fn ensure_local_web_listener(&self) -> Result<Option<SocketAddr>, ProtocolError> {
        if let Some(svc) = self.shared.upgrade_service() {
            return svc.ensure_local_web_listener().await;
        }
        let Some(me) = self
            .self_weak
            .lock()
            .ok()
            .and_then(|g| g.as_ref()?.upgrade())
        else {
            return Ok(None);
        };
        let svc = DaemonService::ready(me);
        svc.ensure_local_web_listener().await
    }

    /// Returns the shared engine reference.
    pub fn engine(&self) -> &Arc<yunta_engine::engine::Engine> {
        &self.engine
    }

    /// Returns the ephemeral voice ring buffer.
    pub fn voice(&self) -> &VoiceRing {
        &self.voice
    }

    /// Attaches live cluster leadership status updated by [`crate::cluster_runtime::ClusterRuntimeHandle`].
    pub fn attach_cluster_status(&self, status: Arc<std::sync::RwLock<ClusterStatusSnapshot>>) {
        if let Ok(mut guard) = self.cluster_status.lock() {
            *guard = Some(status);
        }
    }

    /// Returns the current cluster leadership and backend snapshot exposed on `/healthz`.
    #[must_use]
    pub fn cluster_status(&self) -> ClusterStatusSnapshot {
        if let Ok(guard) = self.cluster_status.lock() {
            if let Some(ref handle) = *guard {
                if let Ok(snap) = handle.read() {
                    return snap.clone();
                }
            }
        }
        let storage_backend = if self.engine.store_arc().is_postgres() {
            "postgres"
        } else {
            "sqlite"
        };
        let blob_backend = if self.engine.blobs().as_s3().is_some() {
            "s3"
        } else {
            "local"
        };
        ClusterStatusSnapshot::standalone(storage_backend, blob_backend)
    }

    /// Sets the reachable base URL used when signing local `/blobs/{digest}` transfer URLs.
    pub fn set_public_base_url(&self, url: String) {
        if let Ok(mut guard) = self.public_base_url.lock() {
            *guard = Some(url);
        }
    }

    /// Returns the configured base URL for local `/blobs/{digest}` presigned transfers, if set.
    #[must_use]
    pub fn public_base_url(&self) -> Option<String> {
        self.public_base_url.lock().ok().and_then(|g| g.clone())
    }

    /// Returns this dispatcher's unique per-instance identifier used to deduplicate
    /// PostgreSQL `LISTEN` / `NOTIFY` messages back onto their originating pod.
    #[must_use]
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// Returns `true` when this Control Plane instance currently holds the Active Leader role
    /// (always `true` for standalone SQLite deployments).
    #[must_use]
    pub fn is_active_leader(&self) -> bool {
        self.cluster_status().leader_role == LeaderRole::Active
    }

    /// Stores an ephemeral voice frame locally without emitting a cross-pod `NOTIFY`
    /// (used by the PostgreSQL `LISTEN` fan-out loop to prevent broadcast loops).
    pub fn publish_voice_local(&self, msg: VoiceMessage) {
        let redactor = self.redactor();
        publish_voice_frame(&self.voice, &self.shared.voice_tx, &redactor, msg);
    }

    /// Returns the canonical actor key used to store and query durable `opened_places`.
    ///
    /// Local non-remote surfaces (Unix CLI/TUI/Desktop and LocalWeb cookies from `yunta open`)
    /// collapse onto the daemon's single local person identity so places opened on LocalWeb
    /// are visible to local TUI/Desktop/CLI, while remote principals remain strictly separated.
    #[must_use]
    pub fn canonical_actor_key(&self, auth: &AuthContext) -> String {
        if !auth.remote {
            self.actor_id.clone()
        } else {
            auth.actor_id.trim().to_string()
        }
    }

    pub(crate) fn record_decision_visit(
        &self,
        auth: &AuthContext,
        decision: &DecisionId,
        place: &str,
    ) {
        if self.check_decision_project_scope(auth, decision).is_ok() {
            // best-effort: a passive page visit must not block login or navigation.
            let _ = self.record_opened_place(&self.canonical_actor_key(auth), decision, place);
        }
    }

    /// Records durably in [`yunta_store::backend::ControlStore`] that `actor_id` opened
    /// canonical decision review `place` (e.g. `overview`, `task:t1`, `file:src/lib.rs`,
    /// `findings`) so state survives restarts and stays consistent across surfaces and pods.
    fn record_opened_place(
        &self,
        actor_id: &str,
        decision_id: &DecisionId,
        place: &str,
    ) -> Result<(), ProtocolError> {
        let actor = actor_id.trim();
        let canonical = place.trim();
        if actor.is_empty() || canonical.is_empty() {
            return Err(ProtocolError::invalid(
                "invalid_place",
                "actor and place must be nonempty",
            ));
        }
        let store = self.engine.store_arc();
        let run = yunta_store::traits::EventStore::decision_run_id(store.as_ref(), decision_id)
            .map_err(store_err)?
            .ok_or_else(|| ProtocolError::not_found("decision", decision_id.as_str()))?;
        store
            .record_opened_place(
                actor,
                decision_id.as_str(),
                run.as_str(),
                canonical,
                now_epoch_ms(),
            )
            .map_err(store_err)
    }

    /// Reads the durable places, first marking `place` when supplied. External
    /// identities use the provider namespace and mapped principal exclusively.
    pub fn opened_places_for_actor(
        &self,
        actor_id: &str,
        external: Option<(&str, &str)>,
        decision_id: &DecisionId,
        place: Option<&str>,
    ) -> Result<BTreeSet<String>, ProtocolError> {
        let mut keys = Vec::new();
        if let Some((prov, ext)) = external {
            keys.push(format!("{prov}:{ext}"));
            if let Some(mapped) = self.engine.resolve_identity_mapping(prov, ext)? {
                keys.push(mapped);
            }
        } else {
            keys.push(actor_id.trim().to_owned());
        }
        let mut out = BTreeSet::new();
        let store = self.engine.store_arc();
        for k in keys {
            if let Some(place) = place {
                self.record_opened_place(&k, decision_id, place)?;
            }
            out.extend(
                store
                    .opened_places_for_actor(&k, decision_id.as_str())
                    .map_err(store_err)?,
            );
        }
        Ok(out)
    }

    /// Checks whether a project-scoped `auth` context is permitted to access `decision_id`.
    /// Fails closed whenever `auth.project` is set and ownership cannot be verified.
    pub fn check_decision_project_scope(
        &self,
        auth: &AuthContext,
        decision_id: &DecisionId,
    ) -> Result<(), ProtocolError> {
        let catalog = self.catalog()?;
        if catalog.restricted(auth) {
            let store = self.engine.store_arc();
            let id = yunta_store::traits::EventStore::decision_run_id(store.as_ref(), decision_id)
                .map_err(store_err)?
                .ok_or_else(workspaces::denied)?;
            if !self.run_visible(&catalog, auth, &id) {
                return Err(workspaces::denied());
            }
        }
        let Some(scoped) = auth.project.as_deref() else {
            return Ok(());
        };
        let store = self.engine.store_arc();
        let owning_run =
            yunta_store::traits::EventStore::decision_run_id(store.as_ref(), decision_id).map_err(
                |err| {
                    ProtocolError::new(
                        ErrorCode::Forbidden,
                        Some("project_scope_denied"),
                        format!(
                    "cannot verify project scope `{scoped}` for decision `{decision_id}`: {err}"
                ),
                    )
                },
            )?;
        let Some(run_id) = owning_run else {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("project_scope_denied"),
                format!(
                    "actor is scoped to project `{scoped}` and decision `{decision_id}` could not be verified in that project"
                ),
            ));
        };
        let Some(run_proj) = self.resolve_run_spend_project(&run_id) else {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("project_scope_denied"),
                format!(
                    "actor is scoped to project `{scoped}` and project ownership for decision `{decision_id}` could not be verified"
                ),
            ));
        };
        if run_proj != scoped {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("project_scope_denied"),
                format!(
                    "actor is scoped to project `{scoped}` and cannot access decision in `{run_proj}`"
                ),
            ));
        }
        Ok(())
    }

    /// Shows a frame to whoever follows the run live: it goes in the ring, to the subscribers of
    /// `run:<id>/voice`, and to the other PostgreSQL pods via `NOTIFY`. The engine keeps it.
    pub fn publish_voice(&self, mut msg: VoiceMessage) {
        let redactor = self.redactor();
        redact_voice(&mut msg, &redactor);
        if let Some(pg) = self.engine.store_arc().as_postgres() {
            if let Some(payload) = serialize_bounded_voice_notify(&self.instance_id, msg.clone()) {
                // best-effort: fan out ephemeral voice frames across stateless API pods.
                let _ = pg.notify(PG_CHANNEL_VOICE, &payload);
            }
        }
        push_and_broadcast_voice_frame(&self.voice, &self.shared.voice_tx, msg);
    }

    fn notify_control_sync(&self, kind: ControlSyncKind) {
        if let Some(pg) = self.engine.store_arc().as_postgres() {
            let note = ControlSyncNotify {
                origin_id: self.instance_id.clone(),
                kind,
            };
            if let Ok(payload) = serde_json::to_string(&note) {
                // best-effort: fan out control-plane invalidation across stateless PostgreSQL pods.
                let _ = pg.notify(PG_CHANNEL_CONTROL_SYNC, &payload);
            }
        }
    }

    /// Reloads persisted `policy_state` from the control store and propagates it to every
    /// cached project engine under one serialized `PolicyManager` sync lock so concurrent
    /// peer notifications can never overwrite a newer local save.
    ///
    /// Returns `true` when reload succeeded and `false` if a store or revision-conflict error
    /// occurred (logging a warning so callers or periodic reconciliation can retry).
    pub async fn reload_policy_from_store_async(&self) -> bool {
        let policy = Arc::clone(&self.policy);
        let engine = Arc::clone(&self.engine);
        let project_engines = Arc::clone(&self.project_engines);
        let local_root_engines = Arc::clone(&self.local_root_engines);
        match tokio::task::spawn_blocking(move || {
            policy.reload_from_store_and_apply(|active_pol| {
                propagate_policy_to_engine_maps(
                    &engine,
                    &project_engines,
                    &local_root_engines,
                    active_pol,
                );
            })
        })
        .await
        {
            Ok(Ok(())) => true,
            Ok(Err(err)) => {
                tracing::warn!(
                    error = %err,
                    "failed reloading persisted organization policy from control store; periodic sync will retry"
                );
                false
            }
            Err(join_err) => {
                tracing::warn!(
                    error = %join_err,
                    "policy reload blocking task aborted; periodic sync will retry"
                );
                false
            }
        }
    }

    /// Invalidates cached adoption-level entries on the default and every cached peer engine.
    pub(crate) fn invalidate_all_adoption_caches(&self) {
        self.engine.invalidate_adoption_cache();
        if let Ok(engines) = self.project_engines.lock() {
            for eng in engines.values() {
                eng.invalidate_adoption_cache();
            }
        }
        if let Ok(engines) = self.local_root_engines.lock() {
            for eng in engines.values() {
                eng.invalidate_adoption_cache();
            }
        }
    }

    /// Evicts local run caches and broadcasts a `RunDeleted` subscription frame locally.
    pub(crate) fn publish_run_deleted_local(&self, run_id: &RunId, project_id: Option<String>) {
        self.voice.clear(run_id);
        self.gateway.evict_run(run_id.as_str());
        if let Ok(mut tracker) = self.last_published_rev.lock() {
            tracker.bury(run_id);
        }
        if let Ok(mut checks) = self.checks_put.lock() {
            checks.forget(run_id);
        }
        let notif = yunta_protocol::views::SubscriptionEvent::RunDeleted {
            topic: format!("run:{run_id}"),
            run_id: run_id.clone(),
            project_id,
        }
        .into_notification();
        // best-effort: broadcast run deletion to active local subscribers.
        let _ = self.shared.events_tx.send(notif);
    }

    /// Broadcasts `RunDeleted` locally and fans it out to peer PostgreSQL pods.
    pub(crate) fn publish_run_deleted(&self, run_id: &RunId, project_id: Option<String>) {
        self.publish_run_deleted_local(run_id, project_id.clone());
        self.notify_control_sync(ControlSyncKind::RunDeleted {
            run_id: run_id.clone(),
            project_id,
        });
    }

    /// Fans out a revoked web session hash to peer PostgreSQL pods so their in-memory caches evict immediately.
    pub(crate) fn notify_web_session_revoked(&self, session_hash: String) {
        self.notify_control_sync(ControlSyncKind::SessionRevoked { session_hash });
    }

    pub(crate) fn on_pg_voice_lagged(&self) {
        // best-effort: inform voice subscribers without loading policy or crowding out state.
        let _ = self.shared.voice_tx.send(voice_resync());
    }

    /// Handles PostgreSQL `LISTEN` broadcast lag by invalidating local caches and instructing
    /// subscribed clients to resync their views.
    pub(crate) async fn on_pg_pubsub_lagged(&self) {
        self.on_pg_pubsub_disruption("pg_pubsub_lagged").await;
    }

    /// Handles PostgreSQL `LISTEN` reconnect after a transient drop by reloading durable state
    /// and instructing subscribed clients to resync views that may have missed notifications.
    pub(crate) async fn on_pg_pubsub_reconnected(&self) {
        self.on_pg_pubsub_disruption("pubsub_reconnected").await;
    }

    async fn on_pg_pubsub_disruption(&self, reason: &str) {
        self.reload_policy_from_store_async().await;
        self.invalidate_all_adoption_caches();
        let notif = yunta_protocol::views::SubscriptionEvent::ResyncRequired {
            topic: "*".to_string(),
            reason: reason.to_string(),
        }
        .into_notification();
        // best-effort: instruct local subscribers to resync after cross-pod notification gap.
        let _ = self.shared.events_tx.send(notif);
    }

    /// Returns the SHA-256 hashed bearer token store.
    pub fn tokens(&self) -> &Arc<TokenStore> {
        &self.tokens
    }

    /// Returns the persistent schedule registry.
    pub fn schedules(&self) -> &Arc<ScheduleStore> {
        &self.schedules
    }

    /// Returns the outward public event stream and webhook hub.
    pub fn outbox(&self) -> &Arc<OutboxHub> {
        &self.outbox
    }

    /// Returns the in-memory organization policy manager.
    pub fn policy(&self) -> &Arc<PolicyManager> {
        &self.policy
    }

    /// Returns the optional included model gateway state.
    pub fn gateway(&self) -> &Arc<GatewayState> {
        &self.gateway
    }

    /// Returns the separate protocol command audit log.
    pub fn audit(&self) -> &Arc<AuditLog> {
        &self.audit
    }

    /// Registers a persistent secret value so it is redacted from daemon logs,
    /// webhooks, and `daemon.diagnose` bundles.
    pub fn register_secret(&self, secret: String) {
        if let Ok(mut cache) = self.secrets.lock() {
            cache.push_persistent(secret);
        }
    }

    /// Registers a bounded ephemeral secret (such as a minted bearer or single-use login token)
    /// that expires from the redactor ring at `expires_at_ms`.
    pub fn register_ephemeral_secret(&self, secret: String, expires_at_ms: Option<i64>) {
        let now_ms = now_epoch_ms();
        let exp =
            expires_at_ms.unwrap_or_else(|| now_ms.saturating_add(DEFAULT_EPHEMERAL_SECRET_TTL_MS));
        if let Ok(mut cache) = self.secrets.lock() {
            cache.push_ephemeral(secret, exp, now_ms);
        }
    }

    fn set_webhook_secret(&self, name: String, secret: String) {
        if let Ok(mut cache) = self.secrets.lock() {
            cache.set_webhook_secret(name, secret);
        }
    }

    fn remove_webhook_secret(&self, name: &str) {
        if let Ok(mut cache) = self.secrets.lock() {
            cache.remove_webhook_secret(name);
        }
    }

    /// Appends one daemon diagnostic log line after applying the active secret redactor,
    /// emitting it via `tracing` (written as JSON Lines to `<data_dir>/logs/daemon.log*` when
    /// daemon logging is active) and retaining a bounded tail for `daemon.diagnose`.
    pub fn append_log(&self, line: &str) {
        let redactor = self.redactor();
        let clean = redactor.redact(line);
        tracing::info!(target: "yunta_daemon", message = %clean);
        if let Ok(mut log) = self.daemon_log.lock() {
            if log.len() >= MAX_DIAGNOSE_LOG_LINES {
                log.remove(0);
            }
            log.push(clean);
        }
    }

    fn redactor(&self) -> Arc<SecretRedactor> {
        let patterns = self
            .policy
            .active_policy()
            .map(|p| p.redaction_patterns)
            .unwrap_or_default();
        if let Ok(mut cache) = self.secrets.lock() {
            cache.get_or_compile(&patterns, now_epoch_ms())
        } else {
            Arc::new(SecretRedactor::with_patterns(Vec::new(), &patterns))
        }
    }

    /// Renders a valid OpenMetrics 1.0 exposition snapshot via `prometheus-client` for `GET /metrics`.
    #[must_use]
    pub fn render_openmetrics(&self) -> String {
        self.render_openmetrics_scoped(None, &self.active_default_engine())
    }

    /// Authorizes `GET /metrics` against organization policy, the caller's project
    /// `metrics_enabled` opt-out, and `auth.project` tenant boundaries, returning an
    /// OpenMetrics exposition scoped strictly to `auth.project` when present.
    pub fn render_openmetrics_for_auth(&self, auth: &AuthContext) -> Result<String, ProtocolError> {
        let managed = self
            .catalog()?
            .scope_request(self, auth, "metrics.export", &Value::Null)?;
        let auth = managed.as_ref().unwrap_or(auth);
        let active_policy = self.policy.active_policy();
        if active_policy.as_ref().is_some_and(|p| !p.metrics_allowed) {
            return Err(ProtocolError::refused(
                "feature_disabled",
                "metrics disabled by organization policy",
            ));
        }
        let target_engine = if let Some(scoped) = auth.project.as_deref() {
            self.engine_for_project(scoped)?
        } else {
            self.active_default_engine()
        };
        let allow_opt_out = active_policy
            .as_ref()
            .is_none_or(|p| p.metrics_allow_project_opt_out);
        if allow_opt_out && !target_engine.load_config().run.metrics_enabled {
            return Err(ProtocolError::refused(
                "feature_disabled",
                "metrics disabled by project configuration",
            ));
        }
        Ok(self.render_openmetrics_scoped(auth.project.as_deref(), &target_engine))
    }

    fn render_openmetrics_scoped(
        &self,
        project_filter: Option<&str>,
        target_engine: &yunta_engine::engine::Engine,
    ) -> String {
        use prometheus_client::metrics::counter::Counter;
        use prometheus_client::metrics::gauge::Gauge;
        use prometheus_client::registry::Registry;

        let active_policy = self.policy.active_policy();
        let summary_res =
            target_engine.metrics_summary_for_project(active_policy.as_ref(), project_filter);
        let (live, waiting, total_reqs, failed_wh) = if project_filter.is_some() {
            let (l, w) = summary_res
                .as_ref()
                .ok()
                .and_then(|s| s.flow.as_ref())
                .map_or((0, 0), |f| {
                    (
                        usize::try_from(f.running_runs).unwrap_or(usize::MAX),
                        usize::try_from(f.waiting_runs).unwrap_or(usize::MAX),
                    )
                });
            // Never expose global cross-tenant RPC or webhook counters to a project-scoped token.
            (l, w, 0, 0)
        } else {
            let (l, w) = self.engine.run_status_counts();
            (
                l,
                w,
                self.shared.requests_total(),
                self.outbox.total_failed_deliveries(),
            )
        };

        let mut registry = Registry::default();

        let reqs = Counter::<u64>::default();
        reqs.inc_by(total_reqs);
        registry.register(
            "yunta_rpc_requests",
            "Total JSON-RPC requests handled",
            reqs,
        );

        let active_gauge = Gauge::<i64>::default();
        active_gauge.set(i64::try_from(live).unwrap_or(i64::MAX));
        registry.register(
            "yunta_runs_active",
            "Active running workflow runs",
            active_gauge,
        );

        let waiting_gauge = Gauge::<i64>::default();
        waiting_gauge.set(i64::try_from(waiting).unwrap_or(i64::MAX));
        registry.register(
            "yunta_runs_waiting",
            "Workflow runs waiting on decisions",
            waiting_gauge,
        );

        let failed_counter = Counter::<u64>::default();
        failed_counter.inc_by(failed_wh);
        registry.register(
            "yunta_webhook_failed_deliveries",
            "Dead-lettered webhook deliveries",
            failed_counter,
        );

        if let Ok(summary) = summary_res {
            yunta_engine::engine::Engine::register_factory_openmetrics(&mut registry, &summary);
        }

        let mut out = String::new();
        // best-effort: encoding into an in-memory String cannot fail I/O.
        let _ = prometheus_client::encoding::text::encode(&mut out, &registry);
        out
    }

    /// Subscribes to server-wide subscription notifications.
    pub fn subscribe_notifications(&self) -> broadcast::Receiver<RpcNotification> {
        self.shared.subscribe_notifications()
    }

    /// Subscribes to graceful shutdown signals (triggered by `daemon.stop` / `daemon.restart`).
    pub fn subscribe_shutdown(&self) -> broadcast::Receiver<()> {
        self.shared.subscribe_shutdown()
    }

    /// Handles one local [`RpcRequest`] over `surface` using local `Admin` privileges.
    pub async fn handle(&self, req: RpcRequest, surface: Surface) -> RpcResponse {
        let auth = AuthContext::local_admin(self.actor_id.clone());
        self.handle_with_local_context(req, surface, &auth, None, true)
            .await
    }

    /// Handles one local Unix-socket [`RpcRequest`] under local `Admin` privileges with an
    /// optional connection-scoped [`LocalProjectContext`].
    pub async fn handle_local_with_project_root(
        &self,
        req: RpcRequest,
        surface: Surface,
        local_ctx: Option<&LocalProjectContext>,
    ) -> RpcResponse {
        let auth = AuthContext::local_admin(self.actor_id.clone());
        self.handle_with_local_context(req, surface, &auth, local_ctx, true)
            .await
    }

    /// Validates and canonicalizes a local Unix-socket `InitializeParams.project_root`,
    /// binding it only when it is a safe git toplevel or a registered project in `ControlStore`.
    /// Filesystem root `/` and directories colliding with `person_root` / `$HOME` (including
    /// `$HOME/.git` dotfiles repositories) always remain [`LocalProjectContext::Unregistered`]
    /// so project-scoped writes never touch personal configuration, workflows, or packs.
    pub fn validate_local_project_root(
        &self,
        raw: &str,
    ) -> Result<LocalProjectContext, ProtocolError> {
        let canon = validate_local_project_root_path(raw)?;
        if yunta_engine::workflows::is_unsafe_implicit_init_root(
            &canon,
            self.engine.person_root(),
            &self.engine.host_paths().home,
        ) {
            return Ok(LocalProjectContext::Unregistered(canon));
        }
        if yunta_engine::workflows::is_git_toplevel(&canon)
            || self.is_registered_project_path(&canon)?
        {
            Ok(LocalProjectContext::Bound(canon))
        } else {
            Ok(LocalProjectContext::Unregistered(canon))
        }
    }

    fn is_registered_project_path(&self, canonical: &Path) -> Result<bool, ProtocolError> {
        Ok(name_of_folder(&self.engine.store_arc(), canonical)?.is_some())
    }

    fn config_write_lock_for(&self, path: &Path) -> Arc<tokio::sync::Mutex<()>> {
        let key = canonical_config_lock_key(path);
        self.config_write_lock_for_key(&key)
    }

    fn config_write_lock_for_key(&self, key: &Path) -> Arc<tokio::sync::Mutex<()>> {
        if let Ok(mut map) = self.config_write_locks.lock() {
            return Arc::clone(
                map.entry(key.to_path_buf())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            );
        }
        Arc::new(tokio::sync::Mutex::new(()))
    }

    fn evict_cached_engines_for_root(&self, root: &Path) {
        let canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let default_canon = std::fs::canonicalize(self.engine.project_root())
            .unwrap_or_else(|_| self.engine.project_root().to_path_buf());
        if canon == default_canon
            && !yunta_engine::workflows::is_unsafe_implicit_init_root(
                self.engine.project_root(),
                self.engine.person_root(),
                &self.engine.host_paths().home,
            )
        {
            self.default_engine_stale.store(true, Ordering::Release);
        }
        if let Ok(mut map) = self.local_root_engines.lock() {
            map.remove(&canon);
        }
        if let Ok(mut map) = self.project_engines.lock() {
            map.retain(|_, eng| {
                let eng_canon = std::fs::canonicalize(eng.project_root())
                    .unwrap_or_else(|_| eng.project_root().to_path_buf());
                eng_canon != canon
            });
        }
    }

    fn evict_all_cached_peer_engines(&self) {
        if !yunta_engine::workflows::is_unsafe_implicit_init_root(
            self.engine.project_root(),
            self.engine.person_root(),
            &self.engine.host_paths().home,
        ) {
            self.default_engine_stale.store(true, Ordering::Release);
        }
        if let Ok(mut map) = self.local_root_engines.lock() {
            map.clear();
        }
        if let Ok(mut map) = self.project_engines.lock() {
            map.clear();
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn record_audit(
        &self,
        timestamp_ms: i64,
        actor_id: &str,
        role: yunta_protocol::methods::Role,
        surface: Surface,
        method: &str,
        allowed: bool,
        error_code: Option<ErrorCode>,
        rule: Option<String>,
    ) {
        let is_read_only_allowed = allowed
            && yunta_protocol::methods::Method::parse(method).is_some_and(|m| {
                m.min_role() == yunta_protocol::methods::Role::Viewer
                    && !matches!(
                        m,
                        yunta_protocol::methods::Method::OrganizationSave
                            | yunta_protocol::methods::Method::OrganizationRemove
                            | yunta_protocol::methods::Method::TeamSave
                            | yunta_protocol::methods::Method::TeamRemove
                            | yunta_protocol::methods::Method::WorkspaceSave
                            | yunta_protocol::methods::Method::WorkspaceRemove
                    )
            });
        if is_read_only_allowed {
            self.audit
                .record_async_buffered(
                    timestamp_ms,
                    actor_id,
                    role,
                    surface,
                    method,
                    allowed,
                    error_code,
                    rule,
                )
                .await;
        } else {
            self.audit
                .record_async(
                    timestamp_ms,
                    actor_id,
                    role,
                    surface,
                    method,
                    allowed,
                    error_code,
                    rule,
                )
                .await;
        }
    }

    /// Handles one [`RpcRequest`] under explicit [`AuthContext`] privileges (non-Unix transport:
    /// `InitializeParams.project_root` is forbidden).
    pub async fn handle_with_auth(
        &self,
        req: RpcRequest,
        surface: Surface,
        auth: &AuthContext,
    ) -> RpcResponse {
        self.handle_with_local_context(req, surface, auth, None, false)
            .await
    }

    /// Handles one [`RpcRequest`] under explicit [`AuthContext`] privileges and optional
    /// local Unix-socket project context.
    pub async fn handle_with_local_context(
        &self,
        req: RpcRequest,
        surface: Surface,
        auth: &AuthContext,
        local_ctx: Option<&LocalProjectContext>,
        allow_local_project_root: bool,
    ) -> RpcResponse {
        self.shared.requests_total.fetch_add(1, Ordering::Relaxed);
        let id = req.id.clone();
        let now_ms = now_epoch_ms();
        if let Some(m) = yunta_protocol::methods::Method::parse(&req.method) {
            if let Err(err) = auth.authorize(m) {
                self.record_audit(
                    now_ms,
                    &auth.actor_id,
                    auth.role,
                    surface,
                    &req.method,
                    false,
                    Some(err.code),
                    err.rule.clone(),
                )
                .await;
                return RpcResponse::err(id, err);
            }
        }
        if req.method != "initialize" {
            if let Err(err) = self.policy.check_rate_limit(&auth.actor_id, now_ms) {
                self.record_audit(
                    now_ms,
                    &auth.actor_id,
                    auth.role,
                    surface,
                    &req.method,
                    false,
                    Some(err.code),
                    err.rule.clone(),
                )
                .await;
                return RpcResponse::err(id, err);
            }
        }
        if req.method == "ingestion.submit" {
            let audit_row = self.audit.prepare_allowed_store_row(
                now_ms,
                &auth.actor_id,
                auth.role,
                surface,
                &req.method,
            );
            let audited = audit_row.is_some();
            let answer = Box::pin(
                self.dispatch_ingestion_submit(req.params, surface, auth, local_ctx, audit_row),
            )
            .await;
            match self.say(answer, auth.role) {
                Ok(val) => {
                    if !audited {
                        self.record_audit(
                            now_ms,
                            &auth.actor_id,
                            auth.role,
                            surface,
                            &req.method,
                            true,
                            None,
                            None,
                        )
                        .await;
                    }
                    return RpcResponse::ok(id, val);
                }
                Err(err) => {
                    self.record_audit(
                        now_ms,
                        &auth.actor_id,
                        auth.role,
                        surface,
                        &req.method,
                        false,
                        Some(err.code),
                        err.rule.clone(),
                    )
                    .await;
                    return RpcResponse::err(id, err);
                }
            }
        }
        let answer = Box::pin(self.dispatch(
            &req.method,
            req.params,
            surface,
            auth,
            local_ctx,
            allow_local_project_root,
        ))
        .await;
        match self.say(answer, auth.role) {
            Ok(val) => {
                self.record_audit(
                    now_ms,
                    &auth.actor_id,
                    auth.role,
                    surface,
                    &req.method,
                    true,
                    None,
                    None,
                )
                .await;
                RpcResponse::ok(id, val)
            }
            Err(err) => {
                // A refused start is audited under the rule of the issue it speaks for, so an
                // audit tells a policy refusal from a missing input.
                let rule = PreflightReport::of_refusal(&err)
                    .and_then(|report| {
                        report
                            .leading_issue()
                            .map(|issue| issue.kind.rule().to_owned())
                    })
                    .or_else(|| err.rule.clone());
                self.record_audit(
                    now_ms,
                    &auth.actor_id,
                    auth.role,
                    surface,
                    &req.method,
                    false,
                    Some(err.code),
                    rule,
                )
                .await;
                RpcResponse::err(id, err)
            }
        }
    }

    /// What a caller of `role` gets of `answer`: with no price when the organization keeps them, a
    /// refusal too.
    fn say(
        &self,
        answer: Result<Answer, ProtocolError>,
        role: yunta_protocol::methods::Role,
    ) -> Result<Value, ProtocolError> {
        let prices = self.policy.prices();
        answer
            .and_then(|answer| answer.read_by(Reader { prices, role }))
            .map_err(|err| err.for_prices(prices))
    }

    fn method_accepts_run_ref(method: &str) -> bool {
        matches!(
            method,
            "run.get"
                | "run.stop"
                | "run.resume"
                | "run.close"
                | "run.delete"
                | "run.grant"
                | "run.grant_preview"
                | "run.sync"
                | "run.events"
                | "run.receipt"
                | "run.stats"
                | "run.verify"
                | "run.thread"
                | "run.voice"
                | "run.plan"
                | "run.changes"
                | "side_chat.get"
                | "side_chat.ask"
                | "side_chat.stop"
                | "decision.list"
                | "decision.get"
                | "decision.note"
                | "decision.mark_opened"
                | "decision.resolve"
                | "session.steer"
                | "session.interrupt"
                | "workflow.graph"
                | "pack.audit"
                | "daemon.diagnose"
                | "learning.purge_run"
                | "merge_queue.enqueue"
        )
    }

    fn resolve_run_ref_in_params(
        &self,
        method: &str,
        params: &mut Value,
        auth: &AuthContext,
    ) -> Result<(), ProtocolError> {
        let field = match method {
            "run.start" | "run.preflight" => "follows",
            _ if Self::method_accepts_run_ref(method) => "run_id",
            _ => return Ok(()),
        };
        let Some(obj) = params.as_object_mut() else {
            return Ok(());
        };
        let catalog = self.catalog()?;
        let resolve_one = |raw: &str| -> Result<RunId, ProtocolError> {
            let run_ref = RunRef::parse(raw)
                .map_err(|e| ProtocolError::invalid("invalid_run_ref", e.to_string()))?;
            if catalog.restricted(auth) {
                self.engine
                    .resolve_run_ref_filtered(&run_ref, |id| self.run_visible(&catalog, auth, id))
            } else if let Some(scoped) = auth.project.as_deref() {
                self.engine.resolve_run_ref_filtered(&run_ref, |rid| {
                    self.run_belongs_to_project(rid, scoped)
                })
            } else {
                self.engine.resolve_run_ref(&run_ref)
            }
        };
        if let Some(val) = obj.get_mut(field) {
            if let Some(raw) = val.as_str() {
                let resolved = resolve_one(raw)?;
                *val = Value::String(resolved.as_str().to_string());
            }
        }
        if method == "decision.note" {
            if let Some(batch) = obj.get_mut("batch").and_then(Value::as_array_mut) {
                for item in batch {
                    if let Some(val) = item.as_object_mut().and_then(|o| o.get_mut("run_id")) {
                        if let Some(raw) = val.as_str() {
                            let resolved = resolve_one(raw)?;
                            *val = Value::String(resolved.as_str().to_string());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    async fn dispatch(
        &self,
        method: &str,
        mut params: Value,
        surface: Surface,
        auth: &AuthContext,
        local_ctx: Option<&LocalProjectContext>,
        allow_local_project_root: bool,
    ) -> Result<Answer, ProtocolError> {
        match method {
            "organization.list" | "organization.save" | "organization.remove" => {
                return self.organization_method(method, params, auth)
            }
            "team.list" | "team.save" | "team.remove" => {
                return self.team_method(method, params, auth)
            }
            "workspace.list" | "workspace.save" | "workspace.remove" | "workspace.enabled" => {
                return self.workspace_method(method, params, auth)
            }
            "workspace.workflows" => return self.workspace_workflows(parse_params(params)?, auth),
            "work.list" => return self.work_list(parse_params(params)?, auth),
            "work.submit" => return self.work_submit(parse_params(params)?, auth),
            "work.diagnose" => {
                return Box::pin(self.work_diagnose(parse_params(params)?, auth)).await
            }
            "work.respond" => {
                return Box::pin(self.work_respond(parse_params(params)?, auth, surface)).await
            }
            _ => {}
        }
        self.resolve_run_ref_in_params(method, &mut params, auth)?;
        let catalog = self.catalog()?;
        let managed = catalog.scope_request(self, auth, method, &params)?;
        let auth = managed.as_ref().unwrap_or(auth);
        let actor = Actor::person(auth.actor_id.clone(), surface);

        match method {
            "initialize" => {
                let p: InitializeParams = parse_params(params)?;
                if p.protocol_version != PROTOCOL_VERSION {
                    return Err(ProtocolError::new(
                        ErrorCode::Incompatible,
                        Some("protocol_version"),
                        format!(
                            "client protocol {} does not match server protocol {PROTOCOL_VERSION}",
                            p.protocol_version
                        ),
                    ));
                }
                let validated_local_root = if let Some(ref raw_root) = p.project_root {
                    if auth.remote || !allow_local_project_root {
                        return Err(ProtocolError::new(
                            ErrorCode::Forbidden,
                            Some("remote_project_root_forbidden"),
                            "initialize `project_root` is accepted strictly on local Unix socket connections",
                        ));
                    }
                    Some(self.validate_local_project_root(raw_root)?)
                } else {
                    None
                };
                let active_policy = self.policy.active_policy();
                let is_team_or_remote =
                    self.is_remote_mode() || self.engine.store_arc().is_postgres();
                let mut capabilities = vec![
                    Capability::Web,
                    Capability::Schedules,
                    Capability::Webhooks,
                    Capability::Knowledge,
                    Capability::Environments,
                ];
                if is_team_or_remote {
                    capabilities.push(Capability::Remote);
                    capabilities.push(Capability::Cluster);
                    capabilities.push(Capability::MergeQueue);
                    capabilities.push(Capability::Initiatives);
                } else {
                    let default_mq = yunta_domain::merge_queue::MergeQueueConfig::default();
                    let local_mq_configured = self
                        .engine
                        .effective_merge_queue_config()
                        .is_ok_and(|cfg| cfg != default_mq)
                        || validated_local_root.as_ref().is_some_and(|ctx| match ctx {
                            LocalProjectContext::Bound(root) => {
                                yunta_engine::engine::load_effective_config(
                                    root,
                                    self.engine.person_root(),
                                    &self.engine.host_paths().home,
                                )
                                .run
                                .merge_queue
                                    != default_mq
                            }
                            LocalProjectContext::Unregistered(_) => false,
                        })
                        || self
                            .engine
                            .store_arc()
                            .list_merge_queue_items(None)
                            .is_ok_and(|items| !items.is_empty());
                    if local_mq_configured {
                        capabilities.push(Capability::MergeQueue);
                    }
                    let has_initiatives = self
                        .engine
                        .store_arc()
                        .list_initiatives()
                        .is_ok_and(|items| !items.is_empty());
                    if has_initiatives {
                        capabilities.push(Capability::Initiatives);
                    }
                }
                if active_policy.as_ref().is_none_or(|p| p.metrics_allowed) {
                    capabilities.push(Capability::Metrics);
                }
                if active_policy.as_ref().is_none_or(|p| p.learning_allowed) {
                    capabilities.push(Capability::Learning);
                }
                if active_policy.is_some() {
                    capabilities.push(Capability::Policy);
                }
                if self.gateway.is_enabled() {
                    capabilities.push(Capability::Gateway);
                }
                let (build_id, exe_path, exe_fingerprint) = if auth.remote {
                    (None, None, None)
                } else {
                    (self.build_id(), self.exe_path(), self.exe_fingerprint())
                };
                to_val(InitializeResult {
                    supports_criterion_scopes: true,
                    protocol_version: PROTOCOL_VERSION,
                    server_version: env!("CARGO_PKG_VERSION").to_string(),
                    capabilities,
                    actor_id: auth.actor_id.clone(),
                    role: auth.role,
                    build_id,
                    exe_path,
                    exe_fingerprint,
                    maintenance_reason: None,
                })
            }
            "subscribe" => {
                let p: SubscribeParams = parse_params(params)?;
                let topic = Topic::parse(&p.topic)?;
                auth.authorize(topic.read_by())?;
                self.authorize_topic_run(auth, &topic)?;
                to_val(SubscribeResult {
                    subscription_id: format!("sub-{}", p.topic),
                    topic: p.topic,
                })
            }
            "unsubscribe" => {
                let p: SubscribeParams = parse_params(params)?;
                to_val(SubscribeResult {
                    subscription_id: format!("unsub-{}", p.topic),
                    topic: p.topic,
                })
            }
            "project.init" => {
                let p: ProjectInitParams = parse_params(params)?;
                let (project_id, target_engine) = self.resolve_project_override_engine(
                    auth,
                    local_ctx,
                    p.project.as_deref(),
                    !p.dry_run,
                    "initialize project",
                )?;
                let mut view = target_engine.init_project(p.force, p.dry_run)?;
                if !p.dry_run {
                    self.evict_cached_engines_for_root(target_engine.project_root());
                }
                if auth.remote {
                    let raw_root = target_engine.project_root().display().to_string();
                    let logical_root = if project_id.is_empty() || project_id == "default" {
                        ".".to_string()
                    } else {
                        project_id
                    };
                    if let Some(detail) = view.detail.as_mut() {
                        *detail = detail.replace(&raw_root, &logical_root);
                    }
                    view.project_root = logical_root;
                }
                to_val(view)
            }
            "project.list" => {
                let rows = self.engine.store_arc().list_projects().map_err(store_err)?;
                let items: Vec<String> = rows
                    .into_iter()
                    .filter(|(k, _)| auth.project.as_deref().is_none_or(|scoped| k == scoped))
                    .filter(|(k, _)| {
                        !catalog.restricted(auth)
                            || catalog.accessible(auth, k, yunta_domain::workspaces::Access::Read)
                    })
                    .map(|(k, v)| {
                        if catalog.restricted(auth) {
                            format!("{k}=")
                        } else {
                            format!("{k}={v}")
                        }
                    })
                    .collect();
                to_val(Page {
                    items,
                    next_cursor: None,
                })
            }
            "project.add" => {
                let p: ProjectParams = parse_params(params)?;
                let name = p.name.unwrap_or_else(|| "default".to_string());
                let path = p.path.unwrap_or_else(|| match local_ctx {
                    Some(
                        LocalProjectContext::Bound(root) | LocalProjectContext::Unregistered(root),
                    ) if !auth.remote => root.display().to_string(),
                    _ => self.engine.project_root().display().to_string(),
                });
                let path_ref = Path::new(&path);
                if yunta_engine::workflows::is_unsafe_implicit_init_root(
                    path_ref,
                    self.engine.person_root(),
                    &self.engine.host_paths().home,
                ) {
                    return Err(ProtocolError::refused(
                        "unsafe_project_root",
                        format!(
                            "refusing to register `{path}` as a project because it is `/` or collides with your personal configuration directory"
                        ),
                    ));
                }
                let prev_path = {
                    let _reg_guard = self.project_register_lock.lock().map_err(|_| {
                        ProtocolError::new(
                            ErrorCode::Internal,
                            Some("lock_poisoned"),
                            "project registration lock poisoned",
                        )
                    })?;
                    let prev = self
                        .engine
                        .store_arc()
                        .get_project(&name)
                        .map_err(store_err)?;
                    if prev.as_deref() != Some(path.as_str()) {
                        self.require_unbound_project(&name)?;
                    }
                    self.engine
                        .store_arc()
                        .upsert_project(&name, &path)
                        .map_err(store_err)?;
                    if name != "default" {
                        self.has_non_default_projects.store(true, Ordering::Release);
                    }
                    prev
                };
                if let Ok(mut stores) = self.other_project_stores.lock() {
                    stores.remove(&name);
                }
                if let Ok(mut engines) = self.project_engines.lock() {
                    engines.remove(&name);
                }
                if let Some(old_root) = prev_path {
                    self.evict_local_root_cache(Path::new(&old_root));
                }
                self.evict_local_root_cache(Path::new(&path));
                to_val(AckResult {
                    ok: true,
                    detail: Some(format!("{name}={path}")),
                })
            }
            "project.remove" => {
                let p: ProjectParams = parse_params(params)?;
                let name = p.name.ok_or_else(|| {
                    ProtocolError::invalid("missing_name", "pass `name` to remove a project")
                })?;
                let (prev_path, removed) = {
                    let _reg_guard = self.project_register_lock.lock().map_err(|_| {
                        ProtocolError::new(
                            ErrorCode::Internal,
                            Some("lock_poisoned"),
                            "project registration lock poisoned",
                        )
                    })?;
                    let prev = self
                        .engine
                        .store_arc()
                        .get_project(&name)
                        .map_err(store_err)?;
                    self.require_unbound_project(&name)?;
                    let rem = self
                        .engine
                        .store_arc()
                        .remove_project(&name)
                        .map_err(store_err)?;
                    (prev, rem)
                };
                if let Ok(mut stores) = self.other_project_stores.lock() {
                    stores.remove(&name);
                }
                if let Ok(mut engines) = self.project_engines.lock() {
                    engines.remove(&name);
                }
                if let Some(old_root) = prev_path {
                    self.evict_local_root_cache(Path::new(&old_root));
                }
                if !removed {
                    return Err(ProtocolError::not_found("project", &name));
                }
                to_val(AckResult {
                    ok: true,
                    detail: Some(name),
                })
            }
            "project.get" => {
                let p: ProjectParams = parse_params(params)?;
                let (name, target_engine) = self.resolve_project_override_engine(
                    auth,
                    local_ctx,
                    p.name.as_deref(),
                    false,
                    "read project",
                )?;
                let registered = self
                    .engine
                    .store_arc()
                    .get_project(&name)
                    .map_err(store_err)?;
                // A remote reader learns the path of a project somebody registered, never of the
                // directory the daemon happens to run in.
                let path = registered
                    .or_else(|| {
                        (!auth.remote).then(|| target_engine.project_root().display().to_string())
                    })
                    .filter(|_| !catalog.restricted(auth));
                // Git walks the whole checkout for uncommitted files, so it stays off the
                // threads that answer other requests.
                let project =
                    tokio::task::spawn_blocking(move || target_engine.project_view(name, path))
                        .await
                        .map_err(|e| {
                            ProtocolError::new(
                                ErrorCode::Internal,
                                Some("project_read"),
                                format!("reading the project failed: {e}"),
                            )
                        })?;
                to_val(project)
            }
            "workflow.list" => {
                let p: WorkflowListParams = parse_params(params)?;
                let (_, target_engine) = self.resolve_project_override_engine(
                    auth,
                    local_ctx,
                    p.project.as_deref(),
                    false,
                    "list workflows in project",
                )?;
                let items = target_engine.workflows().list_scoped(!auth.remote)?;
                to_val(Page {
                    items,
                    next_cursor: None,
                })
            }
            "workflow.usage" => {
                let p: yunta_protocol::methods::WorkflowUsageParams = parse_params(params)?;
                let (project, target_engine) = self.resolve_project_override_engine(
                    auth,
                    local_ctx,
                    p.project.as_deref(),
                    false,
                    "read what the runs of a workflow used in project",
                )?;
                let counts = self.runs_of_project(&catalog, auth, project, &target_engine)?;
                to_val(target_engine.workflow_usage(&p.workflow, counts)?)
            }
            "workflow.get" => {
                let p: WorkflowGetParams = parse_params(params)?;
                if auth.remote && matches!(p.place, Some(WorkflowPlace::Person)) {
                    return Err(ProtocolError::refused(
                        "remote_person_workflow_forbidden",
                        "remote servers have no personal workflow layer",
                    ));
                }
                if let Some(WorkflowPlace::OtherProject { ref project }) = p.place {
                    require_project_access(auth, project, "read workflows in project")?;
                    if auth.remote {
                        if let Ok(other_eng) = self.engine_for_project(project) {
                            if let Some(mut draft_view) = self
                                .try_load_remote_workflow_draft_view(&other_eng, project, &p.name)
                                .await?
                            {
                                draft_view.place = WorkflowPlace::OtherProject {
                                    project: project.clone(),
                                };
                                return to_val(draft_view);
                            }
                        }
                    }
                    let other_store = self.workflow_store_for_project(project)?;
                    let (mut view, _) = other_store.get(&p.name, Some(WorkflowPlace::Project))?;
                    view.place = WorkflowPlace::OtherProject {
                        project: project.clone(),
                    };
                    return to_val(view);
                }
                let (resolved_proj, target_engine) = if p.place == Some(WorkflowPlace::Person) {
                    self.resolve_request_project_or_default_engine(auth, local_ctx)?
                } else {
                    self.resolve_request_project_engine(auth, local_ctx, false)?
                };
                if auth.remote && matches!(p.place, None | Some(WorkflowPlace::Project)) {
                    if let Some(draft_view) = self
                        .try_load_remote_workflow_draft_view(
                            &target_engine,
                            &resolved_proj,
                            &p.name,
                        )
                        .await?
                    {
                        return to_val(draft_view);
                    }
                }
                let (view, _) =
                    target_engine
                        .workflows()
                        .get_scoped(&p.name, p.place, !auth.remote)?;
                to_val(view)
            }
            "workflow.check" => {
                let p: WorkflowCheckParams = parse_params(params)?;
                let (_, target_engine) =
                    if p.project.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                        self.resolve_project_override_engine(
                            auth,
                            local_ctx,
                            p.project.as_deref(),
                            false,
                            "check workflow in project",
                        )?
                    } else if p.source.is_some() {
                        self.resolve_request_project_or_default_engine(auth, local_ctx)?
                    } else {
                        self.resolve_request_project_engine(auth, local_ctx, false)?
                    };
                let cfg = target_engine.load_config();
                let (source, wf_name, wf_path) = if let Some(src) = p.source {
                    (src, None, None)
                } else if let Some(name) = p.name {
                    let (view, _, path) = target_engine.workflows().get_with_path_scoped(
                        &name,
                        None,
                        !auth.remote,
                    )?;
                    (view.source, Some(name), Some(path))
                } else {
                    return Err(ProtocolError::invalid(
                        "missing_workflow",
                        "pass either `name` or `source` to `workflow.check`",
                    ));
                };
                let profile = match p.profile.as_deref().map(str::trim) {
                    None | Some("" | "standard") => CheckProfile::Standard,
                    Some("untrusted-safe") => CheckProfile::UntrustedSafe,
                    Some(other) => {
                        return Err(ProtocolError::invalid(
                            "invalid_profile",
                            format!(
                                "unknown workflow check profile `{other}`; expected `standard` or `untrusted-safe`"
                            ),
                        ));
                    }
                };
                let report = target_engine
                    .workflows()
                    .check_source_with_name_and_context_scoped(
                        &source,
                        &cfg,
                        wf_name.as_deref(),
                        wf_path.as_deref(),
                        profile,
                        !auth.remote,
                    );
                to_val(report)
            }
            "workflow.graph" => {
                let p: WorkflowGraphParams = parse_params(params)?;
                let (eng, run_opt, repo_available) = match &p.run_id {
                    Some(run_id) => {
                        let (eng, avail) = self.engine_for_run_with_availability_authorized(
                            auth,
                            run_id,
                            "read workflow graph for run",
                        )?;
                        let run = eng.get_run(run_id)?;
                        (eng, Some(run), avail)
                    }
                    None => {
                        let (_, eng) = self.resolve_project_override_engine(
                            auth,
                            local_ctx,
                            p.project.as_deref(),
                            false,
                            "read workflow graph for project",
                        )?;
                        (eng, None, true)
                    }
                };
                if let (Some(name), Some(run)) = (p.workflow.as_deref(), run_opt.as_ref()) {
                    if !name.trim().is_empty() && name != run.workflow {
                        return Err(ProtocolError::invalid(
                            "workflow_run_mismatch",
                            format!(
                                "run `{}` belongs to workflow `{}`, not `{name}`",
                                run.id.as_str(),
                                run.workflow
                            ),
                        ));
                    }
                }
                let workflow_name = match (p.workflow.as_deref(), run_opt.as_ref()) {
                    (Some(name), _) if !name.trim().is_empty() => name.to_string(),
                    (_, Some(run)) => run.workflow.clone(),
                    _ => {
                        return Err(ProtocolError::invalid(
                            "missing_workflow",
                            "workflow.graph requires `workflow` or `run_id`",
                        ));
                    }
                };
                let wf = if let Some(run) = run_opt.as_ref() {
                    if let Some(recorded) = eng.workflow_for_run(&run.id) {
                        recorded
                    } else if repo_available {
                        eng.workflows()
                            .get_scoped(&workflow_name, None, !auth.remote)?
                            .1
                    } else {
                        return Err(ProtocolError::not_found(
                            "workflow",
                            &format!(
                                "recorded workflow blob for run `{}` is unavailable and owning repository is unregistered",
                                run.id.as_str()
                            ),
                        ));
                    }
                } else {
                    eng.workflows()
                        .get_scoped(&workflow_name, None, !auth.remote)?
                        .1
                };
                let mut graph =
                    yunta_engine::workflows::WorkflowStore::build_graph(&workflow_name, &wf);
                if let Some(run) = run_opt {
                    for n in &mut graph.nodes {
                        let open_gate = run
                            .decisions
                            .iter()
                            .any(|d| d.open && d.node.as_str() == n.id);
                        if open_gate {
                            n.status = Some("waiting".to_string());
                        } else if let Some(rn) =
                            run.route.nodes.iter().find(|r| r.path.as_str() == n.id)
                        {
                            let normalized = match rn.status.as_str() {
                                "finished" => "done",
                                "parked" => "stopped",
                                "pending" if n.standby || !rn.in_walk => "standby",
                                other => other,
                            };
                            n.status = Some(normalized.to_string());
                        } else if n.standby {
                            n.status = Some("standby".to_string());
                        } else {
                            n.status = Some("pending".to_string());
                        }
                    }
                }
                to_val(graph)
            }
            "workflow.save" => {
                let p: WorkflowSaveParams = parse_params(params)?;
                if auth.remote {
                    yunta_engine::workflows::validate_workflow_filename(&p.name)?;
                    if p.place == WorkflowPlace::Person {
                        return Err(ProtocolError::new(
                            ErrorCode::Refused,
                            Some("remote_person_workflow_forbidden"),
                            "remote servers have no personal workflow layer; save to `project` to open a draft pull request",
                        ));
                    }
                    let (pr_project_id, target_engine) = match &p.place {
                        WorkflowPlace::Project => {
                            let proj = auth.project.as_deref().unwrap_or("default");
                            let eng = self.engine_for_project(proj)?;
                            (proj.to_string(), eng)
                        }
                        WorkflowPlace::OtherProject { project } => {
                            require_project_access(auth, project, "save workflows in project")?;
                            let exists = self
                                .engine
                                .store_arc()
                                .get_project(project)
                                .map_err(store_err)?
                                .is_some();
                            if !exists {
                                return Err(ProtocolError::not_found("project", project));
                            }
                            let eng = self.engine_for_project(project)?;
                            (project.clone(), eng)
                        }
                        WorkflowPlace::Person => unreachable!(),
                    };
                    let cfg = target_engine.load_config();
                    let report = target_engine.workflows().check_source_with_context_scoped(
                        &p.source,
                        &cfg,
                        None,
                        CheckProfile::Standard,
                        false,
                    );
                    if !report.ok {
                        let summary = report
                            .diagnostics
                            .iter()
                            .map(|d| d.message.as_str())
                            .collect::<Vec<_>>()
                            .join("; ");
                        return Err(ProtocolError::invalid(
                            "workflow_invalid",
                            format!(
                                "workflow failed validation before opening draft PR: {summary}"
                            ),
                        ));
                    }
                    let rev = self
                        .open_or_update_workflow_draft_pr(
                            &target_engine,
                            &pr_project_id,
                            &p.name,
                            &p.source,
                            &p.expected,
                        )
                        .await?;
                    return to_val(WorkflowSaveResult {
                        name: p.name,
                        place: p.place,
                        revision: rev,
                    });
                }
                if let WorkflowPlace::OtherProject { ref project } = p.place {
                    require_project_access(auth, project, "save workflows in project")?;
                    let other_store = self.workflow_store_for_project(project)?;
                    let rev = other_store.save(
                        &p.name,
                        &WorkflowPlace::Project,
                        &p.source,
                        &p.expected,
                    )?;
                    return to_val(WorkflowSaveResult {
                        name: p.name,
                        place: p.place,
                        revision: rev,
                    });
                }
                let (_, target_engine) = if p.place == WorkflowPlace::Person {
                    self.resolve_request_project_or_default_engine(auth, local_ctx)?
                } else {
                    self.resolve_request_project_engine(auth, local_ctx, false)?
                };
                let rev =
                    target_engine
                        .workflows()
                        .save(&p.name, &p.place, &p.source, &p.expected)?;
                to_val(WorkflowSaveResult {
                    name: p.name,
                    place: p.place,
                    revision: rev,
                })
            }
            "document.shape" => {
                let p: DocumentShapeParams = parse_params(params)?;
                let schemas = yunta_domain::event::public_schemas();
                if let Some(kind) = p.kind {
                    let found = schemas
                        .into_iter()
                        .find(|(k, _)| *k == kind)
                        .map(|(_, v)| v)
                        .ok_or_else(|| ProtocolError::not_found("document", &kind))?;
                    to_val(Shape(found))
                } else {
                    let map = schemas.into_iter().map(|(k, v)| (k.to_string(), v));
                    to_val(Shape(map.collect()))
                }
            }
            "run.preflight" => {
                let mut p: RunPreflightParams = parse_params(params)?;
                let (project_id, target_engine) = self.resolve_project_override_engine(
                    auth,
                    local_ctx,
                    p.run.project.as_deref(),
                    false,
                    "preflight run in project",
                )?;
                catalog.check_launch(auth, &project_id, &mut p.run)?;
                p.run.project = Some(project_id.clone());
                self.check_followed_run(p.follows.as_ref(), &project_id)?;
                let followed = match &p.follows {
                    Some(earlier) => Some(
                        target_engine
                            .followed_run(earlier, &p.run, &project_id)
                            .await?,
                    ),
                    None => None,
                };
                let report = self
                    .preflight_report(
                        &project_id,
                        &target_engine,
                        &p.run,
                        followed.as_ref(),
                        p.mode,
                        auth,
                    )
                    .await?;
                if !auth.remote {
                    // Whoever checks a run does not wait for what is left of its plans: the next
                    // check has it.
                    let (engine, execution) = (target_engine, report.execution.clone());
                    tokio::spawn(async move { engine.ask_for_quotas_of(&execution).await });
                }
                to_val(report)
            }
            "run.start" => {
                let mut p: RunStartParams = parse_params(params)?;
                let (project_id, target_engine) = self.resolve_project_override_engine(
                    auth,
                    local_ctx,
                    p.run.project.as_deref(),
                    true,
                    "start run in project",
                )?;
                catalog.check_launch(auth, &project_id, &mut p.run)?;
                p.run.project = Some(project_id.clone());
                self.check_followed_run(p.follows.as_ref(), &project_id)?;
                let reserved = self.reserve_workspace_run(&catalog, &actor.id, &mut p)?;
                let mut warnings = Vec::new();
                let launch_report = async |followed: Option<FollowedRun>| {
                    target_engine
                        .ask_for_models_of(
                            &p.run,
                            &target_engine.load_config(),
                            !auth.remote,
                            auth.remote,
                        )
                        .await;
                    let report = self
                        .preflight_report(
                            &project_id,
                            &target_engine,
                            &p.run,
                            followed.as_ref(),
                            PreflightMode::Launch,
                            auth,
                        )
                        .await?;
                    if let Some(refusal) = report.refusal() {
                        return Err(refusal);
                    }
                    warnings = report.warnings;
                    Ok(())
                };
                let admission = target_engine
                    .admit_run_for_project_scoped(
                        &p,
                        Some(&project_id),
                        actor.clone(),
                        !auth.remote,
                        reserved,
                        launch_report,
                    )
                    .await?;
                let answer = match admission {
                    Admission::AlreadyStarted(run) => {
                        self.tell_after_a_drive(&run, auth.remote);
                        RunStartResult {
                            run: *run,
                            warnings: Vec::new(),
                        }
                    }
                    Admission::Created(run_id) => {
                        let early = p.return_after_commit;
                        let run = self
                            .drive_on(&target_engine, &run_id, actor, auth.remote, early)
                            .await?;
                        RunStartResult { run, warnings }
                    }
                };
                to_val(answer)
            }
            "run.get" => {
                let p: RunIdParams = parse_params(params)?;
                let eng =
                    self.engine_for_run_store_backed_authorized(auth, &p.run_id, "read run")?;
                let mut run = eng.get_run(&p.run_id)?;
                eng.follow_pull_request(&run);
                self.show_decision_permissions(&catalog, auth, &mut run);
                to_val(run)
            }
            "run.list" => {
                let mut p: RunListParams = parse_params(params)?;
                let explicit_proj = normalize_optional_project_id(&mut p.project);
                if let Some(ref exp) = explicit_proj {
                    require_project_access(auth, exp, "list runs in project")?;
                }
                let mut runs = self.engine.list_runs()?;
                runs.retain(|r| self.run_visible(&catalog, auth, &r.id));
                let project_filter = explicit_proj.as_deref().or(auth.project.as_deref());
                if let Some(scoped) = project_filter {
                    runs.retain(|r| self.run_belongs_to_project(&r.id, scoped));
                }
                if !p.all {
                    runs.retain(|r| !r.status.is_final());
                }
                if let Some(cursor) = p.cursor.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    if let Some(pos) = runs.iter().position(|r| r.id.as_str() == cursor) {
                        runs = runs.into_iter().skip(pos.saturating_add(1)).collect();
                    } else {
                        runs.clear();
                    }
                }
                let next_cursor = if let Some(lim) = p.limit {
                    if runs.len() > lim {
                        runs.truncate(lim);
                        runs.last().map(|r| r.id.as_str().to_string())
                    } else {
                        None
                    }
                } else {
                    None
                };
                for run in &mut runs {
                    self.show_decision_permissions(&catalog, auth, run);
                }
                to_val(Page {
                    items: runs,
                    next_cursor,
                })
            }
            "run.stop" => {
                let p: RunActionParams = parse_params(params)?;
                let (effective_actor, _, replay) =
                    self.prepare_delegated_bridge_actor(auth, actor, p.delegated_actor.as_ref())?;
                let eng =
                    self.engine_for_run_store_backed_authorized(auth, &p.run_id, "stop run")?;
                self.check_delegated_replay_not_seen(replay.as_ref())?;
                if replay.is_some() {
                    eng.validate_stop_or_close_run(&p.run_id, "stopped")?;
                    self.commit_delegated_approval_replay(replay.as_ref())?;
                }
                let run = eng.stop_run(&p.run_id, effective_actor).await?;
                self.outbox.notify_deliveries();
                self.publish_decisions_change(&run);
                to_val(run)
            }
            "run.resume" => {
                let ResumeSubmission {
                    resume: p,
                    return_after_commit,
                } = parse_params(params)?;
                let (effective_actor, approver_id, replay) =
                    self.prepare_delegated_bridge_actor(auth, actor, p.delegated_actor.as_ref())?;
                let eng = self.engine_for_run_authorized(auth, &p.run_id, "resume run")?;
                if p.grant.is_some() {
                    auth.authorize(yunta_protocol::methods::Method::RunGrant)?;
                    let starter = self.resolve_run_starter(&p.run_id)?;
                    self.policy
                        .check_decision_approver(starter.as_deref(), &approver_id)?;
                }
                let project_id = self
                    .resolve_run_spend_project(&p.run_id)
                    .or_else(|| auth.project.clone())
                    .unwrap_or_else(|| "default".to_string());
                eng.ask_for_models_of_a_resume(&p, auth.remote).await?;
                let (cfg, launches) = eng.launches_of_a_resume(&p)?;
                self.policy.check_run_start_for_project_with_launches(
                    &project_id,
                    &cfg,
                    Some(&launches),
                    auth.remote,
                    now_epoch_ms(),
                )?;
                self.check_delegated_replay_not_seen(replay.as_ref())?;
                let relay_key = replay.map(|r| r.replay_key);
                let mut resumed = eng.commit_resume(&p, effective_actor.clone(), relay_key)?;
                resumed.run = self
                    .drive_on(
                        &eng,
                        &p.run_id,
                        effective_actor,
                        auth.remote,
                        return_after_commit,
                    )
                    .await?;
                to_val(resumed)
            }
            "run.close" => {
                let p: RunActionParams = parse_params(params)?;
                let (effective_actor, _, replay) =
                    self.prepare_delegated_bridge_actor(auth, actor, p.delegated_actor.as_ref())?;
                let (eng, repo_available) =
                    self.engine_for_run_with_availability_authorized(auth, &p.run_id, "close run")?;
                self.check_delegated_replay_not_seen(replay.as_ref())?;
                if replay.is_some() {
                    eng.validate_stop_or_close_run(&p.run_id, "closed")?;
                    self.commit_delegated_approval_replay(replay.as_ref())?;
                }
                let run = eng
                    .close_run_with_repo_available(&p.run_id, effective_actor, repo_available)
                    .await?;
                self.voice.clear(&p.run_id);
                self.gateway.evict_run(p.run_id.as_str());
                self.outbox.notify_deliveries();
                self.publish_decisions_change(&run);
                to_val(run)
            }
            "run.delete" => {
                let p: RunDeleteParams = parse_params(params)?;
                self.policy.check_run_deletion_allowed()?;
                let (eng, repo_available) = self.engine_for_run_with_availability_authorized(
                    auth,
                    &p.run_id,
                    "delete run",
                )?;
                // Resolve owning project BEFORE deleting the run row so project-scoped
                // subscribers still receive `RunDeleted` without losing tenant filtering.
                let deleted_project = self.resolve_run_spend_project(&p.run_id);
                let res = eng
                    .delete_run_with_repo_available(&p, repo_available, |rid| {
                        self.publish_run_deleted(rid, deleted_project)
                    })
                    .await?;
                to_val(res)
            }
            "run.prune" => {
                let p: RunPruneParams = parse_params(params)?;
                self.policy.check_run_deletion_allowed()?;
                let atomic_outbox = !p.dry_run && self.outbox.is_persistent();
                // Capture the owner while filtering the exact candidates held under
                // the prune lock. Missing ownership never implies default access.
                let res = yunta_blocking::run(|| {
                    self.engine.prune_runs_with_resolver(
                        &p,
                        auth.project.as_deref(),
                        |rid| {
                            Ok(self.resolve_run_spend_project(rid).map(|project| {
                                let owner = self.prune_owner_for_project(&project);
                                (project, owner)
                            }))
                        },
                        atomic_outbox.then_some("RunsPruned"),
                        |rid, project| self.publish_run_deleted(rid, Some(project)),
                    )
                })?;
                if !p.dry_run {
                    if atomic_outbox {
                        self.outbox.notify_deliveries();
                    } else {
                        let primary_run = res
                            .deleted_runs
                            .first()
                            .cloned()
                            .unwrap_or_else(RunId::example);
                        self.outbox.record_checked(
                            "RunsPruned",
                            primary_run,
                            json!({
                                "event": "RunsPruned",
                                "include_finished": p.include_finished,
                                "deleted_runs": res.deleted_runs,
                                "removed_trees": res.removed_trees,
                                "removed_branches": res.removed_branches,
                                "removed_blobs": res.removed_blobs,
                                "reclaimed_bytes": res.reclaimed_bytes,
                            }),
                        )?;
                    }
                }
                to_val(res)
            }
            "run.grant" => {
                let p: RunGrantParams = parse_params(params)?;
                let (effective_actor, approver_id, replay) =
                    self.prepare_delegated_bridge_actor(auth, actor, p.delegated_actor.as_ref())?;
                let eng = self.engine_for_run_authorized(auth, &p.run_id, "grant run")?;
                let starter = self.resolve_run_starter(&p.run_id)?;
                self.policy
                    .check_decision_approver(starter.as_deref(), &approver_id)?;
                self.check_delegated_replay_not_seen(replay.as_ref())?;
                if replay.is_some() {
                    eng.validate_grant_run(&p)?;
                    self.commit_delegated_approval_replay(replay.as_ref())?;
                }
                let granted = eng.grant_run(&p, effective_actor, self.policy.prices())?;
                self.publish_run_change(&granted.run);
                to_val(granted)
            }
            // The amounts of a grant are for whoever could sign it.
            "run.grant_preview" => {
                let p: RunGrantPreviewParams = parse_params(params)?;
                let (_, approver_id, _) = self.prepare_delegated_bridge_actor(auth, actor, None)?;
                let eng = self.engine_for_run_authorized(auth, &p.run_id, "grant run")?;
                let starter = self.resolve_run_starter(&p.run_id)?;
                self.policy
                    .check_decision_approver(starter.as_deref(), &approver_id)?;
                to_val(eng.preview_grant(&p, self.policy.prices())?)
            }
            "run.sync" => {
                let p: RunSyncParams = parse_params(params)?;
                let eng = self.engine_for_run_authorized(auth, &p.run_id, "sync run")?;
                let run = if eng.hear_from_the_forge(&p.run_id).await? {
                    self.publish_decisions_change(&eng.get_run(&p.run_id)?);
                    let early = p.return_after_commit;
                    self.drive_on(&eng, &p.run_id, actor, auth.remote, early)
                        .await?
                } else {
                    let run = eng.get_run(&p.run_id)?;
                    self.tell_after_a_drive(&run, auth.remote);
                    run
                };
                to_val(run)
            }
            "run.events" => {
                let p: RunEventsParams = parse_params(params)?;
                let eng = self.engine_for_run_store_backed_authorized(
                    auth,
                    &p.run_id,
                    "read events for run",
                )?;
                let after_seq: u64 = match p.cursor.as_deref() {
                    None => 0,
                    Some(raw) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            0
                        } else {
                            trimmed.parse::<u64>().map_err(|_| {
                                ProtocolError::invalid(
                                    "invalid_cursor",
                                    format!(
                                        "invalid `run.events` cursor `{raw}`; expected event sequence integer"
                                    ),
                                )
                            })?
                        }
                    }
                };
                if p.limit == Some(0) {
                    return Err(ProtocolError::invalid(
                        "invalid_limit",
                        "`limit` must be at least 1 when specified",
                    ));
                }
                let (mut items, has_more) =
                    eng.events_for_run_page(&p.run_id, after_seq, p.limit)?;
                if auth.remote {
                    for ev in &mut items {
                        ev.body.redact_launch_for_remote();
                    }
                }
                let next_cursor = if has_more {
                    items.last().map(|ev| ev.seq.get().to_string())
                } else {
                    None
                };
                to_val(Page { items, next_cursor })
            }
            "run.voice" => {
                let p: RunVoiceParams = parse_params(params)?;
                let eng = self.engine_for_run_store_backed_authorized(
                    auth,
                    &p.run_id,
                    "read what the agents of run said in",
                )?;
                let mut page = eng.run_voice(&p)?;
                let redactor = self.redactor();
                for message in &mut page.items {
                    redact_voice(message, &redactor);
                }
                to_val(page)
            }
            "run.plan" => {
                let p: RunPlanParams = parse_params(params)?;
                let eng = self.engine_for_run_store_backed_authorized(
                    auth,
                    &p.run_id,
                    "read plan of run",
                )?;
                let plan = to_val(eng.run_plan(&p.run_id, &p.document)?)?;
                let redactor = self.redactor();
                Ok(plan.and_then(move |plan| redact_json_value(plan, &redactor)))
            }
            "run.changes" => {
                let p: RunChangesParams = parse_params(params)?;
                let eng = self.engine_for_run_store_backed_authorized(
                    auth,
                    &p.run_id,
                    "read changes of run",
                )?;
                let mut changes = tokio::task::spawn_blocking(move || {
                    eng.run_changes(&p.run_id, p.path.as_deref())
                })
                .await
                .map_err(|e| ProtocolError::internal(e.to_string()))??;
                let redactor = self.redactor();
                for line in changes.files.iter_mut().flat_map(|file| &mut file.lines) {
                    line.text = redactor.redact(&line.text);
                }
                to_val(changes)
            }
            "run.thread" => {
                let p: RunIdParams = parse_params(params)?;
                let eng =
                    self.engine_for_run_store_backed_authorized(auth, &p.run_id, "read run")?;
                let reader = self.run_reader(&catalog, auth, &p.run_id);
                let thread =
                    tokio::task::spawn_blocking(move || eng.run_thread(&p.run_id, &reader))
                        .await
                        .map_err(|e| ProtocolError::internal(e.to_string()))??;
                to_val(thread)
            }
            "side_chat.get" => {
                let p: SideChatGetParams = parse_params(params)?;
                let eng =
                    self.engine_for_run_store_backed_authorized(auth, &p.run_id, "ask about run")?;
                let reader = self.side_chat_reader(&catalog, auth, &p.run_id);
                // Who waits for news reads the chat as it is once the daemon stops.
                let mut stops = self.subscribe_shutdown();
                let after = p.after.as_deref().filter(|_| !self.is_shutting_down());
                let chat = tokio::select! {
                    chat = eng.side_chat(&p.run_id, &reader, after) => chat,
                    _ = stops.recv() => eng.side_chat(&p.run_id, &reader, None).await,
                };
                to_val(chat?)
            }
            "side_chat.ask" => {
                let p: SideChatAskParams = parse_params(params)?;
                let eng =
                    self.engine_for_run_store_backed_authorized(auth, &p.run_id, "ask about run")?;
                let reader = self.side_chat_reader(&catalog, auth, &p.run_id);
                to_val(
                    eng.ask_side_chat(&p.run_id, &reader, &p.question, p.about)
                        .await?,
                )
            }
            "side_chat.stop" => {
                let p: RunIdParams = parse_params(params)?;
                let eng =
                    self.engine_for_run_store_backed_authorized(auth, &p.run_id, "ask about run")?;
                let reader = self.side_chat_reader(&catalog, auth, &p.run_id);
                to_val(eng.stop_side_chat(&p.run_id, &reader).await?)
            }
            "run.receipt" => {
                let p: RunIdParams = parse_params(params)?;
                let eng = self.engine_for_run_store_backed_authorized(
                    auth,
                    &p.run_id,
                    "read receipt for run",
                )?;
                let mut receipt = eng.get_receipt(&p.run_id)?;
                if auth.remote {
                    redact_receipt_launches_for_remote(&mut receipt);
                }
                to_val(receipt)
            }
            "run.stats" => {
                let p: RunStatsParams = parse_params(params)?;
                if let Some(ref rid) = p.run_id {
                    let eng = self.engine_for_run_store_backed_authorized(
                        auth,
                        rid,
                        "read stats for run",
                    )?;
                    to_val(eng.stats(|run| run.run == *rid)?)
                } else {
                    let scoped = auth.project.as_deref();
                    to_val(self.engine.stats(|run| {
                        (p.workflow.as_deref()).is_none_or(|it| run.workflow.as_str() == it)
                            && self.run_visible(&catalog, auth, &run.run)
                            && scoped.is_none_or(|it| self.run_belongs_to_project(&run.run, it))
                    })?)
                }
            }
            "run.verify" => {
                let p: RunIdParams = parse_params(params)?;
                let eng =
                    self.engine_for_run_store_backed_authorized(auth, &p.run_id, "verify run")?;
                let mut report = eng.verify_run(&p.run_id)?;
                if auth.remote {
                    if let Some(ref mut receipt) = report.receipt {
                        redact_receipt_launches_for_remote(receipt);
                    }
                }
                to_val(report)
            }
            "decision.list" => {
                let mut p: DecisionListParams = parse_params(params)?;
                let explicit_proj = normalize_optional_project_id(&mut p.project);
                if let Some(ref exp) = explicit_proj {
                    require_project_access(auth, exp, "list decisions for project")?;
                }
                let runs = if let Some(id) = p.run_id {
                    let eng = self.engine_for_run_store_backed_authorized(
                        auth,
                        &id,
                        "list decisions for run",
                    )?;
                    vec![eng.get_run(&id)?]
                } else {
                    let mut all_runs = self.engine.list_runs()?;
                    all_runs.retain(|r| self.run_visible(&catalog, auth, &r.id));
                    let project_filter = explicit_proj.as_deref().or(auth.project.as_deref());
                    if let Some(scoped) = project_filter {
                        all_runs.retain(|r| self.run_belongs_to_project(&r.id, scoped));
                    }
                    all_runs
                };
                let mut items = Vec::new();
                for mut r in runs {
                    self.show_decision_permissions(&catalog, auth, &mut r);
                    for d in r.decisions {
                        if !p.open_only || d.open {
                            items.push(d);
                        }
                    }
                }
                to_val(Page {
                    items,
                    next_cursor: None,
                })
            }
            "decision.get" => {
                let p: DecisionGetParams = parse_params(params)?;
                let eng = self.engine_for_run_store_backed_authorized(
                    auth,
                    &p.run_id,
                    "read decision for run",
                )?;
                let draft = yunta_engine::notes::AnswerDraft {
                    text: p.text,
                    notes: p.notes,
                };
                let mut decision = eng.get_decision_for_reader(
                    &p.run_id,
                    &p.decision_id,
                    &draft,
                    auth.remote,
                    self.policy.prices(),
                )?;
                self.project_handoff_entry_gate_decision(
                    &catalog,
                    auth,
                    &eng,
                    &p.run_id,
                    &mut decision,
                )?;
                self.mark_own_notes(auth, &mut decision);
                to_val(decision)
            }
            "decision.note" => {
                let req_note: DecisionNoteRequest = parse_params(params)?;
                match req_note {
                    DecisionNoteRequest::Batch { batch } => {
                        let first = batch.first().ok_or_else(|| {
                            ProtocolError::invalid(
                                "empty_note_batch",
                                "at least one note is required in `batch`",
                            )
                        })?;
                        for item in batch.iter().skip(1) {
                            if item.run_id != first.run_id {
                                return Err(ProtocolError::invalid(
                                    "mixed_run_id",
                                    "all notes in an atomic batch must target the same `run_id`",
                                ));
                            }
                            if item.decision_id != first.decision_id {
                                return Err(ProtocolError::invalid(
                                    "mixed_decision_id",
                                    "all notes in an atomic batch must target the same `decision_id`",
                                ));
                            }
                            if item.delegated_actor != first.delegated_actor {
                                return Err(ProtocolError::invalid(
                                    "mixed_delegated_actor",
                                    "all notes in an atomic batch must share the same `delegated_actor`",
                                ));
                            }
                        }
                        let (effective_actor, _, replay) = self.prepare_delegated_bridge_actor(
                            auth,
                            actor,
                            first.delegated_actor.as_ref(),
                        )?;
                        let eng = self.engine_for_run_authorized(
                            auth,
                            &first.run_id,
                            "note decision for run",
                        )?;
                        self.check_delegated_replay_not_seen(replay.as_ref())?;
                        if replay.is_some() {
                            eng.validate_note_decision_batch(&batch)?;
                            self.commit_delegated_approval_replay(replay.as_ref())?;
                        }
                        let dec = eng.note_decision_batch(&batch, effective_actor)?;
                        if let Ok(run) = eng.get_run(&first.run_id) {
                            self.publish_decisions_change(&run);
                        }
                        to_val(self.decision_for_reader(auth, &eng, dec)?)
                    }
                    DecisionNoteRequest::Single(p) => {
                        let (effective_actor, _, replay) = self.prepare_delegated_bridge_actor(
                            auth,
                            actor,
                            p.delegated_actor.as_ref(),
                        )?;
                        let eng = self.engine_for_run_authorized(
                            auth,
                            &p.run_id,
                            "note decision for run",
                        )?;
                        self.check_delegated_replay_not_seen(replay.as_ref())?;
                        if replay.is_some() {
                            eng.validate_note_decision_batch(std::slice::from_ref(&p))?;
                            self.commit_delegated_approval_replay(replay.as_ref())?;
                        }
                        let dec = eng.note_decision(&p, effective_actor)?;
                        if let Ok(run) = eng.get_run(&p.run_id) {
                            self.publish_decisions_change(&run);
                        }
                        to_val(self.decision_for_reader(auth, &eng, dec)?)
                    }
                }
            }
            "decision.mark_opened" => {
                let p: DecisionMarkOpenedParams = parse_params(params)?;
                let place = p.place.trim();
                if place.is_empty() {
                    return Err(ProtocolError::invalid(
                        "empty_place",
                        "`place` must be a non-empty review place identifier",
                    ));
                }
                let eng = self.engine_for_run_store_backed_authorized(
                    auth,
                    &p.run_id,
                    "mark decision place opened",
                )?;
                let _decision = eng.get_decision(&p.run_id, &p.decision_id)?;
                let external = if let Some(ref delegated) = p.delegated_actor {
                    if auth.role != yunta_protocol::methods::Role::BridgeRelay {
                        return Err(ProtocolError::new(
                            ErrorCode::Forbidden,
                            Some("delegated_actor_forbidden"),
                            "only `bridge_relay` callers may supply `delegated_actor` on `decision.mark_opened`",
                        ));
                    }
                    let prov = delegated.provider.trim();
                    let ext = delegated.external_account_id.trim();
                    if prov.is_empty() || ext.is_empty() {
                        return Err(ProtocolError::invalid(
                            "invalid_delegated_actor",
                            "`delegated_actor` requires non-empty `provider` and `external_account_id`",
                        ));
                    }
                    Some((prov, ext))
                } else {
                    if auth.role == yunta_protocol::methods::Role::BridgeRelay {
                        return Err(ProtocolError::invalid(
                            "missing_delegated_actor",
                            "`bridge_relay` callers must specify `delegated_actor` on `decision.mark_opened`",
                        ));
                    }
                    None
                };
                let places: Vec<_> = self
                    .opened_places_for_actor(
                        &self.canonical_actor_key(auth),
                        external,
                        &p.decision_id,
                        Some(place),
                    )?
                    .into_iter()
                    .collect();
                to_val(AckResult {
                    ok: true,
                    detail: Some(places.join(",")),
                })
            }
            "decision.resolve" => {
                let request: yunta_protocol::methods::DecisionSubmission = parse_params(params)?;
                let p = &request.answer;
                let (effective_actor, approver_id, replay) =
                    self.prepare_delegated_bridge_actor(auth, actor, p.delegated_actor.as_ref())?;
                let eng =
                    self.engine_for_run_authorized(auth, &p.run_id, "resolve decision for run")?;
                let starter = self.resolve_run_starter(&p.run_id)?;
                self.policy
                    .check_decision_approver(starter.as_deref(), &approver_id)?;
                self.check_delegated_replay_not_seen(replay.as_ref())?;
                self.authorize_handoff_entry_gate_resolve(&catalog, auth, &eng, p)?;
                // Another model and a runner's new definition are fixed from the lists there are
                // when the answer is written.
                if p.model.is_some() || p.option.as_str() == "rebind" {
                    let provider = p.model.as_ref().and_then(|pick| pick.provider.as_ref());
                    eng.ask_for_models_to_go_on(&p.run_id, provider, auth.remote)
                        .await?;
                }
                let continue_run = eng.commit_decision(
                    &request,
                    effective_actor.clone(),
                    &auth.groups,
                    replay.map(|r| r.replay_key),
                    auth.remote,
                )?;
                let applied =
                    eng.decision_applied(&p.run_id, &p.decision_id, self.policy.prices())?;
                let answered = eng.get_run(&p.run_id)?;
                self.outbox.notify_deliveries();
                self.publish_decisions_change(&answered);
                let run = if continue_run {
                    self.drive_on(
                        &eng,
                        &p.run_id,
                        effective_actor,
                        auth.remote,
                        request.return_after_commit,
                    )
                    .await?
                } else {
                    answered
                };
                to_val(yunta_protocol::methods::DecisionResolveResult {
                    run,
                    rebound: applied.rebound,
                    granted: applied.granted,
                    picked: applied.picked,
                    warnings: applied.warnings,
                })
            }
            "session.steer" => {
                let p: SessionMessageParams = parse_params(params)?;
                let (effective_actor, _, replay) =
                    self.prepare_delegated_bridge_actor(auth, actor, p.delegated_actor.as_ref())?;
                let eng = self.engine_for_run_authorized(auth, &p.run_id, "steer session")?;
                self.check_delegated_replay_not_seen(replay.as_ref())?;
                if replay.is_some() {
                    eng.validate_steer_session(&p)?;
                    self.commit_delegated_approval_replay(replay.as_ref())?;
                }
                let lease = eng.steer_session(&p, false, effective_actor).await?;
                let detail = if lease.is_some() {
                    "Yunta records the message and requests worker delivery. Agent receipt is unconfirmed."
                } else {
                    "Yunta queues the message for this session. Agent receipt is unconfirmed."
                };
                self.broadcast_worker_control(
                    &p.run_id,
                    lease,
                    WorkerControlSignal::Steer {
                        text: p.message.clone().unwrap_or_default(),
                    },
                );
                to_val(AckResult {
                    ok: true,
                    detail: Some(detail.into()),
                })
            }
            "session.interrupt" => {
                let p: SessionMessageParams = parse_params(params)?;
                let (effective_actor, _, replay) =
                    self.prepare_delegated_bridge_actor(auth, actor, p.delegated_actor.as_ref())?;
                let eng = self.engine_for_run_authorized(auth, &p.run_id, "interrupt session")?;
                self.check_delegated_replay_not_seen(replay.as_ref())?;
                if replay.is_some() {
                    eng.validate_steer_session(&p)?;
                    self.commit_delegated_approval_replay(replay.as_ref())?;
                }
                let lease = eng.steer_session(&p, true, effective_actor).await?;
                self.broadcast_worker_control(&p.run_id, lease, WorkerControlSignal::Interrupt);
                to_val(AckResult {
                    ok: true,
                    detail: Some(
                        "Yunta accepts the interrupt request. Check the session for its outcome."
                            .into(),
                    ),
                })
            }
            "pack.list" => {
                let p: PackParams = parse_params(params)?;
                if auth.remote && p.global {
                    return Err(ProtocolError::new(
                        ErrorCode::Forbidden,
                        Some("remote_person_pack_forbidden"),
                        "remote servers do not expose personal host packs",
                    ));
                }
                let (_, target_engine) = if p.global {
                    self.resolve_request_project_or_default_engine(auth, local_ctx)?
                } else {
                    self.resolve_project_override_engine(
                        auth,
                        local_ctx,
                        p.project.as_deref(),
                        false,
                        "list packs in project",
                    )?
                };
                let items = target_engine.packs().list(p.global)?;
                to_val(Page {
                    items,
                    next_cursor: None,
                })
            }
            "pack.add" | "pack.update" => {
                let is_update = method == "pack.update";
                let p: PackParams = parse_params(params)?;
                if auth.remote && p.global {
                    return Err(ProtocolError::new(
                        ErrorCode::Forbidden,
                        Some("remote_person_pack_forbidden"),
                        "remote servers do not expose personal host packs",
                    ));
                }
                let src = p.source.ok_or_else(|| {
                    ProtocolError::invalid("missing_source", "pass `source` path for pack")
                })?;
                let active_policy = self.policy.active_policy();
                let (_, target_engine) = if p.global {
                    self.resolve_request_project_or_default_engine(auth, local_ctx)?
                } else {
                    self.resolve_project_override_engine(
                        auth,
                        local_ctx,
                        p.project.as_deref(),
                        false,
                        "install pack in project",
                    )?
                };
                let existing_names: BTreeSet<String> = target_engine
                    .packs()
                    .list(p.global)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|item| item.name)
                    .collect();
                let src_path = Path::new(&src);
                let bundled_name = src.strip_prefix("yunta/").unwrap_or(src.as_str());
                let src_exists = tokio::fs::try_exists(src_path).await.unwrap_or(false);
                let summary = if !src_exists
                    && yunta_engine::packs::PackManager::bundled_pack_slugs()
                        .contains(&bundled_name)
                {
                    let dir_occupied =
                        target_engine.packs().has_pack_dir(bundled_name, p.global)?;
                    if (is_update || existing_names.contains(bundled_name) || dir_occupied)
                        && !p.yes
                    {
                        return Err(ProtocolError::refused(
                            "pack_confirmation_required",
                            format!(
                                "pack `{bundled_name}` is already installed; pass `--yes` (`yes: true`) to confirm replacing it"
                            ),
                        ));
                    }
                    target_engine.packs().install_bundled_pack(
                        bundled_name,
                        p.global,
                        p.yes,
                        active_policy.as_ref(),
                    )?
                } else {
                    if is_update && !p.yes {
                        return Err(ProtocolError::refused(
                            "pack_confirmation_required",
                            "updating an installed pack requires `--yes` (`yes: true`) confirmation",
                        ));
                    }
                    if !p.yes {
                        let manifest_path = src_path.join("pack.yaml");
                        if let Ok(raw_manifest) = tokio::fs::read_to_string(&manifest_path).await {
                            if let Ok(doc) = yunta_domain::yaml::parse_yaml(&raw_manifest) {
                                if let yunta_domain::yaml::YamlValue::Mapping(map) = &doc.value {
                                    if let Some((_, name_node)) = map.get("name") {
                                        if let yunta_domain::yaml::YamlValue::String(
                                            ref pack_name,
                                        ) = name_node.value
                                        {
                                            let dir_occupied = target_engine
                                                .packs()
                                                .has_pack_dir(pack_name, p.global)?;
                                            if existing_names.contains(pack_name) || dir_occupied {
                                                return Err(ProtocolError::refused(
                                                    "pack_confirmation_required",
                                                    format!(
                                                        "pack `{pack_name}` is already installed; pass `--yes` (`yes: true`) to confirm updating or replacing it"
                                                    ),
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    target_engine.packs().add_from_dir_with_policy_opts(
                        src_path,
                        p.global,
                        p.yes,
                        active_policy.as_ref(),
                    )?
                };
                to_val(AckResult {
                    ok: true,
                    detail: Some(format!("{}@{}", summary.name, summary.version)),
                })
            }
            "pack.remove" => {
                let p: PackParams = parse_params(params)?;
                if auth.remote && p.global {
                    return Err(ProtocolError::new(
                        ErrorCode::Forbidden,
                        Some("remote_person_pack_forbidden"),
                        "remote servers do not expose personal host packs",
                    ));
                }
                let name = p.name.ok_or_else(|| {
                    ProtocolError::invalid("missing_name", "pass `name` of pack to remove")
                })?;
                let (_, target_engine) = if p.global {
                    self.resolve_request_project_or_default_engine(auth, local_ctx)?
                } else {
                    self.resolve_project_override_engine(
                        auth,
                        local_ctx,
                        p.project.as_deref(),
                        false,
                        "remove pack from project",
                    )?
                };
                target_engine.packs().remove(&name, p.global)?;
                to_val(AckResult {
                    ok: true,
                    detail: Some(name),
                })
            }
            "pack.audit" => {
                let p: PackParams = parse_params(params)?;
                if auth.remote && p.global {
                    return Err(ProtocolError::new(
                        ErrorCode::Forbidden,
                        Some("remote_person_pack_forbidden"),
                        "remote servers do not expose personal host packs",
                    ));
                }
                let active_policy = self.policy.active_policy();
                let (target_engine, run_audit_ctx) = if let Some(ref run_id) = p.run_id {
                    let (eng, repo_available) = self.engine_for_run_with_availability_authorized(
                        auth,
                        run_id,
                        "audit packs for run",
                    )?;
                    if !repo_available {
                        return to_val(AckResult {
                            ok: false,
                            detail: Some(format!(
                                "unresolved pack provenance for run `{}`: owning project repository is no longer registered or accessible",
                                run_id.as_str()
                            )),
                        });
                    }
                    let run = eng.get_run(run_id)?;
                    let events = eng.events_for_run(run_id)?;
                    let created_meta = events.iter().find_map(|ev| match &ev.body {
                        EventBody::RunCreated {
                            workflow_digest,
                            workflow_pack,
                            workflow_pack_digest,
                            ..
                        } => Some((
                            workflow_digest.clone(),
                            workflow_pack.clone(),
                            workflow_pack_digest.clone(),
                        )),
                        _ => None,
                    });
                    (eng, Some((run.workflow, created_meta)))
                } else if p.global {
                    let (_, eng) =
                        self.resolve_request_project_or_default_engine(auth, local_ctx)?;
                    (eng, None)
                } else {
                    let (_, eng) = self.resolve_project_override_engine(
                        auth,
                        local_ctx,
                        p.project.as_deref(),
                        false,
                        "audit packs in project",
                    )?;
                    (eng, None)
                };
                let findings = if let Some((wf_name, created_meta)) = run_audit_ctx {
                    let (wf_digest, recorded_pack, recorded_pack_digest) = match created_meta {
                        Some((d, pk, pkd)) => (Some(d), pk, pkd),
                        None => (None, None, None),
                    };
                    if let Some(origin) = recorded_pack {
                        let (scope, pack_name) = origin
                            .split_once(':')
                            .unwrap_or(("project", origin.as_str()));
                        match scope {
                            "repo" => vec![format!(
                                "{pack_name}: workflow originated from unlocked repository `packs/` directory rather than a locked installed pack"
                            )],
                            "person" if auth.remote => vec![format!(
                                "{pack_name}: run originated from host personal pack unavailable in remote mode"
                            )],
                            "project" | "person" => {
                                let is_global = scope == "person";
                                let mut scope_findings = target_engine
                                    .packs()
                                    .audit_with_policy(is_global, active_policy.as_ref())?;
                                scope_findings.retain(|f| f.starts_with(&format!("{pack_name}: ")));
                                let installed = target_engine.packs().list(is_global).unwrap_or_default();
                                if let Some(found_pack) = installed.iter().find(|pk| pk.name == pack_name) {
                                    if let Some(ref want_digest) = recorded_pack_digest {
                                        let pack_dir = PathBuf::from(&found_pack.source);
                                        match target_engine.packs().hash_pack_dir(&pack_dir) {
                                            Ok(actual) if actual != *want_digest => {
                                                scope_findings.push(format!(
                                                    "{pack_name}: pack content changed since run creation (run {}, disk {})",
                                                    want_digest.as_str(),
                                                    actual.as_str()
                                                ));
                                            }
                                            Ok(_) => {}
                                            Err(err) => {
                                                scope_findings.push(format!(
                                                    "{pack_name}: failed verifying pack content digest ({})",
                                                    err.fix
                                                ));
                                            }
                                        }
                                    } else {
                                        scope_findings.push(format!(
                                            "{pack_name}: run record is missing pack content digest for provenance verification"
                                        ));
                                    }
                                } else if scope_findings.is_empty() {
                                    scope_findings.push(format!(
                                        "{pack_name}: originating pack for run workflow `{wf_name}` is missing or unreadable"
                                    ));
                                }
                                scope_findings
                            }
                            _ => vec![format!(
                                "unresolved pack provenance `{origin}` for run workflow `{wf_name}`"
                            )],
                        }
                    } else {
                        // Existing run without recorded `workflow_pack`: positively require either an
                        // intact workflow file inside `.yunta/workflows` (or `~/.yunta/workflows`
                        // locally) matching `RunCreated.workflow_digest`, or a verified installed
                        // pack in the matching scope.
                        let mut project_findings = target_engine
                            .packs()
                            .audit_with_policy(false, active_policy.as_ref())?;
                        let mut person_findings = if !auth.remote {
                            target_engine
                                .packs()
                                .audit_with_policy(true, active_policy.as_ref())?
                        } else {
                            Vec::new()
                        };
                        let proj_wf_dir = target_engine
                            .project_root()
                            .join(".yunta")
                            .join("workflows");
                        let canon_proj_wf_dir = tokio::fs::canonicalize(&proj_wf_dir)
                            .await
                            .unwrap_or(proj_wf_dir);
                        let person_wf_dir = target_engine.person_root().join("workflows");
                        let canon_person_wf_dir = tokio::fs::canonicalize(&person_wf_dir)
                            .await
                            .unwrap_or(person_wf_dir);
                        let proj_packs_dir =
                            target_engine.project_root().join(".yunta").join("packs");
                        let canon_proj_packs = tokio::fs::canonicalize(&proj_packs_dir)
                            .await
                            .unwrap_or(proj_packs_dir);
                        let repo_packs_dir = target_engine.project_root().join("packs");
                        let canon_repo_packs = tokio::fs::canonicalize(&repo_packs_dir)
                            .await
                            .unwrap_or(repo_packs_dir);
                        let person_packs_dir = target_engine.person_root().join("packs");
                        let canon_person_packs = tokio::fs::canonicalize(&person_packs_dir)
                            .await
                            .unwrap_or(person_packs_dir);

                        let wf_lookup = target_engine.workflows().get_with_path_scoped(
                            &wf_name,
                            None,
                            !auth.remote,
                        );
                        match wf_lookup {
                            Ok((_, _, wf_path)) => {
                                let canon_wf =
                                    tokio::fs::canonicalize(&wf_path).await.unwrap_or(wf_path);
                                let parent_is_non_pack_dir = canon_wf.parent()
                                    == Some(canon_proj_wf_dir.as_path())
                                    || (!auth.remote
                                        && canon_wf.parent()
                                            == Some(canon_person_wf_dir.as_path()));
                                if !wf_name.contains('/') && parent_is_non_pack_dir {
                                    let digest_matches = match wf_digest.as_ref() {
                                        Some(want) => tokio::fs::read(&canon_wf)
                                            .await
                                            .ok()
                                            .is_some_and(|bytes| {
                                                yunta_domain::id::Digest::of_bytes(&bytes) == *want
                                            }),
                                        None => false,
                                    };
                                    if digest_matches {
                                        Vec::new()
                                    } else {
                                        vec![format!(
                                            "unresolved pack provenance for run workflow `{wf_name}`: on-disk workflow does not match recorded run workflow digest"
                                        )]
                                    }
                                } else if canon_wf.starts_with(&canon_repo_packs) {
                                    let dir_name = canon_wf
                                        .strip_prefix(&canon_repo_packs)
                                        .ok()
                                        .and_then(|rel| rel.components().next())
                                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                                        .unwrap_or_else(|| wf_name.clone());
                                    vec![format!(
                                        "{dir_name}: workflow resolved from unlocked repository `packs/` directory rather than a locked installed pack"
                                    )]
                                } else if canon_wf.starts_with(&canon_proj_packs) {
                                    let dir_name = canon_wf
                                        .strip_prefix(&canon_proj_packs)
                                        .ok()
                                        .and_then(|rel| rel.components().next())
                                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                                        .unwrap_or_default();
                                    let installed =
                                        target_engine.packs().list(false).unwrap_or_default();
                                    let mut names: BTreeSet<String> = BTreeSet::new();
                                    if !dir_name.is_empty() {
                                        names.insert(dir_name);
                                    }
                                    for pk in installed {
                                        let p_src = PathBuf::from(&pk.source);
                                        let p_canon =
                                            tokio::fs::canonicalize(&p_src).await.unwrap_or(p_src);
                                        if canon_wf.starts_with(&p_canon) {
                                            names.insert(pk.name);
                                        }
                                    }
                                    project_findings.retain(|f| {
                                        names.iter().any(|n| f.starts_with(&format!("{n}: ")))
                                    });
                                    let wf_digest_ok = match wf_digest.as_ref() {
                                        Some(want) => tokio::fs::read(&canon_wf)
                                            .await
                                            .ok()
                                            .is_some_and(|bytes| {
                                                yunta_domain::id::Digest::of_bytes(&bytes) == *want
                                            }),
                                        None => false,
                                    };
                                    if !wf_digest_ok {
                                        let label = names
                                            .iter()
                                            .next()
                                            .cloned()
                                            .unwrap_or_else(|| wf_name.clone());
                                        project_findings.push(format!(
                                            "{label}: on-disk pack workflow `{wf_name}` does not match recorded run workflow digest"
                                        ));
                                    }
                                    project_findings
                                } else if !auth.remote && canon_wf.starts_with(&canon_person_packs)
                                {
                                    let dir_name = canon_wf
                                        .strip_prefix(&canon_person_packs)
                                        .ok()
                                        .and_then(|rel| rel.components().next())
                                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                                        .unwrap_or_default();
                                    let installed =
                                        target_engine.packs().list(true).unwrap_or_default();
                                    let mut names: BTreeSet<String> = BTreeSet::new();
                                    if !dir_name.is_empty() {
                                        names.insert(dir_name);
                                    }
                                    for pk in installed {
                                        let p_src = PathBuf::from(&pk.source);
                                        let p_canon =
                                            tokio::fs::canonicalize(&p_src).await.unwrap_or(p_src);
                                        if canon_wf.starts_with(&p_canon) {
                                            names.insert(pk.name);
                                        }
                                    }
                                    person_findings.retain(|f| {
                                        names.iter().any(|n| f.starts_with(&format!("{n}: ")))
                                    });
                                    let wf_digest_ok = match wf_digest.as_ref() {
                                        Some(want) => tokio::fs::read(&canon_wf)
                                            .await
                                            .ok()
                                            .is_some_and(|bytes| {
                                                yunta_domain::id::Digest::of_bytes(&bytes) == *want
                                            }),
                                        None => false,
                                    };
                                    if !wf_digest_ok {
                                        let label = names
                                            .iter()
                                            .next()
                                            .cloned()
                                            .unwrap_or_else(|| wf_name.clone());
                                        person_findings.push(format!(
                                            "{label}: on-disk pack workflow `{wf_name}` does not match recorded run workflow digest"
                                        ));
                                    }
                                    person_findings
                                } else {
                                    vec![format!(
                                        "unresolved pack provenance for run workflow `{wf_name}`: workflow path is outside verified workflow and pack roots"
                                    )]
                                }
                            }
                            Err(_) => {
                                let mut all_findings = project_findings;
                                all_findings.extend(person_findings);
                                let mut installed =
                                    target_engine.packs().list(false).unwrap_or_default();
                                if !auth.remote {
                                    installed.extend(
                                        target_engine.packs().list(true).unwrap_or_default(),
                                    );
                                }
                                let mut owning_packs: BTreeSet<String> = BTreeSet::new();
                                if let Some((prefix, _)) = wf_name.split_once('/') {
                                    for pk in &installed {
                                        if pk.name == prefix || pk.publisher == prefix {
                                            owning_packs.insert(pk.name.clone());
                                        }
                                    }
                                } else {
                                    let expected_rel = format!("workflows/{wf_name}.yaml");
                                    for pk in &installed {
                                        if pk.manifest.contents.workflows.iter().any(|w| {
                                            w.trim().trim_start_matches("./") == expected_rel
                                        }) {
                                            owning_packs.insert(pk.name.clone());
                                        }
                                    }
                                }
                                if owning_packs.is_empty() {
                                    vec![format!(
                                        "unresolved pack provenance for run workflow `{wf_name}`: workflow or owning pack is missing or unreadable"
                                    )]
                                } else {
                                    all_findings.retain(|f| {
                                        owning_packs
                                            .iter()
                                            .any(|n| f.starts_with(&format!("{n}: ")))
                                    });
                                    if all_findings.is_empty() {
                                        all_findings.push(format!(
                                            "unresolved pack provenance for run workflow `{wf_name}`: workflow file is missing or unreadable"
                                        ));
                                    }
                                    all_findings
                                }
                            }
                        }
                    }
                } else {
                    target_engine
                        .packs()
                        .audit_with_policy(p.global, active_policy.as_ref())?
                };
                to_val(AckResult {
                    ok: findings.is_empty(),
                    detail: if findings.is_empty() {
                        Some("clean".to_string())
                    } else {
                        Some(findings.join("; "))
                    },
                })
            }
            "pack.new" => {
                let p: PackParams = parse_params(params)?;
                if auth.remote && p.global {
                    return Err(ProtocolError::new(
                        ErrorCode::Forbidden,
                        Some("remote_person_pack_forbidden"),
                        "remote servers do not expose personal host packs",
                    ));
                }
                let name = p.name.ok_or_else(|| {
                    ProtocolError::invalid("missing_name", "pass `name` for new pack")
                })?;
                let (_, target_engine) = if p.global {
                    self.resolve_request_project_or_default_engine(auth, local_ctx)?
                } else {
                    self.resolve_project_override_engine(
                        auth,
                        local_ctx,
                        p.project.as_deref(),
                        false,
                        "create pack in project",
                    )?
                };
                let path = target_engine.packs().scaffold_new(&name, p.global)?;
                to_val(AckResult {
                    ok: true,
                    detail: if auth.remote {
                        Some(name)
                    } else {
                        Some(path.display().to_string())
                    },
                })
            }
            "provider.list" | "provider.status" => {
                let (include_project, target_engine) =
                    self.resolve_optional_project_engine(auth, local_ctx)?;
                let config = if include_project && !catalog.restricted(auth) {
                    (*target_engine
                        .load_config_report_scoped(!auth.remote)
                        .effective)
                        .clone()
                } else {
                    target_engine.load_trusted_config_scoped(!auth.remote)
                };
                to_val(target_engine.provider_statuses_for_caller(&config, auth.remote))
            }
            "provider.models" => {
                let p: yunta_protocol::methods::ProviderModelsParams = parse_params(params)?;
                let (_, target_engine) =
                    self.resolve_request_project_or_default_engine(auth, local_ctx)?;
                let refresh = refresh_allowed(auth, p.refresh);
                to_val(target_engine.provider_models(refresh, auth.remote).await)
            }
            "provider.quotas" => {
                let p: yunta_protocol::methods::ProviderQuotasParams = parse_params(params)?;
                let (_, target_engine) = if p.project.is_some() {
                    self.resolve_project_override_engine(
                        auth,
                        local_ctx,
                        p.project.as_deref(),
                        false,
                        "read plans in project",
                    )?
                } else {
                    self.resolve_request_project_or_default_engine(auth, local_ctx)?
                };
                to_val(target_engine.provider_quotas(p.refresh, auth.remote).await)
            }
            "provider.prices" => {
                let p: yunta_protocol::methods::ProviderPricesParams = parse_params(params)?;
                let (project, target_engine) = if p.project.is_some() {
                    self.resolve_project_override_engine(
                        auth,
                        local_ctx,
                        p.project.as_deref(),
                        false,
                        "read the prices of the models of project",
                    )?
                } else {
                    self.resolve_request_project_or_default_engine(auth, local_ctx)?
                };
                let refresh = refresh_allowed(auth, p.refresh);
                let counts = self.runs_of_project(&catalog, auth, project, &target_engine)?;
                let prices = target_engine.provider_prices(refresh, auth.remote, counts);
                to_val(prices.await?)
            }
            "provider.probe" => {
                let p: yunta_protocol::methods::ProviderProbeParams = parse_params(params)?;
                let loads = match (p.loads, auth.remote) {
                    (Some(yunta_domain::config::LoadsPolicy::Person), true) => {
                        return Err(ProtocolError::new(
                            ErrorCode::Forbidden,
                            Some("remote_loads_person_forbidden"),
                            "remote servers forbid `loads: person` provider probes",
                        ));
                    }
                    (None, true) => Some(yunta_domain::config::LoadsPolicy::Run),
                    (loads, _) => loads,
                };
                let (include_project, target_engine) = if p.project.is_some() {
                    let (_, eng) = self.resolve_project_override_engine(
                        auth,
                        local_ctx,
                        p.project.as_deref(),
                        false,
                        "probe provider in project",
                    )?;
                    (true, eng)
                } else {
                    self.resolve_optional_project_engine(auth, local_ctx)?
                };
                self.policy.check_provider_probe_allowed(
                    target_engine.is_external_sandbox(),
                    auth.remote,
                    now_epoch_ms(),
                )?;
                let mut res = target_engine
                    .probe_provider(&yunta_engine::provider_probe::ProbeRequest {
                        provider: &p.provider,
                        loads,
                        turn: p.turn,
                        include_project,
                        allow_person: !auth.remote,
                        remote: auth.remote,
                    })
                    .await?;
                yunta_engine::provider_probe::redact_probe_result(&mut res, &self.redactor());
                to_val(res)
            }
            "config.get" => {
                let p: ConfigGetParams = parse_params(params)?;
                let (_, target_engine) = if p.scope.as_deref() == Some("person") {
                    self.resolve_request_project_or_default_engine(auth, local_ctx)?
                } else {
                    self.resolve_project_override_engine(
                        auth,
                        local_ctx,
                        p.project.as_deref(),
                        false,
                        "read configuration for project",
                    )?
                };
                if let Some(scope_name) = p.scope {
                    let path = match scope_name.as_str() {
                        "person" => {
                            if auth.remote {
                                return Err(ProtocolError::new(
                                    ErrorCode::Forbidden,
                                    Some("remote_person_config_forbidden"),
                                    "remote servers do not expose personal host configuration",
                                ));
                            }
                            target_engine.person_root().join("config.yaml")
                        }
                        "project" => {
                            if yunta_engine::workflows::is_unsafe_implicit_init_root(
                                target_engine.project_root(),
                                target_engine.person_root(),
                                &target_engine.host_paths().home,
                            ) {
                                return to_val(ConfigGetResult::Source(ConfigSourceView {
                                    scope: scope_name,
                                    source: String::new(),
                                    revision: None,
                                }));
                            }
                            yunta_engine::workflows::ensure_no_symlink_escape_under(
                                target_engine.project_root(),
                                &[".yunta", "config.yaml"],
                            )?
                        }
                        other => {
                            return Err(ProtocolError::invalid(
                                "config_scope",
                                format!("unsupported config scope `{other}`; expected `project` or `person`"),
                            ));
                        }
                    };
                    let (source, revision) = if tokio::fs::try_exists(&path).await.unwrap_or(false)
                    {
                        let bytes = tokio::fs::read(&path).await.map_err(|e| {
                            ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string())
                        })?;
                        let rev = yunta_engine::workflows::sha256_hex(&bytes);
                        let src = String::from_utf8(bytes).map_err(|e| {
                            ProtocolError::invalid(
                                "config_utf8",
                                format!(
                                    "configuration file `{}` is not UTF-8: {e}",
                                    path.display()
                                ),
                            )
                        })?;
                        (src, Some(rev))
                    } else {
                        (String::new(), None)
                    };
                    to_val(ConfigGetResult::Source(ConfigSourceView {
                        scope: scope_name,
                        source,
                        revision,
                    }))
                } else {
                    let cfg = target_engine.load_config_scoped(!auth.remote);
                    let redacted = if auth.remote {
                        cfg.redacted_for_remote_wire()
                    } else {
                        cfg.redacted_for_wire()
                    };
                    to_val(ConfigGetResult::Resolved(Box::new(redacted)))
                }
            }
            "config.edit" => {
                use yunta_domain::config::ConfigScope;
                let p: yunta_protocol::methods::ConfigEditParams = parse_params(params)?;
                let (scope, (_, engine)) = match p.scope.as_str() {
                    "person" if auth.remote => {
                        return Err(ProtocolError::new(
                            ErrorCode::Forbidden,
                            Some("remote_person_config_forbidden"),
                            "remote servers do not expose personal host configuration",
                        ));
                    }
                    "person" => (
                        ConfigScope::Person,
                        self.resolve_request_project_or_default_engine(auth, local_ctx)?,
                    ),
                    "project" => (
                        ConfigScope::Project,
                        self.resolve_project_override_engine(
                            auth,
                            local_ctx,
                            p.project.as_deref(),
                            false,
                            "preview configuration for project",
                        )?,
                    ),
                    _ => {
                        return Err(ProtocolError::invalid(
                            "config_scope",
                            "choose project or person",
                        ))
                    }
                };
                let allow_person = !auth.remote;
                let draft = tokio::task::spawn_blocking(move || {
                    engine.preview_config(scope, &p.source, &p.edits, allow_person)
                })
                .await
                .map_err(|_| {
                    ProtocolError::new(
                        ErrorCode::Internal,
                        Some("config_edit"),
                        "cannot preview configuration",
                    )
                })?
                .map_err(|e| ProtocolError::invalid("config_edit", e))?;
                to_val(draft)
            }
            "config.check" => {
                let p: ConfigCheckParams = parse_params(params)?;
                if auth.remote {
                    if p.path.is_some() {
                        return Err(ProtocolError::new(
                            ErrorCode::Forbidden,
                            Some("remote_config_path_forbidden"),
                            "remote callers cannot check arbitrary host file paths; pass `source` or omit `path` to check project config",
                        ));
                    }
                    if p.scope.as_deref() == Some("person") {
                        return Err(ProtocolError::new(
                            ErrorCode::Forbidden,
                            Some("remote_person_config_forbidden"),
                            "remote servers do not maintain a personal host configuration layer",
                        ));
                    }
                }
                let path_is_absolute = p
                    .path
                    .as_deref()
                    .is_some_and(|raw| Path::new(raw).is_absolute());
                let (_, target_engine) =
                    if p.project.as_deref().is_some_and(|s| !s.trim().is_empty())
                        && p.scope.as_deref() != Some("person")
                    {
                        self.resolve_project_override_engine(
                            auth,
                            local_ctx,
                            p.project.as_deref(),
                            false,
                            "check configuration for project",
                        )?
                    } else if p.scope.as_deref() == Some("person")
                        || p.source.is_some()
                        || path_is_absolute
                    {
                        self.resolve_request_project_or_default_engine(auth, local_ctx)?
                    } else {
                        self.resolve_request_project_engine(auth, local_ctx, false)?
                    };
                let scope = match p.scope.as_deref() {
                    Some("machine") => yunta_domain::config::ConfigScope::Machine,
                    Some("organization" | "org") => yunta_domain::config::ConfigScope::Organization,
                    Some("person") => yunta_domain::config::ConfigScope::Person,
                    Some("project") | None => yunta_domain::config::ConfigScope::Project,
                    Some(other) => {
                        return Err(ProtocolError::invalid(
                            "config_scope",
                            format!("unsupported config scope `{other}`; expected `project`, `person`, `organization`, or `machine`"),
                        ));
                    }
                };
                let mut diagnostics = Vec::new();
                if let Some(src) = p.source {
                    if let Err(err) = yunta_domain::config::parse_config(&src, scope) {
                        let (line, column, length) = err.span.to_caret(&src);
                        diagnostics.push(WorkflowDiagnosticView {
                            rule: err.rule.to_string(),
                            message: err.message,
                            fix: err
                                .fix
                                .unwrap_or_else(|| "fix configuration YAML syntax or key".into()),
                            line: Some(line),
                            column: Some(column),
                            length: Some(length),
                        });
                    }
                } else if let Some(raw_path) = p.path {
                    let target = PathBuf::from(&raw_path);
                    if target
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                    {
                        return Err(ProtocolError::invalid(
                            "config_path_escape",
                            format!(
                                "config path `{raw_path}` cannot traverse parent directories (`..`)"
                            ),
                        ));
                    }
                    let resolved = if target.is_absolute() {
                        target.clone()
                    } else {
                        target_engine.project_root().join(&target)
                    };
                    let canon_resolved = tokio::fs::canonicalize(&resolved).await.map_err(|e| {
                        ProtocolError::not_found("config", &format!("{}: {e}", resolved.display()))
                    })?;
                    if !target.is_absolute() {
                        let canon_root = tokio::fs::canonicalize(target_engine.project_root())
                            .await
                            .map_err(|e| {
                                ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string())
                            })?;
                        if !canon_resolved.starts_with(&canon_root) {
                            return Err(ProtocolError::invalid(
                                "config_path_escape",
                                format!("config path `{raw_path}` escapes project root"),
                            ));
                        }
                    }
                    let src = tokio::fs::read_to_string(&canon_resolved)
                        .await
                        .map_err(|e| {
                            ProtocolError::not_found(
                                "config",
                                &format!("{}: {e}", canon_resolved.display()),
                            )
                        })?;
                    if let Err(err) = yunta_domain::config::parse_config(&src, scope) {
                        let (line, column, length) = err.span.to_caret(&src);
                        diagnostics.push(WorkflowDiagnosticView {
                            rule: err.rule.to_string(),
                            message: err.message,
                            fix: err
                                .fix
                                .unwrap_or_else(|| "fix configuration YAML syntax or key".into()),
                            line: Some(line),
                            column: Some(column),
                            length: Some(length),
                        });
                    }
                } else {
                    let report = target_engine.load_config_report_scoped(!auth.remote);
                    for (layer_scope, state) in report.invalid_layers() {
                        if let Some(req_scope) = p.scope.as_deref() {
                            let wanted = match req_scope {
                                "machine" => yunta_domain::config::ConfigScope::Machine,
                                "organization" | "org" => {
                                    yunta_domain::config::ConfigScope::Organization
                                }
                                "person" => yunta_domain::config::ConfigScope::Person,
                                _ => yunta_domain::config::ConfigScope::Project,
                            };
                            if layer_scope != wanted {
                                continue;
                            }
                        }
                        if let Some(sanitized) = yunta_engine::engine::sanitize_config_layer_error(
                            layer_scope,
                            state,
                            auth.remote,
                        ) {
                            let fix = sanitized.fix.unwrap_or_else(|| {
                                if sanitized.scope == "server" {
                                    "contact a server administrator to repair the server configuration"
                                        .to_string()
                                } else {
                                    "fix configuration YAML syntax or key".to_string()
                                }
                            });
                            diagnostics.push(WorkflowDiagnosticView {
                                rule: sanitized.rule,
                                message: format!("{}: {}", sanitized.path, sanitized.message),
                                fix,
                                line: sanitized.line,
                                column: sanitized.column,
                                length: sanitized.length,
                            });
                        }
                    }
                    // What stops a session of each configured provider and an edit to a
                    // configuration layer fixes, from the launch value a session builds, each
                    // issue once with its own code, message and fix: the trust store's among
                    // them. What the machine lacks is the preflight's and `provider.status`'s.
                    {
                        let effective = (*report.effective).clone();
                        let check_engine = Arc::clone(&target_engine);
                        let is_remote = auth.remote;
                        if let Ok(provider_issues) = tokio::task::spawn_blocking(move || {
                            let check = yunta_engine::launch_check::LaunchCheck::new(
                                &check_engine,
                                &effective,
                                is_remote,
                            );
                            let mut found = Vec::new();
                            for provider in
                                yunta_engine::launch_check::configured_providers(&effective)
                            {
                                for issue in check
                                    .configuration_issues(&provider, effective.run.default_loads)
                                {
                                    if !found.contains(&issue) {
                                        found.push(issue);
                                    }
                                }
                            }
                            if let Some(issue) = check
                                .trust_store_issue()
                                .filter(|issue| !found.contains(issue))
                            {
                                found.push(issue);
                            }
                            found
                        })
                        .await
                        {
                            for issue in provider_issues {
                                diagnostics.push(WorkflowDiagnosticView {
                                    rule: issue.code().to_string(),
                                    message: issue.message(auth.remote),
                                    fix: issue.fix(auth.remote),
                                    line: None,
                                    column: None,
                                    length: None,
                                });
                            }
                        }
                    }
                    if p.scope.is_none() || scope == yunta_domain::config::ConfigScope::Project {
                        let effective = &report.effective;
                        diagnostics.extend(target_engine.levels_written_wrong(effective));
                        for (runner_name, runner) in &effective.run.runners {
                            for (message, fix) in runner.level_mistakes(&effective.host.providers) {
                                diagnostics.push(WorkflowDiagnosticView {
                                    rule: "invalid-effort".to_string(),
                                    message: format!("runner `{runner_name}`: {message}"),
                                    fix,
                                    line: None,
                                    column: None,
                                    length: None,
                                });
                            }
                        }
                        if !matches!(
                            report.project,
                            yunta_engine::engine::ConfigLayerLoadState::Invalid { .. }
                        ) && !report.is_project_initialized()
                        {
                            diagnostics.push(WorkflowDiagnosticView {
                                rule: "project_not_initialized".to_string(),
                                message: "repository is not initialized (missing `.yunta/config.yaml` and no configured runners)".to_string(),
                                fix: "run `yunta init` to configure runners and commands".to_string(),
                                line: None,
                                column: None,
                                length: None,
                            });
                        }
                    }
                }
                to_val(WorkflowCheckView {
                    ok: diagnostics.is_empty(),
                    diagnostics,
                })
            }
            "config.save" => {
                let p: ConfigSaveParams = parse_params(params)?;
                let (_, target_engine) = if p.scope == "person" {
                    self.resolve_request_project_or_default_engine(auth, local_ctx)?
                } else {
                    self.resolve_project_override_engine(
                        auth,
                        local_ctx,
                        p.project.as_deref(),
                        false,
                        "save configuration for project",
                    )?
                };
                let (scope, path) = match p.scope.as_str() {
                    "person" => {
                        if auth.remote {
                            return Err(ProtocolError::new(
                                ErrorCode::Forbidden,
                                Some("remote_person_config_forbidden"),
                                "remote servers do not maintain a personal host configuration layer",
                            ));
                        }
                        (
                            yunta_domain::config::ConfigScope::Person,
                            target_engine.person_root().join("config.yaml"),
                        )
                    }
                    "project" => {
                        if yunta_engine::workflows::is_unsafe_implicit_init_root(
                            target_engine.project_root(),
                            target_engine.person_root(),
                            &target_engine.host_paths().home,
                        ) {
                            return Err(ProtocolError::refused(
                                "unsafe_project_root",
                                "cannot save project configuration into `/` or the personal configuration directory",
                            ));
                        }
                        let safe_cfg = yunta_engine::workflows::ensure_no_symlink_escape_under(
                            target_engine.project_root(),
                            &[".yunta", "config.yaml"],
                        )?;
                        (yunta_domain::config::ConfigScope::Project, safe_cfg)
                    }
                    other => {
                        return Err(ProtocolError::invalid(
                            "config_scope",
                            format!("unsupported config scope `{other}`; expected `project` or `person`"),
                        ));
                    }
                };
                let _parsed = yunta_domain::config::parse_config(&p.source, scope)
                    .map_err(|e| ProtocolError::invalid("config_parse", e.to_string()))?;
                let write_lock = self.config_write_lock_for(&path);
                let _write_guard = write_lock.lock().await;
                let current = if tokio::fs::try_exists(&path).await.unwrap_or(false) {
                    let existing = tokio::fs::read(&path).await.map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string())
                    })?;
                    Some(yunta_engine::workflows::sha256_hex(&existing))
                } else {
                    None
                };
                match (&p.expected, current.as_deref()) {
                    (ExpectedRevision::Absent, None) => {}
                    (ExpectedRevision::Absent, Some(found)) => {
                        return Err(ProtocolError::conflict(
                            "already_exists",
                            json!({ "found": found }),
                            format!(
                                "{} config already exists; pass `--expected {found}` or `--force`",
                                p.scope
                            ),
                        ));
                    }
                    (ExpectedRevision::Revision { sha256 }, Some(found)) if sha256 == found => {}
                    (ExpectedRevision::Revision { .. }, found) => {
                        return Err(ProtocolError::conflict(
                            "stale_revision",
                            json!({ "found": found }),
                            "config file changed on disk; reload and retry save",
                        ));
                    }
                }
                let target = path.clone();
                let source_bytes = p.source.into_bytes();
                let is_person_secret = scope == yunta_domain::config::ConfigScope::Person;
                tokio::task::spawn_blocking(move || {
                    write_file_atomic(&target, &source_bytes, is_person_secret)
                })
                .await
                .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?
                .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
                // Evict cached peer engines so updated `forge.repo` / `forge.token` take effect immediately.
                if scope == yunta_domain::config::ConfigScope::Person {
                    self.evict_all_cached_peer_engines();
                    self.engine.follow_price_source();
                } else {
                    self.evict_cached_engines_for_root(target_engine.project_root());
                }
                to_val(AckResult {
                    ok: true,
                    detail: if auth.remote {
                        Some(p.scope)
                    } else {
                        Some(path.display().to_string())
                    },
                })
            }
            "daemon.status" => {
                let (live_runs, waiting_runs, active_clients, failed_deliveries) =
                    if catalog.restricted(auth) {
                        let mut live = 0;
                        let mut waiting = 0;
                        for run in self.engine.list_runs()? {
                            if !self.run_visible(&catalog, auth, &run.id) {
                                continue;
                            }
                            match run.status {
                                yunta_domain::event::RunStatus::Running => live += 1,
                                yunta_domain::event::RunStatus::Waiting => waiting += 1,
                                _ => {}
                            }
                        }
                        (live, waiting, 0, 0)
                    } else if let Some(scoped) = auth.project.as_deref() {
                        let summary = self
                            .engine
                            .store_arc()
                            .compute_metrics_summary_for_project(Some(scoped))
                            .map_err(store_err)?;
                        let (l, w) = summary.flow.as_ref().map_or((0, 0), |f| {
                            (
                                usize::try_from(f.running_runs).unwrap_or(usize::MAX),
                                usize::try_from(f.waiting_runs).unwrap_or(usize::MAX),
                            )
                        });
                        (l, w, 0, 0)
                    } else {
                        let (l, w) = self.engine.run_status_counts();
                        (
                            l,
                            w,
                            self.active_clients(),
                            self.outbox.total_failed_deliveries(),
                        )
                    };
                let backend =
                    yunta_sandbox::probe::probe_sandbox(self.engine.is_external_sandbox())
                        .map(|r| r.backend.as_str().to_string())
                        .unwrap_or_else(|_| "unavailable".to_string());
                let (build_id, exe_path, exe_fingerprint, socket_path) = if auth.remote {
                    (None, None, None, String::new())
                } else {
                    (
                        self.build_id(),
                        self.exe_path(),
                        self.exe_fingerprint(),
                        self.socket_path.display().to_string(),
                    )
                };
                let mut warnings = Vec::new();
                if !auth.remote || auth.role == yunta_protocol::methods::Role::Admin {
                    let cfg = self.engine.load_config_scoped(!auth.remote);
                    if cfg.host.upstream_proxy.is_none() {
                        for var in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"] {
                            if let Ok(raw) = std::env::var(var) {
                                let trimmed = raw.trim();
                                if !trimmed.is_empty() {
                                    let redacted =
                                        yunta_domain::config::redact_proxy_credentials(trimmed);
                                    warnings.push(format!(
                                        "Daemon environment sets `{var}={redacted}`, but `network.upstream_proxy` is unset. Confined sessions strip ambient proxy variables and do not forward `NO_PROXY`; set `network.upstream_proxy` in machine, organization, or person config to route confined traffic through your corporate proxy."
                                    ));
                                    break;
                                }
                            }
                        }
                    }
                    let blocked_ca_vars: Vec<String> = cfg
                        .host
                        .env_pass
                        .iter()
                        .filter(|name| yunta_sandbox::ca_bundle::is_tls_trust_variable(name))
                        .cloned()
                        .collect();
                    if !blocked_ca_vars.is_empty() {
                        let noun = if blocked_ca_vars.len() == 1 {
                            "variable"
                        } else {
                            "variables"
                        };
                        warnings.push(format!(
                            "`env.pass` lists TLS CA trust-store {noun} ({}) which confinement blocks to prevent trust-store hijacking; configure `network.ca_bundle` in machine, organization, or person config instead.",
                            blocked_ca_vars.join(", ")
                        ));
                    }
                }
                let trust = self
                    .daemon_trust
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .view(auth.remote);
                to_val(DaemonStatusView {
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    uptime_secs: self.started_at.elapsed().as_secs(),
                    sandbox_backend: backend,
                    live_runs,
                    waiting_runs,
                    socket_path,
                    build_id,
                    exe_path,
                    exe_fingerprint,
                    instance_id: Some(self.instance_id.clone()),
                    active_clients,
                    failed_deliveries,
                    maintenance_reason: None,
                    notices: daemon_notices(&warnings, &trust),
                    warnings,
                    trust,
                })
            }
            "migration.plan" => {
                let p: MigrationPlanParams = parse_params(params)?;
                let store = self.engine.store_arc();
                let is_pg = store.is_postgres();
                let supported_schema = if is_pg {
                    yunta_store::postgres::migrations::POSTGRES_SCHEMA_VERSION
                } else {
                    yunta_store::migrations::SCHEMA_VERSION
                };
                let (schema_version, projection_version) =
                    store.schema_and_projection_versions().map_err(store_err)?;
                let (include_project, target_engine) =
                    self.resolve_optional_project_engine(auth, local_ctx)?;
                let items = self
                    .inspect_config_auto_model_migrations(
                        &target_engine,
                        include_project,
                        !auth.remote,
                    )
                    .await;
                let mut plan = MigrationPlanView {
                    ready: true,
                    maintenance_mode: false,
                    schema_version,
                    supported_schema_version: supported_schema,
                    projection_version,
                    supported_projection_version: yunta_store::migrations::PROJECTION_VERSION,
                    items,
                };
                if let Some(domain) = p.domain {
                    plan.items.retain(|item| item.domain == domain);
                }
                if auth.remote {
                    sanitize_plan_for_remote(&mut plan, &self.redactor());
                }
                to_val(plan)
            }
            "migration.apply" => {
                let p: MigrationApplyParams = parse_params(params)?;
                if auth.remote && p.ids.iter().any(|id| id.starts_with("config.person.")) {
                    return Err(ProtocolError::new(
                        ErrorCode::Forbidden,
                        Some("remote_person_config_forbidden"),
                        "remote callers cannot apply personal configuration migrations",
                    ));
                }
                let (include_project, target_engine) =
                    self.resolve_optional_project_engine(auth, local_ctx)?;
                let project_cfg_path = target_engine.project_root().join(".yunta/config.yaml");
                let person_cfg_path = target_engine.person_root().join("config.yaml");
                let mut lock_keys = Vec::new();
                if include_project {
                    lock_keys.push(canonical_config_lock_key(&project_cfg_path));
                }
                if !auth.remote {
                    lock_keys.push(canonical_config_lock_key(&person_cfg_path));
                }
                lock_keys.sort();
                lock_keys.dedup();
                let lock_handles: Vec<_> = lock_keys
                    .iter()
                    .map(|key| self.config_write_lock_for_key(key))
                    .collect();
                let mut _cfg_guards = Vec::with_capacity(lock_handles.len());
                for handle in &lock_handles {
                    _cfg_guards.push(handle.lock().await);
                }
                let pending = self
                    .inspect_config_auto_model_migrations(
                        &target_engine,
                        include_project,
                        !auth.remote,
                    )
                    .await;
                let selected: Vec<PendingMigrationView> = if !p.ids.is_empty() {
                    let mut out = Vec::with_capacity(p.ids.len());
                    for id in &p.ids {
                        let Some(found) = pending.iter().find(|item| &item.id == id) else {
                            return Err(ProtocolError::invalid(
                                "unknown_migration_id",
                                format!("unknown pending migration id `{id}`"),
                            ));
                        };
                        out.push(found.clone());
                    }
                    out
                } else if p.include_advisory {
                    pending.clone()
                } else {
                    Vec::new()
                };

                let mut applied = Vec::new();
                for item in selected {
                    let (cfg_path, cfg_scope) = match item.id.as_str() {
                        "config.project.auto_models" => (
                            yunta_engine::workflows::ensure_no_symlink_escape_under(
                                target_engine.project_root(),
                                &[".yunta", "config.yaml"],
                            )?,
                            yunta_domain::config::ConfigScope::Project,
                        ),
                        "config.person.auto_models" => (
                            target_engine.person_root().join("config.yaml"),
                            yunta_domain::config::ConfigScope::Person,
                        ),
                        other => {
                            return Err(ProtocolError::invalid(
                                "unknown_migration_id",
                                format!("unknown pending migration id `{other}`"),
                            ));
                        }
                    };
                    let current_bytes = tokio::fs::read(&cfg_path).await.map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string())
                    })?;
                    let current_rev = yunta_engine::workflows::sha256_hex(&current_bytes);
                    if let Some(expected) = p.expected_revisions.get(&item.id) {
                        if expected != &current_rev {
                            return Err(ProtocolError::conflict(
                                "stale_revision",
                                json!({ "found": current_rev }),
                                format!(
                                    "configuration for `{}` changed on disk; reload migration plan and retry",
                                    item.id
                                ),
                            ));
                        }
                    }
                    let src = String::from_utf8(current_bytes).map_err(|e| {
                        ProtocolError::invalid(
                            "config_utf8",
                            format!("configuration file is not valid UTF-8: {e}"),
                        )
                    })?;
                    let hits = yunta_domain::edit::detect_prior_starter_pinned_models(&src);
                    if hits.is_empty() {
                        continue;
                    }
                    let runner_names: Vec<String> = hits.into_iter().map(|(r, _)| r).collect();
                    let runner_refs: Vec<&str> = runner_names.iter().map(String::as_str).collect();
                    let updated =
                        yunta_domain::edit::migrate_config_remove_pinned_models(&src, &runner_refs)
                            .map_err(|e| {
                                ProtocolError::invalid("config_migration_edit", e.to_string())
                            })?;
                    yunta_domain::config::parse_config(&updated, cfg_scope).map_err(|e| {
                        ProtocolError::invalid("config_migration_invalid", e.to_string())
                    })?;
                    let target = cfg_path.clone();
                    let bytes = updated.into_bytes();
                    let is_person_secret = cfg_scope == yunta_domain::config::ConfigScope::Person;
                    tokio::task::spawn_blocking(move || {
                        write_file_atomic(&target, &bytes, is_person_secret)
                    })
                    .await
                    .map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string())
                    })?
                    .map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string())
                    })?;
                    let runner_noun = if runner_names.len() == 1 {
                        "runner"
                    } else {
                        "runners"
                    };
                    applied.push(AppliedMigrationView {
                        id: item.id,
                        domain: MigrationDomain::ConfigYaml,
                        backup_path: None,
                        detail: format!(
                            "removed prior starter pinned models from {runner_noun}: {}",
                            runner_names.join(", ")
                        ),
                    });
                }

                let mut remaining = self
                    .inspect_config_auto_model_migrations(
                        &target_engine,
                        include_project,
                        !auth.remote,
                    )
                    .await;
                if auth.remote {
                    sanitize_items_for_remote(&mut remaining, &self.redactor());
                }
                to_val(MigrationApplyResult {
                    ok: true,
                    applied,
                    remaining,
                    maintenance_cleared: false,
                })
            }
            "daemon.gc" => {
                let p: GcParams = parse_params(params)?;
                let (_, target_engine) =
                    self.resolve_request_project_or_default_engine(auth, local_ctx)?;
                let report = yunta_blocking::run(|| target_engine.gc(p.dry_run))?;
                let trees = report.removed_trees.len();
                let blobs = report.removed_blobs.len();
                to_val(AckResult {
                    ok: true,
                    detail: Some(format!("removed {trees} worktrees and {blobs} blobs")),
                })
            }
            "daemon.rebuild" => {
                yunta_blocking::run(|| self.engine.rebuild_projections())?;
                to_val(AckResult {
                    ok: true,
                    detail: Some("projections rebuilt from event log".to_string()),
                })
            }
            "daemon.backup" => {
                let p: BackupParams = parse_params(params)?;
                self.audit.flush_async().await;
                let dest = yunta_blocking::run(|| self.engine.backup(Path::new(&p.destination)))?;
                to_val(AckResult {
                    ok: true,
                    detail: Some(dest.display().to_string()),
                })
            }
            "daemon.diagnose" => {
                let p: DiagnoseParams = parse_params(params)?;
                let (_, target_engine) =
                    self.resolve_request_project_or_default_engine(auth, local_ctx)?;
                let redactor = self.outbox.active_redactor();
                let backend =
                    yunta_sandbox::probe::probe_sandbox(target_engine.is_external_sandbox())
                        .map(|r| r.backend.as_str().to_string())
                        .unwrap_or_else(|_| "unavailable".to_string());
                let raw_cfg = target_engine.raw_config_text();
                let config_redacted = target_engine
                    .active_redactor()
                    .redact(&redactor.redact(&raw_cfg));
                // Prefer structured daily rolling JSON logs under `<data_dir>/logs/daemon.log*`
                // so `daemon.diagnose` captures all `tracing` records and prior-process entries;
                // fall back to in-memory `daemon_log` when no rolling file exists (e.g. unit tests).
                let mut daemon_log_tail: Vec<String> = crate::logging::read_recent_log_lines(
                    self.engine.data_dir(),
                    MAX_DIAGNOSE_LOG_LINES,
                )
                .into_iter()
                .map(|line| redactor.redact(&line))
                .collect();
                if daemon_log_tail.is_empty() {
                    daemon_log_tail = self
                        .daemon_log
                        .lock()
                        .map(|g| g.iter().map(|line| redactor.redact(line)).collect())
                        .unwrap_or_default();
                }
                let run_event_kinds = if let Some(run_id) = p.run_id {
                    let run_eng =
                        self.engine_for_run_store_backed_authorized(auth, &run_id, "diagnose run")?;
                    run_eng
                        .events_for_run(&run_id)?
                        .into_iter()
                        .map(|ev| ev.body.kind_name().to_string())
                        .collect()
                } else {
                    Vec::new()
                };
                to_val(DiagnoseBundle {
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    sandbox_backend: backend,
                    config_redacted,
                    daemon_log_tail,
                    run_event_kinds,
                })
            }
            "daemon.stop" => {
                let p: DaemonStopParams = parse_params(params)?;
                // The runs are counted last. A request that starts one is under way until the run
                // is there to count, so at least one of the two is seen.
                if p.only_if_idle
                    && (self.shared.is_in_use(self.has_active_web_sessions())
                        || self.live_running_count() != 0)
                {
                    return Err(ProtocolError::new(
                        ErrorCode::Conflict,
                        Some("daemon_busy"),
                        "daemon has active runs, connected clients, requests under way or an \
                         active local web session",
                    ));
                }
                self.request_shutdown();
                self.audit.flush_async().await;
                to_val(AckResult {
                    ok: true,
                    detail: Some(method.to_string()),
                })
            }
            "daemon.restart" => {
                // Leave active runs marked `Running` in SQLite so the restarted daemon
                // automatically resumes them via `resume_interrupted_runs` on startup.
                self.request_shutdown();
                self.audit.flush_async().await;
                to_val(AckResult {
                    ok: true,
                    detail: Some(method.to_string()),
                })
            }
            "box.run" => {
                let p: BoxRunParams = parse_params(params)?;
                let (_, target_engine) =
                    self.resolve_request_project_engine(auth, local_ctx, false)?;
                let cfg = target_engine.load_config_scoped(!auth.remote);
                self.policy.check_box_run_allowed(
                    &cfg,
                    target_engine.is_external_sandbox(),
                    auth.remote,
                    now_epoch_ms(),
                )?;
                let mut res = target_engine
                    .box_run_with_provider(
                        &p.command,
                        p.provider.as_deref(),
                        !auth.remote,
                        auth.remote,
                    )
                    .await?;
                let redactor = self.redactor();
                res.stdout = redactor.redact(&res.stdout);
                res.stderr = redactor.redact(&res.stderr);
                to_val(res)
            }
            "token.create" => {
                let mut p: TokenCreateParams = parse_params(params)?;
                match p.purpose {
                    yunta_protocol::methods::TokenPurpose::Web => {
                        if auth.remote || auth.role != yunta_protocol::methods::Role::Admin {
                            return Err(ProtocolError::new(
                                ErrorCode::Forbidden,
                                Some("local_only"),
                                "single-use web login tokens can only be minted locally",
                            ));
                        }
                        let now_ms = now_epoch_ms();
                        let max_exp = now_ms.saturating_add(WEB_TOKEN_TTL_MS);
                        if let Some(req_exp) = p.expires_at_ms {
                            if req_exp > max_exp {
                                return Err(ProtocolError::invalid(
                                    "web_token_ttl",
                                    "single-use web tokens cannot exceed the 60-second lifetime",
                                ));
                            }
                        } else {
                            p.expires_at_ms = Some(max_exp);
                        }
                        let mut created = self.tokens.create_with_locality(&p, true)?;
                        self.register_ephemeral_secret(
                            created.token.clone(),
                            created.meta.expires_at_ms,
                        );
                        created.web_bundle_available =
                            Some(crate::web_assets::has_web_bundle(None));
                        match self.ensure_local_web_listener().await {
                            Ok(Some(addr)) => {
                                created.web_url =
                                    Some(format!("http://{addr}/?t={}", created.token));
                            }
                            Ok(None) => {}
                            Err(err) => {
                                // best-effort: revoke unissued web token when loopback bind fails.
                                let _ = self.tokens.revoke(&created.meta.id);
                                return Err(err);
                            }
                        }
                        to_val(created)
                    }
                    yunta_protocol::methods::TokenPurpose::Service => {
                        if auth.role != yunta_protocol::methods::Role::Admin {
                            return Err(ProtocolError::new(
                                ErrorCode::Forbidden,
                                Some("admin_only"),
                                "service tokens can only be created by an admin",
                            ));
                        }
                        enforce_token_project_scope(auth, &mut p.project)?;
                        let created = self.tokens.create(&p)?;
                        if created.meta.expires_at_ms.is_some() {
                            self.register_ephemeral_secret(
                                created.token.clone(),
                                created.meta.expires_at_ms,
                            );
                        } else {
                            // Long-lived service tokens without an expiry stay permanently
                            // registered in the redactor so they are never evicted by
                            // short-lived `web` or `gate_link` bursts.
                            self.register_secret(created.token.clone());
                        }
                        to_val(created)
                    }
                    yunta_protocol::methods::TokenPurpose::GateLink => {
                        if !matches!(
                            auth.role,
                            yunta_protocol::methods::Role::Admin
                                | yunta_protocol::methods::Role::BridgeRelay
                        ) {
                            return Err(ProtocolError::new(
                                ErrorCode::Forbidden,
                                Some("role_denied"),
                                "gate_link tokens require `bridge_relay` or `admin` role",
                            ));
                        }
                        if auth.role == yunta_protocol::methods::Role::BridgeRelay
                            && p.role != yunta_protocol::methods::Role::Viewer
                        {
                            return Err(ProtocolError::new(
                                ErrorCode::Forbidden,
                                Some("role_escalation"),
                                "bridge_relay can only mint viewer-scoped gate_link tokens",
                            ));
                        }
                        enforce_token_project_scope(auth, &mut p.project)?;
                        let now_ms = now_epoch_ms();
                        let max_exp = now_ms.saturating_add(GATE_LINK_TOKEN_TTL_MS);
                        if let Some(req_exp) = p.expires_at_ms {
                            if req_exp > max_exp {
                                return Err(ProtocolError::invalid(
                                    "gate_link_token_ttl",
                                    "single-use gate_link tokens cannot exceed the 15-minute lifetime",
                                ));
                            }
                        } else {
                            p.expires_at_ms = Some(max_exp);
                        }
                        let created = self.tokens.create(&p)?;
                        self.register_ephemeral_secret(
                            created.token.clone(),
                            created.meta.expires_at_ms,
                        );
                        to_val(created)
                    }
                }
            }
            "token.list" => {
                let mut items = self.tokens.list()?;
                if let Some(scoped) = auth.project.as_deref() {
                    items.retain(|t| t.project.as_deref() == Some(scoped));
                }
                to_val(Page {
                    items,
                    next_cursor: None,
                })
            }
            "token.revoke" => {
                let p: TokenRevokeParams = parse_params(params)?;
                if let Some(scoped) = auth.project.as_deref() {
                    if let Some(found) = self.tokens.list()?.into_iter().find(|t| t.id == p.id) {
                        if found.project.as_deref() != Some(scoped) {
                            return Err(ProtocolError::new(
                                ErrorCode::Forbidden,
                                Some("project_scope_denied"),
                                format!(
                                    "token is scoped to project `{scoped}`; cannot revoke token `{}` outside that project",
                                    p.id
                                ),
                            ));
                        }
                    }
                }
                self.tokens.revoke(&p.id)?;
                to_val(AckResult {
                    ok: true,
                    detail: Some(p.id),
                })
            }
            "schedule.list" => {
                let mut p: ScheduleListParams = parse_params(params)?;
                let explicit_proj = normalize_optional_project_id(&mut p.project);
                if let Some(ref exp) = explicit_proj {
                    require_project_access(auth, exp, "list schedules for project")?;
                }
                let filter_proj = explicit_proj.as_deref().or(auth.project.as_deref());
                let items = self.schedules.list_for_project(filter_proj)?;
                to_val(Page {
                    items,
                    next_cursor: None,
                })
            }
            "schedule.set" => {
                let mut p: ScheduleSetParams = parse_params(params)?;
                if let Some(existing_proj) = self.schedules.get_owner(&p.name)? {
                    require_project_access(auth, &existing_proj, "modify schedule for project")?;
                }
                let (proj, _) = self.resolve_project_override_engine(
                    auth,
                    local_ctx,
                    p.project.as_deref(),
                    true,
                    "manage schedules for project",
                )?;
                p.project = Some(proj.clone());
                let entry =
                    self.schedules
                        .set_for_project_scoped(&p, &proj, auth.project.as_deref())?;
                to_val(entry)
            }
            "schedule.remove" => {
                let p: ScheduleNameParams = parse_params(params)?;
                let explicit_proj = p
                    .project
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(req_proj) = explicit_proj {
                    require_project_access(auth, req_proj, "remove schedule for project")?;
                }
                let owner_opt = self.schedules.get_owner(&p.name)?;
                let target_proj = owner_opt.as_deref().or(explicit_proj).unwrap_or("default");
                require_project_access(auth, target_proj, "remove schedule for project")?;
                if let (Some(req_proj), Some(owner)) = (explicit_proj, owner_opt.as_deref()) {
                    if owner != req_proj {
                        return Err(ProtocolError::conflict(
                            "schedule_project_mismatch",
                            json!({
                                "schedule": p.name,
                                "requested_project": req_proj,
                            }),
                            format!(
                                "schedule `{}` does not belong to project `{req_proj}`",
                                p.name
                            ),
                        ));
                    }
                }
                let scope_constraint = auth.project.as_deref().or(explicit_proj);
                self.schedules.remove_scoped(&p.name, scope_constraint)?;
                to_val(AckResult {
                    ok: true,
                    detail: Some(p.name),
                })
            }
            "schedule.fire" => {
                let p: ScheduleFireParams = parse_params(params)?;
                let explicit_proj = p
                    .project
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(req_proj) = explicit_proj {
                    require_project_access(auth, req_proj, "fire schedule for project")?;
                }
                let owner_opt = self.schedules.get_owner(&p.name)?;
                let target_proj = owner_opt.as_deref().or(explicit_proj).unwrap_or("default");
                require_project_access(auth, target_proj, "fire schedule for project")?;
                if let (Some(req_proj), Some(owner)) = (explicit_proj, owner_opt.as_deref()) {
                    if owner != req_proj {
                        return Err(ProtocolError::conflict(
                            "schedule_project_mismatch",
                            json!({
                                "schedule": p.name,
                                "requested_project": req_proj,
                            }),
                            format!(
                                "schedule `{}` does not belong to project `{req_proj}`",
                                p.name
                            ),
                        ));
                    }
                }
                let allowed_project = auth
                    .project
                    .as_deref()
                    .or(explicit_proj)
                    .or(owner_opt.as_deref());
                let fire_at_ms = p.fire_at_ms.unwrap_or_else(now_epoch_ms);
                let res = self
                    .fire_schedule_slot_scoped(
                        &p.name,
                        fire_at_ms,
                        actor,
                        auth.remote,
                        allowed_project,
                    )
                    .await?;
                to_val(res)
            }
            "events.since" => {
                let p: EventsSinceParams = parse_params(params)?;
                // Workspace relays act on behalf of a verified caller. Their background
                // reader has no such caller, so it may advance without seeing run events.
                let private_relay = auth.role == yunta_protocol::methods::Role::BridgeRelay
                    && catalog.restricted(auth);
                let scope = auth.project.as_deref();
                to_val(self.outbox.since_for_project_filtered(&p, scope, |rid| {
                    !private_relay
                        && scope.is_none_or(|project| self.run_belongs_to_project(rid, project))
                })?)
            }
            "events.ack" => {
                let p: EventsAckParams = parse_params(params)?;
                self.outbox
                    .ack_for_project(auth.project.as_deref(), &p.reader, p.cursor)?;
                to_val(AckResult {
                    ok: true,
                    detail: Some(format!("{}@{}", p.reader, p.cursor)),
                })
            }
            "webhook.list" => {
                let items = self.outbox.list_webhooks()?;
                to_val(Page {
                    items,
                    next_cursor: None,
                })
            }
            "webhook.set" => {
                let p: WebhookSetParams = parse_params(params)?;
                let entry = self.outbox.set_webhook(&p)?;
                self.set_webhook_secret(p.name, p.secret);
                to_val(entry)
            }
            "webhook.remove" => {
                let p: WebhookNameParams = parse_params(params)?;
                self.outbox.remove_webhook(&p.name)?;
                self.remove_webhook_secret(&p.name);
                to_val(AckResult {
                    ok: true,
                    detail: Some(p.name),
                })
            }
            "policy.status" => {
                let status = self.policy.status(self.gateway.is_enabled())?;
                to_val(self.with_closest_projects(auth, status)?)
            }
            "policy.save" => {
                let p: PolicySaveParams = parse_params(params)?;
                let notify_payload = serde_json::to_string(&ControlSyncNotify {
                    origin_id: self.instance_id.clone(),
                    kind: ControlSyncKind::PolicyUpdated,
                })
                .ok();
                let notify_pair = notify_payload
                    .as_deref()
                    .map(|pl| (PG_CHANNEL_CONTROL_SYNC, pl));
                let view = self.policy.save_policy_and_apply_with_notify(
                    p.policy,
                    now_epoch_ms(),
                    p.ttl_ms,
                    self.gateway.is_enabled(),
                    notify_pair,
                    |active_pol| {
                        propagate_policy_to_engine_maps(
                            &self.engine,
                            &self.project_engines,
                            &self.local_root_engines,
                            active_pol,
                        );
                    },
                )?;
                to_val(self.with_closest_projects(auth, view)?)
            }
            "audit.export" => {
                let p: AuditExportParams = parse_params(params)?;
                to_val(self.audit.export_async(&p).await?)
            }
            "workspace.preview" => {
                let p: WorkspacePreviewParams = parse_params(params)?;
                let (_, target_engine) =
                    self.resolve_request_project_engine(auth, local_ctx, false)?;
                to_val(target_engine.preview_workspace(&p)?)
            }
            "knowledge.sources" => {
                let p: yunta_protocol::methods::KnowledgeSourcesParams = parse_params(params)?;
                let (_, target_engine) = self.resolve_project_override_engine(
                    auth,
                    local_ctx,
                    p.project_id.as_deref(),
                    false,
                    "list project knowledge",
                )?;
                let mut sources = target_engine.knowledge().sources()?;
                if let Ok(rag_sources) = target_engine.rag().sources() {
                    for rs in rag_sources {
                        sources.push(yunta_domain::knowledge::KnowledgeSourceSpec {
                            source_id: rs.source_id,
                            kind: yunta_domain::knowledge::KnowledgeSourceKind::Rag,
                            location: rs.endpoint,
                            git_ref: None,
                            precedence: 40,
                            mode: yunta_domain::knowledge::KnowledgeMode::OnDemand,
                            required: false,
                            allowed_projects: rs.allowed_projects,
                            allowed_groups: rs.allowed_groups,
                            pinned_sha: None,
                        });
                    }
                }
                if let Some(scoped) = auth.project.as_deref() {
                    sources.retain(|s| {
                        let proj_ok = s.allowed_projects.is_empty()
                            || s.allowed_projects.iter().any(|p| p == scoped);
                        let group_ok = !auth.remote
                            || s.allowed_groups.is_empty()
                            || s.allowed_groups.iter().any(|g| auth.groups.contains(g));
                        proj_ok && group_ok
                    });
                }
                sources.retain(|s| catalog.source_visible(auth, &s.source_id));
                to_val(KnowledgeSourcesResult { sources })
            }
            "knowledge.resolve" => {
                let mut p: KnowledgeResolveParams = parse_params(params)?;
                if auth.remote {
                    // Never trust client-supplied `actor_groups` on remote RPC calls.
                    p.actor_groups = auth.groups.clone();
                }
                let (_, target_engine) = self.resolve_optional_project_target(
                    auth,
                    local_ctx,
                    &mut p.project_id,
                    false,
                    "resolve knowledge for project",
                )?;
                if catalog.restricted(auth) {
                    let registry = target_engine
                        .knowledge()
                        .scoped(|id| catalog.source_visible(auth, id))?;
                    return to_val(registry.resolve_with_auth(
                        &p,
                        Some(target_engine.workspace().git()),
                        || target_engine.remote_git_auth(),
                    )?);
                }
                to_val(target_engine.resolve_knowledge(&p)?)
            }
            "knowledge.search" => {
                let mut p: KnowledgeSearchParams = parse_params(params)?;
                if auth.remote {
                    // Never trust client-supplied `actor_groups` on remote RPC calls.
                    p.actor_groups = auth.groups.clone();
                }
                let (proj_id, target_engine) = self.resolve_optional_project_target(
                    auth,
                    local_ctx,
                    &mut p.project_id,
                    false,
                    "search knowledge for project",
                )?;
                if let Some(ref sid) = p.source_id {
                    if !catalog.source_visible(auth, sid) {
                        return Err(workspaces::denied());
                    }
                    if target_engine.rag().has_source(sid) {
                        let node_path = yunta_domain::id::NodePath::parse("rpc")
                            .unwrap_or_else(|_| yunta_domain::id::NodePath::example());
                        let step_id = yunta_domain::id::StepId::derive(
                            &node_path,
                            1,
                            None,
                            yunta_domain::id::StepKind::SessionOpen,
                            1,
                        );
                        let ctx = yunta_engine::rag::RagQueryContext {
                            run_id: yunta_domain::id::RunId::example(),
                            node_path,
                            visit_index: 1,
                            step_id,
                            project_id: p.project_id.clone().unwrap_or(proj_id),
                            actor_kind: if !auth.remote || auth.oidc_token.is_some() {
                                ActorKind::Person
                            } else {
                                ActorKind::Engine
                            },
                            actor_groups: p.actor_groups.clone(),
                            actor_subject: Some(auth.actor_id.clone()),
                            actor_oidc_token: auth.oidc_token.clone(),
                            project_attributes: BTreeMap::new(),
                            network_is_none: false,
                            node_is_edit: false,
                            policy_allow_untrusted_with_edit: self
                                .policy
                                .active_policy()
                                .is_some_and(|pol| pol.rag_allow_untrusted_with_edit),
                            use_replay_cache: false,
                        };
                        let redactor = target_engine.active_redactor();
                        let (rag_res, _, _) = target_engine
                            .rag()
                            .query(sid, &p.query, &ctx, &redactor, target_engine.blobs())
                            .await?;
                        let hits = rag_res
                            .chunks
                            .into_iter()
                            .map(|c| yunta_protocol::methods::KnowledgeSearchHit {
                                source_id: rag_res.source_id.clone(),
                                path: c.uri,
                                precedence: 40,
                                pinned_sha: None,
                                snippet: c.text,
                                score: c.score_milli,
                            })
                            .collect();
                        return to_val(yunta_protocol::methods::KnowledgeSearchResult { hits });
                    }
                }
                if catalog.restricted(auth) {
                    let registry = target_engine
                        .knowledge()
                        .scoped(|id| catalog.source_visible(auth, id))?;
                    return to_val(registry.search_with_auth(
                        &p,
                        Some(target_engine.workspace().git()),
                        || target_engine.remote_git_auth(),
                    )?);
                }
                to_val(target_engine.search_knowledge(&p)?)
            }
            "knowledge.get" => {
                let mut p: KnowledgeGetParams = parse_params(params)?;
                if auth.remote {
                    // Never trust client-supplied `actor_groups` on remote RPC calls.
                    p.actor_groups = auth.groups.clone();
                }
                let (_, target_engine) = self.resolve_optional_project_target(
                    auth,
                    local_ctx,
                    &mut p.project_id,
                    false,
                    "read knowledge for project",
                )?;
                if !catalog.source_visible(auth, &p.source_id) {
                    return Err(workspaces::denied());
                }
                if catalog.restricted(auth) {
                    let registry = target_engine
                        .knowledge()
                        .scoped(|id| catalog.source_visible(auth, id))?;
                    return to_val(registry.get_with_auth(
                        &p,
                        Some(target_engine.workspace().git()),
                        || target_engine.remote_git_auth(),
                    )?);
                }
                to_val(target_engine.get_knowledge(&p)?)
            }
            "knowledge.sync" => {
                let p: KnowledgeSyncParams = parse_params(params)?;
                let (_, target_engine) = self.resolve_project_override_engine(
                    auth,
                    local_ctx,
                    p.project_id.as_deref(),
                    false,
                    "sync project knowledge",
                )?;
                if p.source_id
                    .as_deref()
                    .is_some_and(|id| !catalog.source_visible(auth, id))
                {
                    return Err(workspaces::denied());
                }
                if let Some(scoped) = auth.project.as_deref() {
                    let Some(ref sid) = p.source_id else {
                        return Err(ProtocolError::new(
                            ErrorCode::Forbidden,
                            Some("project_scope_denied"),
                            format!(
                                "token is scoped to project `{scoped}`; pass `source_id` authorized for that project instead of syncing all sources"
                            ),
                        ));
                    };
                    let sources = target_engine.knowledge().sources()?;
                    let found = sources.into_iter().find(|s| s.source_id == *sid);
                    if let Some(spec) = found {
                        let proj_ok = spec.allowed_projects.is_empty()
                            || spec.allowed_projects.iter().any(|ap| ap == scoped);
                        let group_ok = !auth.remote
                            || spec.allowed_groups.is_empty()
                            || spec.allowed_groups.iter().any(|g| auth.groups.contains(g));
                        if !proj_ok || !group_ok {
                            return Err(ProtocolError::new(
                                ErrorCode::Forbidden,
                                Some("project_scope_denied"),
                                format!(
                                    "token is scoped to project `{scoped}`; cannot sync restricted knowledge source `{sid}`"
                                ),
                            ));
                        }
                    }
                }
                to_val(target_engine.sync_knowledge(&p)?)
            }
            "ingestion.submit" => {
                Box::pin(self.dispatch_ingestion_submit(params, surface, auth, local_ctx, None))
                    .await
            }
            "adoption.status" => {
                let mut p: AdoptionStatusParams = parse_params(params)?;
                let (_, target_engine) = self.resolve_optional_project_target(
                    auth,
                    local_ctx,
                    &mut p.project_id,
                    false,
                    "inspect adoption status for project",
                )?;
                let active_policy = self.policy.active_policy();
                to_val(target_engine.adoption_status(&p, active_policy.as_ref())?)
            }
            "adoption.promote" => {
                let mut p: AdoptionPromoteParams = parse_params(params)?;
                let (proj, target_engine) = self.resolve_optional_project_target(
                    auth,
                    local_ctx,
                    &mut p.project_id,
                    true,
                    "promote adoption level for project",
                )?;
                let active_policy = self.policy.active_policy();
                let res = target_engine.adoption_promote(&p, active_policy.as_ref())?;
                self.invalidate_all_adoption_caches();
                self.notify_control_sync(ControlSyncKind::AdoptionChanged {
                    project_id: Some(proj),
                });
                to_val(res)
            }
            "metrics.summary" => {
                let mut p: MetricsSummaryParams = parse_params(params)?;
                let explicit_proj = normalize_optional_project_id(&mut p.project);
                let (_, target_engine) = if let Some(ref exp) = explicit_proj {
                    require_project_access(auth, exp, "read metrics summary for project")?;
                    (exp.clone(), self.engine_for_project(exp)?)
                } else {
                    self.resolve_request_project_or_default_engine(auth, local_ctx)?
                };
                let active_policy = self.policy.active_policy();
                let project_filter = explicit_proj.as_deref().or(auth.project.as_deref());
                to_val(target_engine.metrics_summary_for_project_window(
                    active_policy.as_ref(),
                    project_filter,
                    p.since_ms,
                    p.until_ms,
                )?)
            }
            "metrics.flaky" => {
                let (_, target_engine) =
                    self.resolve_request_project_or_default_engine(auth, local_ctx)?;
                let active_policy = self.policy.active_policy();
                to_val(
                    target_engine.metrics_flaky_for_project(
                        active_policy.as_ref(),
                        auth.project.as_deref(),
                    )?,
                )
            }
            "metrics.export" => {
                let (_, target_engine) =
                    self.resolve_request_project_or_default_engine(auth, local_ctx)?;
                let active_policy = self.policy.active_policy();
                to_val(
                    target_engine.metrics_export_for_project(
                        active_policy.as_ref(),
                        auth.project.as_deref(),
                    )?,
                )
            }
            "learning.signals" => {
                let p: LearningSignalsParams = parse_params(params)?;
                let active_policy = self.policy.active_policy();
                to_val(self.engine.learning_signals_for_project(
                    &p,
                    active_policy.as_ref(),
                    auth.project.as_deref(),
                )?)
            }
            "learning.proposals" => {
                let active_policy = self.policy.active_policy();
                to_val(self.engine.learning_proposals(active_policy.as_ref())?)
            }
            "learning.dismiss" => {
                let p: LearningDismissParams = parse_params(params)?;
                let active_policy = self.policy.active_policy();
                to_val(self.engine.learning_dismiss(&p, active_policy.as_ref())?)
            }
            "learning.trigger" => {
                let p: LearningTriggerParams = parse_params(params)?;
                let (_, target_engine) =
                    self.resolve_request_project_engine(auth, local_ctx, false)?;
                let active_policy = self.policy.active_policy();
                let res = target_engine.learning_trigger(&p, active_policy.as_ref())?;
                self.outbox.notify_deliveries();
                to_val(res)
            }
            "learning.purge_run" => {
                let p: LearningPurgeRunParams = parse_params(params)?;
                self.require_run_project_access(auth, &p.run_id, "purge learning signals for run")?;
                let purged = self.engine.learning_purge_run(&p.run_id)?;
                to_val(AckResult {
                    ok: true,
                    detail: Some(format!("purged {purged} learning signals")),
                })
            }
            "learning.purge_actor" => {
                let p: LearningPurgeActorParams = parse_params(params)?;
                let purged = self.engine.learning_purge_actor(&p.actor_id)?;
                to_val(AckResult {
                    ok: true,
                    detail: Some(format!("purged {purged} learning signals")),
                })
            }
            "merge_queue.enqueue" => {
                let mut p: MergeQueueEnqueueParams = parse_params(params)?;
                let explicit_proj = normalize_optional_project_id(&mut p.project_id);
                let run_proj = match self.resolve_run_spend_project(&p.run_id) {
                    Some(rp) => Some(rp),
                    None if self
                        .engine
                        .store_arc()
                        .get_run_status(p.run_id.as_str())
                        .map_err(store_err)?
                        .is_some() =>
                    {
                        Some("default".to_string())
                    }
                    None => None,
                };
                if let Some(ref exp) = explicit_proj {
                    require_project_access(auth, exp, "enqueue merge item for project")?;
                }
                if let Some(ref rp) = run_proj {
                    require_project_access(auth, rp, "enqueue merge item for run project")?;
                }
                let resolved_proj = if let Some(exp) = explicit_proj.clone() {
                    exp
                } else if let Some(rp) = run_proj.clone() {
                    rp
                } else if let Some(scoped) = auth.project.as_deref() {
                    scoped.to_string()
                } else if !auth.remote && local_ctx.is_some() {
                    self.resolve_request_project_engine(auth, local_ctx, true)?
                        .0
                } else {
                    "default".to_string()
                };
                let target_engine = self.engine_for_project(&resolved_proj)?;
                if let (Some(ref exp), Some(ref rp)) = (&explicit_proj, &run_proj) {
                    if exp != rp {
                        return Err(ProtocolError::invalid(
                            "run_project_mismatch",
                            format!("run `{}` belongs to project `{rp}`, not `{exp}`", p.run_id),
                        ));
                    }
                }
                p.project_id = Some(resolved_proj);
                let item =
                    tokio::task::spawn_blocking(move || target_engine.merge_queue_enqueue(&p))
                        .await
                        .map_err(|err| {
                            ProtocolError::new(ErrorCode::Internal, Some("forge"), err.to_string())
                        })??;
                self.publish_merge_queue_change(Some(&item.project_id));
                to_val(item)
            }
            "merge_queue.status" => {
                let mut p: MergeQueueStatusParams = parse_params(params)?;
                let explicit_proj = normalize_optional_project_id(&mut p.project_id);
                let target_engine = if let Some(scoped) = auth.project.as_deref() {
                    if let Some(ref exp) = explicit_proj {
                        require_project_access(auth, exp, "inspect merge queue for project")?;
                    }
                    p.project_id = Some(scoped.to_string());
                    self.engine_for_project(scoped)?
                } else if let Some(ref exp) = explicit_proj {
                    self.engine_for_project(exp)?
                } else {
                    self.resolve_request_project_or_default_engine(auth, local_ctx)?
                        .1
                };
                to_val(target_engine.merge_queue_status(&p)?)
            }
            "merge_queue.pause" => {
                let p: MergeQueueItemIdParams = parse_params(params)?;
                let existing = self.load_authorized_merge_queue_item(
                    auth,
                    &p.item_id,
                    "pause merge queue item for project",
                )?;
                let item = self.engine.merge_queue_pause(&existing.item_id)?;
                self.publish_merge_queue_change(Some(&item.project_id));
                to_val(item)
            }
            "merge_queue.resume" => {
                let p: MergeQueueItemIdParams = parse_params(params)?;
                let existing = self.load_authorized_merge_queue_item(
                    auth,
                    &p.item_id,
                    "resume merge queue item for project",
                )?;
                let item = self.engine.merge_queue_resume(&existing.item_id)?;
                self.publish_merge_queue_change(Some(&item.project_id));
                to_val(item)
            }
            "merge_queue.evict" => {
                let p: MergeQueueEvictParams = parse_params(params)?;
                let existing = self.load_authorized_merge_queue_item(
                    auth,
                    &p.item_id,
                    "evict merge queue item for project",
                )?;
                let item = match self.engine_for_project(&existing.project_id) {
                    Ok(eng) => tokio::task::spawn_blocking(move || eng.merge_queue_evict(&p))
                        .await
                        .map_err(|err| {
                            ProtocolError::new(ErrorCode::Internal, Some("forge"), err.to_string())
                        })??,
                    Err(_) => self.engine.merge_queue_evict_store_only(&p)?,
                };
                self.publish_merge_queue_change(Some(&item.project_id));
                to_val(item)
            }
            "merge_queue.verify" => {
                let p: MergeQueueItemIdParams = parse_params(params)?;
                let existing = self.load_authorized_merge_queue_item(
                    auth,
                    &p.item_id,
                    "verify merge queue item for project",
                )?;
                to_val(self.engine.merge_queue_verify(&existing.item_id)?)
            }
            "initiative.define" => {
                let p: InitiativeDefineParams = parse_params(params)?;
                if catalog.revision > 0
                    && self
                        .engine
                        .store_arc()
                        .get_initiative(&p.spec.id)
                        .map_err(store_err)?
                        .is_some()
                {
                    return Err(workspaces::conflict());
                }
                require_initiative_spec_project_access(
                    auth,
                    &p.spec,
                    "define initiative for project",
                )?;
                let op_errors = self.validate_initiative_operations(
                    &catalog,
                    auth,
                    &p.spec,
                    p.workspace.as_deref(),
                    yunta_domain::workspaces::Access::Run,
                )?;
                if !op_errors.is_empty() {
                    return Err(ProtocolError::invalid(
                        "initiative_invalid",
                        op_errors.join("; "),
                    ));
                }
                let view = self
                    .engine
                    .initiative_define_scoped(&p.spec, !auth.remote)?;
                self.publish_initiative_change(&view.id, view.state);
                to_val(view)
            }
            "initiative.check" => {
                let p: InitiativeDefineParams = parse_params(params)?;
                require_initiative_spec_project_access(
                    auth,
                    &p.spec,
                    "check initiative for project",
                )?;
                let mut res = self.engine.initiative_check_scoped(&p.spec, !auth.remote);
                let op_errors = self.validate_initiative_operations(
                    &catalog,
                    auth,
                    &p.spec,
                    p.workspace.as_deref(),
                    yunta_domain::workspaces::Access::Read,
                )?;
                if !op_errors.is_empty() {
                    res.ok = false;
                    res.errors.extend(op_errors);
                }
                to_val(res)
            }
            "initiative.start" => {
                let p: yunta_protocol::methods::InitiativeStartParams = parse_params(params)?;
                let view = self
                    .start_initiative_authorized(
                        &p.id,
                        auth,
                        actor,
                        p.workspace.as_deref(),
                        p.work_item.as_deref(),
                    )
                    .await?;
                to_val(view)
            }
            "initiative.get" => {
                let p: InitiativeIdParams = parse_params(params)?;
                self.require_initiative_id_project_access(
                    auth,
                    &p.id,
                    "read initiative for project",
                )?;
                to_val(self.engine.initiative_get(&p.id)?)
            }
            "initiative.list" => {
                let mut list = self.engine.initiative_list()?;
                list.initiatives.retain(|v| {
                    self.initiative_visible(
                        &catalog,
                        auth,
                        &v.id,
                        yunta_domain::workspaces::Access::Read,
                    )
                });
                if let Some(scoped) = auth.project.as_deref() {
                    list.initiatives
                        .retain(|view| self.initiative_belongs_to_project(&view.id, scoped));
                }
                to_val(list)
            }
            "initiative.pause" => {
                let p: InitiativeIdParams = parse_params(params)?;
                self.require_initiative_id_project_access(
                    auth,
                    &p.id,
                    "pause initiative for project",
                )?;
                let lock = self.initiative_mutex(&p.id);
                let _guard = lock.lock().await;
                let view = self.engine.initiative_pause(&p.id)?;
                self.publish_initiative_change(&view.id, view.state);
                to_val(view)
            }
            "initiative.resume" => {
                let p: InitiativeIdParams = parse_params(params)?;
                self.require_initiative_id_project_access(
                    auth,
                    &p.id,
                    "resume initiative for project",
                )?;
                let lock = self.initiative_mutex(&p.id);
                let _guard = lock.lock().await;
                let (spec, _) = self
                    .engine
                    .store_arc()
                    .get_initiative(&p.id)
                    .map_err(store_err)?
                    .ok_or_else(|| ProtocolError::not_found("initiative", &p.id))?;
                to_val(self.set_initiative_going(&spec, auth, actor).await?)
            }
            "initiative.abort" => {
                let p: InitiativeIdParams = parse_params(params)?;
                self.require_initiative_id_project_access(
                    auth,
                    &p.id,
                    "abort initiative for project",
                )?;
                // The answer names the runs that go on, so a start under way finishes first.
                let lock = self.initiative_mutex(&p.id);
                let _guard = lock.lock().await;
                let view = self.engine.initiative_abort(&p.id)?;
                self.publish_initiative_change(&view.initiative.id, view.initiative.state);
                to_val(view)
            }
            "deployment.status" => {
                let mut p: DeploymentStatusParams = parse_params(params)?;
                let (proj, target_engine) = self.resolve_optional_project_target(
                    auth,
                    local_ctx,
                    &mut p.project_id,
                    true,
                    "record deployment status for project",
                )?;
                let res = target_engine.record_deployment_status(&p)?;
                self.invalidate_all_adoption_caches();
                self.notify_control_sync(ControlSyncKind::AdoptionChanged {
                    project_id: Some(proj),
                });
                to_val(res)
            }
            "worker.register" => {
                let p: WorkerRegisterParams = parse_params(params)?;
                enforce_worker_actor_binding(auth, &p.worker_id)?;
                to_val(self.engine.worker_register(&p)?)
            }
            "worker.claim" => {
                let mut p: WorkerClaimParams = parse_params(params)?;
                enforce_worker_actor_binding(auth, &p.worker_id)?;
                if let Some(ref rid) = p.run_id {
                    self.require_run_project_access(auth, rid, "claim worker lease for run")?;
                }
                let mut per_project_limits: BTreeMap<String, u32> = BTreeMap::new();
                if let Some(ref rid) = p.run_id {
                    let raw_proj = self
                        .engine
                        .store_arc()
                        .get_run_project(rid.as_str())
                        .map_err(|e| {
                            ProtocolError::new(ErrorCode::Internal, Some("store"), e.to_string())
                        })?;
                    let owner =
                        yunta_domain::cluster::worker_project(raw_proj.as_deref()).to_string();
                    let eng = self.engine_for_project(&owner)?;
                    let limit = eng
                        .load_config()
                        .run
                        .limits
                        .max_concurrent_runs_per_repo
                        .max(1);
                    per_project_limits.insert(owner, limit);
                } else {
                    let effective_pool = match p.pool.as_deref().map(str::trim) {
                        Some(pool_s) if !pool_s.is_empty() => pool_s.to_string(),
                        _ => self
                            .engine
                            .store_arc()
                            .list_worker_nodes()
                            .map_err(|e| {
                                ProtocolError::new(
                                    ErrorCode::Internal,
                                    Some("store"),
                                    e.to_string(),
                                )
                            })?
                            .into_iter()
                            .find(|n| n.worker_id == p.worker_id)
                            .map(|n| n.capabilities.pool)
                            .unwrap_or_else(|| "linux-default".to_string()),
                    };
                    p.pool = Some(effective_pool.clone());
                    let mut candidate_projects: BTreeSet<String> = BTreeSet::new();
                    if auth
                        .project
                        .as_deref()
                        .is_none_or(|scoped| scoped == "default")
                    {
                        candidate_projects.insert("default".to_string());
                    }
                    if let Ok(registered) = self.engine.store_arc().list_projects() {
                        for (name, _) in registered {
                            if auth.project.as_deref().is_none_or(|scoped| scoped == name) {
                                candidate_projects.insert(name);
                            }
                        }
                    }
                    let queued = self
                        .engine
                        .store_arc()
                        .list_worker_queue(Some(effective_pool.as_str()))
                        .map_err(|e| {
                            ProtocolError::new(ErrorCode::Internal, Some("store"), e.to_string())
                        })?;
                    for row in queued {
                        let norm = row.project_id;
                        if auth.project.as_deref().is_none_or(|scoped| scoped == norm) {
                            candidate_projects.insert(norm);
                        }
                    }
                    for proj in candidate_projects {
                        if let Ok(eng) = self.engine_for_project(&proj) {
                            let limit = eng
                                .load_config()
                                .run
                                .limits
                                .max_concurrent_runs_per_repo
                                .max(1);
                            per_project_limits.insert(proj, limit);
                        }
                    }
                }
                to_val(self.engine.worker_claim_scoped_with_limits(
                    &p,
                    auth.project.as_deref(),
                    &per_project_limits,
                )?)
            }
            "worker.heartbeat" => {
                let p: WorkerHeartbeatParams = parse_params(params)?;
                enforce_worker_actor_binding(auth, &p.worker_id)?;
                if let Some(ref rid) = p.run_id {
                    self.require_run_project_access(auth, rid, "heartbeat worker lease for run")?;
                }
                to_val(self.engine.worker_heartbeat(&p)?)
            }
            "worker.append_events" => {
                let p: WorkerAppendEventsParams = parse_params(params)?;
                enforce_worker_actor_binding(auth, &p.worker_id)?;
                let eng = self.engine_for_run_authorized(
                    auth,
                    &p.run_id,
                    "append worker events for run",
                )?;
                let count = eng.worker_append_events(&p)?;
                self.outbox.notify_deliveries();
                if let Ok(run) = eng.get_run(&p.run_id) {
                    self.publish_run_change(&run);
                }
                to_val(AckResult {
                    ok: true,
                    detail: Some(format!("appended {count} events")),
                })
            }
            "delegation.claim" => {
                let person: DelegatedActor = parse_params(params)?;
                let (_, _, replay) =
                    self.prepare_delegated_bridge_actor(auth, actor, Some(&person))?;
                self.commit_delegated_approval_replay(replay.as_ref())?;
                to_val(AckResult {
                    ok: true,
                    detail: None,
                })
            }
            "worker.voice_stream" => {
                let p: WorkerVoiceStreamParams = parse_params(params)?;
                enforce_worker_actor_binding(auth, &p.worker_id)?;
                self.require_run_project_access(auth, &p.run_id, "stream voice for run")?;
                self.engine
                    .worker_verify_active_lease(&p.run_id, &p.worker_id, p.lease_epoch)?;
                if p.message.run_id != p.run_id {
                    return Err(ProtocolError::invalid(
                        "run_id_mismatch",
                        "voice message run_id must match leased run_id",
                    ));
                }
                self.publish_voice(p.message);
                to_val(AckResult {
                    ok: true,
                    detail: None,
                })
            }
            "worker.control_stream" => {
                let p: WorkerControlStreamParams = parse_params(params)?;
                enforce_worker_actor_binding(auth, &p.worker_id)?;
                self.require_run_project_access(auth, &p.run_id, "poll worker control for run")?;
                to_val(self.engine.worker_poll_control_signals(&p)?)
            }
            "worker.release" => {
                let p: WorkerReleaseParams = parse_params(params)?;
                enforce_worker_actor_binding(auth, &p.worker_id)?;
                let eng = self.engine_for_run_authorized(
                    auth,
                    &p.run_id,
                    "release worker lease for run",
                )?;
                eng.worker_release(&p)?;
                self.outbox.notify_deliveries();
                if let Ok(run) = eng.get_run(&p.run_id) {
                    self.publish_run_change(&run);
                }
                to_val(AckResult {
                    ok: true,
                    detail: Some(p.reason),
                })
            }
            "blob.presign_put" => {
                let p: BlobPresignPutParams = parse_params(params)?;
                to_val(self.handle_blob_presign_put(auth, &p)?)
            }
            "blob.presign_get" => {
                let p: BlobPresignGetParams = parse_params(params)?;
                to_val(self.handle_blob_presign_get(auth, &p)?)
            }
            other => Err(ProtocolError::invalid(
                "unknown_method",
                format!("method `{other}` is not supported"),
            )),
        }
    }

    fn broadcast_worker_control(
        &self,
        run_id: &RunId,
        lease: Option<yunta_domain::cluster::WorkerLeaseRecord>,
        signal: WorkerControlSignal,
    ) {
        let Some(lease) = lease else { return };
        self.engine.worker_queue_control_signal(
            run_id,
            &lease.worker_id,
            lease.lease_epoch,
            signal.clone(),
        );
        if let Some(pg) = self.engine.store_arc().as_postgres() {
            if let Some(payload) = serialize_bounded_worker_control_notify(
                &self.instance_id,
                run_id,
                &lease.worker_id,
                lease.lease_epoch,
                signal,
            ) {
                // best-effort: deliver worker steer/interrupt signals across stateless API pods.
                let _ = pg.notify(PG_CHANNEL_WORKER_CONTROL, &payload);
            }
        }
    }

    fn handle_blob_presign_put(
        &self,
        auth: &AuthContext,
        params: &BlobPresignPutParams,
    ) -> Result<BlobPresignResult, ProtocolError> {
        let empty_blob_ok =
            params.max_bytes == 0 && params.digest == yunta_domain::id::Digest::of_bytes(b"");
        if (!empty_blob_ok && params.max_bytes == 0)
            || params.max_bytes > MAX_LOCAL_BLOB_UPLOAD_BYTES
        {
            return Err(ProtocolError::invalid(
                "blob_size_limit",
                format!(
                    "blob upload size {} must be between 1 and {} bytes (or 0 for the empty digest)",
                    params.max_bytes, MAX_LOCAL_BLOB_UPLOAD_BYTES
                ),
            ));
        }
        let is_worker = auth.role == yunta_protocol::methods::Role::Worker;
        if is_worker
            || (params.run_id.is_some()
                && params.worker_id.is_some()
                && params.lease_epoch.is_some())
        {
            let run_id = params.run_id.as_ref().ok_or_else(|| {
                ProtocolError::invalid("missing_run_id", "worker presign_put requires `run_id`")
            })?;
            let worker_id = params.worker_id.as_deref().ok_or_else(|| {
                ProtocolError::invalid(
                    "missing_worker_id",
                    "worker presign_put requires `worker_id`",
                )
            })?;
            let lease_epoch = params.lease_epoch.ok_or_else(|| {
                ProtocolError::invalid(
                    "missing_lease_epoch",
                    "worker presign_put requires `lease_epoch`",
                )
            })?;
            enforce_worker_actor_binding(auth, worker_id)?;
            self.require_run_project_access(auth, run_id, "presign blob upload for run")?;
            self.engine
                .worker_verify_active_lease(run_id, worker_id, lease_epoch)?;
            self.engine
                .record_worker_presigned_put(run_id, &params.digest)?;
        } else if let Some(ref run_id) = params.run_id {
            self.require_run_project_access(auth, run_id, "presign blob upload for run")?;
            self.engine
                .record_worker_presigned_put(run_id, &params.digest)?;
        } else if let Some(scoped) = auth.project.as_deref() {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("project_scope_denied"),
                format!(
                    "token is scoped to project `{scoped}`; `blob.presign_put` requires a `run_id` belonging to `{scoped}`"
                ),
            ));
        }

        let ttl = params
            .ttl_secs
            .unwrap_or(DEFAULT_BLOB_PRESIGN_TTL_SECS)
            .clamp(1, MAX_BLOB_PRESIGN_TTL_SECS);
        let now_ms = now_epoch_ms();
        if let Some(s3) = self.engine.blobs().as_s3() {
            let signed = s3
                .presign_put(&params.digest, params.max_bytes, now_ms, ttl)
                .map_err(store_err)?;
            return Ok(BlobPresignResult {
                method: signed.method,
                url: signed.url,
                object_key: signed.object_key,
                expires_at_ms: signed.expires_at_ms,
            });
        }
        let base_url = self
            .public_base_url()
            .unwrap_or_else(|| "http://127.0.0.1".to_string());
        Ok(sign_local_blob_url(
            self.policy.keypair(),
            &base_url,
            LocalBlobOp::Put,
            &params.digest,
            params.max_bytes,
            now_ms,
            ttl,
        ))
    }

    fn handle_blob_presign_get(
        &self,
        auth: &AuthContext,
        params: &BlobPresignGetParams,
    ) -> Result<BlobPresignResult, ProtocolError> {
        let is_worker = auth.role == yunta_protocol::methods::Role::Worker;
        if is_worker
            || (params.run_id.is_some()
                && params.worker_id.is_some()
                && params.lease_epoch.is_some())
        {
            let run_id = params.run_id.as_ref().ok_or_else(|| {
                ProtocolError::invalid("missing_run_id", "worker presign_get requires `run_id`")
            })?;
            let worker_id = params.worker_id.as_deref().ok_or_else(|| {
                ProtocolError::invalid(
                    "missing_worker_id",
                    "worker presign_get requires `worker_id`",
                )
            })?;
            let lease_epoch = params.lease_epoch.ok_or_else(|| {
                ProtocolError::invalid(
                    "missing_lease_epoch",
                    "worker presign_get requires `lease_epoch`",
                )
            })?;
            enforce_worker_actor_binding(auth, worker_id)?;
            self.require_run_project_access(auth, run_id, "presign blob download for run")?;
            self.engine
                .worker_verify_active_lease(run_id, worker_id, lease_epoch)?;
            if !self
                .engine
                .is_object_scoped_to_run(run_id, &params.digest)?
            {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("blob_scope_denied"),
                    format!("blob `{}` is not scoped to run `{}`", params.digest, run_id),
                ));
            }
        } else if let Some(ref run_id) = params.run_id {
            self.require_run_project_access(auth, run_id, "presign blob download for run")?;
            if auth.project.is_some()
                && !self
                    .engine
                    .is_object_scoped_to_run(run_id, &params.digest)?
            {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("blob_scope_denied"),
                    format!("blob `{}` is not scoped to run `{}`", params.digest, run_id),
                ));
            }
        } else if let Some(scoped) = auth.project.as_deref() {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("project_scope_denied"),
                format!(
                    "token is scoped to project `{scoped}`; `blob.presign_get` requires a `run_id` belonging to `{scoped}`"
                ),
            ));
        }

        let ttl = params
            .ttl_secs
            .unwrap_or(DEFAULT_BLOB_PRESIGN_TTL_SECS)
            .clamp(1, MAX_BLOB_PRESIGN_TTL_SECS);
        let now_ms = now_epoch_ms();
        if let Some(s3) = self.engine.blobs().as_s3() {
            let signed = s3
                .presign_get(&params.digest, now_ms, ttl)
                .map_err(store_err)?;
            return Ok(BlobPresignResult {
                method: signed.method,
                url: signed.url,
                object_key: signed.object_key,
                expires_at_ms: signed.expires_at_ms,
            });
        }
        let base_url = self
            .public_base_url()
            .unwrap_or_else(|| "http://127.0.0.1".to_string());
        Ok(sign_local_blob_url(
            self.policy.keypair(),
            &base_url,
            LocalBlobOp::Get,
            &params.digest,
            MAX_LOCAL_BLOB_UPLOAD_BYTES,
            now_ms,
            ttl,
        ))
    }

    fn workflow_store_for_project(
        &self,
        project: &str,
    ) -> Result<Arc<yunta_engine::workflows::WorkflowStore>, ProtocolError> {
        let root = self
            .engine
            .store_arc()
            .get_project(project)
            .map_err(store_err)?
            .ok_or_else(|| ProtocolError::not_found("project", project))?;
        if let Ok(mut cache) = self.other_project_stores.lock() {
            let store = cache.entry(project.to_string()).or_insert_with(|| {
                Arc::new(yunta_engine::workflows::WorkflowStore::new(
                    PathBuf::from(&root),
                    self.engine.person_root().to_path_buf(),
                ))
            });
            return Ok(Arc::clone(store));
        }
        Ok(Arc::new(yunta_engine::workflows::WorkflowStore::new(
            PathBuf::from(root),
            self.engine.person_root().to_path_buf(),
        )))
    }

    /// Puts the `yunta/verified` check of a finished run on its pull request, once for each
    /// receipt. The forge answers when it can, so this is done on a thread of its own: neither
    /// the call that drove the run nor any other request waits for it. A check the forge did not
    /// take is put again the next time the run is told of.
    fn publish_verified_check(&self, run: &yunta_protocol::views::RunView) {
        if run.status != RunStatus::Finished || run.head_commit.is_empty() {
            return;
        }
        let (Some(pull_request), Some(receipt)) = (&run.pull_request, &run.receipt) else {
            return;
        };
        let Ok(engine) = self.engine_for_run(&run.id) else {
            return;
        };
        let checks = self.checks_put.lock();
        if !checks.is_ok_and(|mut checks| checks.is_new(&run.id, receipt)) {
            return;
        }
        let (run_id, number) = (run.id.clone(), pull_request.number);
        let check = CommitCheckSpec {
            sha: run.head_commit.clone(),
            context: "yunta/verified".to_string(),
            state: "success".to_string(),
            description: format!("Verified receipt {receipt} for {}", run.workflow),
            workflow_digest: String::new(),
            receipt_digest: receipt.as_str().to_string(),
        };
        let checks_put = Arc::clone(&self.checks_put);
        tokio::task::spawn_blocking(move || {
            if put_verified_check(&engine, &run_id, number, check) {
                return;
            }
            if let Ok(mut checks) = checks_put.lock() {
                checks.forget(&run_id);
            }
        });
    }

    async fn try_load_remote_workflow_draft_view(
        &self,
        target_engine: &yunta_engine::engine::Engine,
        project_id: &str,
        workflow_name: &str,
    ) -> Result<Option<yunta_protocol::views::WorkflowSourceView>, ProtocolError> {
        let store = self.engine.store_arc();
        let Some(draft) = store
            .get_workflow_draft_pr(project_id, workflow_name)
            .map_err(store_err)?
        else {
            return Ok(None);
        };
        let forge = target_engine.forge_arc();
        let git = target_engine.workspace().git().clone();
        let repo_root = target_engine.project_root().to_path_buf();
        let remote = target_engine.load_config().run.forge.remote.clone();
        let remote_auth = target_engine.remote_git_auth();
        let wf_name = workflow_name.to_string();
        tokio::task::spawn_blocking(move || {
            load_remote_workflow_draft_view_sync(
                &forge,
                &git,
                &repo_root,
                &remote,
                &remote_auth,
                &wf_name,
                &draft,
            )
        })
        .await
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("forge"), e.to_string()))?
    }

    async fn open_or_update_workflow_draft_pr(
        &self,
        target_engine: &yunta_engine::engine::Engine,
        project_id: &str,
        workflow_name: &str,
        source: &str,
        expected: &ExpectedRevision,
    ) -> Result<String, ProtocolError> {
        /// Durable mutation lease duration (`30 s`) serializing remote workflow draft PR edits
        /// across Control Plane pods before external forge mutations execute.
        const WORKFLOW_DRAFT_LOCK_MS: i64 = 30_000;
        /// Renewal cadence fraction (`1/3` of lock TTL) for background draft lock heartbeats.
        const WORKFLOW_DRAFT_RENEWAL_DIVISOR: i64 = 3;

        let lock_key = (project_id.to_string(), workflow_name.to_string());
        let lock_arc = {
            let mut locks = self.workflow_draft_locks.lock().map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("lock"),
                    "workflow draft lock map poisoned",
                )
            })?;
            locks.retain(|k, v| k == &lock_key || Arc::strong_count(v) > 1);
            Arc::clone(
                locks
                    .entry(lock_key)
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        let _draft_guard = lock_arc.lock().await;

        let store = self.engine.store_arc();
        let durable_lock_key = format!("workflow-draft:{project_id}:{workflow_name}");
        let lock_holder = random_draft_lease_holder_id()?;
        let acquired = store
            .try_acquire_merge_queue_reconcile_lock(
                &durable_lock_key,
                &lock_holder,
                now_epoch_ms(),
                WORKFLOW_DRAFT_LOCK_MS,
            )
            .map_err(store_err)?;
        if !acquired {
            return Err(ProtocolError::conflict(
                "workflow_draft_busy",
                json!({ "workflow": workflow_name }),
                "another save is currently updating this workflow draft; retry shortly",
            ));
        }
        let renew_ms = (WORKFLOW_DRAFT_LOCK_MS / WORKFLOW_DRAFT_RENEWAL_DIVISOR).max(1_000);
        let (renew_tx, mut renew_rx) = tokio::sync::watch::channel(false);
        let lease_lost = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let renew_store = Arc::clone(&store);
        let renew_key = durable_lock_key.clone();
        let renew_holder = lock_holder.clone();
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
                        let still_held = renew_store
                            .try_acquire_merge_queue_reconcile_lock(
                                &renew_key,
                                &renew_holder,
                                now_epoch_ms(),
                                WORKFLOW_DRAFT_LOCK_MS,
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
        struct DurableDraftLockGuard {
            store: Arc<yunta_store::backend::ControlStore>,
            key: String,
            holder: String,
            renew_tx: tokio::sync::watch::Sender<bool>,
        }
        impl Drop for DurableDraftLockGuard {
            fn drop(&mut self) {
                // best-effort: stop draft lease renewal heartbeat task on exit.
                let _ = self.renew_tx.send(true);
                // best-effort: release durable workflow draft lock when save completes or errors.
                let _ = self
                    .store
                    .release_merge_queue_reconcile_lock(&self.key, &self.holder);
            }
        }
        let _durable_guard = DurableDraftLockGuard {
            store: Arc::clone(&store),
            key: durable_lock_key.clone(),
            holder: lock_holder.clone(),
            renew_tx,
        };
        let check_draft_lock = || -> Result<(), ProtocolError> {
            let still_held = !lease_lost.load(std::sync::atomic::Ordering::Acquire)
                && store
                    .is_merge_queue_reconcile_lock_held(
                        &durable_lock_key,
                        &lock_holder,
                        now_epoch_ms(),
                    )
                    .map_err(store_err)?;
            if !still_held {
                return Err(ProtocolError::conflict(
                    "workflow_draft_busy",
                    json!({ "workflow": workflow_name }),
                    "workflow draft mutation lease expired before completion; reload and retry save",
                ));
            }
            Ok(())
        };

        let mut existing_draft = store
            .get_workflow_draft_pr(project_id, workflow_name)
            .map_err(store_err)?;
        let forge = target_engine.forge_arc();
        if let Some(ref draft) = existing_draft {
            let pr_num = draft.pr_number;
            let forge_check = Arc::clone(&forge);
            let live_res =
                tokio::task::spawn_blocking(move || forge_check.get_pull_request(pr_num))
                    .await
                    .map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("forge"), e.to_string())
                    })?;
            check_draft_lock()?;
            match live_res {
                Ok(live_pr)
                    if matches!(
                        live_pr.state,
                        yunta_forge::port::PullRequestState::Closed
                            | yunta_forge::port::PullRequestState::Merged
                    ) =>
                {
                    let retired = store
                        .delete_workflow_draft_pr_if_revision(
                            project_id,
                            workflow_name,
                            &draft.revision,
                        )
                        .map_err(store_err)?;
                    if !retired {
                        let found = store
                            .get_workflow_draft_pr(project_id, workflow_name)
                            .ok()
                            .flatten()
                            .map(|d| d.revision);
                        return Err(ProtocolError::conflict(
                            "stale_revision",
                            json!({ "found": found }),
                            "workflow draft pull request changed concurrently; reload and retry save",
                        ));
                    }
                    existing_draft = None;
                }
                Ok(_) => {}
                Err(yunta_forge::port::ForgeError::NotFound { .. }) => {
                    let retired = store
                        .delete_workflow_draft_pr_if_revision(
                            project_id,
                            workflow_name,
                            &draft.revision,
                        )
                        .map_err(store_err)?;
                    if !retired {
                        let found = store
                            .get_workflow_draft_pr(project_id, workflow_name)
                            .ok()
                            .flatten()
                            .map(|d| d.revision);
                        return Err(ProtocolError::conflict(
                            "stale_revision",
                            json!({ "found": found }),
                            "workflow draft pull request changed concurrently; reload and retry save",
                        ));
                    }
                    existing_draft = None;
                }
                Err(err) => {
                    return Err(ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some("forge"),
                        err.to_string(),
                    ));
                }
            }
        }

        let current_rev = if let Some(ref draft) = existing_draft {
            if draft.revision.is_empty() {
                Some(format!("draft-pr#{}", draft.pr_number))
            } else {
                Some(draft.revision.clone())
            }
        } else {
            target_engine
                .workflows()
                .get_scoped(workflow_name, Some(WorkflowPlace::Project), false)
                .ok()
                .map(|(v, _)| v.revision)
        };
        match (expected, current_rev.as_deref()) {
            (ExpectedRevision::Absent, None) => {}
            (ExpectedRevision::Absent, Some(found)) => {
                return Err(ProtocolError::conflict(
                    "already_exists",
                    json!({ "found": found }),
                    format!(
                        "workflow `{workflow_name}` already exists; pass `expected` revision `{found}`"
                    ),
                ));
            }
            (ExpectedRevision::Revision { sha256 }, Some(found)) if sha256 == found => {}
            (ExpectedRevision::Revision { .. }, found) => {
                return Err(ProtocolError::conflict(
                    "stale_revision",
                    json!({ "found": found }),
                    "workflow changed since last load; reload and retry save",
                ));
            }
        }

        check_draft_lock()?;
        let branch = existing_draft.as_ref().map_or_else(
            || format!("yunta/workflow/{workflow_name}"),
            |d| d.branch_name.clone(),
        );
        let expected_draft_head_sha = existing_draft
            .as_ref()
            .map(|d| d.head_sha.trim().to_string())
            .filter(|s| !s.is_empty());
        let pending_draft_head_sha = existing_draft
            .as_ref()
            .map(|d| d.pending_head_sha.trim().to_string())
            .filter(|s| !s.is_empty());
        let base_branch = target_engine.resolve_default_base_branch_async(None).await;
        let commit_spec = WorkflowDraftCommitSpec {
            git: target_engine.workspace().git().clone(),
            repo_root: target_engine.project_root().to_path_buf(),
            remote: target_engine.load_config().run.forge.remote.clone(),
            remote_auth: target_engine.remote_git_auth(),
            workflow_name: workflow_name.to_string(),
            branch: branch.clone(),
            base_branch: base_branch.clone(),
            expected_draft_head_sha,
            pending_draft_head_sha,
            source: source.to_string(),
            store: Arc::clone(&store),
            lock_key: durable_lock_key.clone(),
            lock_holder: lock_holder.clone(),
            lease_lost: Arc::clone(&lease_lost),
            existing_draft: existing_draft.clone(),
        };
        let published_commit_sha = tokio::task::spawn_blocking(move || {
            publish_workflow_draft_branch_commit_sync(&commit_spec)
        })
        .await
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("git"), e.to_string()))??;

        check_draft_lock()?;
        let title = format!("Update workflow `{workflow_name}`");
        let body = format!(
            "Draft pull request proposing changes to `.yunta/workflows/{workflow_name}.yaml`.\n\n```yaml\n{source}\n```"
        );
        let content_digest = yunta_engine::engine::Engine::digest_hex(source.as_bytes());
        let short_sha: String = content_digest.chars().take(12).collect();
        let persisted_head_sha = published_commit_sha.clone().unwrap_or_default();
        let head_sha = published_commit_sha.unwrap_or(content_digest);
        let existing_num = existing_draft.as_ref().map(|d| d.pr_number);

        let pr = if let Some(num) = existing_num {
            let title_owned = title.clone();
            let body_owned = body.clone();
            let head_sha_owned = head_sha.clone();
            let forge_upd = Arc::clone(&forge);
            tokio::task::spawn_blocking(move || {
                forge_upd.update_pull_request(
                    num,
                    Some(&title_owned),
                    Some(&body_owned),
                    Some(&head_sha_owned),
                )
            })
            .await
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("forge"), e.to_string()))?
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("forge"), e.to_string()))?
        } else {
            let branch_for_pr = branch.clone();
            let head_sha_owned = head_sha.clone();
            let forge_open = Arc::clone(&forge);
            tokio::task::spawn_blocking(move || {
                forge_open.open_pull_request(
                    &PullRequestSpec {
                        head_branch: branch_for_pr,
                        base_branch,
                        title,
                        body,
                        draft: true,
                    },
                    &head_sha_owned,
                )
            })
            .await
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("forge"), e.to_string()))?
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("forge"), e.to_string()))?
        };
        check_draft_lock()?;
        let rev = format!("draft-pr#{}:{short_sha}", pr.number);
        let expected_db_rev = existing_draft.as_ref().map(|d| d.revision.as_str());
        let draft_row = yunta_store::server_state::PersistedWorkflowDraftPr {
            project_id: project_id.to_string(),
            workflow_name: workflow_name.to_string(),
            branch_name: branch,
            pr_number: pr.number,
            revision: rev.clone(),
            head_sha: persisted_head_sha,
            pending_head_sha: String::new(),
            updated_at_ms: now_epoch_ms(),
        };
        let saved = store
            .cas_upsert_workflow_draft_pr(&draft_row, expected_db_rev)
            .map_err(store_err)?;
        drop(_durable_guard);
        // best-effort: await cancellation of draft lock renewal task.
        let _ = renew_task.await;
        if !saved {
            let found = store
                .get_workflow_draft_pr(project_id, workflow_name)
                .ok()
                .flatten()
                .map(|d| d.revision);
            return Err(ProtocolError::conflict(
                "stale_revision",
                json!({ "found": found }),
                "workflow draft pull request changed concurrently; reload and retry save",
            ));
        }
        Ok(rev)
    }

    /// Handles `ingestion.submit`, folding the allowed audit record into the atomic ingestion
    /// transaction to avoid a second serial SQLite/PostgreSQL commit round-trip. It answers once
    /// the run exists: whoever sends a work item, such as a webhook, does not wait for an agent.
    async fn dispatch_ingestion_submit(
        &self,
        params: serde_json::Value,
        surface: Surface,
        auth: &AuthContext,
        local_ctx: Option<&LocalProjectContext>,
        audit_row: Option<(i64, String, String, String)>,
    ) -> Result<Answer, ProtocolError> {
        let mut p: IngestionSubmitParams = parse_params(params)?;
        let actor = Actor::person(&auth.actor_id, surface);
        let active_policy = self.policy.active_policy();
        let ingest_actor = self.resolve_ingestion_actor(auth, actor, &p.envelope)?;
        let catalog = self.catalog()?;
        if p.envelope.target.work_item.is_some()
            || p.envelope.fingerprint.starts_with("workspace:")
            || p.envelope.source == yunta_domain::ingestion::WorkItemSource::Workspace
            || (p.envelope.source == yunta_domain::ingestion::WorkItemSource::Slack
                && (catalog.revision > 0
                    || auth.role != yunta_protocol::methods::Role::BridgeRelay))
        {
            return Err(workspaces::denied());
        }
        let target_proj_trimmed = p.envelope.target.project_id.trim().to_string();
        p.envelope.target.project_id = target_proj_trimmed.clone();
        let scoped_project = auth.project.as_deref();
        if let Some(scoped) = scoped_project {
            if !target_proj_trimmed.is_empty()
                && target_proj_trimmed != "default"
                && target_proj_trimmed != scoped
            {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("project_scope_denied"),
                    format!(
                        "token is scoped to project `{scoped}`; cannot submit ingestion for `{target_proj_trimmed}`"
                    ),
                ));
            }
            if target_proj_trimmed.is_empty() || target_proj_trimmed == "default" {
                p.envelope.target.project_id = scoped.to_string();
            }
        }
        let effective_target = p.envelope.target.project_id.trim();
        let local_routed = !auth.remote
            && scoped_project.is_none()
            && local_ctx.is_some()
            && (effective_target.is_empty() || effective_target == "default");
        let explicit_non_default = !effective_target.is_empty() && effective_target != "default";
        let needs_routing_or_policy = catalog.revision > 0
            || p.envelope.target.workspace.is_some()
            || active_policy.is_some()
            || self.has_non_default_projects.load(Ordering::Acquire)
            || scoped_project.is_some()
            || explicit_non_default
            || local_routed;
        let (engine, admitted) = if !needs_routing_or_policy {
            let engine = self.active_default_engine();
            let admitted = engine
                .admit_work_item(&p, None, &ingest_actor, None, None, audit_row, !auth.remote)
                .await?;
            (engine, admitted)
        } else {
            let (base_project_id, root_engine) = if let Some(scoped) = scoped_project {
                (scoped.to_string(), self.engine_for_project(scoped)?)
            } else if local_routed {
                self.resolve_request_project_engine(auth, local_ctx, true)?
            } else {
                ("default".to_string(), self.active_default_engine())
            };
            if local_routed && base_project_id != "default" {
                p.envelope.target.project_id = base_project_id;
            }
            let allow_person = !auth.remote;
            let is_remote = auth.remote;
            let (resolved_project, resolved_wf, resolved_prio, resolved_inputs) = if catalog
                .revision
                > 0
            {
                let mut principal = auth.clone();
                if auth.role == yunta_protocol::methods::Role::BridgeRelay {
                    if !matches!(
                        p.envelope.source,
                        yunta_domain::ingestion::WorkItemSource::Github
                            | yunta_domain::ingestion::WorkItemSource::Jira
                    ) || ingest_actor.relayed_by.is_none()
                    {
                        return Err(workspaces::denied());
                    }
                    principal.actor_id = ingest_actor.id.clone();
                    principal.groups.clear();
                    p.envelope.content_trust =
                        yunta_domain::ingestion::ContentTrust::ExternalUntrusted;
                }
                let routed = self.resolve_workspace_ingestion(
                    &catalog,
                    &principal,
                    scoped_project,
                    &p.envelope,
                    BTreeMap::new(),
                )?;
                p.envelope.target.workspace = routed.workspace;
                p.envelope.target.project_id = routed.project_id.clone();
                if !routed.workflow.trim().is_empty() {
                    p.envelope.target.workflow = routed.workflow.clone();
                }
                p.envelope.target.priority = routed.priority;
                (
                    routed.project_id,
                    routed.workflow,
                    routed.priority,
                    yunta_domain::ingestion::IngestionInputBindings::Literals(routed.input_map),
                )
            } else {
                let env_for_route = p.envelope.clone();
                let route_engine = Arc::clone(&root_engine);
                let resolved = tokio::task::spawn_blocking(move || {
                    let report = route_engine.load_config_report_scoped(allow_person);
                    yunta_engine::engine::Engine::resolve_envelope_with_config(
                        &report.effective,
                        &env_for_route,
                    )
                })
                .await
                .map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("runtime"), e.to_string())
                })?;
                if let Some(scoped) = scoped_project {
                    if resolved.0 != scoped {
                        return Err(ProtocolError::new(
                                ErrorCode::Forbidden,
                                Some("project_scope_denied"),
                                format!(
                                    "token is scoped to project `{scoped}`; ingestion route resolved to `{}`",
                                    resolved.0
                                ),
                            ));
                    }
                }
                if p.envelope.target.workspace.is_some() {
                    return Err(workspaces::denied());
                }
                (
                    resolved.0,
                    resolved.1,
                    resolved.2,
                    yunta_domain::ingestion::IngestionInputBindings::Expressions(resolved.3),
                )
            };
            let target_engine = self.engine_for_project(&resolved_project)?;
            let same_engine = target_engine.project_root() == root_engine.project_root();
            if !same_engine {
                p.envelope.target.project_id = resolved_project.clone();
                if !resolved_wf.trim().is_empty() {
                    p.envelope.target.workflow = resolved_wf.clone();
                }
                p.envelope.target.priority = resolved_prio;
            }
            let target_clone = Arc::clone(&target_engine);
            let target_validated = tokio::task::spawn_blocking(move || {
                let rep = target_clone.validate_config_for_start(allow_person, is_remote)?;
                Ok::<_, ProtocolError>(yunta_engine::engine::PreloadedStartConfig {
                    config: rep.effective,
                    revision: rep.revision,
                    project_raw_bytes: rep.project_raw_bytes,
                })
            })
            .await
            .map_err(|e| {
                ProtocolError::new(ErrorCode::Internal, Some("runtime"), e.to_string())
            })??;
            let live_policy = target_engine
                .active_policy()
                .or_else(|| self.policy.active_policy());
            let ingested = RunRequest {
                workflow: resolved_wf.trim().to_owned(),
                ..RunRequest::default()
            };
            self.check_unattended_start(
                &resolved_project,
                &target_engine,
                &target_validated.config,
                &ingested,
                !auth.remote,
                auth.remote,
            )
            .await?;
            let preloaded = Some(target_validated);
            let resolved_route = yunta_engine::engine::ResolvedIngestionRoute {
                project_id: resolved_project,
                workflow: resolved_wf,
                inputs: resolved_inputs,
            };
            let admitted = target_engine
                .admit_work_item(
                    &p,
                    live_policy.as_ref(),
                    &ingest_actor,
                    preloaded,
                    Some(resolved_route),
                    audit_row,
                    !auth.remote,
                )
                .await?;
            (target_engine, admitted)
        };
        if let Some(run_id) = &admitted.to_drive {
            self.drive_on(&engine, run_id, ingest_actor, auth.remote, true)
                .await?;
        }
        let answer = admitted.answer;
        if let Some(id) = &answer.run_id {
            self.link_ingestion(&catalog, &p.envelope, id)?;
        }
        if answer.accepted {
            self.outbox.notify_deliveries();
        }
        to_val(answer)
    }

    /// Resolves the initiating [`Actor`] for `ingestion.submit` when submitted by a
    /// `bridge_relay` token, mapping `trigger_actor.external_account_id` through
    /// `identity_mappings` so `run_starters` and `RunCreated.actor` record the human
    /// initiator rather than the relay service account.
    fn resolve_ingestion_actor(
        &self,
        auth: &AuthContext,
        actor: Actor,
        envelope: &yunta_domain::ingestion::WorkItemEnvelope,
    ) -> Result<Actor, ProtocolError> {
        if auth.role != yunta_protocol::methods::Role::BridgeRelay {
            return Ok(actor);
        }
        let ext_id = envelope.trigger_actor.external_account_id.trim();
        if ext_id.is_empty() {
            return Ok(actor);
        }
        let provider = match envelope.source {
            yunta_domain::ingestion::WorkItemSource::Schedule => {
                if envelope.fingerprint.starts_with("slack:")
                    || envelope.external_id.starts_with("slack:")
                    || envelope
                        .callback
                        .as_ref()
                        .is_some_and(|c| c.bridge.to_ascii_lowercase().contains("slack"))
                {
                    "slack"
                } else if envelope.fingerprint.starts_with("github:")
                    || envelope
                        .callback
                        .as_ref()
                        .is_some_and(|c| c.bridge.to_ascii_lowercase().contains("github"))
                {
                    "github"
                } else if envelope.fingerprint.starts_with("jira:")
                    || envelope
                        .callback
                        .as_ref()
                        .is_some_and(|c| c.bridge.to_ascii_lowercase().contains("jira"))
                {
                    "jira"
                } else {
                    envelope.source.as_str()
                }
            }
            other => other.as_str(),
        };
        let resolved_id = match self.engine.resolve_identity_mapping(provider, ext_id)? {
            Some(oidc_subject) => oidc_subject,
            None => format!("{provider}:{ext_id}"),
        };
        Ok(Actor {
            kind: ActorKind::Person,
            id: resolved_id,
            via: Surface::Bridge,
            relayed_by: Some(auth.actor_id.clone()),
        })
    }

    /// Validates `bridge_relay` delegated-actor rules on human-triggered mutations WITHOUT
    /// consuming `webhook_event_id` yet: only `Role::BridgeRelay` may supply `delegated_actor`,
    /// and `Role::BridgeRelay` cannot act as itself and must carry a `DelegatedActor` verified
    /// against `policy.trusted_identity_mapping` and `identity_mappings`.
    ///
    /// Callers must validate target authorization, approver policy, and mutation preconditions
    /// before calling [`Self::commit_delegated_approval_replay`] so invalid or unauthorized
    /// requests never burn a `webhook_event_id`.
    fn prepare_delegated_bridge_actor(
        &self,
        auth: &AuthContext,
        actor: Actor,
        delegated: Option<&DelegatedActor>,
    ) -> Result<(Actor, String, Option<DelegatedReplay>), ProtocolError> {
        if let Some(da) = delegated {
            if auth.role != yunta_protocol::methods::Role::BridgeRelay {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("delegated_actor_bridge_only"),
                    "only `bridge_relay` callers may supply `delegated_actor`",
                ));
            }
            let provider = da.provider.trim();
            let external_account_id = da.external_account_id.trim();
            let webhook_event_id = da.webhook_event_id.trim();
            if provider.is_empty() || external_account_id.is_empty() || webhook_event_id.is_empty()
            {
                return Err(ProtocolError::invalid(
                    "invalid_delegated_actor",
                    "delegated_actor requires non-empty provider, external_account_id, and webhook_event_id",
                ));
            }
            let active_policy = self.policy.active_policy();
            if !active_policy
                .as_ref()
                .is_some_and(|pol| pol.trusted_identity_mapping)
            {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("trusted_identity_mapping"),
                    "delegated bridge actions require `policy.trusted_identity_mapping: true`",
                ));
            }
            let Some(oidc_subject) = self
                .engine
                .resolve_identity_mapping(provider, external_account_id)?
            else {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("unmapped_bridge_actor"),
                    format!(
                        "external account `{external_account_id}` on `{provider}` is not mapped in `identity_mappings`"
                    ),
                ));
            };
            let replay = DelegatedReplay {
                provider: provider.to_string(),
                webhook_event_id: webhook_event_id.to_string(),
                replay_key: format!("{}:{webhook_event_id}", provider.to_ascii_lowercase()),
            };
            return Ok((
                Actor {
                    kind: ActorKind::Person,
                    id: oidc_subject.clone(),
                    via: Surface::Bridge,
                    relayed_by: Some(auth.actor_id.clone()),
                },
                oidc_subject,
                Some(replay),
            ));
        }
        if auth.role == yunta_protocol::methods::Role::BridgeRelay {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("bridge_delegated_actor_required"),
                "bridge_relay must supply `delegated_actor` and cannot approve or mutate runs as itself",
            ));
        }
        Ok((actor, auth.actor_id.clone(), None))
    }

    fn check_delegated_replay_not_seen(
        &self,
        replay: Option<&DelegatedReplay>,
    ) -> Result<(), ProtocolError> {
        let Some(r) = replay else {
            return Ok(());
        };
        if self.engine.has_delegated_approval(&r.replay_key)? {
            return Err(ProtocolError::conflict(
                "delegated_approval_replay",
                json!({
                    "webhook_event_id": r.webhook_event_id,
                    "provider": r.provider,
                }),
                "delegated bridge webhook event was already processed",
            ));
        }
        Ok(())
    }

    fn commit_delegated_approval_replay(
        &self,
        replay: Option<&DelegatedReplay>,
    ) -> Result<(), ProtocolError> {
        let Some(r) = replay else {
            return Ok(());
        };
        let first_seen = self
            .engine
            .record_delegated_approval_once(&r.replay_key, now_epoch_ms())?;
        if !first_seen {
            return Err(ProtocolError::conflict(
                "delegated_approval_replay",
                json!({
                    "webhook_event_id": r.webhook_event_id,
                    "provider": r.provider,
                }),
                "delegated bridge webhook event was already processed",
            ));
        }
        Ok(())
    }

    /// Resolves who started `run_id` from durable `run_starters`, falling back
    /// to `RunCreated.actor.id` in the event log when absent.
    fn resolve_run_starter(&self, run_id: &RunId) -> Result<Option<String>, ProtocolError> {
        let persisted = self
            .engine
            .store_arc()
            .get_run_starter(run_id.as_str())
            .map_err(store_err)?;
        if persisted.is_some() {
            return Ok(persisted);
        }
        let events = self.engine.events_for_run(run_id)?;
        let from_log = events.into_iter().find_map(|ev| match ev.body {
            EventBody::RunCreated { .. } => Some(ev.actor.id),
            _ => None,
        });
        Ok(from_log)
    }

    /// Resolves the persisted spend-accounting project key for `run_id` from `run_starters`,
    /// falling back to `RunCreated.spend_project` and then `RunCreated.project` when non-placeholder.
    fn resolve_run_spend_project(&self, run_id: &RunId) -> Option<String> {
        if let Some(proj) = self
            .engine
            .store_arc()
            .get_run_project(run_id.as_str())
            .ok()?
        {
            return Some(yunta_domain::cluster::worker_project(Some(&proj)).to_owned());
        }
        let events = self.engine.events_for_run(run_id).ok()?;
        events.into_iter().find_map(|ev| match ev.body {
            EventBody::RunCreated {
                project,
                spend_project,
                ..
            } => {
                if let Some(sp) = spend_project
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(sp.to_string());
                }
                Some(yunta_domain::cluster::worker_project(Some(project.as_str())).to_owned())
            }
            _ => None,
        })
    }

    /// `status` with the project closest to each limit of the organization, of the ones `auth` may
    /// see. What is in progress counts the turns of this server alone.
    fn with_closest_projects(
        &self,
        auth: &AuthContext,
        status: PolicyStatusView,
    ) -> Result<PolicyStatusView, ProtocolError> {
        let catalog = self.catalog()?;
        let may_see = |project: &str| {
            let is_own = auth.project.as_deref().is_none_or(|own| own == project);
            is_own
                && (!catalog.restricted(auth)
                    || catalog.accessible(auth, project, yunta_domain::workspaces::Access::Read))
        };
        let mut in_progress = BTreeMap::<String, Used>::new();
        for (run, used) in self.engine.used_by_open_turns() {
            if let Some(project) = self.resolve_run_spend_project(&run) {
                let all = in_progress.entry(project).or_default();
                *all = all.plus(used);
            }
        }
        let now_ms = now_epoch_ms();
        let [today, this_month] = (self.policy).closest_to_a_limit(in_progress, may_see, now_ms)?;
        Ok(PolicyStatusView {
            today,
            this_month,
            ..status
        })
    }

    /// Inspects project (when `include_project` is true) and person (when `allow_person` is true)
    /// configuration files for prior starter pinned models so `migration.plan` / `migration.apply`
    /// can offer lossless upgrades.
    async fn inspect_config_auto_model_migrations(
        &self,
        engine: &yunta_engine::engine::Engine,
        include_project: bool,
        allow_person: bool,
    ) -> Vec<PendingMigrationView> {
        let mut candidates = Vec::new();
        if include_project
            && !yunta_engine::workflows::is_unsafe_implicit_init_root(
                engine.project_root(),
                engine.person_root(),
                &engine.host_paths().home,
            )
        {
            if let Ok(safe_cfg) = yunta_engine::workflows::ensure_no_symlink_escape_under(
                engine.project_root(),
                &[".yunta", "config.yaml"],
            ) {
                candidates.push((
                    "config.project.auto_models",
                    safe_cfg,
                    ".yunta/config.yaml".to_string(),
                ));
            }
        }
        if allow_person {
            let person_path = engine.person_root().join("config.yaml");
            let target = person_path.display().to_string();
            candidates.push(("config.person.auto_models", person_path, target));
        }

        let mut items = Vec::new();
        for (id, path, target) in candidates {
            if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
                continue;
            }
            let Ok(bytes) = tokio::fs::read(&path).await else {
                continue;
            };
            let Ok(src) = String::from_utf8(bytes.clone()) else {
                continue;
            };
            let hits = yunta_domain::edit::detect_prior_starter_pinned_models(&src);
            if hits.is_empty() {
                continue;
            }
            let revision = yunta_engine::workflows::sha256_hex(&bytes);
            let preview_list = hits
                .iter()
                .map(|(runner, model)| format!("{runner} ({model})"))
                .collect::<Vec<_>>()
                .join(", ");
            let (model_noun, runner_noun) = if hits.len() == 1 {
                ("model", "runner")
            } else {
                ("models", "runners")
            };
            items.push(PendingMigrationView {
                id: id.to_string(),
                domain: MigrationDomain::ConfigYaml,
                severity: MigrationSeverity::Advisory,
                risk: MigrationRisk::UserFileEdit,
                target,
                summary: if id == "config.project.auto_models" {
                    yunta_engine::engine::starter_pin_warning(&preview_list)
                } else {
                    format!("Remove prior starter pinned {model_noun} from {} {runner_noun} to follow automatic provider defaults", hits.len())
                },
                preview: format!("remove pinned model keys: {preview_list}"),
                backup_path: None,
                reversible: true,
                expected_revision: Some(revision),
            });
        }
        items
    }

    /// The report `run.preflight` answers and `run.start` is refused by: the engine's report
    /// with its gateway step, then this server's run-start policy, which the engine does not
    /// hold, over the configuration the engine checked. The policy is not asked while the
    /// configuration does not load, which the report says already.
    async fn preflight_report(
        &self,
        project_id: &str,
        engine: &yunta_engine::engine::Engine,
        req: &RunRequest,
        followed: Option<&FollowedRun>,
        mode: PreflightMode,
        auth: &AuthContext,
    ) -> Result<PreflightReport, ProtocolError> {
        let yunta_engine::engine::CheckedPreflight {
            mut report,
            config,
            launches,
        } = engine
            .preflight_dialing_gateways(
                req,
                followed,
                mode,
                !auth.remote,
                auth.remote,
                Some(project_id),
            )
            .await?;
        let Some(cfg) = config else {
            return Ok(report);
        };
        if let Err(err) = self.policy.check_run_start_for_project_with_launches(
            project_id,
            &cfg,
            launches.as_deref(),
            auth.remote,
            now_epoch_ms(),
        ) {
            let rule = err.rule.unwrap_or_else(|| "policy".to_string());
            // A provider the policy refuses is reported already as the policy's refusal of
            // that provider's launch, under the same rule.
            let already_reported = report.issues.iter().any(|issue| {
                matches!(&issue.kind, PreflightIssueKind::PolicyDenied { rule: said } if said == &rule)
            });
            if !already_reported {
                let fix = if rule == PROJECT_LIMIT {
                    "wait until it starts again, or ask an organization administrator for a higher limit"
                } else {
                    "update runner/provider configuration or contact an organization administrator"
                };
                report.issues.push(PreflightIssue {
                    kind: PreflightIssueKind::PolicyDenied { rule },
                    message: err.fix,
                    fix: fix.to_string(),
                    remediation: None,
                });
            }
        }
        Ok(report)
    }

    /// This server's run-start policy for a run nobody watches start, over what `req` launches
    /// under `config`. The providers it reaches that never listed their models are asked first,
    /// so the start after it fixes the versions those lists give.
    pub(crate) async fn check_unattended_start(
        &self,
        project_id: &str,
        engine: &yunta_engine::engine::Engine,
        config: &yunta_domain::config::Config,
        req: &RunRequest,
        allow_person: bool,
        remote: bool,
    ) -> Result<(), ProtocolError> {
        engine
            .ask_for_models_of(req, config, allow_person, remote)
            .await;
        let launches = engine.launches_of(req, config, allow_person);
        self.policy.check_run_start_for_project_with_launches(
            project_id,
            config,
            launches.as_deref(),
            remote,
            now_epoch_ms(),
        )
    }

    /// Claims `(name, fire_at_ms)` idempotently and starts or queues the scheduled run honoring
    /// `ScheduleOverlap` (`skip`, `queue`, `allow`) and active organization policy. The daemon
    /// drives a run it started in a task of its own.
    pub async fn fire_schedule_slot(
        &self,
        name: &str,
        fire_at_ms: i64,
        actor: Actor,
        remote: bool,
    ) -> Result<ScheduleFireResult, ProtocolError> {
        self.fire_schedule_slot_scoped(name, fire_at_ms, actor, remote, None)
            .await
    }

    /// Variant of [`Self::fire_schedule_slot`] enforcing `allowed_project` atomically inside
    /// the database claim transaction so concurrent schedule ownership changes cannot cross
    /// tenant boundaries.
    pub async fn fire_schedule_slot_scoped(
        &self,
        name: &str,
        fire_at_ms: i64,
        actor: Actor,
        remote: bool,
        allowed_project: Option<&str>,
    ) -> Result<ScheduleFireResult, ProtocolError> {
        self.fire_schedule_slot_fenced(name, fire_at_ms, actor, remote, allowed_project, None)
            .await
    }

    async fn fire_schedule_slot_fenced(
        &self,
        name: &str,
        fire_at_ms: i64,
        actor: Actor,
        remote: bool,
        allowed_project: Option<&str>,
        expected_generation: Option<i64>,
    ) -> Result<ScheduleFireResult, ProtocolError> {
        let candidate_id = self.engine.allocate_run_id();
        match self.schedules.admit_slot_fenced(
            name,
            fire_at_ms,
            now_epoch_ms(),
            allowed_project,
            expected_generation,
            candidate_id.as_str(),
        )? {
            crate::schedules::AdmittedScheduleSlot::AlreadyClaimed => Ok(ScheduleFireResult {
                fired: false,
                skipped_reason: Some("already_fired".to_string()),
                run_id: None,
            }),
            crate::schedules::AdmittedScheduleSlot::Skipped => Ok(ScheduleFireResult {
                fired: false,
                skipped_reason: Some("overlap_skip".to_string()),
                run_id: None,
            }),
            crate::schedules::AdmittedScheduleSlot::Queued => Ok(ScheduleFireResult {
                fired: false,
                skipped_reason: Some("overlap_queued".to_string()),
                run_id: None,
            }),
            crate::schedules::AdmittedScheduleSlot::Reserved {
                entry,
                generation,
                run_id,
                queue_slot_id,
            } => {
                let reserved_run_id = RunId::parse(&run_id).map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("run_id"), e.to_string())
                })?;
                self.start_scheduled_run(
                    &entry,
                    generation,
                    fire_at_ms,
                    reserved_run_id,
                    Some(queue_slot_id),
                    actor,
                    remote,
                )
                .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_scheduled_run(
        &self,
        entry: &yunta_protocol::methods::ScheduleEntry,
        schedule_generation: i64,
        fire_at_ms: i64,
        reserved_run_id: RunId,
        queue_slot_id: Option<i64>,
        actor: Actor,
        remote: bool,
    ) -> Result<ScheduleFireResult, ProtocolError> {
        let project_id = entry
            .project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("default");
        let finish_err = |err: ProtocolError| -> ProtocolError {
            let permanent = !finds_no_place_yet(&err)
                && matches!(
                    err.code,
                    ErrorCode::NotFound
                        | ErrorCode::Forbidden
                        | ErrorCode::Invalid
                        | ErrorCode::Refused
                );
            let next_status = if permanent { "failed" } else { "queued" };
            let prune_slot = if permanent { queue_slot_id } else { None };
            // best-effort: atomically release overlap hold and prune permanently failed slot.
            let _ = self.schedules.complete_firing_atomic(
                &entry.name,
                fire_at_ms,
                None,
                next_status,
                prune_slot,
            );
            err
        };
        let target_eng = match self.engine_for_project(project_id) {
            Ok(eng) => eng,
            Err(err) => return Err(finish_err(err)),
        };
        let req = RunRequest {
            workspace: None,
            work_item: None,
            workflow: entry.workflow.clone(),
            request: Some(format!(
                "scheduled firing of `{}` at {fire_at_ms}",
                entry.name
            )),
            inputs: BTreeMap::new(),
            gates: BTreeMap::new(),
            ask_always: false,
            base: None,
            with_changes: false,
            runners: BTreeMap::new(),
            models: Vec::new(),
            idempotency_key: Some(format!(
                "{}schedule:{}:g{schedule_generation}@{fire_at_ms}",
                yunta_engine::engine::INTERNAL_IDEMPOTENCY_PREFIX,
                entry.name
            )),
            project: Some(project_id.to_string()),
            limit: WrittenLimit::default(),
        };
        let cfg = target_eng.load_config();
        if let Err(err) = self
            .check_unattended_start(project_id, &target_eng, &cfg, &req, !remote, remote)
            .await
        {
            return Err(finish_err(err));
        }
        let admission = target_eng
            .admit_scheduled_run(
                &req,
                Some(project_id),
                actor.clone(),
                !remote,
                reserved_run_id,
            )
            .await
            .map_err(finish_err)?;
        let run_id = match &admission {
            Admission::Created(run_id) => run_id.clone(),
            Admission::AlreadyStarted(run) => run.id.clone(),
        };
        // best-effort: atomically mark firing started and prune its recovery queue slot.
        let _ = self.schedules.complete_firing_atomic(
            &entry.name,
            fire_at_ms,
            Some(run_id.as_str()),
            "started",
            queue_slot_id,
        );
        match admission {
            Admission::Created(_) => {
                self.drive_on(&target_eng, &run_id, actor, remote, true)
                    .await?;
            }
            Admission::AlreadyStarted(run) => self.tell_after_a_drive(&run, remote),
        }
        Ok(ScheduleFireResult {
            fired: true,
            skipped_reason: None,
            run_id: Some(run_id),
        })
    }

    /// Evaluates queued overlap slots and due cron schedules at `now_ms`, starting runs
    /// according to each schedule's `catchup` (`skip` or `once`) and `overlap` policy.
    /// Returns the count of newly started scheduled runs.
    pub async fn tick_schedules_at(&self, now_ms: i64) -> usize {
        let mut started = 0usize;
        let is_remote = self.is_remote_server.load(Ordering::Acquire);

        // 1. Drain any pending or deferred `schedule_queue` slots (including crash-recovered
        //    immediate firings) while atomically enforcing project ownership, generation,
        //    overlap exclusion, and exactly-once `RunId` reservation in `schedule_firings`.
        if let Ok(queued) = self.schedules.list_queued_slots() {
            for slot in queued {
                let Ok(maybe_entry) = self.schedules.get_with_generation(&slot.schedule_name)
                else {
                    continue;
                };
                let Some((entry, owner_project, current_generation)) = maybe_entry else {
                    // best-effort: prune queued slot for removed or corrupt schedule.
                    let _ = self.schedules.delete_queued_slot(slot.id);
                    continue;
                };
                if owner_project != slot.project_id
                    || current_generation != slot.schedule_generation
                {
                    tracing::warn!(
                        schedule = %slot.schedule_name,
                        slot_id = slot.id,
                        fire_at_ms = slot.fire_at_ms,
                        slot_project = %slot.project_id,
                        owner_project = %owner_project,
                        slot_generation = slot.schedule_generation,
                        current_generation = current_generation,
                        "discarding deferred schedule queue slot with mismatched or unverified pre-migration ownership"
                    );
                    // best-effort: discard stale or unverified deferred slot.
                    let _ = self.schedules.delete_queued_slot(slot.id);
                    continue;
                }
                let candidate_id = self.engine.allocate_run_id();
                let reserved_id = match self.schedules.reserve_deferred_firing(
                    slot.id,
                    &slot.schedule_name,
                    &owner_project,
                    current_generation,
                    slot.fire_at_ms,
                    candidate_id.as_str(),
                ) {
                    Ok(yunta_store::server_state::DeferredScheduleReservation::Reserved(rid)) => {
                        match RunId::parse(&rid) {
                            Ok(parsed) => parsed,
                            Err(_) => continue,
                        }
                    }
                    Ok(
                        yunta_store::server_state::DeferredScheduleReservation::AlreadyStarted(_)
                        | yunta_store::server_state::DeferredScheduleReservation::Busy
                        | yunta_store::server_state::DeferredScheduleReservation::Stale,
                    )
                    | Err(_) => continue,
                };
                if let Ok(res) = self
                    .start_scheduled_run(
                        &entry,
                        current_generation,
                        slot.fire_at_ms,
                        reserved_id,
                        Some(slot.id),
                        Actor::schedule(&entry.name),
                        is_remote,
                    )
                    .await
                {
                    if res.fired {
                        started += 1;
                    }
                }
            }
        }

        // 2. Evaluate all registered cron schedules at `now_ms`, passing the listed owning
        //    project and generation into the transactional claim so concurrent project
        //    reassignment can never start the new project's workflow on the prior owner's slot.
        let Ok(entries) = self.schedules.list_with_generation() else {
            return started;
        };
        let current_minute_start = now_ms.div_euclid(MILLIS_PER_MINUTE) * MILLIS_PER_MINUTE;
        let current_minute_before = current_minute_start.saturating_sub(1);
        for (entry, owner_project, generation) in entries {
            let Ok(cron) = CronSchedule::parse(&entry.cron) else {
                continue;
            };
            let due_slot = match entry.catchup {
                ScheduleCatchup::Skip => {
                    let from_exclusive =
                        entry.last_fired_ms.map_or(current_minute_before, |last| {
                            last.max(current_minute_before)
                        });
                    cron.latest_slot_between(from_exclusive, now_ms)
                }
                ScheduleCatchup::Once => {
                    let from_exclusive = entry.last_fired_ms.unwrap_or(current_minute_before);
                    cron.latest_slot_between(from_exclusive, now_ms)
                }
            };
            if let Some(slot_ms) = due_slot {
                if let Ok(res) = self
                    .fire_schedule_slot_fenced(
                        &entry.name,
                        slot_ms,
                        Actor::schedule(&entry.name),
                        is_remote,
                        Some(owner_project.as_str()),
                        Some(generation),
                    )
                    .await
                {
                    if res.fired {
                        started += 1;
                    }
                }
            }
        }

        started
    }

    /// Spawns the daemon's background work: the HTTP webhook delivery worker, and each kind of
    /// round in a task of its own, so one that waits holds up none of the others. The rounds are
    /// the cron schedules, the deadlines of open gates, the forge's answers, the PR-only merge
    /// queue and the multi-repository initiatives. All of it is bound cleanly to
    /// [`Self::subscribe_shutdown`] and gated on [`Self::is_active_leader`] so Standby Control
    /// Plane replicas never duplicate side effects. The prices of the models are kept fresh by each
    /// daemon for itself, whether it leads or not.
    pub fn spawn_background_workers(
        self: &Arc<Self>,
        webhook_cfg: WebhookWorkerConfig,
        ca_bundle: &yunta_engine::trust::DaemonCaBundle,
        schedule_poll: Duration,
    ) -> Result<Vec<tokio::task::JoinHandle<()>>, ProtocolError> {
        *self
            .daemon_trust
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = ca_bundle.clone();
        let mut handles = Vec::new();
        let wh_disp = Arc::clone(self);
        let wh_handle = self.outbox.spawn_delivery_worker_with_gate(
            webhook_cfg,
            ca_bundle,
            self.subscribe_shutdown(),
            Arc::new(move || wh_disp.is_active_leader()),
        )?;
        handles.push(wh_handle);

        let every = schedule_poll.max(Duration::from_millis(50));
        handles.extend([
            self.spawn_rounds(every, |daemon| async move {
                daemon.tick_schedules_at(now_epoch_ms()).await;
            }),
            self.spawn_rounds(every, |daemon| async move {
                daemon.tick_expired_decisions_at(now_epoch_ms()).await;
            }),
            self.spawn_rounds(every, |daemon| async move {
                daemon.tick_external_forge_gates().await;
            }),
            self.spawn_rounds(every, |daemon| async move {
                daemon.tick_merge_queue_once().await;
            }),
            self.spawn_rounds(every, |daemon| async move {
                daemon.tick_initiatives().await;
            }),
        ]);
        let (prices, mut shutdown_rx) = (self.engine.price_feed(), self.subscribe_shutdown());
        handles.push(tokio::spawn(async move {
            tokio::select! {
                _ = shutdown_rx.recv() => {}
                () = prices.keep_fresh() => {}
            }
        }));
        Ok(handles)
    }

    /// Does `round` once `every` while this daemon leads, in a task of its own that ends with the
    /// daemon. A round that takes longer puts off only its own next one.
    fn spawn_rounds<Round>(
        self: &Arc<Self>,
        every: Duration,
        round: impl Fn(Arc<Self>) -> Round + Send + 'static,
    ) -> tokio::task::JoinHandle<()>
    where
        Round: Future<Output = ()> + Send + 'static,
    {
        let daemon = Arc::clone(self);
        let mut shutdown_rx = self.subscribe_shutdown();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(every);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = shutdown_rx.recv() => break,
                    _ = ticker.tick() => {
                        if daemon.is_active_leader() {
                            round(Arc::clone(&daemon)).await;
                        }
                    }
                }
            }
        })
    }

    /// Broadcasts a live `"merge_queue"` subscription notification locally without
    /// emitting a cross-pod PostgreSQL `NOTIFY`.
    pub(crate) fn publish_merge_queue_change_local(&self, project_id: Option<&str>) {
        self.outbox.notify_deliveries();
        let target_engine = project_id
            .and_then(|proj| self.engine_for_project(proj).ok())
            .unwrap_or_else(|| self.active_default_engine());
        let _turn = self
            .tells_of_a_queue
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Ok(status) = target_engine.merge_queue_status(&MergeQueueStatusParams {
            project_id: project_id.map(str::to_string),
        }) {
            let notif = yunta_protocol::views::SubscriptionEvent::MergeQueueChanged {
                topic: "merge_queue".to_string(),
                project_id: project_id.map(str::to_string),
                status,
            }
            .into_notification();
            // best-effort: broadcast merge queue state to any active subscribers.
            let _ = self.shared.events_tx.send(notif);
        }
    }

    /// Broadcasts a live `"merge_queue"` subscription notification, fans it out across
    /// PostgreSQL pods, and wakes pending webhook deliveries.
    pub fn publish_merge_queue_change(&self, project_id: Option<&str>) {
        self.publish_merge_queue_change_local(project_id);
        self.notify_control_sync(ControlSyncKind::MergeQueueChanged {
            project_id: project_id.map(str::to_string),
        });
    }

    fn resolve_optional_project_target(
        &self,
        auth: &AuthContext,
        local_ctx: Option<&LocalProjectContext>,
        project_id: &mut Option<String>,
        register_if_new: bool,
        action: &str,
    ) -> Result<(String, Arc<yunta_engine::engine::Engine>), ProtocolError> {
        if let Some(exp) = normalize_optional_project_id(project_id) {
            require_project_access(auth, &exp, action)?;
            let eng = self.engine_for_project(&exp)?;
            *project_id = Some(exp.clone());
            Ok((exp, eng))
        } else {
            let (proj, eng) =
                self.resolve_request_project_engine(auth, local_ctx, register_if_new)?;
            *project_id = Some(proj.clone());
            Ok((proj, eng))
        }
    }

    fn load_authorized_merge_queue_item(
        &self,
        auth: &AuthContext,
        item_id: &str,
        action: &str,
    ) -> Result<yunta_domain::merge_queue::MergeQueueItem, ProtocolError> {
        let Some(existing) = self
            .engine
            .store_arc()
            .get_merge_queue_item(item_id)
            .map_err(store_err)?
        else {
            return Err(ProtocolError::not_found("merge_queue_item", item_id));
        };
        require_project_access(auth, &existing.project_id, action)?;
        Ok(existing)
    }

    /// Broadcasts a live `"initiatives"` subscription notification locally without
    /// emitting a cross-pod PostgreSQL `NOTIFY`.
    pub(crate) fn publish_initiative_change_local(
        &self,
        initiative_id: &str,
        state: yunta_domain::initiative::InitiativeState,
    ) {
        let notif = yunta_protocol::views::SubscriptionEvent::InitiativesChanged {
            topic: "initiatives".to_string(),
            initiative_id: initiative_id.to_string(),
            state,
        }
        .into_notification();
        // best-effort: broadcast initiative state transition to any active subscribers.
        let _ = self.shared.events_tx.send(notif);
    }

    /// Broadcasts a live `"initiatives"` subscription notification locally and across
    /// PostgreSQL pods when an initiative transitions state or advances across stages.
    pub fn publish_initiative_change(
        &self,
        initiative_id: &str,
        state: yunta_domain::initiative::InitiativeState,
    ) {
        self.publish_initiative_change_local(initiative_id, state);
        self.notify_control_sync(ControlSyncKind::InitiativesChanged {
            initiative_id: initiative_id.to_string(),
            state,
        });
    }

    /// Scans open waiting decisions past their `expires_at` deadline across owning project
    /// engines, appends `DeadlineReached`, resolves expired gates per `on_expiry`, and broadcasts
    /// updates. The runs it answered go on in tasks of their own. Returns how many decisions
    /// expired.
    pub async fn tick_expired_decisions_at(&self, now_ms: i64) -> usize {
        let Ok(runs) = self.engine.list_runs() else {
            return 0;
        };
        let mut by_project: BTreeMap<String, BTreeSet<RunId>> = BTreeMap::new();
        for run in runs {
            if run.status == RunStatus::Waiting && run.decisions.iter().any(|d| d.open) {
                let proj = self
                    .resolve_run_spend_project(&run.id)
                    .unwrap_or_else(|| "default".to_string());
                by_project.entry(proj).or_default().insert(run.id);
            }
        }
        let mut expired_total = 0usize;
        for (proj, run_ids) in by_project {
            let Ok(eng) = self.engine_for_project(&proj) else {
                continue;
            };
            let Ok(expired) = eng.expire_decisions_at(now_ms, Some(&run_ids)) else {
                continue;
            };
            expired_total = expired_total.saturating_add(expired.len());
            let mut runs: BTreeMap<RunId, bool> = BTreeMap::new();
            for decision in expired {
                *runs.entry(decision.run).or_default() |= decision.answered;
            }
            for (run_id, answered) in runs {
                self.after_a_round(&eng, &run_id, answered).await;
            }
        }
        if expired_total > 0 {
            self.outbox.notify_deliveries();
        }
        expired_total
    }

    /// Polls external forge gates on waiting runs when each owning project's `forge.poll`
    /// interval has elapsed. Runs whose pull requests were approved, merged, or closed go on in
    /// tasks of their own. Returns how many runs the forge answered about.
    pub async fn tick_external_forge_gates(&self) -> usize {
        let Ok(runs) = self.engine.list_runs() else {
            return 0;
        };
        let now_ms = now_epoch_ms();
        let mut by_project: BTreeMap<String, Vec<RunId>> = BTreeMap::new();
        for run in runs {
            if run.status == RunStatus::Waiting && run.pull_request.is_some() {
                let proj = self
                    .resolve_run_spend_project(&run.id)
                    .unwrap_or_else(|| "default".to_string());
                by_project.entry(proj).or_default().push(run.id);
            }
        }
        let mut synced = 0usize;
        for (proj, run_ids) in by_project {
            let Ok(eng) = self.engine_for_project(&proj) else {
                continue;
            };
            let poll_secs = eng.load_config().run.forge.poll.0;
            if poll_secs == 0 {
                continue;
            }
            let poll_ms = i64::try_from(poll_secs.saturating_mul(1_000)).unwrap_or(i64::MAX);
            let due = self.last_forge_poll_ms.lock().ok().is_some_and(|mut map| {
                let prev = map.get(&proj).copied().unwrap_or(0);
                if now_ms.saturating_sub(prev) >= poll_ms {
                    map.insert(proj.clone(), now_ms);
                    true
                } else {
                    false
                }
            });
            if !due {
                continue;
            }
            for rid in run_ids {
                if let Ok(moved) = eng.hear_from_the_forge(&rid).await {
                    synced += 1;
                    self.after_a_round(&eng, &rid, moved).await;
                }
            }
        }
        if synced > 0 {
            self.outbox.notify_deliveries();
        }
        synced
    }

    /// Runs one leader-gated PR-only merge queue reconciliation tick routed through the next
    /// available queued item's owning project engine, advancing `Repairing`/`AwaitingReapproval`
    /// items and skipping projects whose root directory is unavailable so one deleted repository
    /// never stalls the rest of the queue. A repair the tick starts goes on in a task of its own.
    pub async fn tick_merge_queue_once(&self) -> Option<yunta_domain::merge_queue::MergeQueueItem> {
        let all_items = self
            .engine
            .store_arc()
            .list_merge_queue_items(None)
            .unwrap_or_default();
        let mut candidate_projects: BTreeSet<String> = BTreeSet::new();
        for item in all_items {
            if matches!(
                item.state,
                yunta_domain::merge_queue::MergeQueueItemState::Queued
                    | yunta_domain::merge_queue::MergeQueueItemState::Syncing
                    | yunta_domain::merge_queue::MergeQueueItemState::Rejudging
                    | yunta_domain::merge_queue::MergeQueueItemState::Repairing
                    | yunta_domain::merge_queue::MergeQueueItemState::AwaitingReapproval
            ) {
                candidate_projects.insert(item.project_id);
            }
        }
        if candidate_projects.is_empty() {
            return None;
        }
        let projects: Vec<String> = candidate_projects.into_iter().collect();
        let len = projects.len();
        let start = self.merge_queue_rr_cursor.load(Ordering::Relaxed) % len;
        for offset in 0..len {
            let idx = (start + offset) % len;
            let Some(proj) = projects.get(idx) else {
                continue;
            };
            let target_engine = match self.engine_for_project(proj) {
                Ok(eng) => eng,
                Err(err) => {
                    tracing::warn!(
                        project_id = %proj,
                        error = %err,
                        "skipping unavailable merge queue project; continuing to next queued project"
                    );
                    continue;
                }
            };
            let (tick_res, news) = target_engine
                .merge_queue_reconcile_next_report(Some(proj.as_str()))
                .await;
            if let Some(repair) = &news.repair {
                let remote = self.is_remote_mode();
                let driven = self.drive_on(&target_engine, repair, Actor::engine(), remote, true);
                if let Err(error) = driven.await {
                    tracing::warn!(run = %repair, ?error, "Cannot read a repair after starting it");
                }
            }
            match tick_res {
                Ok(Some(item)) => {
                    self.merge_queue_rr_cursor
                        .store((idx + 1) % len, Ordering::Relaxed);
                    self.publish_merge_queue_change(Some(&item.project_id));
                    return Some(item);
                }
                Ok(None) => {
                    if news.changed {
                        self.outbox.notify_deliveries();
                        self.publish_merge_queue_change(Some(proj.as_str()));
                    }
                    // This project's queue is waiting (e.g. Repairing or AwaitingReapproval) or locked;
                    // continue round-robin to the next candidate project so one project never starves others.
                    continue;
                }
                Err(_) => {
                    if news.changed {
                        self.publish_merge_queue_change(Some(proj.as_str()));
                    }
                    // Wake outbox deliveries in case reconciliation recorded an eviction public event before returning an error.
                    self.outbox.notify_deliveries();
                    continue;
                }
            }
        }
        None
    }

    /// Verifies caller holds at least `Role::Runner` for every project targeted by initiative `id`,
    /// starts the initiative, and spawns real child runs for ready stages whose projects are registered.
    async fn start_initiative_authorized(
        &self,
        id: &str,
        auth: &AuthContext,
        actor: Actor,
        workspace: Option<&str>,
        work_item: Option<&str>,
    ) -> Result<yunta_domain::initiative::InitiativeView, ProtocolError> {
        let (spec, _) = self
            .engine
            .store_arc()
            .get_initiative(id)
            .map_err(store_err)?
            .ok_or_else(|| ProtocolError::not_found("initiative", id))?;

        // Enforce per-project `runner` authorization and tenant project scope on every stage.
        if auth.role < yunta_protocol::methods::Role::Runner {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("initiative_role_denied"),
                "initiative.start requires at least `runner` role",
            ));
        }
        require_initiative_spec_project_access(auth, &spec, "start initiative stage in project")?;
        let catalog = self.catalog()?;
        let op_errors = self.validate_initiative_operations(
            &catalog,
            auth,
            &spec,
            workspace,
            yunta_domain::workspaces::Access::Run,
        )?;
        if !op_errors.is_empty() {
            return Err(ProtocolError::invalid(
                "initiative_invalid",
                op_errors.join("; "),
            ));
        }

        for stage in &spec.stages {
            if !stage.after.is_empty() || stage.operation.is_some() {
                continue;
            }
            if let Ok(target_engine) = self.engine_for_project(&stage.project_id) {
                if stage.project_id == "default"
                    || self
                        .engine
                        .store_arc()
                        .get_project(&stage.project_id)
                        .ok()
                        .flatten()
                        .is_some_and(|root| Path::new(&root).exists())
                {
                    let first = RunRequest {
                        workflow: stage.workflow.clone(),
                        ..RunRequest::default()
                    };
                    self.check_unattended_start(
                        &stage.project_id,
                        &target_engine,
                        &target_engine.load_config(),
                        &first,
                        !auth.remote,
                        auth.remote,
                    )
                    .await?;
                }
            }
        }

        let lock = self.initiative_mutex(id);
        let _guard = lock.lock().await;
        self.admit_initiative(&spec, auth, workspace, work_item)?;
        self.set_initiative_going(&spec, auth, actor).await
    }

    /// Sets an initiative going, for the first time or again, and starts the stages that are
    /// ready. One that failed tries its failed stages again, and whoever asks needs the grants
    /// those take.
    async fn set_initiative_going(
        &self,
        spec: &yunta_domain::initiative::InitiativeSpec,
        auth: &AuthContext,
        actor: Actor,
    ) -> Result<yunta_domain::initiative::InitiativeView, ProtocolError> {
        let current = self.engine.initiative_get(&spec.id)?;
        if current.state == yunta_domain::initiative::InitiativeState::Failed {
            self.prepare_initiative_resume(spec, &current, auth)?;
        }
        let view = self.engine.initiative_set_going(&spec.id)?;
        self.publish_initiative_change(&view.id, view.state);
        self.spawn_running_initiative_stage_runs(spec, view, actor, auth.remote)
            .await
    }

    /// Advances all `Running` multi-repository initiatives by inspecting their active child runs
    /// and tracked PR merge state, cascading `no_changes` skips, rendering `${stages.<id>.*}`
    /// inputs, and launching real downstream child runs in registered project repositories.
    pub async fn tick_initiatives(&self) -> usize {
        let is_remote = self.is_remote_server.load(Ordering::Acquire);
        let list = match self.engine.initiative_list() {
            Ok(list) => list,
            Err(err) => {
                tracing::warn!(error = %err, "failed to list initiatives during tick");
                return 0;
            }
        };
        let mut advanced = 0usize;
        for init in list.initiatives {
            if init.state != yunta_domain::initiative::InitiativeState::Running {
                continue;
            }
            let lock = self.initiative_mutex(&init.id);
            let _guard = lock.lock().await;
            let (spec, view) = match self.engine.store_arc().get_initiative(&init.id) {
                Ok(Some(pair)) => pair,
                Ok(None) => continue,
                Err(err) => {
                    tracing::warn!(initiative = %init.id, error = %err, "failed to load initiative during tick");
                    continue;
                }
            };
            if view.state != yunta_domain::initiative::InitiativeState::Running {
                continue;
            }
            let view = match self
                .spawn_running_initiative_stage_runs(&spec, view, Actor::engine(), is_remote)
                .await
            {
                Ok(v) => v,
                Err(err) => {
                    tracing::warn!(
                        initiative = %spec.id,
                        code = ?err.code,
                        error = %err,
                        "failed to spawn pending running initiative stage runs"
                    );
                    match self.engine.store_arc().get_initiative(&spec.id) {
                        Ok(Some((_, latest))) => latest,
                        Ok(None) => continue,
                        Err(load_err) => {
                            tracing::warn!(
                                initiative = %spec.id,
                                error = %load_err,
                                "failed to reload initiative after spawn failure"
                            );
                            continue;
                        }
                    }
                }
            };

            for stage_rt in &view.stages {
                if stage_rt.status != yunta_domain::initiative::InitiativeStageStatus::Running {
                    continue;
                }
                let Some(stage_spec) = spec.stages.iter().find(|s| s.id == stage_rt.id) else {
                    continue;
                };
                let stage_attempt = stage_rt
                    .attempt
                    .max(yunta_domain::initiative::INITIAL_STAGE_ATTEMPT);
                if stage_spec.operation.is_some() {
                    match self
                        .advance_initiative_operation_stage(&spec, stage_spec, stage_rt, is_remote)
                        .await
                    {
                        Ok(Some(updated_view)) => {
                            self.start_what_follows(&spec, updated_view, is_remote)
                                .await;
                            advanced += 1;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            tracing::warn!(
                                initiative = %spec.id,
                                stage = %stage_rt.id,
                                code = ?err.code,
                                error = %err,
                                "failed to advance initiative operation stage"
                            );
                        }
                    }
                    continue;
                }
                let Some(ref run_id_raw) = stage_rt.run_id else {
                    continue;
                };
                let Ok(run_id) = RunId::parse(run_id_raw) else {
                    continue;
                };
                let Ok(events) = self.engine.events_for_run(&run_id) else {
                    continue;
                };
                let mut run_state = yunta_domain::fold::RunState::default();
                for ev in &events {
                    run_state = yunta_domain::fold::fold(run_state, ev);
                }

                let failure_reason = if events.is_empty() {
                    Some(format!("run `{run_id}` was deleted"))
                } else if run_state.status == RunStatus::Closed {
                    Some(format!("run `{run_id}` was closed"))
                } else {
                    None
                };
                let finished_outcome = events.iter().rev().find_map(|e| match &e.body {
                    EventBody::RunFinished { outcome, .. } => Some(*outcome),
                    _ => None,
                });
                if finished_outcome == Some(yunta_domain::event::RunOutcome::NoChanges) {
                    let mut completion = yunta_engine::engine::StageCompletion::new(
                        yunta_domain::initiative::InitiativeStageStatus::NoChanges,
                    );
                    completion.expected_attempt = Some(stage_attempt);
                    completion.head_sha = Some(run_state.head_commit.clone());
                    match self
                        .engine
                        .initiative_complete_stage(&spec.id, &stage_rt.id, completion)
                    {
                        Ok(updated_view) => {
                            self.start_what_follows(&spec, updated_view, is_remote)
                                .await;
                            advanced += 1;
                        }
                        Err(err) => {
                            tracing::warn!(
                                initiative = %spec.id,
                                stage = %stage_rt.id,
                                code = ?err.code,
                                error = %err,
                                "failed to complete no_changes initiative stage"
                            );
                        }
                    }
                    continue;
                }

                let pr_opened = events.iter().rev().find_map(|e| match &e.body {
                    EventBody::PullRequestOpened { number, url, .. } => {
                        Some((*number, url.clone()))
                    }
                    _ => None,
                });
                let head_sha = if run_state.head_commit.is_empty() {
                    None
                } else {
                    Some(run_state.head_commit.clone())
                };
                let recorded_pr_num = pr_opened.as_ref().map(|(num, _)| *num);
                let Ok(matching_queue_item) = self
                    .engine
                    .store_arc()
                    .find_merge_queue_item_for_run_strict(
                        &stage_rt.project_id,
                        run_id_raw,
                        recorded_pr_num,
                    )
                else {
                    continue;
                };
                let tracked_merge = if let Some(mq_item) = matching_queue_item {
                    (mq_item.state == yunta_domain::merge_queue::MergeQueueItemState::Merged)
                        .then_some(mq_item.merge_sha)
                        .flatten()
                } else {
                    let Ok(prs) = self
                        .engine
                        .store_arc()
                        .list_tracked_prs(Some(&stage_rt.project_id))
                    else {
                        continue;
                    };
                    prs.into_iter()
                        .find(|p| {
                            p.run_id == *run_id_raw
                                && p.merge_sha.is_some()
                                && recorded_pr_num.is_none_or(|num| p.pr_number == num)
                        })
                        .and_then(|p| p.merge_sha)
                };

                let ready_to_complete = match stage_spec.wait_for {
                    yunta_domain::initiative::StageWaitFor::PrOpened => {
                        pr_opened.is_some()
                            || finished_outcome == Some(yunta_domain::event::RunOutcome::Delivered)
                    }
                    yunta_domain::initiative::StageWaitFor::Merged => tracked_merge.is_some(),
                };

                if ready_to_complete {
                    let mut completion = yunta_engine::engine::StageCompletion::new(
                        yunta_domain::initiative::InitiativeStageStatus::Succeeded,
                    );
                    completion.expected_attempt = Some(stage_attempt);
                    completion.pr_url = pr_opened.map(|(_, url)| url);
                    completion.head_sha = head_sha;
                    completion.merge_sha = tracked_merge;
                    match self
                        .engine
                        .initiative_complete_stage(&spec.id, &stage_rt.id, completion)
                    {
                        Ok(updated_view) => {
                            self.start_what_follows(&spec, updated_view, is_remote)
                                .await;
                            advanced += 1;
                        }
                        Err(err) => {
                            tracing::warn!(
                                initiative = %spec.id,
                                stage = %stage_rt.id,
                                code = ?err.code,
                                error = %err,
                                "failed to complete succeeded initiative stage"
                            );
                        }
                    }
                } else if failure_reason.is_some() {
                    let mut completion = yunta_engine::engine::StageCompletion::new(
                        yunta_domain::initiative::InitiativeStageStatus::Failed,
                    );
                    completion.expected_attempt = Some(stage_attempt);
                    completion.head_sha = head_sha;
                    completion.failure_reason = failure_reason;
                    match self
                        .engine
                        .initiative_complete_stage(&spec.id, &stage_rt.id, completion)
                    {
                        Ok(updated_view) => {
                            self.publish_initiative_change(&updated_view.id, updated_view.state);
                            advanced += 1;
                        }
                        Err(err) => {
                            tracing::warn!(
                                initiative = %spec.id,
                                stage = %stage_rt.id,
                                code = ?err.code,
                                error = %err,
                                "failed to mark an initiative stage failed"
                            );
                        }
                    }
                }
            }
        }
        advanced
    }

    /// Tells how `view` stands once a stage of `spec` came to its end, and starts what that stage
    /// held back. What cannot start now is tried again in the next round.
    async fn start_what_follows(
        &self,
        spec: &yunta_domain::initiative::InitiativeSpec,
        view: yunta_domain::initiative::InitiativeView,
        remote: bool,
    ) {
        self.publish_initiative_change(&view.id, view.state);
        let started = self
            .spawn_running_initiative_stage_runs(spec, view, Actor::engine(), remote)
            .await;
        if let Err(error) = started {
            tracing::warn!(
                initiative = %spec.id,
                code = ?error.code,
                %error,
                "Cannot start the stages that follow the one that ended"
            );
        }
    }

    fn evict_local_root_cache(&self, root: &Path) {
        let canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        if let Ok(mut guard) = self.local_root_engines.lock() {
            guard.remove(&canon);
            guard.remove(root);
        }
    }

    fn active_default_engine(&self) -> Arc<yunta_engine::engine::Engine> {
        if self.default_engine_stale.load(Ordering::Acquire) {
            if let Ok(refreshed) = self.engine_for_local_root(self.engine.project_root()) {
                return refreshed;
            }
        }
        Arc::clone(&self.engine)
    }

    /// Returns a cached or newly constructed peer [`yunta_engine::engine::Engine`] rooted at
    /// `canonical_root`, sharing this dispatcher's store, blob store, and run-indexed maps.
    pub fn engine_for_local_root(
        &self,
        canonical_root: &Path,
    ) -> Result<Arc<yunta_engine::engine::Engine>, ProtocolError> {
        let canon =
            std::fs::canonicalize(canonical_root).unwrap_or_else(|_| canonical_root.to_path_buf());
        let default_canon = std::fs::canonicalize(self.engine.project_root())
            .unwrap_or_else(|_| self.engine.project_root().to_path_buf());
        if canon == default_canon && !self.default_engine_stale.load(Ordering::Acquire) {
            return Ok(Arc::clone(&self.engine));
        }
        if let Ok(guard) = self.local_root_engines.lock() {
            if let Some(cached) = guard.get(&canon) {
                return Ok(Arc::clone(cached));
            }
        }
        let spawned = Arc::new(self.engine.for_project_root(canon.clone())?);
        if let Ok(mut guard) = self.local_root_engines.lock() {
            guard.insert(canon, Arc::clone(&spawned));
        }
        Ok(spawned)
    }

    /// Computes the deterministic project slug for `canonical_root` without mutating the store:
    /// returns `(existing_id, true)` when already registered, otherwise `(candidate_slug, false)`
    /// matching what [`Self::ensure_local_project_registered`] assigns.
    fn resolve_or_predict_local_project_id(
        &self,
        canonical_root: &Path,
    ) -> Result<(String, bool), ProtocolError> {
        if let Some(existing_id) = name_of_folder(&self.engine.store_arc(), canonical_root)? {
            return Ok((existing_id, true));
        }
        let base_slug = sanitize_local_project_slug(canonical_root);
        let path_hash =
            yunta_engine::workflows::sha256_hex(canonical_root.to_string_lossy().as_bytes());
        let short_hash: String = path_hash.chars().take(8).collect();
        let existing_for_base = if base_slug.is_empty() || base_slug == "default" {
            None
        } else {
            self.engine
                .store_arc()
                .get_project(&base_slug)
                .map_err(store_err)?
        };
        if let Some(ref existing_root) = existing_for_base {
            let existing_canon = std::fs::canonicalize(Path::new(existing_root))
                .unwrap_or_else(|_| PathBuf::from(existing_root));
            if existing_canon == canonical_root {
                return Ok((base_slug, true));
            }
        }
        let candidate =
            if base_slug.is_empty() || base_slug == "default" || existing_for_base.is_some() {
                if base_slug.is_empty() || base_slug == "default" {
                    format!("project-{short_hash}")
                } else {
                    format!("{base_slug}-{short_hash}")
                }
            } else {
                base_slug
            };
        Ok((candidate, false))
    }

    fn ensure_local_project_registered(
        &self,
        canonical_root: &Path,
    ) -> Result<(String, Arc<yunta_engine::engine::Engine>), ProtocolError> {
        let project_id = {
            let _reg_guard = self.project_register_lock.lock().map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("lock_poisoned"),
                    "project registration lock poisoned",
                )
            })?;
            let (candidate, already_registered) =
                self.resolve_or_predict_local_project_id(canonical_root)?;
            if !already_registered {
                if !yunta_engine::workflows::is_git_toplevel(canonical_root) {
                    return Err(ProtocolError::refused(
                        "unregistered_project_root",
                        format!(
                            "directory `{}` is neither a git repository nor a registered project; run `git init` or `yunta project add <name> <path>` first",
                            canonical_root.display()
                        ),
                    ));
                }
                self.engine
                    .store_arc()
                    .upsert_project(&candidate, &canonical_root.display().to_string())
                    .map_err(store_err)?;
                self.has_non_default_projects.store(true, Ordering::Release);
            }
            candidate
        };
        let eng = self.engine_for_local_root(canonical_root)?;
        if let Ok(mut guard) = self.project_engines.lock() {
            guard.insert(project_id.clone(), Arc::clone(&eng));
        }
        Ok((project_id, eng))
    }

    fn resolve_project_override_engine(
        &self,
        auth: &AuthContext,
        local_ctx: Option<&LocalProjectContext>,
        explicit_project: Option<&str>,
        register_if_new: bool,
        action: &str,
    ) -> Result<(String, Arc<yunta_engine::engine::Engine>), ProtocolError> {
        if let Some(proj) = explicit_project.map(str::trim).filter(|s| !s.is_empty()) {
            require_project_access(auth, proj, action)?;
            let eng = self.engine_for_project(proj)?;
            Ok((proj.to_string(), eng))
        } else {
            self.resolve_request_project_engine(auth, local_ctx, register_if_new)
        }
    }

    fn resolve_request_project_engine(
        &self,
        auth: &AuthContext,
        local_ctx: Option<&LocalProjectContext>,
        register_if_new: bool,
    ) -> Result<(String, Arc<yunta_engine::engine::Engine>), ProtocolError> {
        if auth.remote || auth.project.is_some() {
            let proj = auth.project.as_deref().unwrap_or("default");
            return Ok((proj.to_string(), self.engine_for_project(proj)?));
        }
        match local_ctx {
            Some(LocalProjectContext::Bound(canon)) => {
                if !yunta_engine::workflows::is_git_toplevel(canon)
                    && !self.is_registered_project_path(canon)?
                {
                    return Err(ProtocolError::refused(
                        "unregistered_project_root",
                        format!(
                            "directory `{}` is neither a git repository nor a registered project; run `git init` or `yunta project add <name> <path>` first",
                            canon.display()
                        ),
                    ));
                }
                if register_if_new {
                    self.ensure_local_project_registered(canon)
                } else {
                    let (proj, _) = self.resolve_or_predict_local_project_id(canon)?;
                    let eng = self.engine_for_local_root(canon)?;
                    Ok((proj, eng))
                }
            }
            Some(LocalProjectContext::Unregistered(canon))
                if yunta_engine::workflows::is_unsafe_implicit_init_root(canon,
self.engine.person_root(),
&self.engine.host_paths().home,
) =>
            {
                Err(ProtocolError::refused(
                    "unsafe_project_root",
                    format!(
                        "refusing project-scoped operation at `{}`; move into a git repository directory instead of `/` or your home directory",
                        canon.display()
                    ),
                ))
            }
            Some(LocalProjectContext::Unregistered(canon))
                if self.is_registered_project_path(canon)? =>
            {
                let (proj, _) = self.resolve_or_predict_local_project_id(canon)?;
                let eng = self.engine_for_local_root(canon)?;
                Ok((proj, eng))
            }
            Some(LocalProjectContext::Unregistered(canon)) => Err(ProtocolError::refused(
                "unregistered_project_root",
                format!(
                    "directory `{}` is neither a git repository nor a registered project; run `git init` or `yunta project add <name> <path>` first",
                    canon.display()
                ),
            )),
            None => Ok(("default".to_string(), self.active_default_engine())),
        }
    }

    /// Resolves the request's project engine for global or person-scoped operations where an
    /// unregistered local working directory (such as `$HOME`) should fall back to the default
    /// engine rather than failing closed.
    fn resolve_request_project_or_default_engine(
        &self,
        auth: &AuthContext,
        local_ctx: Option<&LocalProjectContext>,
    ) -> Result<(String, Arc<yunta_engine::engine::Engine>), ProtocolError> {
        if auth.remote || auth.project.is_some() {
            let proj = auth.project.as_deref().unwrap_or("default");
            return Ok((proj.to_string(), self.engine_for_project(proj)?));
        }
        match local_ctx {
            Some(LocalProjectContext::Bound(canon))
                if yunta_engine::workflows::is_git_toplevel(canon)
                    || self.is_registered_project_path(canon)? =>
            {
                let (proj, _) = self.resolve_or_predict_local_project_id(canon)?;
                let eng = self.engine_for_local_root(canon)?;
                Ok((proj, eng))
            }
            Some(LocalProjectContext::Unregistered(canon))
                if !yunta_engine::workflows::is_unsafe_implicit_init_root(
                    canon,
                    self.engine.person_root(),
                    &self.engine.host_paths().home,
                ) && self.is_registered_project_path(canon)? =>
            {
                let (proj, _) = self.resolve_or_predict_local_project_id(canon)?;
                let eng = self.engine_for_local_root(canon)?;
                Ok((proj, eng))
            }
            None | Some(LocalProjectContext::Bound(_) | LocalProjectContext::Unregistered(_)) => {
                Ok(("default".to_string(), self.active_default_engine()))
            }
        }
    }

    fn resolve_optional_project_engine(
        &self,
        auth: &AuthContext,
        local_ctx: Option<&LocalProjectContext>,
    ) -> Result<(bool, Arc<yunta_engine::engine::Engine>), ProtocolError> {
        if !auth.remote && auth.project.is_none() {
            match local_ctx {
                Some(LocalProjectContext::Unregistered(canon))
                    if yunta_engine::workflows::is_unsafe_implicit_init_root(
                        canon,
                        self.engine.person_root(),
                        &self.engine.host_paths().home,
                    ) || !self.is_registered_project_path(canon)? =>
                {
                    return Ok((false, self.active_default_engine()));
                }
                Some(LocalProjectContext::Bound(canon))
                    if !yunta_engine::workflows::is_git_toplevel(canon)
                        && !self.is_registered_project_path(canon)? =>
                {
                    return Ok((false, self.active_default_engine()));
                }
                _ => {}
            }
        }
        let (_, eng) = self.resolve_request_project_or_default_engine(auth, local_ctx)?;
        Ok((true, eng))
    }

    fn engine_for_project(
        &self,
        project_id: &str,
    ) -> Result<Arc<yunta_engine::engine::Engine>, ProtocolError> {
        let norm = project_id.trim();
        if norm.is_empty() || norm == "default" {
            return Ok(self.active_default_engine());
        }
        let Some(root) = self
            .engine
            .store_arc()
            .get_project(norm)
            .map_err(store_err)?
        else {
            return Err(ProtocolError::not_found("project", norm));
        };
        let root_path = PathBuf::from(&root);
        if !root_path.exists() || !root_path.is_dir() {
            return Err(ProtocolError::not_found(
                "project_root",
                &format!("{norm} ({root})"),
            ));
        }
        let canon_root = std::fs::canonicalize(&root_path).unwrap_or(root_path);
        let default_canon = std::fs::canonicalize(self.engine.project_root())
            .unwrap_or_else(|_| self.engine.project_root().to_path_buf());
        if canon_root == default_canon && !self.default_engine_stale.load(Ordering::Acquire) {
            return Ok(Arc::clone(&self.engine));
        }
        if let Ok(guard) = self.project_engines.lock() {
            if let Some(cached) = guard.get(norm) {
                let cached_canon = std::fs::canonicalize(cached.project_root())
                    .unwrap_or_else(|_| cached.project_root().to_path_buf());
                if cached_canon == canon_root {
                    return Ok(Arc::clone(cached));
                }
            }
        }
        let spawned = self.engine_for_local_root(&canon_root)?;
        if let Ok(mut guard) = self.project_engines.lock() {
            guard.insert(norm.to_string(), Arc::clone(&spawned));
        }
        Ok(spawned)
    }

    fn ensure_run_exists(&self, run_id: &RunId) -> Result<(), ProtocolError> {
        let exists = self
            .engine
            .store_arc()
            .get_run_status(run_id.as_str())
            .map_err(store_err)?
            .is_some();
        if !exists {
            return Err(ProtocolError::not_found("run", run_id.as_str()));
        }
        Ok(())
    }

    fn engine_for_run(
        &self,
        run_id: &RunId,
    ) -> Result<Arc<yunta_engine::engine::Engine>, ProtocolError> {
        self.ensure_run_exists(run_id)?;
        if let Some(proj) = self.resolve_run_spend_project(run_id) {
            if proj != "default" {
                return self.engine_for_project(&proj);
            }
        }
        Ok(self.active_default_engine())
    }

    fn run_belongs_to_project(&self, run_id: &RunId, scoped: &str) -> bool {
        self.resolve_run_spend_project(run_id).as_deref() == Some(scoped)
    }

    /// Which runs count for what `auth` asks about the past of `project`, whose folder `engine`
    /// serves: the ones that started under any name of that folder, of the names `auth` may read.
    fn runs_of_project<'a>(
        &'a self,
        catalog: &'a workspaces::Catalog,
        auth: &'a AuthContext,
        project: String,
        engine: &yunta_engine::engine::Engine,
    ) -> Result<impl Fn(&RunSummary) -> bool + 'a, ProtocolError> {
        let folder =
            |root: &Path| std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let served = folder(engine.project_root());
        let known = self.engine.store_arc().list_projects().map_err(store_err)?;
        let its_own = known.into_iter().filter(|(name, root)| {
            require_project_access(auth, name, "read the runs of project").is_ok()
                && folder(Path::new(root)) == served
        });
        let names: BTreeSet<String> = its_own.map(|(name, _)| name).chain([project]).collect();
        Ok(move |run: &RunSummary| {
            let of = self.resolve_run_spend_project(&run.run);
            of.is_some_and(|of| names.contains(&of)) && self.run_visible(catalog, auth, &run.run)
        })
    }

    /// Refuses a start that follows a run of another project as if that run did not exist: the
    /// answer reveals neither its project nor its existence.
    fn check_followed_run(
        &self,
        follows: Option<&RunId>,
        project_id: &str,
    ) -> Result<(), ProtocolError> {
        match follows {
            Some(earlier) if !self.run_belongs_to_project(earlier, project_id) => {
                Err(ProtocolError::not_found("run", earlier.as_str()))
            }
            _ => Ok(()),
        }
    }

    fn show_decision_permissions(
        &self,
        catalog: &workspaces::Catalog,
        auth: &AuthContext,
        run: &mut yunta_protocol::views::RunView,
    ) {
        if !run.decisions.iter().any(|decision| decision.open) {
            return;
        }
        let eligible = self.may_answer(catalog, auth, &run.id);
        for decision in run.decisions.iter_mut().filter(|decision| decision.open) {
            decision.can_resolve = Some(
                eligible
                    && match decision.kind {
                        yunta_domain::event::DecisionKind::Gate
                        | yunta_domain::event::DecisionKind::Reopen => self
                            .engine
                            .check_decision_gate_approvers(
                                &run.id,
                                &decision.id,
                                &auth.actor_id,
                                &auth.groups,
                            )
                            .is_ok(),
                        _ => true,
                    },
            );
        }
    }

    fn require_run_project_access(
        &self,
        auth: &AuthContext,
        run_id: &RunId,
        action: &str,
    ) -> Result<(), ProtocolError> {
        if auth.project.is_none() {
            return Ok(());
        }
        self.ensure_run_exists(run_id)?;
        let target_proj = self
            .resolve_run_spend_project(run_id)
            .ok_or_else(|| ProtocolError::not_found("run", run_id.as_str()))?;
        require_project_access(auth, &target_proj, action)
    }

    fn engine_for_run_authorized(
        &self,
        auth: &AuthContext,
        run_id: &RunId,
        action: &str,
    ) -> Result<Arc<yunta_engine::engine::Engine>, ProtocolError> {
        self.require_run_project_access(auth, run_id, action)?;
        self.engine_for_run(run_id)
    }

    fn engine_for_run_with_availability_authorized(
        &self,
        auth: &AuthContext,
        run_id: &RunId,
        action: &str,
    ) -> Result<(Arc<yunta_engine::engine::Engine>, bool), ProtocolError> {
        self.require_run_project_access(auth, run_id, action)?;
        self.engine_for_run_with_availability(run_id)
    }

    fn engine_for_run_store_backed_authorized(
        &self,
        auth: &AuthContext,
        run_id: &RunId,
        action: &str,
    ) -> Result<Arc<yunta_engine::engine::Engine>, ProtocolError> {
        self.require_run_project_access(auth, run_id, action)?;
        self.engine_for_run_store_backed(run_id)
    }

    fn initiative_belongs_to_project(&self, initiative_id: &str, scoped: &str) -> bool {
        let Ok(Some((spec, _))) = self.engine.store_arc().get_initiative(initiative_id) else {
            return false;
        };
        !spec.stages.is_empty() && spec.stages.iter().all(|s| s.project_id == scoped)
    }

    fn require_initiative_id_project_access(
        &self,
        auth: &AuthContext,
        initiative_id: &str,
        action: &str,
    ) -> Result<(), ProtocolError> {
        if auth.project.is_none() {
            return Ok(());
        }
        let (spec, _) = self
            .engine
            .store_arc()
            .get_initiative(initiative_id)
            .map_err(store_err)?
            .ok_or_else(|| ProtocolError::not_found("initiative", initiative_id))?;
        require_initiative_spec_project_access(auth, &spec, action)
    }

    fn authorize_topic_run(&self, auth: &AuthContext, topic: &Topic) -> Result<(), ProtocolError> {
        let Some(run_id) = topic.run() else {
            return Ok(());
        };
        if !self.run_visible(&self.catalog()?, auth, run_id) {
            return Err(workspaces::denied());
        }
        match auth.project.as_deref() {
            Some(scoped) if !self.run_belongs_to_project(run_id, scoped) => {
                Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("project_scope_denied"),
                    format!(
                        "token is scoped to project `{scoped}`; cannot subscribe to run `{run_id}`"
                    ),
                ))
            }
            _ => Ok(()),
        }
    }

    /// Filters a live subscription push notification against `subscribed` topics and
    /// `auth.project` tenant boundaries so cross-project updates never leak over WebSockets
    /// or Unix sockets.
    #[must_use]
    pub fn filter_notification_for_auth(
        &self,
        auth: &AuthContext,
        subscribed: &HashSet<String>,
        notif: RpcNotification,
    ) -> Option<RpcNotification> {
        if !notification_matches(subscribed, &notif) {
            return None;
        }
        let catalog = self.catalog().ok()?;
        if catalog.restricted(auth) {
            return self.filter_managed(&catalog, auth, notif);
        }
        let Some(scoped) = auth.project.as_deref() else {
            return Some(notif);
        };
        let event: yunta_protocol::views::SubscriptionEvent =
            serde_json::from_value(notif.params.clone()).ok()?;
        match event {
            yunta_protocol::views::SubscriptionEvent::RunChanged { change, .. } => self
                .run_belongs_to_project(&change.run_id, scoped)
                .then_some(notif),
            yunta_protocol::views::SubscriptionEvent::RunVoice { run_id, .. } => self
                .run_belongs_to_project(&run_id, scoped)
                .then_some(notif),
            yunta_protocol::views::SubscriptionEvent::DecisionsChanged { run_id, .. } => self
                .run_belongs_to_project(&run_id, scoped)
                .then_some(notif),
            yunta_protocol::views::SubscriptionEvent::MergeQueueChanged {
                topic,
                project_id,
                mut status,
            } => {
                let owns_origin = project_id.as_deref() == Some(scoped);
                let has_own = status.items.iter().any(|i| i.project_id == scoped);
                if !owns_origin && !has_own {
                    return None;
                }
                status.items.retain(|i| i.project_id == scoped);
                Some(
                    yunta_protocol::views::SubscriptionEvent::MergeQueueChanged {
                        topic,
                        project_id: Some(scoped.to_string()),
                        status,
                    }
                    .into_notification(),
                )
            }
            yunta_protocol::views::SubscriptionEvent::RunDeleted { project_id, .. } => {
                (project_id.as_deref() == Some(scoped)).then_some(notif)
            }
            yunta_protocol::views::SubscriptionEvent::ResyncRequired { .. } => Some(notif),
            yunta_protocol::views::SubscriptionEvent::InitiativesChanged {
                initiative_id, ..
            } => self
                .initiative_belongs_to_project(&initiative_id, scoped)
                .then_some(notif),
        }
    }

    /// Resolves `(engine, repo_available)` for store-backed historical reads, stop, close,
    /// and cleanup. When the run's owning project directory has been removed or unregistered,
    /// returns `(self.engine, false)` so callers never mutate local git branches in the
    /// default repository.
    fn engine_for_run_with_availability(
        &self,
        run_id: &RunId,
    ) -> Result<(Arc<yunta_engine::engine::Engine>, bool), ProtocolError> {
        self.ensure_run_exists(run_id)?;
        if let Some(proj) = self.resolve_run_spend_project(run_id) {
            if proj != "default" {
                return match self.engine_for_project(&proj) {
                    Ok(eng) => Ok((eng, true)),
                    Err(err) if err.code == ErrorCode::NotFound => {
                        Ok((Arc::clone(&self.engine), false))
                    }
                    Err(err) => Err(err),
                };
            }
        }
        Ok((self.active_default_engine(), true))
    }

    fn engine_for_run_store_backed(
        &self,
        run_id: &RunId,
    ) -> Result<Arc<yunta_engine::engine::Engine>, ProtocolError> {
        self.engine_for_run_with_availability(run_id)
            .map(|(eng, _)| eng)
    }

    fn prune_owner_for_project(&self, project: &str) -> yunta_engine::engine::PruneRunOwner {
        use yunta_engine::engine::PruneRunOwner;
        if project == "default" {
            return PruneRunOwner::DefaultRepo;
        }
        match self.engine_for_project(project) {
            Ok(eng) => PruneRunOwner::ProjectRepo(eng),
            Err(_) => PruneRunOwner::OrphanedStoreOnly,
        }
    }

    /// Starts the run of every stage of `view` that is `Running` and has none yet, and answers
    /// with the initiative that names them. Each run goes on in a task of its own, so the stages
    /// that depend on nothing pending work at the same time, and one that cannot start holds up no
    /// other. A stage refused for good fails and keeps the reason, and any other waits for a later
    /// round. The first refusal is the answer when it leaves nothing of the initiative at work.
    async fn spawn_running_initiative_stage_runs(
        &self,
        spec: &yunta_domain::initiative::InitiativeSpec,
        mut view: yunta_domain::initiative::InitiativeView,
        actor: Actor,
        remote: bool,
    ) -> Result<yunta_domain::initiative::InitiativeView, ProtocolError> {
        let to_spawn: Vec<(String, u32)> = view
            .stages
            .iter()
            .filter(|s| {
                s.status == yunta_domain::initiative::InitiativeStageStatus::Running
                    && s.run_id.is_none()
                    && s.work_item_id.is_none()
            })
            .map(|s| {
                (
                    s.id.clone(),
                    s.attempt
                        .max(yunta_domain::initiative::INITIAL_STAGE_ATTEMPT),
                )
            })
            .collect();

        let mut first_refusal = None;
        for (stage_id, attempt) in to_spawn {
            let Some(stage_spec) = spec.stages.iter().find(|s| s.id == stage_id) else {
                continue;
            };
            let started = self
                .start_initiative_stage(spec, &mut view, stage_spec, attempt, &actor, remote)
                .await;
            match started {
                Ok(()) => {}
                Err(refusal) if is_refused_for_good(&refusal) => {
                    let mut completion = yunta_engine::engine::StageCompletion::new(
                        yunta_domain::initiative::InitiativeStageStatus::Failed,
                    );
                    completion.expected_attempt = Some(attempt);
                    completion.failure_reason = Some(refusal.fix.clone());
                    view = self
                        .engine
                        .initiative_complete_stage(&spec.id, &stage_id, completion)?;
                    self.publish_initiative_change(&view.id, view.state);
                    first_refusal.get_or_insert(refusal);
                }
                Err(error) if finds_no_place_yet(&error) => {}
                Err(error) => {
                    tracing::warn!(initiative = %spec.id, stage = %stage_id, ?error, "Cannot start a stage yet");
                }
            }
        }
        match first_refusal {
            Some(refusal) if view.state == yunta_domain::initiative::InitiativeState::Failed => {
                Err(refusal)
            }
            _ => Ok(view),
        }
    }

    /// Starts `attempt` of the stage `stage_spec`: asks another team for its operation, or sets
    /// its run going and records it on `view`. Whoever follows the initiatives hears of each.
    async fn start_initiative_stage(
        &self,
        spec: &yunta_domain::initiative::InitiativeSpec,
        view: &mut yunta_domain::initiative::InitiativeView,
        stage_spec: &yunta_domain::initiative::InitiativeStageSpec,
        attempt: u32,
        actor: &Actor,
        remote: bool,
    ) -> Result<(), ProtocolError> {
        if stage_spec.operation.is_some() {
            self.dispatch_initiative_operation_stage(spec, view, stage_spec, remote)?;
            self.publish_initiative_change(&view.id, view.state);
            return Ok(());
        }
        let target_engine = self.engine_for_project(&stage_spec.project_id)?;

        let rendered_inputs = yunta_domain::initiative::render_stage_inputs(stage_spec, view)
            .map_err(|e| ProtocolError::invalid("initiative_inputs", e))?;
        let request_text = rendered_inputs.get("request").cloned();
        let idem_key = if attempt <= yunta_domain::initiative::INITIAL_STAGE_ATTEMPT {
            format!("initiative:{}:{}", spec.id, stage_spec.id)
        } else {
            format!("initiative:{}:{}:{attempt}", spec.id, stage_spec.id)
        };
        let mut req = RunRequest {
            workspace: None,
            work_item: None,
            workflow: stage_spec.workflow.clone(),
            request: request_text,
            inputs: rendered_inputs,
            gates: BTreeMap::new(),
            ask_always: false,
            runners: BTreeMap::new(),
            models: Vec::new(),
            base: None,
            with_changes: false,
            idempotency_key: Some(idem_key),
            project: Some(stage_spec.project_id.clone()),
            limit: WrittenLimit::default(),
        };
        self.check_unattended_start(
            &stage_spec.project_id,
            &target_engine,
            &target_engine.load_config(),
            &req,
            !remote,
            remote,
        )
        .await?;
        let mut stage_actor = actor.clone();
        let reserved =
            self.stage_admission(spec, &stage_spec.id, attempt, &mut req, &mut stage_actor)?;
        let params = RunStartParams {
            run: req,
            ..RunStartParams::default()
        };
        let admission = target_engine
            .admit_run_for_project_scoped(
                &params,
                Some(&stage_spec.project_id),
                stage_actor.clone(),
                !remote && reserved.is_none(),
                reserved,
                |_| std::future::ready(Ok(())),
            )
            .await?;
        // The run goes on before the initiative records it: when that fails, the next round
        // finds the run under its key and takes it for one that is under way.
        let child_run = match admission {
            Admission::Created(run_id) => {
                self.drive_on(&target_engine, &run_id, stage_actor, remote, true)
                    .await?
            }
            Admission::AlreadyStarted(run) => {
                self.publish_run_change(&run);
                *run
            }
        };
        let catalog = self.catalog()?;
        if catalog.revision > 0 {
            let relation = if attempt > yunta_domain::initiative::INITIAL_STAGE_ATTEMPT {
                "retry"
            } else {
                "initiative_stage"
            };
            self.append_parent_initiative_event(
                &spec.id,
                initiative_ops::ParentInitiativeEvent {
                    status: yunta_domain::workspaces::WorkStatus::Running,
                    kind: "stage_started",
                    stage_id: Some(stage_spec.id.clone()),
                    attempt: Some(attempt),
                    operation: None,
                    run_link: Some(work::RelatedRunLink {
                        run_id: child_run.id.clone(),
                        project: stage_spec.project_id.clone(),
                        workflow: stage_spec.workflow.clone(),
                        relation: relation.to_string(),
                        stage_id: Some(stage_spec.id.clone()),
                        attempt: Some(attempt),
                        audience: work::HistoryAudience::Requester,
                    }),
                    summary: Some(format!(
                        "Started stage `{}` in `{}` (attempt {attempt}).",
                        stage_spec.id, stage_spec.project_id
                    )),
                    catalog_revision: catalog.revision,
                },
            )?;
        }
        *view = self.engine.initiative_set_stage_run(
            &spec.id,
            &stage_spec.id,
            child_run.id.as_str(),
        )?;
        self.publish_initiative_change(&view.id, view.state);
        Ok(())
    }

    /// Drives `run_id` on once `engine` recorded what moves it, for a start, a resume, an answer
    /// and what the forge says alike, and answers with the run: as it settles, or, for an `early`
    /// answer, as the daemon reads it while a task of its own drives it.
    async fn drive_on(
        &self,
        engine: &Arc<yunta_engine::engine::Engine>,
        run_id: &RunId,
        actor: Actor,
        remote: bool,
        early: bool,
    ) -> Result<yunta_protocol::views::RunView, ProtocolError> {
        let dispatcher = self
            .self_weak
            .lock()
            .ok()
            .and_then(|g| g.as_ref()?.upgrade());
        if early && (!remote || dispatcher.is_some()) {
            drive_detached(
                dispatcher,
                Arc::clone(engine),
                run_id.clone(),
                actor,
                remote,
            );
            return engine.get_run(run_id);
        }
        engine.drive_run(run_id, actor).await?;
        let run = engine.get_run(run_id)?;
        self.tell_after_a_drive(&run, remote);
        Ok(run)
    }

    /// What follows a round of the daemon's own that read or answered a gate of `run_id`: a run it
    /// `moved` is driven on in a task of its own, and who follows `decisions` hears which ones
    /// wait.
    async fn after_a_round(
        &self,
        engine: &Arc<yunta_engine::engine::Engine>,
        run_id: &RunId,
        moved: bool,
    ) {
        let run = if moved {
            self.drive_on(engine, run_id, Actor::engine(), self.is_remote_mode(), true)
                .await
        } else {
            engine.get_run(run_id)
        };
        match run {
            Ok(run) => self.publish_decisions_change(&run),
            Err(error) => {
                tracing::warn!(run = %run_id, ?error, "Cannot read a run after a round of the daemon");
            }
        }
    }

    /// What follows a drive: the verified check of a `remote` caller's run, the deliveries it
    /// left, and the change every subscriber hears.
    fn tell_after_a_drive(&self, run: &yunta_protocol::views::RunView, remote: bool) {
        if remote {
            self.publish_verified_check(run);
        }
        self.outbox.notify_deliveries();
        self.publish_run_change(run);
    }

    pub(crate) fn publish_run_change(&self, run: &yunta_protocol::views::RunView) {
        broadcast_run_change(
            &self.shared.events_tx,
            &self.last_published_rev,
            run,
            false,
            self.policy.prices(),
        );
    }

    pub(crate) fn publish_decisions_change(&self, run: &yunta_protocol::views::RunView) {
        broadcast_run_change(
            &self.shared.events_tx,
            &self.last_published_rev,
            run,
            true,
            self.policy.prices(),
        );
    }
}

/// Puts `check` on the pull request `number` of `run_id` while the commit it speaks of is the one
/// there, and says whether that is settled: the forge took it, or it has nothing left to say. The
/// merge queue judged the commit since, whose check of it says more than the run's, or the run was
/// deleted, and what the queue found went with it.
fn put_verified_check(
    engine: &yunta_engine::engine::Engine,
    run_id: &RunId,
    number: u64,
    mut check: CommitCheckSpec,
) -> bool {
    let forge = engine.forge();
    let there = forge.get_pull_request(number);
    if !there.is_ok_and(|there| there.head_sha == check.sha) {
        return false;
    }
    match engine.merge_queue_judged(run_id, number, &check.sha) {
        Ok(false) => {}
        Ok(true) => return true,
        Err(_) => return false,
    }
    let Ok(events) = engine.events_for_run(run_id) else {
        return false;
    };
    let digest_of = |event: yunta_domain::event::Event| match event.body {
        EventBody::RunCreated {
            workflow_digest, ..
        } => Some(workflow_digest),
        _ => None,
    };
    let Some(digest) = events.into_iter().find_map(digest_of) else {
        return true;
    };
    check.workflow_digest = digest.as_str().to_string();
    match forge.publish_commit_check(number, &check) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(run = %run_id, %error, "Cannot put a run's check on its pull request");
            false
        }
    }
}

/// Drives `run_id` in a task of its own, for a call that already answered, and then does what the
/// call does after an inline drive, through `dispatcher` when there is one. The call publishes
/// nothing itself: the engine's sink tells subscribers each event as it is written, so the view
/// the call answers with has nothing to add. A drive that fails has no caller left to tell: the
/// run records its own stop, and the task logs the error. A daemon that shuts down ends the drive
/// as it ends an inline one, with no fault, and the next daemon resumes the run.
fn drive_detached(
    dispatcher: Option<Arc<Dispatcher>>,
    engine: Arc<yunta_engine::engine::Engine>,
    run_id: RunId,
    actor: Actor,
    remote: bool,
) {
    tokio::spawn(async move {
        if let Err(error) = engine.drive_run(&run_id, actor).await {
            tracing::warn!(run = %run_id, ?error, "Cannot drive a run after answering its caller");
        }
        if let (Some(dispatcher), Ok(run)) = (dispatcher, engine.get_run(&run_id)) {
            dispatcher.tell_after_a_drive(&run, remote);
        }
    });
}

/// Whether a start is refused only because it finds no place yet, so a later round tries it again.
fn finds_no_place_yet(error: &ProtocolError) -> bool {
    error.code == ErrorCode::Refused
        && matches!(
            error.rule.as_deref(),
            Some("parallel_runs" | "rate_limited")
        )
}

/// Whether a stage is refused for what it asks, so that asking again gets the same answer. Not for
/// a lack of place, nor for the limit of its project, which counts anew the next day or month, nor
/// for a policy that expired or a grant that was taken away, which somebody may give back.
fn is_refused_for_good(error: &ProtocolError) -> bool {
    let waits = finds_no_place_yet(error)
        || matches!(
            error.rule.as_deref(),
            Some(PROJECT_LIMIT | "policy_expired")
        );
    !waits
        && matches!(
            error.code,
            ErrorCode::NotFound | ErrorCode::Invalid | ErrorCode::Refused
        )
}

fn sanitize_local_project_slug(path: &Path) -> String {
    let raw = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("project");
    let mut slug = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || matches!(lower, '-' | '_') {
            slug.push(lower);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_matches('-').to_string()
}

fn canonical_spend_project(project: &str) -> &str {
    let trimmed = project.trim();
    if trimmed.is_empty() || trimmed == yunta_domain::id::ProjectId::example().as_str() {
        "default"
    } else {
        trimmed
    }
}

fn store_err(err: yunta_store::traits::StoreError) -> ProtocolError {
    yunta_engine::engine::store_error_to_protocol(err)
}

pub(crate) fn voice_resync() -> RpcNotification {
    yunta_protocol::views::SubscriptionEvent::ResyncRequired {
        topic: "*".to_string(),
        reason: "voice_lagged".to_string(),
    }
    .into_notification()
}

// The ring, socket broadcast and cross-pod envelope all carry the same policy-filtered fields.
fn redact_voice(msg: &mut VoiceMessage, redactor: &SecretRedactor) {
    msg.text = redactor.redact(&msg.text);
    if let Some(tool) = &mut msg.tool_call {
        tool.name = redactor.redact(&tool.name);
        for value in [&mut tool.command, &mut tool.arguments, &mut tool.result]
            .into_iter()
            .flatten()
        {
            *value = redactor.redact(value);
        }
    }
}

fn publish_voice_frame(
    voice: &VoiceRing,
    events_tx: &broadcast::Sender<RpcNotification>,
    redactor: &SecretRedactor,
    mut msg: VoiceMessage,
) {
    redact_voice(&mut msg, redactor);
    push_and_broadcast_voice_frame(voice, events_tx, msg);
}

fn push_and_broadcast_voice_frame(
    voice: &VoiceRing,
    events_tx: &broadcast::Sender<RpcNotification>,
    msg: VoiceMessage,
) {
    let run_id = msg.run_id.clone();
    let topic = format!("run:{run_id}/voice");
    let notif = yunta_protocol::views::SubscriptionEvent::RunVoice {
        topic,
        run_id,
        message: msg.clone(),
    }
    .into_notification();
    voice.push(msg);
    // best-effort: broadcast live voice frame to any active subscribers.
    let _ = events_tx.send(notif);
}

/// Tells subscribers of `run`: its snapshot when it is newer than the last one told or its pull
/// request went on since, and its open decisions when they differ from the last ones told, or
/// when `force_decisions` asks and nobody was told them at that revision. A view older than one
/// already told says nothing of its own: a caller that read the run before a later event was
/// written would otherwise take the decision that event opened off every subscriber's list.
/// Forced, it tells the newest view's decisions when nobody was told them. Each notice is sent
/// under the tracker's lock, so notices reach the channel in the order their revisions were
/// compared.
fn broadcast_run_change(
    events_tx: &broadcast::Sender<RpcNotification>,
    last_published_rev: &Mutex<PublishedRunState>,
    run: &yunta_protocol::views::RunView,
    force_decisions: bool,
    prices: Prices,
) {
    let open_decisions: Vec<yunta_protocol::views::DecisionSummaryView> =
        run.decisions.iter().filter(|d| d.open).cloned().collect();
    let Ok(mut tracker) = last_published_rev.lock() else {
        send_run_changed(events_tx, run, prices);
        if !open_decisions.is_empty() || force_decisions {
            send_decisions_changed(events_tx, &run.id, run.revision, open_decisions, prices);
        }
        return;
    };
    if tracker.deleted.contains(&run.id) {
        return;
    }
    let prev = tracker.entries.get(&run.id);
    if let Some(newest) = prev.filter(|told| told.is_newer_than(run)) {
        if force_decisions && newest.decisions_rev != Some(newest.run_rev) {
            let (revision, decisions) = (newest.run_rev, newest.open_decisions.clone());
            if let Some(entry) = tracker.entries.get_mut(&run.id) {
                entry.decisions_rev = Some(revision);
            }
            send_decisions_changed(events_tx, &run.id, revision, decisions, prices);
        }
        return;
    }
    let emit_run =
        prev.is_none_or(|p| p.run_rev < run.revision || p.pull_request != run.pull_request);
    let already_sent_decisions = prev.is_some_and(|p| {
        p.decisions_rev == Some(run.revision) && p.open_decisions == open_decisions
    });
    let decisions_differ = match prev {
        Some(p) => p.open_decisions != open_decisions,
        None => !open_decisions.is_empty(),
    };
    let emit_decisions = !already_sent_decisions && (decisions_differ || force_decisions);
    if !emit_run && !emit_decisions {
        return;
    }
    let decisions_rev = if emit_decisions {
        Some(run.revision)
    } else {
        prev.and_then(|p| p.decisions_rev)
    };
    tracker.next_seq = tracker.next_seq.saturating_add(1);
    let order_seq = tracker.next_seq;
    tracker.entries.insert(
        run.id.clone(),
        PublishedRunEntry {
            run_rev: run.revision,
            pull_request: run.pull_request.clone(),
            decisions_rev,
            open_decisions: open_decisions.clone(),
            is_final: run.status.is_final(),
            order_seq,
        },
    );
    if run.status.is_final() {
        tracker.evict_finished_if_over_cap();
    }
    if emit_run {
        send_run_changed(events_tx, run, prices);
    }
    if emit_decisions {
        send_decisions_changed(events_tx, &run.id, run.revision, open_decisions, prices);
    }
}

fn send_run_changed(
    events_tx: &broadcast::Sender<RpcNotification>,
    run: &yunta_protocol::views::RunView,
    prices: Prices,
) {
    let told = yunta_protocol::views::SubscriptionEvent::RunChanged {
        topic: format!("run:{}", run.id),
        change: Box::new(RunChange {
            run_id: run.id.clone(),
            revision: run.revision,
            snapshot: run.clone(),
        }),
    };
    // best-effort: no subscribers may be attached.
    let _ = events_tx.send(told.read_by(Reader::subscribed(prices)).into_notification());
}

fn send_decisions_changed(
    events_tx: &broadcast::Sender<RpcNotification>,
    run_id: &RunId,
    revision: u64,
    decisions: Vec<yunta_protocol::views::DecisionSummaryView>,
    prices: Prices,
) {
    let told = yunta_protocol::views::SubscriptionEvent::DecisionsChanged {
        topic: "decisions".to_string(),
        run_id: run_id.clone(),
        revision,
        decisions,
    };
    // best-effort: no subscribers may be attached.
    let _ = events_tx.send(told.read_by(Reader::subscribed(prices)).into_notification());
}

#[cfg_attr(not(unix), allow(unused_variables))]
fn write_file_atomic(target: &Path, bytes: &[u8], is_person_secret: bool) -> std::io::Result<()> {
    use std::io::Write as _;

    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    #[cfg(unix)]
    let desired_mode: u32 = {
        use std::os::unix::fs::PermissionsExt as _;
        if is_person_secret {
            PERSON_CONFIG_FILE_MODE
        } else {
            std::fs::metadata(target)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(PROJECT_CONFIG_FILE_MODE)
        }
    };
    let mut tmp = tempfile::Builder::new()
        .prefix(".config.yaml.tmp.")
        .tempfile_in(parent)?;
    tmp.write_all(bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(desired_mode))?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(target).map_err(|err| err.error)?;
    Ok(())
}

fn now_epoch_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn parse_params<T: DeserializeOwned>(val: Value) -> Result<T, ProtocolError> {
    let normalized = if val.is_null() { json!({}) } else { val };
    serde_json::from_value(normalized)
        .map_err(|e| ProtocolError::invalid("invalid_params", format!("invalid parameters: {e}")))
}

/// What a client is told right after it subscribes, on Unix sockets and WebSockets alike: the run
/// as it is when it is newer than the one the client has, or the last frames of its agents.
/// Nothing for a run the caller cannot read.
pub(crate) fn build_initial_subscription_frames(
    dispatcher: &Dispatcher,
    auth: &AuthContext,
    sub: &SubscribeParams,
) -> Vec<RpcNotification> {
    use yunta_protocol::views::SubscriptionEvent;

    let Ok(topic) = Topic::parse(&sub.topic) else {
        return Vec::new();
    };
    if dispatcher.authorize_topic_run(auth, &topic).is_err() {
        return Vec::new();
    }
    match topic {
        Topic::Voice(run_id) => dispatcher
            .voice()
            .snapshot(&run_id)
            .into_iter()
            .map(|message| {
                SubscriptionEvent::RunVoice {
                    topic: sub.topic.clone(),
                    run_id: run_id.clone(),
                    message,
                }
                .into_notification()
            })
            .collect(),
        Topic::Run(run_id) => dispatcher
            .engine_for_run_store_backed(&run_id)
            .ok()
            .and_then(|eng| eng.get_run(&run_id).ok())
            .filter(|run| sub.since_revision.is_none_or(|since| run.revision > since))
            .map(|run| {
                let told = SubscriptionEvent::RunChanged {
                    topic: sub.topic.clone(),
                    change: Box::new(RunChange {
                        run_id: run.id.clone(),
                        revision: run.revision,
                        snapshot: run,
                    }),
                };
                let reader = Reader::subscribed(dispatcher.policy.prices());
                told.read_by(reader).into_notification()
            })
            .into_iter()
            .collect(),
        Topic::Runs | Topic::Decisions | Topic::MergeQueue | Topic::Initiatives => Vec::new(),
    }
}

/// Returns `true` when `notif` matches one of the topics currently tracked in `subscribed`.
pub(crate) fn notification_matches(subscribed: &HashSet<String>, notif: &RpcNotification) -> bool {
    if subscribed.is_empty() || notif.method != yunta_protocol::views::SUBSCRIPTION_EVENT_METHOD {
        return false;
    }
    let Some(topic) = notif
        .params
        .get("topic")
        .and_then(serde_json::Value::as_str)
    else {
        return false;
    };
    if topic == "*"
        && notif
            .params
            .get("reason")
            .and_then(serde_json::Value::as_str)
            == Some("voice_lagged")
    {
        return subscribed.iter().any(|topic| topic.ends_with("/voice"));
    }
    if topic == "*" || subscribed.contains(topic) {
        return true;
    }
    // Whoever follows `runs` hears of the state of each run, not of what its agents say.
    subscribed.contains("runs") && matches!(Topic::parse(topic), Ok(Topic::Run(_)))
}

fn enforce_token_project_scope(
    auth: &AuthContext,
    target: &mut Option<String>,
) -> Result<(), ProtocolError> {
    if let Some(ref scoped_project) = auth.project {
        match target.as_deref() {
            None => *target = Some(scoped_project.clone()),
            Some(req_proj) if req_proj == scoped_project.as_str() => {}
            Some(other) => {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("project_scope_denied"),
                    format!(
                        "caller scoped to project `{scoped_project}` cannot mint a token for `{other}`"
                    ),
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_local_project_root_path(raw: &str) -> Result<PathBuf, ProtocolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProtocolError::invalid(
            "invalid_project_root",
            "initialize `project_root` cannot be empty",
        ));
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err(ProtocolError::invalid(
            "invalid_project_root",
            format!("local `project_root` `{trimmed}` must be an absolute path"),
        ));
    }
    let canon = std::fs::canonicalize(path).map_err(|err| {
        ProtocolError::invalid(
            "invalid_project_root",
            format!("cannot resolve local `project_root` `{trimmed}`: {err}"),
        )
    })?;
    if !canon.is_dir() {
        return Err(ProtocolError::invalid(
            "invalid_project_root",
            format!(
                "local `project_root` `{}` is not a directory",
                canon.display()
            ),
        ));
    }
    Ok(canon)
}

/// What a caller who asks for `refresh` gets. A CLI starts on this machine, and a list is
/// downloaded, for its own people and for an administrator of the whole server. Everyone else reads
/// what the daemon has.
fn refresh_allowed(
    auth: &AuthContext,
    refresh: yunta_protocol::methods::Refresh,
) -> yunta_protocol::methods::Refresh {
    let may_ask = !auth.remote
        || (auth.role == yunta_protocol::methods::Role::Admin && auth.project.is_none());
    if may_ask {
        refresh
    } else {
        yunta_protocol::methods::Refresh::Never
    }
}

fn normalize_optional_project_id(raw: &mut Option<String>) -> Option<String> {
    let norm = raw
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    *raw = norm.clone();
    norm
}

/// Enforces tenant project isolation when `auth.project` is set, returning `Forbidden`
/// (`project_scope_denied`) whenever `target_project` does not match the caller's bound project.
fn require_project_access(
    auth: &AuthContext,
    target_project: &str,
    action: &str,
) -> Result<(), ProtocolError> {
    if let Some(scoped) = auth.project.as_deref() {
        if target_project != scoped {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("project_scope_denied"),
                format!(
                    "token is scoped to project `{scoped}`; cannot {action} `{target_project}`"
                ),
            ));
        }
    }
    Ok(())
}

fn require_initiative_spec_project_access(
    auth: &AuthContext,
    spec: &yunta_domain::initiative::InitiativeSpec,
    action: &str,
) -> Result<(), ProtocolError> {
    if auth.project.is_none() {
        return Ok(());
    }
    for stage in &spec.stages {
        require_project_access(auth, &stage.project_id, action)?;
    }
    Ok(())
}

/// Ensures `Role::Worker` callers can only register, heartbeat, claim, stream, or release
/// using the exact `worker_id` bound to their authenticated token identity (`auth.actor_id`).
fn enforce_worker_actor_binding(auth: &AuthContext, worker_id: &str) -> Result<(), ProtocolError> {
    if auth.role == yunta_protocol::methods::Role::Worker && worker_id.trim() != auth.actor_id {
        return Err(ProtocolError::new(
            ErrorCode::Forbidden,
            Some("worker_id_mismatch"),
            format!(
                "worker token `{}` cannot act as worker_id `{worker_id}`",
                auth.actor_id
            ),
        ));
    }
    Ok(())
}

fn canonical_config_lock_key(path: &Path) -> PathBuf {
    path.parent()
        .and_then(|p| std::fs::canonicalize(p).ok())
        .map(|dir| match path.file_name() {
            Some(name) => dir.join(name),
            None => dir,
        })
        .unwrap_or_else(|| path.to_path_buf())
}

fn random_draft_lease_holder_id() -> Result<String, ProtocolError> {
    /// Number of OS CSPRNG entropy bytes (`128` bits) embedded in each draft mutation lease holder ID.
    const DRAFT_LEASE_ENTROPY_BYTES: usize = 16;
    let mut rnd = [0u8; DRAFT_LEASE_ENTROPY_BYTES];
    getrandom::fill(&mut rnd).map_err(|err| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("entropy_unavailable"),
            format!("OS cryptographic randomness unavailable: {err}"),
        )
    })?;
    Ok(format!("wfd-{}", const_hex::encode(rnd)))
}

fn propagate_policy_to_engine_maps(
    default_engine: &Arc<yunta_engine::engine::Engine>,
    project_engines: &Arc<Mutex<BTreeMap<String, Arc<yunta_engine::engine::Engine>>>>,
    local_root_engines: &Arc<Mutex<BTreeMap<PathBuf, Arc<yunta_engine::engine::Engine>>>>,
    active_pol: Option<yunta_domain::policy::OrgPolicy>,
) {
    default_engine.set_active_policy(active_pol.clone());
    if let Ok(engines) = project_engines.lock() {
        for eng in engines.values() {
            eng.set_active_policy(active_pol.clone());
        }
    }
    if let Ok(engines) = local_root_engines.lock() {
        for eng in engines.values() {
            eng.set_active_policy(active_pol.clone());
        }
    }
}

struct WorkflowDraftCommitSpec {
    git: yunta_workspace::git::HermeticGit,
    repo_root: PathBuf,
    remote: String,
    remote_auth: yunta_workspace::git::RemoteGitAuth,
    workflow_name: String,
    branch: String,
    base_branch: String,
    expected_draft_head_sha: Option<String>,
    pending_draft_head_sha: Option<String>,
    source: String,
    store: Arc<yunta_store::backend::ControlStore>,
    lock_key: String,
    lock_holder: String,
    lease_lost: Arc<std::sync::atomic::AtomicBool>,
    existing_draft: Option<yunta_store::server_state::PersistedWorkflowDraftPr>,
}

fn check_draft_lease_sync(spec: &WorkflowDraftCommitSpec) -> Result<(), ProtocolError> {
    let still_held = !spec.lease_lost.load(std::sync::atomic::Ordering::Acquire)
        && spec
            .store
            .is_merge_queue_reconcile_lock_held(&spec.lock_key, &spec.lock_holder, now_epoch_ms())
            .map_err(store_err)?;
    if !still_held {
        return Err(ProtocolError::conflict(
            "workflow_draft_busy",
            json!({ "workflow": spec.workflow_name }),
            "workflow draft mutation lease expired before git push; reload and retry save",
        ));
    }
    Ok(())
}

fn publish_workflow_draft_branch_commit_sync(
    spec: &WorkflowDraftCommitSpec,
) -> Result<Option<String>, ProtocolError> {
    let tracked_commit_present = spec
        .existing_draft
        .as_ref()
        .is_some_and(|d| !d.head_sha.trim().is_empty() || !d.pending_head_sha.trim().is_empty());
    if !spec.repo_root.join(".git").exists()
        || spec
            .git
            .rev_parse(&spec.repo_root, "HEAD^{commit}")
            .is_err()
    {
        if tracked_commit_present {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("git_unavailable"),
                "cannot update commit-tracked workflow draft while Git metadata or HEAD commit is unavailable",
            ));
        }
        return Ok(None);
    }
    let has_remote = spec
        .git
        .run(&spec.repo_root, &["remote", "get-url", "--", &spec.remote])
        .is_ok();
    let (expected_remote_sha, start_sha) = if has_remote {
        let remote_sha = spec
            .git
            .ls_remote_branch_sha_with_auth(
                &spec.repo_root,
                &spec.remote,
                &spec.branch,
                &spec.remote_auth,
            )
            .map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("forge_workflow_fetch"),
                    format!(
                        "failed checking remote workflow draft branch `{}`: {e}",
                        spec.branch
                    ),
                )
            })?;
        if let (Some(ref exp), Some(ref live)) = (&spec.expected_draft_head_sha, &remote_sha) {
            let matches_pending = spec
                .pending_draft_head_sha
                .as_deref()
                .is_some_and(|p| p == live);
            if exp != live && !matches_pending {
                return Err(ProtocolError::conflict(
                    "stale_revision",
                    json!({ "found": live }),
                    format!(
                        "workflow draft branch `{}` moved on remote (`{live}` vs expected `{exp}`); reload and retry save",
                        spec.branch
                    ),
                ));
            }
        }
        let start = if let Some(ref rsha) = remote_sha {
            spec.git
                .fetch_with_auth(
                    &spec.repo_root,
                    &spec.remote,
                    &spec.branch,
                    &spec.remote_auth,
                )
                .map_err(|e| {
                    ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some("forge_workflow_fetch"),
                        format!(
                            "failed fetching remote workflow draft branch `{}`: {e}",
                            spec.branch
                        ),
                    )
                })?;
            spec.git
                .rev_parse(&spec.repo_root, &format!("{rsha}^{{commit}}"))
                .map_err(|e| {
                    ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some("forge_workflow_fetch"),
                        format!(
                            "fetched remote workflow draft commit `{rsha}` missing locally: {e}"
                        ),
                    )
                })?
        } else {
            // best-effort: refresh remote base branch before branching a new workflow draft.
            let _ = spec.git.fetch_with_auth(
                &spec.repo_root,
                &spec.remote,
                &spec.base_branch,
                &spec.remote_auth,
            );
            spec.git
                .rev_parse(
                    &spec.repo_root,
                    &format!("refs/remotes/{}/{}", spec.remote, spec.base_branch),
                )
                .or_else(|_| {
                    spec.git
                        .rev_parse(&spec.repo_root, &format!("refs/heads/{}", spec.base_branch))
                })
                .or_else(|_| spec.git.rev_parse(&spec.repo_root, "HEAD"))
                .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("git"), e.to_string()))?
        };
        (remote_sha, start)
    } else {
        let start = spec
            .expected_draft_head_sha
            .as_deref()
            .and_then(|sha| {
                spec.git
                    .rev_parse(&spec.repo_root, &format!("{sha}^{{commit}}"))
                    .ok()
            })
            .or_else(|| {
                spec.git
                    .rev_parse(&spec.repo_root, &format!("refs/heads/{}", spec.branch))
                    .ok()
            })
            .or_else(|| {
                spec.git
                    .rev_parse(&spec.repo_root, &format!("refs/heads/{}", spec.base_branch))
                    .ok()
            })
            .or_else(|| spec.git.rev_parse(&spec.repo_root, "HEAD").ok())
            .ok_or_else(|| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("git"),
                    "unable to resolve base commit",
                )
            })?;
        (None, start)
    };

    let tmp_dir = tempfile::Builder::new()
        .prefix("yunta-wf-draft-")
        .tempdir()
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    let wt_path = tmp_dir.path().join("wt");
    let wt_str = wt_path.to_string_lossy().into_owned();
    spec.git
        .run(
            &spec.repo_root,
            &["worktree", "add", "--detach", &wt_str, &start_sha],
        )
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("git"), e.to_string()))?;

    struct DraftWorktreeGuard<'a> {
        git: &'a yunta_workspace::git::HermeticGit,
        repo_root: &'a Path,
        wt_str: String,
    }
    impl Drop for DraftWorktreeGuard<'_> {
        fn drop(&mut self) {
            // best-effort: clean up temporary detached worktree after committing draft workflow.
            let _ = self.git.run(
                self.repo_root,
                &["worktree", "remove", "--force", &self.wt_str],
            );
        }
    }
    let _wt_guard = DraftWorktreeGuard {
        git: &spec.git,
        repo_root: &spec.repo_root,
        wt_str,
    };

    let yunta_dir = wt_path.join(".yunta");
    if let Ok(meta) = std::fs::symlink_metadata(&yunta_dir) {
        if meta.file_type().is_symlink() {
            return Err(ProtocolError::refused(
                "symlink_escape",
                "refusing to write workflow draft through symlinked `.yunta` directory",
            ));
        }
    }
    let workflows_dir = yunta_dir.join("workflows");
    if let Ok(meta) = std::fs::symlink_metadata(&workflows_dir) {
        if meta.file_type().is_symlink() {
            return Err(ProtocolError::refused(
                "symlink_escape",
                "refusing to write workflow draft through symlinked `.yunta/workflows` directory",
            ));
        }
    }
    std::fs::create_dir_all(&workflows_dir)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
    let target_file = workflows_dir.join(format!("{}.yaml", spec.workflow_name));
    if let Ok(meta) = std::fs::symlink_metadata(&target_file) {
        if meta.file_type().is_symlink() {
            return Err(ProtocolError::refused(
                "symlink_escape",
                "refusing to overwrite symlinked workflow file in draft branch",
            ));
        }
    }
    std::fs::write(&target_file, spec.source.as_bytes())
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;

    let rel_path = format!(".yunta/workflows/{}.yaml", spec.workflow_name);
    spec.git
        .run(&wt_path, &["add", "--", &rel_path])
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("git"), e.to_string()))?;
    let has_staged_changes = spec
        .git
        .run(&wt_path, &["diff", "--cached", "--quiet"])
        .is_err();
    if has_staged_changes {
        let msg = format!("Update workflow `{}`", spec.workflow_name);
        spec.git
            .run(
                &wt_path,
                &[
                    "-c",
                    "user.name=Yunta",
                    "-c",
                    "user.email=yunta@localhost",
                    "commit",
                    "-m",
                    &msg,
                ],
            )
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("git"), e.to_string()))?;
    }
    let commit_sha = spec
        .git
        .rev_parse(&wt_path, "HEAD")
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("git"), e.to_string()))?;
    // Re-check durable lease ownership RIGHT BEFORE persisting pending_head_sha and executing
    // `git push`, and record `pending_head_sha` via CAS so an interrupted forge update after a
    // successful push recovers cleanly on the next save without stranding the draft branch.
    check_draft_lease_sync(spec)?;
    if let Some(ref existing) = spec.existing_draft {
        if existing.pending_head_sha != commit_sha {
            let mut pending_row = existing.clone();
            pending_row.pending_head_sha = commit_sha.clone();
            pending_row.updated_at_ms = now_epoch_ms();
            let marked = spec
                .store
                .cas_upsert_workflow_draft_pr(&pending_row, Some(existing.revision.as_str()))
                .map_err(store_err)?;
            if !marked {
                return Err(ProtocolError::conflict(
                    "stale_revision",
                    json!({ "workflow": spec.workflow_name }),
                    "workflow draft changed concurrently before git push; reload and retry save",
                ));
            }
        }
    }
    check_draft_lease_sync(spec)?;
    if has_remote {
        spec.git
            .push_commit_with_auth(
                &spec.repo_root,
                &spec.remote,
                &commit_sha,
                &spec.branch,
                expected_remote_sha.as_deref(),
                &spec.remote_auth,
            )
            .map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Conflict,
                    Some("forge_workflow_push"),
                    format!(
                        "failed pushing workflow draft branch `{}`: {e}",
                        spec.branch
                    ),
                )
            })?;
    }
    // Update the local branch ref strictly AFTER remote publication succeeds so a failed push
    // can never leave a pod's local ref ahead of the remote draft branch.
    spec.git
        .run(
            &spec.repo_root,
            &[
                "update-ref",
                &format!("refs/heads/{}", spec.branch),
                &commit_sha,
            ],
        )
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("git"), e.to_string()))?;
    Ok(Some(commit_sha))
}

fn extract_workflow_yaml_from_pr_body(body: &str) -> Option<String> {
    let (_, rest) = body.split_once("```yaml\n")?;
    let (yaml, _) = rest.rsplit_once("\n```")?;
    Some(yaml.to_string())
}

fn load_remote_workflow_draft_view_sync(
    forge: &Arc<dyn yunta_forge::port::ForgePort>,
    git: &yunta_workspace::git::HermeticGit,
    repo_root: &Path,
    remote: &str,
    remote_auth: &yunta_workspace::git::RemoteGitAuth,
    workflow_name: &str,
    draft: &yunta_store::server_state::PersistedWorkflowDraftPr,
) -> Result<Option<yunta_protocol::views::WorkflowSourceView>, ProtocolError> {
    let live_pr = match forge.get_pull_request(draft.pr_number) {
        Ok(pr)
            if !matches!(
                pr.state,
                yunta_forge::port::PullRequestState::Closed
                    | yunta_forge::port::PullRequestState::Merged
            ) =>
        {
            pr
        }
        Ok(_) | Err(yunta_forge::port::ForgeError::NotFound { .. }) => return Ok(None),
        Err(err) => {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("forge"),
                err.to_string(),
            ));
        }
    };
    let rel_path = format!(".yunta/workflows/{workflow_name}.yaml");
    let has_git = repo_root.join(".git").exists() && git.rev_parse(repo_root, "HEAD").is_ok();
    let has_remote = has_git
        && git
            .run(repo_root, &["remote", "get-url", "--", remote])
            .is_ok();
    let persisted_sha = (!draft.head_sha.trim().is_empty()).then_some(draft.head_sha.trim());
    let target_sha = persisted_sha
        .or_else(|| (!live_pr.head_sha.trim().is_empty()).then_some(live_pr.head_sha.trim()));
    let mut git_source: Option<String> = None;
    if has_git {
        if let Some(sha) = target_sha {
            let commit_spec = format!("{sha}^{{commit}}");
            if git.rev_parse(repo_root, &commit_spec).is_err() && has_remote {
                // best-effort: fetch remote draft branch when another pod published a newer commit.
                let _ = git.fetch_with_auth(repo_root, remote, &draft.branch_name, remote_auth);
                if git.rev_parse(repo_root, &commit_spec).is_err() {
                    // best-effort: fallback direct commit-SHA fetch for non-tip tracked revisions.
                    let _ = git.fetch_with_auth(repo_root, remote, sha, remote_auth);
                }
            }
            if git.rev_parse(repo_root, &commit_spec).is_ok() {
                git_source = git.show_file_at_rev(repo_root, sha, &rel_path).ok();
            }
        }
    }
    let source = if let Some(src) = git_source {
        Some(src)
    } else if persisted_sha.is_some() {
        // Never fall back to mutable PR body YAML when a tracked git commit SHA is persisted.
        return Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("stale_workflow_draft"),
            format!(
                "tracked workflow draft commit `{}` is unavailable in git object store for PR #{} (live head `{}`); refusing unverified PR body fallback",
                draft.head_sha, draft.pr_number, live_pr.head_sha
            ),
        ));
    } else {
        extract_workflow_yaml_from_pr_body(&live_pr.body)
    };
    let Some(source) = source else {
        return Ok(None);
    };
    let wf = yunta_domain::workflow::parse_workflow(&source)
        .map_err(|e| ProtocolError::invalid("workflow_parse", e.to_string()))?;
    let inputs = yunta_protocol::views::WorkflowInputView::declared(&wf);
    let mut gates: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (nid, node) in &wf.nodes {
        if let yunta_domain::workflow::NodeKind::Gate(g) = &node.kind {
            gates.insert(
                nid.to_string(),
                g.options.iter().map(|o| o.id.to_string()).collect(),
            );
        }
    }
    let revision = if draft.revision.is_empty() {
        format!("draft-pr#{}", draft.pr_number)
    } else {
        draft.revision.clone()
    };
    Ok(Some(yunta_protocol::views::WorkflowSourceView {
        name: workflow_name.to_string(),
        place: WorkflowPlace::Project,
        source,
        revision,
        inputs,
        gates,
    }))
}

/// Takes out of a receipt what a remote reader may not see of each session's launch.
fn redact_receipt_launches_for_remote(receipt: &mut yunta_domain::document::Receipt) {
    for s in &mut receipt.sessions {
        s.launch = s.launch.redacted_for_remote();
    }
}

#[cfg(test)]
mod outbox_redactor_tests {
    use super::*;

    #[test]
    fn outbox_redactor_includes_peer_project_engine_secrets_and_caches_compiled_redactor() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo_a = tmp.path().join("repo-a");
        let repo_b = tmp.path().join("repo-b");
        let person_a = tmp.path().join("person-a");
        let person_b = tmp.path().join("person-b");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&repo_a).expect("repo_a");
        std::fs::create_dir_all(&repo_b).expect("repo_b");
        std::fs::create_dir_all(&person_a).expect("person_a");
        std::fs::create_dir_all(&person_b).expect("person_b");
        std::fs::create_dir_all(&data).expect("data");

        let peer_secret = "PEER_CONFIG_SECRET_9876543210";
        let secret_file = tmp.path().join("peer-secret.txt");
        std::fs::write(&secret_file, peer_secret).expect("secret_file");
        std::fs::write(
            person_b.join("config.yaml"),
            format!(
                "version: 1\nsecrets:\n  PEER_TOK:\n    file: {}\n",
                secret_file.display()
            ),
        )
        .expect("person_b config");

        let clock: yunta_engine::engine::Clock =
            Arc::new(|| yunta_domain::id::Timestamp(1_700_000_000_000));
        let engine_a = Arc::new(
            yunta_engine::engine::Engine::open(
                repo_a,
                person_a,
                data.clone(),
                Arc::new(yunta_forge::port::InMemoryForge::default()),
                Arc::clone(&clock),
                false,
                yunta_testkit::host::host_paths(tmp.path().join("home")),
            )
            .expect("engine_a"),
        );
        let dispatcher = Dispatcher::new(
            Arc::clone(&engine_a),
            data.join("daemon.sock"),
            "test".into(),
        )
        .expect("dispatcher");
        let engine_b = Arc::new(
            yunta_engine::engine::Engine::open(
                repo_b,
                person_b,
                data.join("peer-b"),
                Arc::new(yunta_forge::port::InMemoryForge::default()),
                clock,
                false,
                yunta_testkit::host::host_paths(tmp.path().join("home")),
            )
            .expect("peer engine_b"),
        );
        dispatcher
            .project_engines
            .lock()
            .expect("lock project_engines")
            .insert("proj-b".to_string(), Arc::clone(&engine_b));

        let r1 = dispatcher.outbox.active_redactor();
        let r2 = dispatcher.outbox.active_redactor();
        assert!(
            Arc::ptr_eq(&r1, &r2),
            "unchanged outbox secrets/patterns must reuse cached SecretRedactor"
        );
        let scrubbed = r1.redact(&format!("leaked={peer_secret}"));
        assert!(
            !scrubbed.contains(peer_secret),
            "outbox redactor must scrub peer project engine secrets: {scrubbed}"
        );

        // `daemon.diagnose` must also scrub peer project secrets from `daemon_log_tail`.
        dispatcher
            .daemon_log
            .lock()
            .expect("lock daemon_log")
            .push(format!("peer log entry secret={peer_secret}"));
        let diag_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let diag_val = diag_rt
            .block_on(dispatcher.dispatch(
                "daemon.diagnose",
                serde_json::json!({}),
                yunta_domain::event::Surface::Cli,
                &AuthContext::local_admin("test".to_string()),
                None,
                false,
            ))
            .and_then(|answer| answer.read_by(Reader::subscribed(Prices::Shown)))
            .expect("daemon.diagnose");
        let diag_json = serde_json::to_string(&diag_val).expect("serialize diagnose");
        assert!(
            !diag_json.contains(peer_secret),
            "daemon.diagnose in-memory log tail must scrub peer project secrets: {diag_json}"
        );

        // Also verify the primary rolling log file path (`<data_dir>/logs/daemon.log`).
        let log_dir = data.join("logs");
        std::fs::create_dir_all(&log_dir).expect("log_dir");
        std::fs::write(
            log_dir.join("daemon.log"),
            format!("{{\"message\":\"rolling entry secret={peer_secret}\"}}\n"),
        )
        .expect("write rolling daemon.log");
        let rolling_diag_val = diag_rt
            .block_on(dispatcher.dispatch(
                "daemon.diagnose",
                serde_json::json!({}),
                yunta_domain::event::Surface::Cli,
                &AuthContext::local_admin("test".to_string()),
                None,
                false,
            ))
            .and_then(|answer| answer.read_by(Reader::subscribed(Prices::Shown)))
            .expect("daemon.diagnose rolling");
        let rolling_json = serde_json::to_string(&rolling_diag_val).expect("serialize rolling");
        assert!(
            rolling_json.contains("rolling entry secret=[REDACTED]"),
            "daemon.diagnose must read and scrub rolling daemon.log: {rolling_json}"
        );
        assert!(
            !rolling_json.contains(peer_secret),
            "daemon.diagnose rolling log tail must not leak peer project secrets: {rolling_json}"
        );
    }
}

#[cfg(test)]
mod run_change_tests {
    use super::*;
    use yunta_domain::event::DecisionKind;
    use yunta_domain::id::NodePath;
    use yunta_protocol::usage::UsageView;
    use yunta_protocol::views::{
        DecisionSummaryView, PullRequestView, RouteView, RunView, SubscriptionEvent,
    };

    fn run_at(revision: u64, gate_open: bool) -> RunView {
        let gate = DecisionSummaryView {
            id: DecisionId::example(),
            kind: DecisionKind::Gate,
            node: NodePath::parse("approve").expect("a node path"),
            open: true,
            about_the_checks: false,
            limit_reached: None,
            can_resolve: None,
            note_count: 0,
            resolved_option: None,
            expires_at: None,
        };
        RunView {
            id: RunId::example(),
            revision,
            workflow: "demo".into(),
            status: RunStatus::Running,
            stop_reason: None,
            limit_reached: None,
            outcome: None,
            request: None,
            base_sha: "abc123".into(),
            head_commit: "abc123".into(),
            branch: None,
            route: RouteView::default(),
            tasks: Vec::new(),
            decisions: if gate_open { vec![gate] } else { Vec::new() },
            failures: Vec::new(),
            follows: None,
            findings: Vec::new(),
            sessions: Vec::new(),
            usage: UsageView::default(),
            trees: Vec::new(),
            delivery: Vec::new(),
            pull_request: None,
            receipt: None,
            worker_recovery: None,
            work_item_fingerprint: None,
            project: None,
            stopped_on: None,
            target: None,
        }
    }

    /// Every notice the channel holds, in the order sent.
    fn told(rx: &mut broadcast::Receiver<RpcNotification>) -> Vec<String> {
        let mut told = Vec::new();
        while let Ok(notif) = rx.try_recv() {
            told.push(match SubscriptionEvent::from_notification(&notif) {
                Some(SubscriptionEvent::RunChanged { change, .. }) => {
                    format!("run at {}", change.revision)
                }
                Some(SubscriptionEvent::DecisionsChanged {
                    revision,
                    decisions,
                    ..
                }) => format!("{} open at {revision}", decisions.len()),
                _ => "another notice".to_string(),
            });
        }
        told
    }

    /// A call that read the run before its gate opened publishes after the event sink told the
    /// gate. Its older view takes no decision back off a subscriber's list, forced or not.
    #[test]
    fn an_older_view_never_takes_back_a_decision_a_newer_view_told() {
        let (tx, mut rx) = broadcast::channel(16);
        let tracker = Mutex::new(PublishedRunState::default());

        broadcast_run_change(&tx, &tracker, &run_at(3, true), false, Prices::Shown);
        assert_eq!(told(&mut rx), ["run at 3", "1 open at 3"]);

        broadcast_run_change(&tx, &tracker, &run_at(2, false), false, Prices::Shown);
        broadcast_run_change(&tx, &tracker, &run_at(2, false), true, Prices::Shown);
        assert_eq!(told(&mut rx), Vec::<String>::new());

        broadcast_run_change(&tx, &tracker, &run_at(4, false), false, Prices::Shown);
        assert_eq!(told(&mut rx), ["run at 4", "0 open at 4"]);
    }

    /// The pull request of a finished run goes on after its last event, so whoever follows the
    /// run hears that it merged, or that the forge stopped answering, once, at the revision the
    /// run ended with. A merge is its end: who read the run before it takes nothing back.
    #[test]
    fn a_pull_request_that_goes_on_after_the_run_is_told_at_the_same_revision() {
        let (tx, mut rx) = broadcast::channel(16);
        let tracker = Mutex::new(PublishedRunState::default());
        let finished = |state: &str, stale: bool| RunView {
            status: RunStatus::Finished,
            pull_request: Some(PullRequestView {
                number: 212,
                url: "https://example.com/pull/212".into(),
                head_branch: "yunta/retry".into(),
                base_branch: "main".into(),
                state: state.into(),
                merge_commit: None,
                stale,
            }),
            ..run_at(9, false)
        };
        for (state, stale, tells) in [
            ("open", false, vec!["run at 9"]),
            ("open", false, vec![]),
            ("open", true, vec!["run at 9"]),
            ("open", true, vec![]),
            ("open", false, vec!["run at 9"]),
            ("merged", false, vec!["run at 9"]),
            ("merged", false, vec![]),
            ("open", false, vec![]),
        ] {
            broadcast_run_change(&tx, &tracker, &finished(state, stale), false, Prices::Shown);
            assert_eq!(told(&mut rx), tells, "{state} {stale}");
        }
    }

    /// Nothing is told of a deleted run, also when the task that drove it comes with the run as
    /// it left it, after more deletions than the finished runs the daemon remembers and a while in
    /// which nobody listened.
    #[test]
    fn a_deleted_run_is_not_told_of_again() {
        let (tx, mut rx) = broadcast::channel(16);
        let tracker = Mutex::new(PublishedRunState::default());
        broadcast_run_change(&tx, &tracker, &run_at(3, true), false, Prices::Shown);
        assert_eq!(told(&mut rx), ["run at 3", "1 open at 3"]);

        let mut state = tracker.lock().unwrap();
        state.bury(&RunId::example());
        for later in 0..MAX_FINISHED_PUBLISHED_RUNS {
            state.bury(&RunId::from_parts(later as u64, 0));
        }
        state.remove(&RunId::example());
        drop(state);
        broadcast_run_change(&tx, &tracker, &run_at(4, false), false, Prices::Shown);
        broadcast_run_change(&tx, &tracker, &run_at(4, false), true, Prices::Shown);
        assert_eq!(told(&mut rx), Vec::<String>::new());
    }

    /// Whoever asks again about an old run puts its check once, though the daemon put those of as
    /// many newer runs as it remembers.
    #[test]
    fn the_check_of_a_run_older_than_the_rest_is_put_once() {
        let mut checks = ChecksPut::default();
        let run = |created_at: usize| RunId::from_parts(created_at as u64, 0);
        let (receipt, next_receipt) = (Digest::of_bytes(b"receipt"), Digest::of_bytes(b"next"));
        for newer in 0..MAX_FINISHED_PUBLISHED_RUNS {
            assert!(checks.is_new(&run(10 + newer), &receipt));
        }
        for old in [run(1), run(2)] {
            assert!(checks.is_new(&old, &receipt));
        }
        for old in [run(1), run(2)] {
            assert!(!checks.is_new(&old, &receipt));
            assert!(checks.is_new(&old, &next_receipt));
        }
        assert_eq!(checks.0.len(), MAX_FINISHED_PUBLISHED_RUNS);
    }

    /// Nobody is told an empty list when a run is first seen, so a forced call tells it. Forced
    /// with an older view, it tells the newest view's list once and never the older view's.
    #[test]
    fn a_forced_older_view_tells_the_newest_decisions_nobody_was_told() {
        let (tx, mut rx) = broadcast::channel(16);
        let tracker = Mutex::new(PublishedRunState::default());

        broadcast_run_change(&tx, &tracker, &run_at(3, false), false, Prices::Shown);
        assert_eq!(told(&mut rx), ["run at 3"]);

        broadcast_run_change(&tx, &tracker, &run_at(2, true), true, Prices::Shown);
        assert_eq!(told(&mut rx), ["0 open at 3"]);

        broadcast_run_change(&tx, &tracker, &run_at(2, true), true, Prices::Shown);
        assert_eq!(told(&mut rx), Vec::<String>::new());
    }
}

#[cfg(test)]
mod voice_preview_tests {
    use super::*;

    /// Reached by: `crates/server/src/cluster_runtime.rs`
    #[test]
    fn activity_is_redacted_before_broadcast_and_survives_the_notify_limit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut message = VoiceMessage {
            run_id: RunId::example(),
            session_id: yunta_domain::id::SessionId::example(),
            seq: 2,
            first_seq: 2,
            at: yunta_domain::id::Timestamp::example(),
            turn: Some(1),
            kind: "tool_error".into(),
            text: "hidden".into(),
            tool_call: Some(Box::new(yunta_protocol::views::ToolCallView {
                id: 1,
                name: "hidden".into(),
                command: Some("run hidden".into()),
                arguments: Some("hidden".into()),
                result: Some("hidden💡\n".repeat(3000)),
                ..Default::default()
            })),
            stand_in: None,
        };
        redact_voice(&mut message, &SecretRedactor::new(["hidden".into()]));
        assert!(!format!("{message:?}").contains("hidden"));
        let json = serialize_bounded_voice_notify("one", message).ok_or("activity lost")?;
        assert!(json.len() <= yunta_store::postgres::pubsub::MAX_PG_NOTIFY_BYTES);
        let envelope: crate::cluster_runtime::VoiceNotifyEnvelope = serde_json::from_str(&json)?;
        let view = envelope.message.tool_call.ok_or("preview lost")?;
        assert_eq!(view.id, 1);
        assert_eq!(view.command.as_deref(), Some("run [REDACTED]"));
        assert!(view.result.is_some_and(|s| s.ends_with('…')));
        Ok(())
    }
}
