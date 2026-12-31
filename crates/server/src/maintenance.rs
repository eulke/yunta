//! Outer daemon service router, cross-transition shared process state, and
//! local-only Maintenance Mode for safe storage repair and evolution.
//!
//! [`Dispatcher`] remains strictly Ready-only with a live [`yunta_engine::engine::Engine`].
//! [`DaemonService`] wraps an atomic [`DaemonRuntime`] (`Maintenance` or `Ready`)
//! alongside [`SharedDaemonState`] so active Unix socket and WebSocket subscribers,
//! browser session cookies, the single on-demand loopback web listener, active
//! client accounting, and graceful shutdown signals survive `Maintenance -> Ready`
//! transitions without dropping connections or double-binding listeners.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::broadcast;
use tokio_util::task::TaskTracker;
use yunta_domain::breakdown::counted;
use yunta_domain::event::Surface;
use yunta_domain::policy::PolicyKeyPair;
use yunta_engine::engine::{store_error_to_protocol, Clock, Engine, ReceiptBodyRenderer};
use yunta_engine::prices::ListClient;
use yunta_engine::trust::DaemonCaBundle;
use yunta_forge::port::{ForgeFactory, ForgePort};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AckResult, Capability, DaemonStopParams, DiagnoseBundle, DiagnoseParams, InitializeParams,
    InitializeResult, Method, Role, SubscribeParams, SubscribeResult, TokenCreateParams,
    TokenPurpose, PROTOCOL_VERSION,
};
use yunta_protocol::rpc::{RpcNotification, RpcRequest, RpcResponse};
use yunta_protocol::views::{
    daemon_notices, AppliedMigrationView, DaemonStatusView, MigrationApplyParams,
    MigrationApplyResult, MigrationDomain, MigrationPlanParams, MigrationPlanView, MigrationRisk,
    MigrationSeverity, PendingMigrationView,
};
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::host_paths::HostPaths;
use yunta_store::backend::{BlobBackend, ControlStore};
use yunta_store::blobs::LocalBlobStore;
use yunta_store::migrations::{
    apply_sqlite_maintenance_steps, inspect_sqlite_readonly, SqliteInspectionReport,
    SqliteMaintenanceRequest, PROJECTION_VERSION, SCHEMA_VERSION,
};

use crate::auth::{AuthContext, TokenStore, WebSessionStore, WEB_TOKEN_TTL_MS};
use crate::dispatch::{
    build_initial_subscription_frames, validate_local_project_root_path, ActiveClientGuard,
    Dispatcher, LocalProjectContext,
};
use crate::gateway::GatewayConfig;
use crate::http::RemoteServer;
use crate::oidc::OidcVerifier;
use crate::outbox::WebhookWorkerConfig;
use crate::policy::{inspect_persisted_policy_bundle, PolicyAttachError, PolicyManager};
use crate::topic::Topic;

/// Broadcast buffer size for live subscription notifications shared across daemon transitions.
const SHARED_BROADCAST_CAPACITY: usize = 256;

/// Broadcast buffer size for high-volume ephemeral voice frames isolated from state notifications.
const VOICE_BROADCAST_CAPACITY: usize = 256;

/// Base port for deterministic loopback web listener binding so browser storage persists across restarts.
const LOCAL_WEB_PORT_RANGE_START: u16 = 49_152;

/// Number of candidate ports in the deterministic loopback web port range (`49152..60000`).
const LOCAL_WEB_PORT_RANGE_LEN: u16 = 10_848;

/// Broadcast buffer size for graceful daemon shutdown notifications.
const SHUTDOWN_BROADCAST_CAPACITY: usize = 8;

/// 2 s: what is still under way once a stopping daemon let go of its runs is a change that takes a
/// moment, such as the checkout a run starts in, or an answer that nobody will wait for.
const REQUESTS_END_WITHIN: Duration = Duration::from_secs(2);

/// Poll interval in milliseconds for closing the on-demand loopback web listener once idle.
const LOCAL_WEB_REAPER_POLL_MS: u64 = 250;

/// Maximum daemon log lines included in maintenance `daemon.diagnose` responses.
const MAX_MAINTENANCE_DIAGNOSE_LOG_LINES: usize = 200;

/// Stable migration identifier for SQLite schema upgrade and physical drift repair.
pub const MIGRATION_ID_SQLITE_SCHEMA: &str = "store.sqlite.schema";

/// Stable migration identifier for SQLite derived-projection rebuild.
pub const MIGRATION_ID_SQLITE_PROJECTIONS: &str = "store.sqlite.projections";

/// Stable migration identifier for recovering an orphaned local `policy_state` bundle after key loss or rotation.
pub const MIGRATION_ID_POLICY_BUNDLE_RECOVERY: &str = "store.policy_bundle_recovery";

pub(crate) struct LocalWebSlot {
    pub(crate) addr: SocketAddr,
    pub(crate) server: RemoteServer,
}

/// Process-wide state shared across [`DaemonService`] and [`Dispatcher`] so live
/// subscriptions, browser cookies, the single loopback web listener, and shutdown
/// signals survive `Maintenance -> Ready` seamlessly.
pub struct SharedDaemonState {
    pub(crate) events_tx: broadcast::Sender<RpcNotification>,
    pub(crate) voice_tx: broadcast::Sender<RpcNotification>,
    pub(crate) shutdown_tx: broadcast::Sender<()>,
    pub(crate) shutting_down: AtomicBool,
    pub(crate) active_clients: Arc<AtomicUsize>,
    /// What the daemon was asked over any connection and has yet to finish, also when whoever
    /// asked is gone.
    pub(crate) requests: TaskTracker,
    pub(crate) requests_total: AtomicU64,
    pub(crate) web_sessions: Arc<WebSessionStore>,
    pub(crate) local_web: tokio::sync::Mutex<Option<LocalWebSlot>>,
    pub(crate) local_web_addr: Mutex<Option<SocketAddr>>,
    pub(crate) service_weak: Mutex<Option<Weak<DaemonService>>>,
}

impl Default for SharedDaemonState {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedDaemonState {
    /// Creates fresh shared process state for a daemon service or standalone dispatcher.
    #[must_use]
    pub fn new() -> Self {
        let (events_tx, _) = broadcast::channel(SHARED_BROADCAST_CAPACITY);
        let (voice_tx, _) = broadcast::channel(VOICE_BROADCAST_CAPACITY);
        let (shutdown_tx, _) = broadcast::channel(SHUTDOWN_BROADCAST_CAPACITY);
        Self {
            events_tx,
            voice_tx,
            shutdown_tx,
            shutting_down: AtomicBool::new(false),
            active_clients: Arc::new(AtomicUsize::new(0)),
            requests: TaskTracker::new(),
            requests_total: AtomicU64::new(0),
            web_sessions: Arc::new(WebSessionStore::default()),
            local_web: tokio::sync::Mutex::new(None),
            local_web_addr: Mutex::new(None),
            service_weak: Mutex::new(None),
        }
    }

    pub(crate) fn attach_service(&self, weak: &Weak<DaemonService>) {
        if let Ok(mut guard) = self.service_weak.lock() {
            *guard = Some(Weak::clone(weak));
        }
    }

    pub(crate) fn upgrade_service(&self) -> Option<Arc<DaemonService>> {
        self.service_weak
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref()?.upgrade())
    }

    /// Increments the active client counter and returns an RAII decrement guard.
    #[must_use]
    pub fn track_client(&self) -> ActiveClientGuard {
        self.active_clients.fetch_add(1, Ordering::SeqCst);
        ActiveClientGuard::new(Arc::clone(&self.active_clients))
    }

    /// Returns the number of live connected clients across Unix socket, HTTP, and WebSocket.
    #[must_use]
    pub fn active_clients(&self) -> usize {
        self.active_clients.load(Ordering::SeqCst)
    }

    /// Returns the total JSON-RPC requests processed since daemon startup.
    #[must_use]
    pub fn requests_total(&self) -> u64 {
        self.requests_total.load(Ordering::Relaxed)
    }

    /// Whether somebody besides the client that asks this uses the daemon: another client, a
    /// request under way or a browser session.
    pub(crate) fn is_in_use(&self, has_web_sessions: bool) -> bool {
        self.active_clients() > 1 || self.requests.len() > 1 || has_web_sessions
    }

    /// Signals graceful shutdown to every listener and background task.
    pub fn request_shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        // best-effort: broadcast graceful shutdown signal to listeners.
        let _ = self.shutdown_tx.send(());
    }

    /// Returns `true` once graceful shutdown has been initiated.
    #[must_use]
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    /// Subscribes to live JSON-RPC push notifications.
    #[must_use]
    pub fn subscribe_notifications(&self) -> broadcast::Receiver<RpcNotification> {
        self.events_tx.subscribe()
    }

    /// Subscribes to high-volume ephemeral voice notifications isolated from state transitions.
    #[must_use]
    pub fn subscribe_voice(&self) -> broadcast::Receiver<RpcNotification> {
        self.voice_tx.subscribe()
    }

    /// Subscribes to graceful shutdown signals.
    #[must_use]
    pub fn subscribe_shutdown(&self) -> broadcast::Receiver<()> {
        self.shutdown_tx.subscribe()
    }

    /// Returns the currently bound on-demand loopback web listener address, if active.
    #[must_use]
    pub fn local_web_addr(&self) -> Option<SocketAddr> {
        self.local_web_addr.lock().ok().and_then(|g| *g)
    }
}

/// Pre-parsed and pre-validated daemon startup configuration applied identically at normal
/// boot and during an atomic `Maintenance -> Ready` transition.
pub struct DaemonRuntimeConfig {
    pub connector_installer: Option<crate::connectors::Installer>,
    pub connector_forges: crate::connectors::ForgeRegistry,
    pub build_id: Option<String>,
    pub exe_path: Option<String>,
    pub exe_fingerprint: Option<String>,
    pub env_backend_pref: Option<String>,
    pub storage_secrets: Vec<String>,
    pub oidc_verifier: Option<Arc<OidcVerifier>>,
    /// The roots every HTTP client of the daemon trusts (knowledge search, webhooks and the
    /// built-in gateway's upstream), or why the daemon has none.
    pub ca_bundle: DaemonCaBundle,
    /// What brings the prices that providers publish. With none, which is how a test starts a
    /// daemon, it opens no connection for them and prices with the list it was built with.
    pub price_lists: Option<Arc<dyn ListClient>>,
    pub gateway: Option<GatewayConfig>,
    pub webhook_cfg: WebhookWorkerConfig,
    pub schedule_poll: Duration,
    pub receipt_renderer: Option<ReceiptBodyRenderer>,
    pub remote_mode: bool,
}

impl Default for DaemonRuntimeConfig {
    fn default() -> Self {
        Self {
            connector_installer: None,
            connector_forges: Default::default(),
            build_id: None,
            exe_path: None,
            exe_fingerprint: None,
            env_backend_pref: None,
            storage_secrets: Vec::new(),
            oidc_verifier: None,
            ca_bundle: DaemonCaBundle::default(),
            price_lists: None,
            gateway: None,
            webhook_cfg: WebhookWorkerConfig::default(),
            schedule_poll: Duration::from_secs(crate::dispatch::DEFAULT_SCHEDULE_POLL_SECS),
            receipt_renderer: None,
            remote_mode: false,
        }
    }
}

/// Applies purely synchronous post-construction `Engine` and `Dispatcher` configuration
/// identically at normal boot and during a `Maintenance -> Ready` transition.
pub fn configure_dispatcher(
    engine: &Arc<Engine>,
    dispatcher: &Arc<Dispatcher>,
    cfg: &DaemonRuntimeConfig,
) -> Result<(), ProtocolError> {
    if cfg.remote_mode {
        dispatcher.set_remote_mode(true);
    }
    if let Some(install) = cfg.connector_installer {
        dispatcher
            .connectors
            .enable(install, &cfg.ca_bundle, dispatcher)?;
        cfg.connector_forges.attach(dispatcher);
    }
    if let Some(ref renderer) = cfg.receipt_renderer {
        engine.set_receipt_renderer(Arc::clone(renderer));
    }
    if cfg.env_backend_pref.as_deref() != Some("inmemory") {
        if let Some(endpoint) =
            yunta_environments::ComposeBackend::detect_bollard_endpoint(&engine.host_paths().home)
        {
            // best-effort: activate Docker/Podman socket backend when detected on host.
            let _ = engine
                .set_compose_backend(yunta_environments::ComposeBackend::Bollard { endpoint });
        }
    }
    for secret in &cfg.storage_secrets {
        dispatcher.register_secret(secret.clone());
    }
    dispatcher.set_build_info(
        cfg.build_id.clone(),
        cfg.exe_path.clone(),
        cfg.exe_fingerprint.clone(),
    );
    if let Some(ref verifier) = cfg.oidc_verifier {
        dispatcher.set_oidc_verifier(Arc::clone(verifier));
    }
    engine.rag().set_ca_bundle(cfg.ca_bundle.clone())?;
    if let Some(ref lists) = cfg.price_lists {
        engine.open_price_feed(Arc::clone(lists));
    }
    if let Some(ref gw_cfg) = cfg.gateway {
        if !gw_cfg.provider_api_key.is_empty() {
            dispatcher.register_secret(gw_cfg.provider_api_key.clone());
        }
        dispatcher
            .gateway()
            .configure(gw_cfg.clone(), cfg.ca_bundle.bundle()?)?;
    }
    Ok(())
}

/// Builds a [`MigrationPlanView`] from a read-only SQLite inspection report and an optional
/// existing local signing keypair (creating zero files on disk).
///
/// Fails closed on tampered same-key policy signatures ([`PolicyAttachError::SignatureInvalid`])
/// or corrupt policy JSON ([`PolicyAttachError::Corrupt`]).
pub fn build_sqlite_migration_plan(
    db_path: &Path,
    data_dir: &Path,
    maintenance_mode: bool,
    inspection: &SqliteInspectionReport,
    existing_keypair: Option<&PolicyKeyPair>,
) -> Result<MigrationPlanView, ProtocolError> {
    let mut items = Vec::new();
    let target = db_path.display().to_string();

    if inspection.exists && (inspection.pending_schema_upgrade || inspection.schema_drift.is_some())
    {
        let summary = match &inspection.schema_drift {
            Some(detail) => format!(
                "Repair SQLite schema drift ({detail}) and ensure schema version {SCHEMA_VERSION}"
            ),
            None => format!(
                "Upgrade SQLite schema from version {} to version {SCHEMA_VERSION}",
                inspection.schema_version
            ),
        };
        let preview = format!(
            "Write 0600 VACUUM INTO backup beside `{}`, run forward SQLite migrations and safe additive drift repair to schema {SCHEMA_VERSION}, and verify contract + integrity_check.",
            db_path.display()
        );
        items.push(PendingMigrationView {
            id: MIGRATION_ID_SQLITE_SCHEMA.to_string(),
            domain: MigrationDomain::StoreSchema,
            severity: MigrationSeverity::Blocking,
            risk: MigrationRisk::SchemaRepair,
            target: target.clone(),
            summary,
            preview,
            backup_path: None,
            reversible: true,
            expected_revision: None,
        });
    }

    if inspection.exists && inspection.pending_projection_rebuild {
        items.push(PendingMigrationView {
            id: MIGRATION_ID_SQLITE_PROJECTIONS.to_string(),
            domain: MigrationDomain::StoreProjections,
            severity: MigrationSeverity::Blocking,
            risk: MigrationRisk::DerivedRebuild,
            target: target.clone(),
            summary: format!(
                "Rebuild SQLite derived projections from version {} to {PROJECTION_VERSION} ({})",
                inspection.projection_version,
                counted(inspection.event_count as usize, "event", "events")
            ),
            preview: format!(
                "Write 0600 VACUUM INTO backup beside `{}` and replay {} into derived projection tables.",
                db_path.display(),
                counted(inspection.event_count as usize, "event", "events")
            ),
            backup_path: None,
            reversible: true,
            expected_revision: None,
        });
    }

    if inspection.exists {
        match inspect_persisted_policy_bundle(
            inspection.policy_bundle_json.as_deref(),
            existing_keypair,
        ) {
            Ok(_) => {}
            Err(PolicyAttachError::KeyMismatch {
                bundle_key_id,
                local_key_id,
            }) => {
                let detail = match local_key_id {
                    Some(local) => format!(
                        "Persisted policy_state was signed by `{bundle_key_id}`, which does not match local signing key `{local}`"
                    ),
                    None => format!(
                        "Persisted policy_state was signed by `{bundle_key_id}`, but `{}` is missing",
                        data_dir.join("signing.key").display()
                    ),
                };
                items.push(PendingMigrationView {
                    id: MIGRATION_ID_POLICY_BUNDLE_RECOVERY.to_string(),
                    domain: MigrationDomain::PolicyState,
                    severity: MigrationSeverity::Blocking,
                    risk: MigrationRisk::PolicyReset,
                    target,
                    summary: format!(
                        "{detail}; clear orphaned policy_state and initialize a fresh local signing key"
                    ),
                    preview: format!(
                        "Write 0600 VACUUM INTO backup, execute DELETE FROM policy_state, and ensure `{}` exists.",
                        data_dir.join("signing.key").display()
                    ),
                    backup_path: None,
                    reversible: true,
                    expected_revision: None,
                });
            }
            Err(other) => return Err(other.into_protocol_error()),
        }
    }

    let has_blocking = items
        .iter()
        .any(|item| item.severity == MigrationSeverity::Blocking);
    Ok(MigrationPlanView {
        ready: !maintenance_mode && !has_blocking,
        maintenance_mode,
        schema_version: inspection.schema_version,
        supported_schema_version: SCHEMA_VERSION,
        projection_version: inspection.projection_version,
        supported_projection_version: PROJECTION_VERSION,
        items,
    })
}

/// Startup context captured when a local-only daemon boots into Maintenance Mode.
pub struct MaintenanceContext {
    pub project_root: PathBuf,
    pub person_dir: PathBuf,
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub socket_path: PathBuf,
    pub actor_id: String,
    pub external_sandbox: bool,
    /// The account the daemon runs as, handed to the engine it opens once migration applies.
    pub host_paths: HostPaths,
    pub forge: Arc<dyn ForgePort>,
    pub forge_factory: Option<Arc<dyn ForgeFactory>>,
    pub clock: Clock,
    pub runtime_cfg: DaemonRuntimeConfig,
    pub reason: String,
    pub initial_plan: MigrationPlanView,
}

/// Self-contained local Maintenance Mode handler that opens zero SQLite connections while
/// waiting for explicit operator confirmation via `migration.apply`.
pub struct MaintenanceRuntime {
    ctx: MaintenanceContext,
    cached_plan: RwLock<MigrationPlanView>,
    tokens: Arc<TokenStore>,
    started_at: Instant,
    instance_id: String,
    daemon_log: Mutex<Vec<String>>,
}

impl MaintenanceRuntime {
    fn new(ctx: MaintenanceContext) -> Self {
        let cached_plan = RwLock::new(ctx.initial_plan.clone());
        let inst_hi = RandomState::new().build_hasher().finish();
        let inst_lo = RandomState::new().build_hasher().finish();
        let instance_id = format!("pod-{inst_hi:016x}{inst_lo:016x}");
        Self {
            ctx,
            cached_plan,
            tokens: Arc::new(TokenStore::new()),
            started_at: Instant::now(),
            instance_id,
            daemon_log: Mutex::new(Vec::new()),
        }
    }

    /// Returns the human-readable maintenance reason reported in `initialize` and `daemon.status`.
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.ctx.reason
    }

    /// Appends a diagnostic log line to the maintenance-mode in-memory ring.
    pub fn append_log(&self, line: impl Into<String>) {
        if let Ok(mut guard) = self.daemon_log.lock() {
            guard.push(line.into());
            if guard.len() > MAX_MAINTENANCE_DIAGNOSE_LOG_LINES {
                let excess = guard.len() - MAX_MAINTENANCE_DIAGNOSE_LOG_LINES;
                guard.drain(..excess);
            }
        }
    }

    fn current_plan(&self) -> MigrationPlanView {
        self.cached_plan
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| self.ctx.initial_plan.clone())
    }

    fn set_plan(&self, plan: MigrationPlanView) {
        if let Ok(mut guard) = self.cached_plan.write() {
            *guard = plan;
        }
    }

    fn redactor(&self) -> SecretRedactor {
        let mut secrets = self.ctx.runtime_cfg.storage_secrets.clone();
        if let Some(ref gw_cfg) = self.ctx.runtime_cfg.gateway {
            if !gw_cfg.provider_api_key.is_empty() {
                secrets.push(gw_cfg.provider_api_key.clone());
            }
        }
        SecretRedactor::new(secrets)
    }

    fn sanitize_error(&self, auth: &AuthContext, error: ProtocolError) -> ProtocolError {
        let db_parent = self.ctx.db_path.parent();
        let folders = [
            Some(self.ctx.host_paths.home.as_path()),
            Some(self.ctx.data_dir.as_path()),
            Some(self.ctx.person_dir.as_path()),
            Some(self.ctx.project_root.as_path()),
            Some(self.ctx.db_path.as_path()),
            db_parent,
        ]
        .into_iter()
        .flatten();
        sanitize_error_for_caller(
            auth,
            yunta_domain::spend::Prices::Shown,
            &self.redactor(),
            folders,
            error,
        )
    }

    fn maintenance_unavailable_error(&self) -> ProtocolError {
        let pending_count = self.current_plan().items.len();
        ProtocolError::new(
            ErrorCode::Unavailable,
            Some("migration_required"),
            "pending storage migration required",
        )
        .with_fix("Run `yunta migrate --apply` or apply it from the Migration view.")
        .with_data(json!({
            "reason": self.ctx.reason,
            "pending_count": pending_count,
        }))
    }
}

/// Active daemon execution mode wrapped inside [`DaemonService`].
#[derive(Clone)]
pub enum DaemonRuntime {
    Maintenance(Arc<MaintenanceRuntime>),
    Ready(Arc<Dispatcher>),
}

/// Outer daemon service router owning cross-transition [`SharedDaemonState`] and an
/// atomic [`DaemonRuntime`] (`Maintenance` or `Ready`).
pub struct DaemonService {
    shared: Arc<SharedDaemonState>,
    runtime: RwLock<DaemonRuntime>,
    transition_lock: tokio::sync::Mutex<()>,
    worker_handles: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl DaemonService {
    /// Wraps an already-ready [`Dispatcher`] in a [`DaemonService`], sharing its
    /// [`SharedDaemonState`] and wiring `service_weak` via `Arc::new_cyclic`.
    #[must_use]
    pub fn ready(dispatcher: Arc<Dispatcher>) -> Arc<Self> {
        dispatcher.attach_self(&dispatcher);
        let shared = Arc::clone(dispatcher.shared_state());
        Arc::new_cyclic(|weak| {
            shared.attach_service(weak);
            Self {
                shared,
                runtime: RwLock::new(DaemonRuntime::Ready(dispatcher)),
                transition_lock: tokio::sync::Mutex::new(()),
                worker_handles: Mutex::new(Vec::new()),
            }
        })
    }

    /// Creates a local-only [`DaemonService`] starting in Maintenance Mode with zero
    /// open SQLite connections.
    #[must_use]
    pub fn new_maintenance(ctx: MaintenanceContext) -> Arc<Self> {
        let shared = Arc::new(SharedDaemonState::new());
        let maint = Arc::new(MaintenanceRuntime::new(ctx));
        Arc::new_cyclic(|weak| {
            shared.attach_service(weak);
            Self {
                shared,
                runtime: RwLock::new(DaemonRuntime::Maintenance(maint)),
                transition_lock: tokio::sync::Mutex::new(()),
                worker_handles: Mutex::new(Vec::new()),
            }
        })
    }

    /// Returns a snapshot of the active [`DaemonRuntime`].
    #[must_use]
    pub fn runtime(&self) -> DaemonRuntime {
        match self.runtime.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Returns the Ready [`Dispatcher`] when normal operation is active, or `None` in Maintenance Mode.
    #[must_use]
    pub fn ready_dispatcher(&self) -> Option<Arc<Dispatcher>> {
        match self.runtime() {
            DaemonRuntime::Ready(disp) => Some(disp),
            DaemonRuntime::Maintenance(_) => None,
        }
    }

    /// Returns the active maintenance reason when in Maintenance Mode, or `None` when Ready.
    #[must_use]
    pub fn maintenance_reason(&self) -> Option<String> {
        match self.runtime() {
            DaemonRuntime::Maintenance(maint) => Some(maint.reason().to_string()),
            DaemonRuntime::Ready(_) => None,
        }
    }

    /// Returns the shared cross-transition process state.
    #[must_use]
    pub fn shared_state(&self) -> &Arc<SharedDaemonState> {
        &self.shared
    }

    /// Returns the browser session cookie store surviving `Maintenance -> Ready`.
    #[must_use]
    pub fn web_sessions(&self) -> &Arc<WebSessionStore> {
        &self.shared.web_sessions
    }

    /// Returns the currently bound on-demand loopback web listener address, if active.
    #[must_use]
    pub fn local_web_addr(&self) -> Option<SocketAddr> {
        self.shared.local_web_addr()
    }

    /// Returns the daemon's build identifier if configured.
    #[must_use]
    pub fn build_id(&self) -> Option<String> {
        match self.runtime() {
            DaemonRuntime::Ready(disp) => disp.build_id(),
            DaemonRuntime::Maintenance(maint) => maint.ctx.runtime_cfg.build_id.clone(),
        }
    }

    /// Returns the daemon's executable path if configured.
    #[must_use]
    pub fn exe_path(&self) -> Option<String> {
        match self.runtime() {
            DaemonRuntime::Ready(disp) => disp.exe_path(),
            DaemonRuntime::Maintenance(maint) => maint.ctx.runtime_cfg.exe_path.clone(),
        }
    }

    /// Returns the daemon's executable fingerprint if configured.
    #[must_use]
    pub fn exe_fingerprint(&self) -> Option<String> {
        match self.runtime() {
            DaemonRuntime::Ready(disp) => disp.exe_fingerprint(),
            DaemonRuntime::Maintenance(maint) => maint.ctx.runtime_cfg.exe_fingerprint.clone(),
        }
    }

    /// Increments the active client counter and returns an RAII decrement guard.
    #[must_use]
    pub fn track_client(&self) -> ActiveClientGuard {
        self.shared.track_client()
    }

    /// Returns the number of live connected clients across all transports.
    #[must_use]
    pub fn active_clients(&self) -> usize {
        self.shared.active_clients()
    }

    /// Returns total JSON-RPC requests handled across all modes.
    #[must_use]
    pub fn requests_total(&self) -> u64 {
        self.shared.requests_total()
    }

    /// What the daemon was asked over any connection and has yet to finish.
    pub(crate) fn requests(&self) -> &TaskTracker {
        &self.shared.requests
    }

    /// Returns the count of live executing runs (`0` while in Maintenance Mode).
    #[must_use]
    pub fn live_running_count(&self) -> usize {
        match self.runtime() {
            DaemonRuntime::Ready(disp) => disp.live_running_count(),
            DaemonRuntime::Maintenance(_) => 0,
        }
    }

    /// Returns `true` when any schedule is active (`false` while in Maintenance Mode).
    #[must_use]
    pub fn has_active_schedules(&self) -> bool {
        match self.runtime() {
            DaemonRuntime::Ready(disp) => disp.has_active_schedules(),
            DaemonRuntime::Maintenance(_) => false,
        }
    }

    /// Returns `true` while any browser session or unredeemed single-use `web` token is active.
    #[must_use]
    pub fn has_active_web_sessions(&self) -> bool {
        let now_ms = now_epoch_ms();
        if self.shared.web_sessions.prune_and_count(now_ms) > 0 {
            return true;
        }
        match self.runtime() {
            DaemonRuntime::Ready(disp) => disp.tokens().has_pending_web_tokens(now_ms),
            DaemonRuntime::Maintenance(maint) => maint.tokens.has_pending_web_tokens(now_ms),
        }
    }

    /// Appends a diagnostic log entry to whichever runtime is currently active.
    pub fn append_log(&self, line: &str) {
        match self.runtime() {
            DaemonRuntime::Ready(disp) => disp.append_log(line),
            DaemonRuntime::Maintenance(maint) => maint.append_log(line),
        }
    }

    /// Signals graceful shutdown across listeners, background workers, and loopback web reaper.
    pub fn request_shutdown(&self) {
        self.shared.request_shutdown();
    }

    /// Returns `true` once graceful shutdown has been initiated.
    #[must_use]
    pub fn is_shutting_down(&self) -> bool {
        self.shared.is_shutting_down()
    }

    /// Subscribes to live push notifications shared across `Maintenance -> Ready`.
    #[must_use]
    pub fn subscribe_notifications(&self) -> broadcast::Receiver<RpcNotification> {
        self.shared.subscribe_notifications()
    }

    /// Subscribes to ephemeral voice notifications isolated from state-transition events.
    #[must_use]
    pub fn subscribe_voice(&self) -> broadcast::Receiver<RpcNotification> {
        self.shared.subscribe_voice()
    }

    /// Subscribes to graceful shutdown signals shared across `Maintenance -> Ready`.
    #[must_use]
    pub fn subscribe_shutdown(&self) -> broadcast::Receiver<()> {
        self.shared.subscribe_shutdown()
    }

    /// Authenticates a single-use local `?t=` web login token against the active runtime.
    pub fn authenticate_web_login(
        &self,
        raw_token: &str,
        now_ms: i64,
        require_local_person: bool,
    ) -> Result<AuthContext, ProtocolError> {
        match self.runtime() {
            DaemonRuntime::Ready(disp) => {
                disp.tokens()
                    .authenticate_web_login(raw_token, now_ms, require_local_person)
            }
            DaemonRuntime::Maintenance(maint) => {
                maint
                    .tokens
                    .authenticate_web_login(raw_token, now_ms, require_local_person)
            }
        }
    }

    /// Authenticates a remote gate-link `?t=` token (unavailable during Maintenance Mode).
    pub fn authenticate_gate_link(
        &self,
        raw_token: &str,
        now_ms: i64,
    ) -> Result<AuthContext, ProtocolError> {
        match self.runtime() {
            DaemonRuntime::Ready(disp) => disp.tokens().authenticate_gate_link(raw_token, now_ms),
            DaemonRuntime::Maintenance(maint) => Err(maint.maintenance_unavailable_error()),
        }
    }

    /// Builds initial subscription snapshot frames for a newly subscribed topic
    /// scoped to `auth.project` (empty while in Maintenance Mode).
    #[must_use]
    pub fn build_initial_subscription_frames(
        &self,
        auth: &AuthContext,
        sub: &SubscribeParams,
    ) -> Vec<RpcNotification> {
        match self.runtime() {
            DaemonRuntime::Ready(disp) => build_initial_subscription_frames(&disp, auth, sub),
            DaemonRuntime::Maintenance(_) => Vec::new(),
        }
    }

    /// Filters a live push notification against `subscribed` topics and `auth.project`
    /// tenant boundaries, returning `None` when the notification is unsubscribed or belongs
    /// to a different project.
    #[must_use]
    pub fn filter_notification_for_auth(
        &self,
        auth: &AuthContext,
        subscribed: &std::collections::HashSet<String>,
        notif: RpcNotification,
    ) -> Option<RpcNotification> {
        match self.runtime() {
            DaemonRuntime::Ready(disp) => {
                disp.filter_notification_for_auth(auth, subscribed, notif)
            }
            DaemonRuntime::Maintenance(_) => None,
        }
    }

    /// Stops the background workers and lets go of the runs, so whoever waits for one is answered.
    /// Then what the daemon was asked comes to its end, and the pages hear their answers. Only
    /// after that it takes down what the engines hold, and flushes durable audit logs and the
    /// SQLite WAL.
    pub async fn shutdown_and_flush_async(&self) {
        let workers = self
            .worker_handles
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        for handle in workers {
            handle.abort();
            // best-effort: wait for background worker cancellation before flushing storage.
            let _ = handle.await;
        }
        let ready = self.ready_dispatcher();
        if let Some(disp) = &ready {
            disp.audit().flush_async().await;
            disp.let_go_of_the_runs().await;
        }
        self.requests().close();
        let ends = tokio::time::timeout(REQUESTS_END_WITHIN, self.requests().wait());
        // best-effort: what takes longer ends with the process, as in a crash.
        let _ = tokio::join!(ends, self.stop_local_web());
        if let Some(disp) = &ready {
            disp.tear_down().await;
            disp.audit().flush_async().await;
            disp.engine().flush_storage();
        }
    }

    /// Synchronous best-effort flush used by `Drop for LocalDaemon`.
    pub fn flush_sync(&self) {
        if let Ok(mut workers) = self.worker_handles.lock() {
            for handle in workers.drain(..) {
                handle.abort();
            }
        }
        if let Some(disp) = self.ready_dispatcher() {
            disp.audit().flush();
            disp.engine().flush_storage();
        }
    }

    /// Stops and clears the on-demand loopback web listener if bound.
    pub async fn stop_local_web(&self) {
        let taken = self.shared.local_web.lock().await.take();
        if let Ok(mut g) = self.shared.local_web_addr.lock() {
            *g = None;
        }
        if let Some(slot) = taken {
            if let DaemonRuntime::Ready(disp) = self.runtime() {
                disp.engine()
                    .unregister_denied_loopback_port(slot.addr.port());
            }
            slot.server.stop().await;
        }
    }

    /// Starts (or reuses) the single on-demand loopback HTTP/WebSocket web listener on
    /// `127.0.0.1:0` owned by [`SharedDaemonState`] and reaped via `Weak<DaemonService>`.
    pub async fn ensure_local_web_listener(
        self: &Arc<Self>,
    ) -> Result<Option<SocketAddr>, ProtocolError> {
        let mut slot = self.shared.local_web.lock().await;
        if self.is_shutting_down() {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("shutting_down"),
                "daemon is shutting down; restart before opening the local web workspace",
            ));
        }
        if let Some(existing) = slot.as_ref() {
            return Ok(Some(existing.addr));
        }
        let data_dir = match self.runtime() {
            DaemonRuntime::Ready(disp) => disp.engine().data_dir().to_path_buf(),
            DaemonRuntime::Maintenance(maint) => maint.ctx.data_dir.clone(),
        };
        let preferred_port = preferred_local_web_port(&data_dir);
        let preferred_addr = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, preferred_port));
        let server =
            match RemoteServer::bind_local_web_service(preferred_addr, Arc::clone(self)).await {
                Ok(srv) => srv,
                Err(_) => {
                    let fallback_addr = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0));
                    RemoteServer::bind_local_web_service(fallback_addr, Arc::clone(self))
                        .await
                        .map_err(|e| {
                            ProtocolError::new(
                                ErrorCode::Internal,
                                Some("web_bind"),
                                format!("failed to bind loopback web listener: {e}"),
                            )
                        })?
                }
            };
        let addr = server.local_addr();
        if let DaemonRuntime::Ready(disp) = self.runtime() {
            disp.engine().register_denied_loopback_port(addr.port());
        }
        *slot = Some(LocalWebSlot { addr, server });
        if let Ok(mut g) = self.shared.local_web_addr.lock() {
            *g = Some(addr);
        }
        drop(slot);

        let service_weak = Arc::downgrade(self);
        let mut shutdown_rx = self.subscribe_shutdown();
        tokio::spawn(async move {
            let mut interval =
                tokio::time::interval(Duration::from_millis(LOCAL_WEB_REAPER_POLL_MS));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await;
            loop {
                tokio::select! {
                    // A daemon that stops closes it itself, once whoever waits is answered.
                    _ = shutdown_rx.recv() => break,
                    _ = interval.tick() => {
                        let Some(svc) = service_weak.upgrade() else {
                            break;
                        };
                        if !svc.has_active_web_sessions() {
                            let mut guard = svc.shared.local_web.lock().await;
                            if !svc.has_active_web_sessions() {
                                let taken = guard.take();
                                if let Ok(mut g) = svc.shared.local_web_addr.lock() {
                                    *g = None;
                                }
                                drop(guard);
                                if let Some(s) = taken {
                                    if let DaemonRuntime::Ready(disp) = svc.runtime() {
                                        disp.engine()
                                            .unregister_denied_loopback_port(s.addr.port());
                                    }
                                    s.server.stop().await;
                                }
                                break;
                            }
                        }
                    }
                }
            }
        });

        Ok(Some(addr))
    }

    /// Validates and canonicalizes a local Unix-socket `InitializeParams.project_root`
    /// without opening SQLite while in Maintenance Mode.
    pub fn validate_local_project_root(
        &self,
        raw: &str,
    ) -> Result<LocalProjectContext, ProtocolError> {
        match self.runtime() {
            DaemonRuntime::Ready(disp) => disp.validate_local_project_root(raw),
            DaemonRuntime::Maintenance(maint) => validate_local_project_root_without_store(
                raw,
                &maint.ctx.person_dir,
                &maint.ctx.host_paths.home,
            ),
        }
    }

    /// Handles a local Unix-socket JSON-RPC request under local Admin context.
    pub async fn handle(self: &Arc<Self>, req: RpcRequest, surface: Surface) -> RpcResponse {
        self.handle_local_with_project_root(req, surface, None)
            .await
    }

    /// Handles a local Unix-socket JSON-RPC request under local Admin context and an optional
    /// connection-scoped [`LocalProjectContext`].
    pub async fn handle_local_with_project_root(
        self: &Arc<Self>,
        req: RpcRequest,
        surface: Surface,
        local_ctx: Option<&LocalProjectContext>,
    ) -> RpcResponse {
        let actor_id = match self.runtime() {
            DaemonRuntime::Ready(disp) => {
                return disp
                    .handle_local_with_project_root(req, surface, local_ctx)
                    .await;
            }
            DaemonRuntime::Maintenance(maint) => maint.ctx.actor_id.clone(),
        };
        let auth = AuthContext::local_admin(actor_id);
        self.handle_with_local_context(req, surface, &auth, local_ctx, true)
            .await
    }

    /// Handles a JSON-RPC request under an explicit authenticated [`AuthContext`]
    /// (non-Unix transport: `InitializeParams.project_root` is forbidden).
    pub async fn handle_with_auth(
        self: &Arc<Self>,
        req: RpcRequest,
        surface: Surface,
        auth: &AuthContext,
    ) -> RpcResponse {
        self.handle_with_local_context(req, surface, auth, None, false)
            .await
    }

    async fn handle_with_local_context(
        self: &Arc<Self>,
        req: RpcRequest,
        surface: Surface,
        auth: &AuthContext,
        local_ctx: Option<&LocalProjectContext>,
        allow_local_project_root: bool,
    ) -> RpcResponse {
        match self.runtime() {
            DaemonRuntime::Ready(disp) => {
                disp.handle_with_local_context(
                    req,
                    surface,
                    auth,
                    local_ctx,
                    allow_local_project_root,
                )
                .await
            }
            DaemonRuntime::Maintenance(maint) => {
                self.shared.requests_total.fetch_add(1, Ordering::Relaxed);
                let id = req.id.clone();
                let res = self
                    .dispatch_maintenance(
                        &maint,
                        &req.method,
                        req.params,
                        surface,
                        auth,
                        local_ctx,
                        allow_local_project_root,
                    )
                    .await;
                match res {
                    Ok(value) => RpcResponse::ok(id, value),
                    Err(err) => RpcResponse::err(id, maint.sanitize_error(auth, err)),
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_maintenance(
        self: &Arc<Self>,
        maint: &Arc<MaintenanceRuntime>,
        method: &str,
        params: Value,
        _surface: Surface,
        auth: &AuthContext,
        local_ctx: Option<&LocalProjectContext>,
        allow_local_project_root: bool,
    ) -> Result<Value, ProtocolError> {
        let Some(parsed_method) = Method::parse(method) else {
            return Err(ProtocolError::invalid(
                "unknown_method",
                format!("method `{method}` is not supported"),
            ));
        };
        auth.authorize(parsed_method)?;

        match method {
            "initialize" => {
                let p: InitializeParams = parse_params(params)?;
                p.check_protocol_version()?;
                if let Some(ref raw_root) = p.project_root {
                    if auth.remote || !allow_local_project_root {
                        return Err(ProtocolError::new(
                            ErrorCode::Forbidden,
                            Some("remote_project_root_forbidden"),
                            "initialize `project_root` is accepted strictly on local Unix-socket connections",
                        ));
                    }
                    drop(validate_local_project_root_without_store(
                        raw_root,
                        &maint.ctx.person_dir,
                        &maint.ctx.host_paths.home,
                    )?);
                }
                let (build_id, exe_path, exe_fingerprint) = if auth.remote {
                    (None, None, None)
                } else {
                    (
                        maint.ctx.runtime_cfg.build_id.clone(),
                        maint.ctx.runtime_cfg.exe_path.clone(),
                        maint.ctx.runtime_cfg.exe_fingerprint.clone(),
                    )
                };
                to_val(InitializeResult {
                    supports_criterion_scopes: false,
                    can_link_accounts: false,
                    protocol_version: PROTOCOL_VERSION,
                    server_version: env!("CARGO_PKG_VERSION").to_string(),
                    capabilities: vec![Capability::Web],
                    actor_id: auth.actor_id.clone(),
                    role: auth.role,
                    build_id,
                    exe_path,
                    exe_fingerprint,
                    maintenance_reason: Some(maint.ctx.reason.clone()),
                })
            }
            "daemon.status" => {
                let backend = yunta_sandbox::probe::probe_sandbox(maint.ctx.external_sandbox)
                    .map(|r| r.backend.as_str().to_string())
                    .unwrap_or_else(|_| "unavailable".to_string());
                let (build_id, exe_path, exe_fingerprint, socket_path) = if auth.remote {
                    (None, None, None, String::new())
                } else {
                    (
                        maint.ctx.runtime_cfg.build_id.clone(),
                        maint.ctx.runtime_cfg.exe_path.clone(),
                        maint.ctx.runtime_cfg.exe_fingerprint.clone(),
                        maint.ctx.socket_path.display().to_string(),
                    )
                };
                let trust = maint.ctx.runtime_cfg.ca_bundle.view(auth.remote);
                to_val(DaemonStatusView {
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    uptime_secs: maint.started_at.elapsed().as_secs(),
                    sandbox_backend: backend,
                    live_runs: 0,
                    waiting_runs: 0,
                    socket_path,
                    build_id,
                    exe_path,
                    exe_fingerprint,
                    instance_id: Some(maint.instance_id.clone()),
                    active_clients: self.active_clients(),
                    failed_deliveries: 0,
                    maintenance_reason: Some(maint.ctx.reason.clone()),
                    notices: daemon_notices(&[], &trust),
                    warnings: Vec::new(),
                    trust,
                })
            }
            "daemon.stop" => {
                let p: DaemonStopParams = parse_params(params)?;
                if p.only_if_idle && self.shared.is_in_use(self.has_active_web_sessions()) {
                    return Err(ProtocolError::new(
                        ErrorCode::Conflict,
                        Some("daemon_busy"),
                        "daemon has connected clients, requests under way or an active local web \
                         session",
                    ));
                }
                self.request_shutdown();
                to_val(AckResult {
                    ok: true,
                    detail: Some(method.to_string()),
                })
            }
            "daemon.restart" => {
                self.request_shutdown();
                to_val(AckResult {
                    ok: true,
                    detail: Some(method.to_string()),
                })
            }
            "daemon.diagnose" => {
                // Opens ZERO SQLite connections and never calls `resolve_run_ref`.
                let _p: DiagnoseParams = parse_params(params)?;
                let redactor = maint.redactor();
                let backend = yunta_sandbox::probe::probe_sandbox(maint.ctx.external_sandbox)
                    .map(|r| r.backend.as_str().to_string())
                    .unwrap_or_else(|_| "unavailable".to_string());
                let person_cfg_path = maint.ctx.person_dir.join("config.yaml");
                let effective_project_root = match local_ctx {
                    Some(LocalProjectContext::Bound(root)) if !auth.remote => root.as_path(),
                    _ => maint.ctx.project_root.as_path(),
                };
                let mut raw_cfg_parts = Vec::new();
                if !auth.remote {
                    if let Ok(text) = tokio::fs::read_to_string(&person_cfg_path).await {
                        raw_cfg_parts.push(format!("# {}\n{text}", person_cfg_path.display()));
                    }
                }
                if !yunta_engine::workflows::is_unsafe_implicit_init_root(
                    effective_project_root,
                    &maint.ctx.person_dir,
                    &maint.ctx.host_paths.home,
                ) {
                    let proj_root = effective_project_root.to_path_buf();
                    if let Ok(Ok(text)) = tokio::task::spawn_blocking(move || {
                        yunta_engine::workflows::read_confined_text_file(
                            &proj_root,
                            ".yunta/config.yaml",
                        )
                    })
                    .await
                    {
                        let header = if auth.remote {
                            ".yunta/config.yaml".to_string()
                        } else {
                            effective_project_root
                                .join(".yunta/config.yaml")
                                .display()
                                .to_string()
                        };
                        raw_cfg_parts.push(format!("# {header}\n{text}"));
                    }
                }
                let config_redacted = redactor.redact(&raw_cfg_parts.join("\n\n"));

                let data_dir = maint.ctx.data_dir.clone();
                let log_lines = tokio::task::spawn_blocking(move || {
                    crate::logging::read_recent_log_lines(
                        &data_dir,
                        MAX_MAINTENANCE_DIAGNOSE_LOG_LINES,
                    )
                })
                .await
                .unwrap_or_default();
                let mut daemon_log_tail: Vec<String> = log_lines
                    .into_iter()
                    .map(|line| redactor.redact(&line))
                    .collect();
                if daemon_log_tail.is_empty() {
                    daemon_log_tail = maint
                        .daemon_log
                        .lock()
                        .map(|g| g.iter().map(|line| redactor.redact(line)).collect())
                        .unwrap_or_default();
                }
                to_val(DiagnoseBundle {
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    sandbox_backend: backend,
                    config_redacted,
                    daemon_log_tail,
                    run_event_kinds: Vec::new(),
                })
            }
            "token.create" => {
                let mut p: TokenCreateParams = parse_params(params)?;
                if auth.remote || auth.role != Role::Admin || p.purpose != TokenPurpose::Web {
                    return Err(maint.maintenance_unavailable_error());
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
                let mut created = maint.tokens.create_with_locality(&p, true)?;
                created.web_bundle_available = Some(crate::web_assets::has_web_bundle(None));
                match self.ensure_local_web_listener().await {
                    Ok(Some(addr)) => {
                        created.web_url = Some(format!("http://{addr}/?t={}", created.token));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        // best-effort: revoke unissued web token when loopback bind fails.
                        let _ = maint.tokens.revoke(&created.meta.id);
                        return Err(err);
                    }
                }
                to_val(created)
            }
            "subscribe" => {
                let p: SubscribeParams = parse_params(params)?;
                auth.authorize(Topic::parse(&p.topic)?.read_by())?;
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
            "migration.plan" => {
                // Serves strictly from `cached_plan` with zero SQLite connections.
                let p: MigrationPlanParams = parse_params(params)?;
                let mut plan = maint.current_plan();
                if let Some(domain) = p.domain {
                    plan.items.retain(|item| item.domain == domain);
                }
                if auth.remote {
                    sanitize_plan_for_remote(&mut plan, &maint.redactor());
                }
                to_val(plan)
            }
            "migration.apply" => {
                let p: MigrationApplyParams = parse_params(params)?;
                let result = self.apply_maintenance_migrations(p, auth).await?;
                to_val(result)
            }
            _ => Err(maint.maintenance_unavailable_error()),
        }
    }

    async fn apply_maintenance_migrations(
        self: &Arc<Self>,
        params: MigrationApplyParams,
        auth: &AuthContext,
    ) -> Result<MigrationApplyResult, ProtocolError> {
        let _transition_guard = self.transition_lock.lock().await;

        // Re-check after acquiring transition_lock in case a concurrent caller already cleared maintenance.
        if let DaemonRuntime::Ready(_) = self.runtime() {
            return Ok(MigrationApplyResult {
                ok: true,
                applied: Vec::new(),
                remaining: Vec::new(),
                maintenance_cleared: true,
            });
        }

        let DaemonRuntime::Maintenance(maint) = self.runtime() else {
            return Ok(MigrationApplyResult {
                ok: true,
                applied: Vec::new(),
                remaining: Vec::new(),
                maintenance_cleared: true,
            });
        };

        let current_plan = maint.current_plan();
        let selected: Vec<PendingMigrationView> = if params.ids.is_empty() {
            current_plan
                .items
                .iter()
                .filter(|item| {
                    (item.severity == MigrationSeverity::Blocking || params.include_advisory)
                        && !(auth.remote && item.id.starts_with("config.person."))
                })
                .cloned()
                .collect()
        } else {
            let mut chosen = Vec::new();
            for req_id in &params.ids {
                if auth.remote && req_id.starts_with("config.person.") {
                    return Err(ProtocolError::new(
                        ErrorCode::Forbidden,
                        Some("remote_person_config_forbidden"),
                        "remote callers cannot apply personal configuration migrations",
                    ));
                }
                let Some(found) = current_plan.items.iter().find(|item| item.id == *req_id) else {
                    return Err(ProtocolError::invalid(
                        "unknown_migration_id",
                        format!("unknown pending migration id `{req_id}`"),
                    ));
                };
                chosen.push(found.clone());
            }
            chosen
        };

        let mut req = SqliteMaintenanceRequest::default();
        for item in &selected {
            match item.domain {
                MigrationDomain::StoreSchema => req.repair_or_upgrade_schema = true,
                MigrationDomain::StoreProjections => req.rebuild_projections = true,
                MigrationDomain::PolicyState => req.clear_policy_state = true,
                MigrationDomain::ConfigYaml
                | MigrationDomain::WorkflowYaml
                | MigrationDomain::PacksLock => {}
            }
        }

        let db_path = maint.ctx.db_path.clone();
        let data_dir = maint.ctx.data_dir.clone();
        let maint_req = req.clone();
        let apply_res = tokio::task::spawn_blocking(move || {
            let outcome = apply_sqlite_maintenance_steps(&db_path, maint_req.clone());
            match outcome {
                Ok(out) => {
                    if maint_req.clear_policy_state {
                        if let Err(mut err) = PolicyManager::load_or_create(&data_dir) {
                            if let Some(ref backup) = out.backup_path {
                                if let Err(rb_err) =
                                    yunta_store::migrations::rollback_sqlite_from_backup(
                                        &db_path, backup,
                                    )
                                {
                                    tracing::error!(
                                        backup = %backup.display(),
                                        error = %rb_err,
                                        "SQLite rollback from backup failed after maintenance failure"
                                    );
                                    err.problem = format!(
                                        "{}; rollback from backup also failed",
                                        err.problem
                                    );
                                    err = err.with_fix(
                                        "Inspect daemon logs and restore from a verified backup.",
                                    );
                                }
                            }
                            let refreshed =
                                inspect_sqlite_readonly(&db_path).ok().and_then(|insp| {
                                    let kp = PolicyManager::load_existing_keypair(&data_dir)
                                        .ok()
                                        .flatten();
                                    build_sqlite_migration_plan(
                                        &db_path,
                                        &data_dir,
                                        true,
                                        &insp,
                                        kp.as_ref(),
                                    )
                                    .ok()
                                });
                            return Err(Box::new((err, refreshed)));
                        }
                    }
                    Ok(out)
                }
                Err(store_err) => {
                    // Refresh cached plan after WAL-clean rollback inside `apply_sqlite_maintenance_steps`.
                    let refreshed = inspect_sqlite_readonly(&db_path).ok().and_then(|insp| {
                        let kp = PolicyManager::load_existing_keypair(&data_dir)
                            .ok()
                            .flatten();
                        build_sqlite_migration_plan(&db_path, &data_dir, true, &insp, kp.as_ref())
                            .ok()
                    });
                    Err(Box::new((store_error_to_protocol(store_err), refreshed)))
                }
            }
        })
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "maintenance task panicked or cancelled");
            ProtocolError::new(
                ErrorCode::Internal,
                Some("maintenance_join"),
                "maintenance task failed",
            )
        })?;

        let outcome = match apply_res {
            Ok(out) => out,
            Err(boxed) => {
                let (err, refreshed) = *boxed;
                if let Some(plan) = refreshed {
                    maint.set_plan(plan);
                }
                return Err(err);
            }
        };

        let backup_str = if auth.remote {
            None
        } else {
            outcome
                .backup_path
                .as_ref()
                .map(|p| p.display().to_string())
        };
        let mut applied = Vec::new();
        for item in &selected {
            let detail = match item.domain {
                MigrationDomain::StoreSchema => {
                    format!("Repaired and verified SQLite schema at version {SCHEMA_VERSION}")
                }
                MigrationDomain::StoreProjections => format!(
                    "Rebuilt derived projections ({}) at version {PROJECTION_VERSION}",
                    counted(
                        outcome.rebuilt_events.unwrap_or(0) as usize,
                        "event",
                        "events"
                    )
                ),
                MigrationDomain::PolicyState => {
                    "Cleared orphaned policy_state and ensured local signing.key".to_string()
                }
                MigrationDomain::ConfigYaml
                | MigrationDomain::WorkflowYaml
                | MigrationDomain::PacksLock => "Applied".to_string(),
            };
            applied.push(AppliedMigrationView {
                id: item.id.clone(),
                domain: item.domain,
                backup_path: backup_str.clone(),
                detail,
            });
        }

        // Re-inspect strictly read-only to confirm whether any blocking items still remain.
        let reinspect_db = maint.ctx.db_path.clone();
        let reinspect_data = maint.ctx.data_dir.clone();
        let post_plan = tokio::task::spawn_blocking(
            move || -> Result<MigrationPlanView, ProtocolError> {
                let insp =
                    inspect_sqlite_readonly(&reinspect_db).map_err(store_error_to_protocol)?;
                let kp = PolicyManager::load_existing_keypair(&reinspect_data)?;
                build_sqlite_migration_plan(
                    &reinspect_db,
                    &reinspect_data,
                    true,
                    &insp,
                    kp.as_ref(),
                )
            },
        )
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "post-maintenance inspection task panicked or cancelled");
            ProtocolError::new(
                ErrorCode::Internal,
                Some("maintenance_join"),
                "post-maintenance inspection task failed",
            )
        })??;

        let still_blocking = post_plan
            .items
            .iter()
            .any(|item| item.severity == MigrationSeverity::Blocking);
        if still_blocking {
            let mut remaining = post_plan.items.clone();
            maint.set_plan(post_plan);
            if auth.remote {
                sanitize_items_for_remote(&mut remaining, &maint.redactor());
            }
            return Ok(MigrationApplyResult {
                ok: true,
                applied,
                remaining,
                maintenance_cleared: false,
            });
        }
        // Keep `cached_plan` up to date in case Ready construction or worker spawn fails below.
        maint.set_plan(post_plan.clone());

        // All blocking storage items are clear: construct Ready Engine + Dispatcher sharing
        // `self.shared`, run `configure_dispatcher`, and spawn background workers BEFORE swapping!
        let project_root = maint.ctx.project_root.clone();
        let person_dir = maint.ctx.person_dir.clone();
        let data_dir = maint.ctx.data_dir.clone();
        let db_path = maint.ctx.db_path.clone();
        let socket_path = maint.ctx.socket_path.clone();
        let actor_id = maint.ctx.actor_id.clone();
        let external_sandbox = maint.ctx.external_sandbox;
        let host_paths = maint.ctx.host_paths.clone();
        let forge = Arc::clone(&maint.ctx.forge);
        let forge_factory = maint.ctx.forge_factory.clone();
        let clock = Arc::clone(&maint.ctx.clock);
        let shared = Arc::clone(&self.shared);
        let remote_mode = maint.ctx.runtime_cfg.remote_mode;

        let (engine, dispatcher) = tokio::task::spawn_blocking(
            move || -> Result<(Arc<Engine>, Arc<Dispatcher>), ProtocolError> {
                let policy_manager = Arc::new(if remote_mode {
                    PolicyManager::load_or_create(&data_dir)?
                } else {
                    PolicyManager::load_or_ephemeral(&data_dir)?
                });
                let store = ControlStore::open_sqlite(&db_path).map_err(store_error_to_protocol)?;
                let blobs = BlobBackend::Local(
                    LocalBlobStore::open(data_dir.join("objects"))
                        .map_err(store_error_to_protocol)?,
                );
                let engine = Arc::new(Engine::open_with_backends(
                    project_root,
                    person_dir,
                    data_dir,
                    store,
                    blobs,
                    forge,
                    clock,
                    external_sandbox,
                    host_paths,
                )?);
                if let Some(factory) = forge_factory {
                    engine.set_forge_factory(factory);
                }
                let disp = Arc::new(Dispatcher::prepare_with_shared_state(
                    Arc::clone(&engine),
                    socket_path,
                    actor_id,
                    policy_manager,
                    shared,
                )?);
                disp.attach_self(&disp);
                Ok((engine, disp))
            },
        )
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "ready transition task panicked or cancelled");
            ProtocolError::new(
                ErrorCode::Internal,
                Some("maintenance_join"),
                "ready transition task failed",
            )
        })??;

        if let Err(err) = configure_dispatcher(&engine, &dispatcher, &maint.ctx.runtime_cfg) {
            tracing::error!(error = %err, "configure_dispatcher failed during Maintenance -> Ready transition");
            return Err(err);
        }

        let handles = match dispatcher.spawn_background_workers(
            maint.ctx.runtime_cfg.webhook_cfg.clone(),
            &maint.ctx.runtime_cfg.ca_bundle,
            maint.ctx.runtime_cfg.schedule_poll,
        ) {
            Ok(h) => h,
            Err(err) => {
                tracing::error!(error = %err, "spawn_background_workers failed during Maintenance -> Ready transition");
                return Err(err);
            }
        };

        // Publish the durable sessions and Ready dispatcher under the same
        // runtime write lock, after all other fallible setup succeeds.
        {
            let mut runtime = self.runtime.write().unwrap_or_else(|e| e.into_inner());
            if let Err(err) = self.shared.web_sessions.attach_store(engine.store_arc()) {
                for handle in handles {
                    handle.abort();
                }
                return Err(err);
            }
            *runtime = DaemonRuntime::Ready(Arc::clone(&dispatcher));
            self.worker_handles
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(handles);
        }

        // Spawn run resumption asynchronously strictly AFTER the atomic swap so `migration.apply`
        // returns promptly even when interrupted `Running` runs exist.
        let resume_disp = Arc::clone(&dispatcher);
        tokio::spawn(async move {
            // best-effort: auto-resume runs left running after maintenance clears.
            let _ = resume_disp.resume_interrupted_runs().await;
        });

        let mut remaining = post_plan.items;
        if auth.remote {
            sanitize_items_for_remote(&mut remaining, &maint.redactor());
        }
        Ok(MigrationApplyResult {
            ok: true,
            applied,
            remaining,
            maintenance_cleared: true,
        })
    }
}

fn is_actionable_internal_rule(rule: Option<&str>) -> bool {
    matches!(
        rule,
        Some("store_migration" | "digest_mismatch" | "unreadable_record" | "store")
    )
}

fn next_fault_id() -> String {
    /// Number of random entropy bytes (`64` bits) embedded in each `flt_<hex>` fault ID.
    const FAULT_ID_ENTROPY_BYTES: usize = 8;
    let mut bytes = [0u8; FAULT_ID_ENTROPY_BYTES];
    if getrandom::fill(&mut bytes).is_ok() {
        format!("flt_{}", const_hex::encode(bytes))
    } else {
        let hi = RandomState::new().build_hasher().finish();
        format!("flt_{hi:016x}")
    }
}

/// Scrubs unexpected [`ErrorCode::Internal`] faults into a safe generic message with a logged
/// CSPRNG `fault_id`, while preserving actionable storage migration/recovery rules.
pub(crate) fn scrub_unexpected_internal(mut error: ProtocolError) -> ProtocolError {
    if error.code == ErrorCode::Internal
        && !is_actionable_internal_rule(error.rule.as_deref())
        && (error.fault_id.is_none() || error.problem != "An internal daemon error occurred.")
    {
        let fault_id = error
            .fault_id
            .take()
            .map(String::from)
            .unwrap_or_else(next_fault_id);
        tracing::error!(
            fault_id = %fault_id,
            code = %error.code.as_str(),
            rule = ?error.rule,
            problem = %error.problem,
            fix = ?error.fix,
            "internal server fault"
        );
        error = error
            .with_problem("An internal daemon error occurred.")
            .with_fix("Retry the operation. If it persists, check daemon logs with this fault ID.")
            .with_fault_id(fault_id);
    }
    error
}

/// Sanitizes an outbound [`ProtocolError`] for `auth`: applies price visibility, scrubs
/// unexpected `ErrorCode::Internal` faults into a generic message with a logged `fault_id`,
/// and redacts server filesystem paths and active secrets for remote and bridge callers.
pub(crate) fn sanitize_error_for_caller<'a>(
    auth: &AuthContext,
    prices: yunta_domain::spend::Prices,
    secret_redactor: &SecretRedactor,
    folders: impl IntoIterator<Item = &'a Path>,
    error: ProtocolError,
) -> ProtocolError {
    let mut error = scrub_unexpected_internal(error.for_prices(prices));

    if auth.remote || auth.role == Role::BridgeRelay {
        let expanded_folders = folders.into_iter().flat_map(|folder| {
            let real = std::fs::canonicalize(folder).ok();
            [Some(folder.to_path_buf()), real].into_iter().flatten()
        });
        let path_redactor = SecretRedactor::of_folders(expanded_folders);
        let redact_text = |text: &str| {
            let without_paths = path_redactor.redact(text);
            secret_redactor.redact(&without_paths)
        };
        error.problem = redact_text(&error.problem);
        if let Some(fix) = &mut error.fix {
            *fix = redact_text(fix);
        }
        crate::outbox::redact_json_value(&mut error.data, &path_redactor);
        crate::outbox::redact_json_value(&mut error.data, secret_redactor);
    }

    error
}

/// Applies remote hygiene to a [`MigrationPlanView`]: removes `config.person.*` items,
/// clears local `backup_path`, and redacts `target` and `preview` through `redactor`.
pub fn sanitize_plan_for_remote(plan: &mut MigrationPlanView, redactor: &SecretRedactor) {
    sanitize_items_for_remote(&mut plan.items, redactor);
    let has_blocking = plan
        .items
        .iter()
        .any(|item| item.severity == MigrationSeverity::Blocking);
    plan.ready = !plan.maintenance_mode && !has_blocking;
}

/// Applies remote hygiene to pending migration items.
pub fn sanitize_items_for_remote(items: &mut Vec<PendingMigrationView>, redactor: &SecretRedactor) {
    items.retain(|item| !item.id.starts_with("config.person."));
    for item in items.iter_mut() {
        item.backup_path = None;
        item.target = redactor.redact(&item.target);
        item.preview = redactor.redact(&item.preview);
        item.summary = redactor.redact(&item.summary);
    }
}

fn validate_local_project_root_without_store(
    raw: &str,
    person_dir: &Path,
    home: &Path,
) -> Result<LocalProjectContext, ProtocolError> {
    let canon = validate_local_project_root_path(raw)?;
    if yunta_engine::workflows::is_unsafe_implicit_init_root(&canon, person_dir, home) {
        return Ok(LocalProjectContext::Unregistered(canon));
    }
    if yunta_engine::workflows::is_git_toplevel(&canon) {
        Ok(LocalProjectContext::Bound(canon))
    } else {
        Ok(LocalProjectContext::Unregistered(canon))
    }
}

fn preferred_local_web_port(data_dir: &Path) -> u16 {
    use sha2::{Digest as _, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(data_dir.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let mut prefix = [0u8; 2];
    if let Some(slice) = digest.get(..2) {
        prefix.copy_from_slice(slice);
    }
    let offset = u16::from_be_bytes(prefix) % LOCAL_WEB_PORT_RANGE_LEN;
    LOCAL_WEB_PORT_RANGE_START.saturating_add(offset)
}

fn now_epoch_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn parse_params<T: DeserializeOwned>(val: Value) -> Result<T, ProtocolError> {
    let normalized = if val.is_null() { json!({}) } else { val };
    serde_json::from_value(normalized).map_err(|e| {
        tracing::warn!(error = %e, "invalid maintenance RPC parameters");
        ProtocolError::invalid("invalid_params", "invalid request parameters")
            .with_fix("Check the parameter names and types and try again.")
    })
}

fn to_val<T: Serialize>(v: T) -> Result<Value, ProtocolError> {
    serde_json::to_value(v).map_err(|e| {
        tracing::error!(error = %e, "failed serializing maintenance RPC response");
        ProtocolError::new(
            ErrorCode::Internal,
            Some("serde"),
            "failed encoding server response",
        )
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use tokio::sync::oneshot;
    use tokio::time::timeout;
    use yunta_domain::id::Timestamp;
    use yunta_forge::port::InMemoryForge;

    use super::*;

    /// 1 s, less than a daemon that stops gives its requests.
    const A_SECOND: Duration = Duration::from_secs(1);

    fn service(root: &Path) -> Arc<DaemonService> {
        let dirs = ["repo", "person", "data"].map(|name| root.join(name));
        for dir in &dirs {
            std::fs::create_dir_all(dir).unwrap();
        }
        let [repo, person, data] = dirs;
        let engine = Engine::open(
            repo,
            person,
            data,
            Arc::new(InMemoryForge::new()),
            Arc::new(|| Timestamp::from_millis(1_780_000_000_000)),
            true,
            yunta_testkit::host::host_paths(root.join("home")),
        )
        .unwrap();
        let dispatcher = Dispatcher::new(Arc::new(engine), root.join("d.sock"), "ana".into());
        DaemonService::ready(Arc::new(dispatcher.unwrap()))
    }

    /// What the daemon was asked comes to its end before it lets go of its store, and what never
    /// ends does not hold it for ever.
    #[tokio::test(start_paused = true)]
    async fn a_daemon_that_stops_lets_its_requests_end() {
        let tmp = tempfile::tempdir().unwrap();
        let one = service(&tmp.path().join("one"));
        let (ends, waits) = oneshot::channel::<()>();
        let request = one.requests().spawn(waits);
        let mut stops = std::pin::pin!(one.shutdown_and_flush_async());
        assert!(timeout(A_SECOND, &mut stops).await.is_err());
        ends.send(()).unwrap();
        stops.await;
        assert!(request.is_finished());

        let other = service(&tmp.path().join("other"));
        other.requests().spawn(std::future::pending::<()>());
        let stops = other.shutdown_and_flush_async();
        assert!(timeout(REQUESTS_END_WITHIN + A_SECOND, stops).await.is_ok());
    }
}
