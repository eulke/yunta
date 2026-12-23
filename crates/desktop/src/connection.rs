//! Shared multi-window daemon transport and GPUI connection entity (`Entity<DaemonConnection>`).
//!
//! Maintains ONE multiplexed live push subscription stream shared across the main
//! window and every torn-off window:
//! - On Unix (`cfg(unix)`): connects over local Unix domain socket with optional
//!   on-demand daemon auto-start (`--idle-exit 15m`).
//! - On remote servers (all OSes): connects over authenticated WebSocket (`WssClient`,
//!   TLS 1.3 + optional mTLS + jittered reconnect) with automatic HTTP `/rpc` fallback
//!   for endpoints without WebSocket upgrade.
//! - Every pushed notification is tagged with its transport `generation` (`u64`) so
//!   runtime daemon switches discard stale in-flight RPCs and buffered push frames.

mod workspaces_rpc;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use gpui::{App, Context, Entity};
use serde_json::{json, Value};
use tokio::sync::broadcast;
use yunta_client::core::ClientCore;
use yunta_client::http::HttpClient;
use yunta_client::ws::WssClient;
use yunta_domain::event::{RunStatus, Surface};
use yunta_domain::id::{DecisionId, OptionId, RunId};
use yunta_domain::metrics::MetricsSummaryView;
use yunta_domain::workspaces::{Access, Workspace, WorkspaceListResult, WorkspaceSaveParams};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AckResult, ConfigGetParams, ConfigSaveParams, DecisionGetParams, DecisionMarkOpenedParams,
    DecisionNoteParams, DecisionResolveParams, DecisionResolveResult, InitiativeIdParams,
    InitiativeListResult, KnowledgeSearchParams, KnowledgeSearchResult, KnowledgeSourcesResult,
    KnowledgeSyncParams, LearningDismissParams, LearningProposalsResult, MergeQueueEvictParams,
    MergeQueueItemIdParams, MergeQueueStatusParams, MergeQueueStatusView, Method, PackParams,
    PolicyStatusView, PreflightMode, ProjectInitParams, ProjectParams, ProviderProbeParams,
    ProviderProbeResult, Role, RunActionParams, RunDeleteParams, RunDeleteResult, RunIdParams,
    RunListParams, RunPreflightParams, RunRequest, RunResumeParams, RunStartParams,
    SessionMessageParams, WorkflowCheckParams, WorkflowGetParams, WorkflowListParams,
    WorkflowSaveParams, WorkflowSaveResult,
};
use yunta_protocol::rpc::RpcNotification;
use yunta_protocol::views::{
    ConfigGetResult, ConfigSourceView, DaemonStatusView, DecisionView, ExpectedRevision,
    MigrationApplyParams, MigrationApplyResult, MigrationPlanParams, MigrationPlanView,
    PackSummary, Page, PreflightReport, ProjectInitView, ProviderModelCatalogView,
    ProviderStatusView, RunView, RunViewSurface, SubscriptionEvent, WorkflowCheckView,
    WorkflowPlace, WorkflowSourceView, WorkflowSummaryView,
};
use yunta_render::plan::{applied_lines, option_label};

use crate::workspace::{
    read_only_role_notice, ConfigScope, ConfigScopeEditorState, ConnectionState, DaemonOption,
    DecisionWords, DesktopStore, FactorySection, OperationalState, ProviderProbe, StatusNotice,
    TabKind, WindowOrigin, WorkflowEditorState,
};
#[cfg(unix)]
use crate::workspace::{FocusedPane, TerminalLaunchRequest};

/// Capacity of the epoch-tagged broadcast bus carrying daemon push notifications.
const DESKTOP_NOTIFICATION_CAPACITY: usize = 256;

/// Bounds paginated `run.list` sweeps so a buggy or cyclical cursor cannot loop forever.
const MAX_RUN_LIST_PAGES: usize = 64;

/// Balances rapid detection of external migration recovery against low idle daemon traffic (`5s`).
const MAINTENANCE_POLL_INTERVAL_SECS: u64 = 5;

/// Sentinel generation indicating stale-daemon handoff has not yet completed for the active target.
#[cfg(unix)]
const UNCHECKED_HANDOFF_GEN: u64 = u64::MAX;

/// Target daemon endpoint selectable at launch or at runtime in the titlebar switcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonTarget {
    /// No daemon or remote server configured yet (default on Windows without `--server` or `--preview`).
    Unconfigured,
    /// Offline preview backed by seeded sample data when `--preview` is passed explicitly.
    OfflinePreview,
    /// Local Unix domain socket daemon (macOS and Linux) with optional auto-start.
    #[cfg(unix)]
    LocalSocket {
        path: PathBuf,
        label: String,
        auto_start: bool,
    },
    /// Remote team server endpoint using authenticated WSS push and HTTPS `/rpc`.
    RemoteHttp {
        endpoint: String,
        token: String,
        label: String,
    },
}

impl DaemonTarget {
    /// Stable identifier used by the multi-daemon switcher and confirmation fencing.
    #[must_use]
    pub fn id(&self) -> String {
        match self {
            Self::Unconfigured => DaemonOption::UNCONFIGURED_ID.to_string(),
            Self::OfflinePreview => "preview".to_string(),
            #[cfg(unix)]
            Self::LocalSocket { path, .. } => format!("local:{}", path.display()),
            Self::RemoteHttp { endpoint, .. } => format!("remote:{endpoint}"),
        }
    }

    /// Human-readable label shown in the titlebar chip and status bar.
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::Unconfigured => "not connected",
            Self::OfflinePreview => "preview",
            #[cfg(unix)]
            Self::LocalSocket { label, .. } => label.as_str(),
            Self::RemoteHttp { label, .. } => label.as_str(),
        }
    }

    /// Returns `true` when targeting a remote HTTPS/WSS team server.
    #[must_use]
    pub fn is_remote(&self) -> bool {
        matches!(self, Self::RemoteHttp { .. })
    }

    /// Converts this target into a UI [`DaemonOption`].
    #[must_use]
    pub fn to_option(&self) -> DaemonOption {
        DaemonOption {
            id: self.id(),
            label: self.label().to_string(),
            is_remote: self.is_remote(),
            is_preview: matches!(self, Self::OfflinePreview),
        }
    }
}

/// Epoch-tagged server push notification preventing cross-daemon leaks across switches.
#[derive(Debug, Clone)]
pub struct EpochNotification {
    pub generation: u64,
    pub notification: RpcNotification,
}

/// Async protocol transport consumed by [`DaemonConnection`].
pub trait DesktopTransport: Send + Sync {
    /// Invokes a protocol RPC `method` with JSON `params`.
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> BoxFuture<'a, Result<Value, ProtocolError>>;

    /// Subscribes to live push notifications on `topic`.
    fn subscribe<'a>(
        &'a self,
        _topic: &'a str,
        _since_revision: Option<u64>,
    ) -> BoxFuture<'a, Result<(), ProtocolError>> {
        Box::pin(async { Ok(()) })
    }

    /// Unsubscribes from live push notifications on `topic`.
    fn unsubscribe<'a>(&'a self, _topic: &'a str) -> BoxFuture<'a, Result<(), ProtocolError>> {
        Box::pin(async { Ok(()) })
    }

    /// Returns a live epoch-tagged notification receiver when push streaming is active.
    fn notifications(&self) -> Option<broadcast::Receiver<EpochNotification>> {
        None
    }

    /// Returns the active transport generation epoch.
    fn current_generation(&self) -> u64 {
        0
    }

    /// Returns the authenticated daemon role reported by the last `initialize` handshake, if known.
    fn connected_role(&self) -> Option<Role> {
        None
    }

    /// Returns any non-error stale-daemon handoff notice tagged with the transport generation.
    fn handoff_notice(&self) -> Option<(u64, String)> {
        None
    }

    /// Switches the active daemon target at runtime, incrementing the generation epoch.
    fn switch_target<'a>(
        &'a self,
        target_id: &'a str,
    ) -> BoxFuture<'a, Result<(u64, DaemonOption), ProtocolError>> {
        let id = target_id.to_string();
        Box::pin(async move {
            Err(ProtocolError::not_found(
                "daemon_target",
                &format!("daemon target `{id}` is not configured"),
            ))
        })
    }

    /// Registers a runtime target (such as a remote server entered in the connect prompt
    /// or explicit offline preview) and switches to it immediately.
    fn register_and_switch_target<'a>(
        &'a self,
        target: DaemonTarget,
    ) -> BoxFuture<'a, Result<(u64, DaemonOption), ProtocolError>> {
        let id = target.id();
        Box::pin(async move {
            Err(ProtocolError::not_found(
                "daemon_target",
                &format!("daemon target `{id}` cannot be registered on this transport"),
            ))
        })
    }

    /// Invokes a protocol RPC strictly against `expected_gen`, failing immediately with
    /// `daemon_switched` if a target switch occurred before selecting the transport target.
    ///
    /// The default implementation is intended ONLY for fixed-target or single-target test
    /// transports; any switchable transport (such as [`TargetDesktopTransport`]) MUST override
    /// this method to validate `expected_gen` atomically with target selection.
    fn invoke_for_generation<'a>(
        &'a self,
        expected_gen: u64,
        method: Method,
        params: Value,
    ) -> BoxFuture<'a, Result<Value, ProtocolError>> {
        Box::pin(async move {
            if self.current_generation() != expected_gen {
                return Err(daemon_switched_err("before target dispatch"));
            }
            self.invoke(method, params).await
        })
    }

    /// Updates the preferred local `project_root` advertised during Unix daemon handshakes.
    fn set_project_root(&self, _root: Option<PathBuf>) {}

    /// Opens an existing local file in `$VISUAL` / `$EDITOR` (or the OS opener) on Unix.
    #[cfg_attr(not(unix), allow(unused_variables))]
    fn open_local_file(
        &self,
        path: &Path,
        line: Option<u32>,
    ) -> Result<String, Box<ProtocolError>> {
        #[cfg(unix)]
        {
            yunta_client::socket::open_in_local_editor(path, line).map_err(Box::new)
        }
        #[cfg(not(unix))]
        {
            Err(Box::new(ProtocolError::refused(
                "local_editor_unavailable",
                "local worktree editor handoff is only available with a local Unix daemon",
            )))
        }
    }
}

#[cfg(unix)]
type UnixSlot = Option<(
    u64,
    PathBuf,
    Option<PathBuf>,
    yunta_client::socket::UnixSocketClient,
)>;

type WssSlot = Option<(u64, String, WssClient)>;

type HttpSlot = Option<(u64, String, Arc<HttpClient>)>;

/// Persistent, epoch-fenced desktop transport supporting local Unix sockets (with
/// auto-start) and authenticated remote WSS push subscriptions (with pooled HTTP fallback).
pub struct TargetDesktopTransport {
    active: RwLock<(u64, DaemonTarget)>,
    targets: RwLock<Vec<DaemonTarget>>,
    #[cfg(unix)]
    yunta_bin: Option<PathBuf>,
    #[cfg(unix)]
    auto_spawn_idle_exit: String,
    project_root: RwLock<Option<PathBuf>>,
    #[cfg(unix)]
    unix_client: tokio::sync::Mutex<UnixSlot>,
    #[cfg(unix)]
    unix_connect_lock: tokio::sync::Mutex<()>,
    #[cfg(unix)]
    upgrade_checked_gen: AtomicU64,
    wss_client: tokio::sync::Mutex<WssSlot>,
    wss_connect_lock: tokio::sync::Mutex<()>,
    http_client: tokio::sync::Mutex<HttpSlot>,
    http_connect_lock: tokio::sync::Mutex<()>,
    subscribed_topics: Mutex<BTreeSet<String>>,
    connected_role: RwLock<Option<Role>>,
    handoff_notice: RwLock<Option<(u64, String)>>,
    notifications_tx: broadcast::Sender<EpochNotification>,
    generation: Arc<AtomicU64>,
    gen_tx: tokio::sync::watch::Sender<u64>,
}

impl TargetDesktopTransport {
    /// Creates a transport targeting a single daemon target.
    #[must_use]
    pub fn new(target: DaemonTarget) -> Self {
        Self::with_targets(target.clone(), vec![target], None)
    }

    /// Creates a multi-daemon transport able to switch at runtime across `available_targets`.
    #[must_use]
    #[cfg_attr(not(unix), allow(unused_variables))]
    pub fn with_targets(
        target: DaemonTarget,
        mut available_targets: Vec<DaemonTarget>,
        yunta_bin: Option<PathBuf>,
    ) -> Self {
        if !available_targets.iter().any(|t| t.id() == target.id()) {
            available_targets.insert(0, target.clone());
        }
        let (notifications_tx, _) = broadcast::channel(DESKTOP_NOTIFICATION_CAPACITY);
        let (gen_tx, _) = tokio::sync::watch::channel(0_u64);
        Self {
            active: RwLock::new((0, target)),
            targets: RwLock::new(available_targets),
            #[cfg(unix)]
            yunta_bin,
            #[cfg(unix)]
            auto_spawn_idle_exit: yunta_client::default_auto_spawn_idle_exit(),
            project_root: RwLock::new(None),
            #[cfg(unix)]
            unix_client: tokio::sync::Mutex::new(None),
            #[cfg(unix)]
            unix_connect_lock: tokio::sync::Mutex::new(()),
            #[cfg(unix)]
            upgrade_checked_gen: AtomicU64::new(UNCHECKED_HANDOFF_GEN),
            wss_client: tokio::sync::Mutex::new(None),
            wss_connect_lock: tokio::sync::Mutex::new(()),
            http_client: tokio::sync::Mutex::new(None),
            http_connect_lock: tokio::sync::Mutex::new(()),
            subscribed_topics: Mutex::new(BTreeSet::new()),
            connected_role: RwLock::new(None),
            handoff_notice: RwLock::new(None),
            notifications_tx,
            generation: Arc::new(AtomicU64::new(0)),
            gen_tx,
        }
    }

    /// Attaches an initial local `project_root` (used when macOS Finder/Dock launches with `cwd = /`).
    #[must_use]
    pub fn with_project_root(self, root: Option<PathBuf>) -> Self {
        let sanitized = root.filter(|p| p != Path::new("/") && p.is_dir());
        if let Ok(mut guard) = self.project_root.write() {
            *guard = sanitized;
        }
        self
    }

    #[cfg(unix)]
    fn effective_project_root(&self) -> Option<PathBuf> {
        self.project_root
            .read()
            .ok()
            .and_then(|g| g.clone())
            .filter(|p| p != Path::new("/") && p.is_dir())
    }

    fn active_snapshot(&self) -> (u64, DaemonTarget) {
        self.active.read().map(|g| g.clone()).unwrap_or_else(|_| {
            (
                self.generation.load(Ordering::Acquire),
                DaemonTarget::OfflinePreview,
            )
        })
    }

    /// Returns a snapshot of the currently active [`DaemonTarget`].
    #[must_use]
    pub fn active_target(&self) -> DaemonTarget {
        self.active_snapshot().1
    }

    fn spawn_notification_forwarder(
        &self,
        expected_gen: u64,
        mut rx: broadcast::Receiver<RpcNotification>,
    ) {
        let tx = self.notifications_tx.clone();
        let gen_ref = Arc::clone(&self.generation);
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(notification) => {
                        if gen_ref.load(Ordering::Acquire) != expected_gen {
                            break;
                        }
                        // best-effort: zero subscribers is valid before pump attaches.
                        let _ = tx.send(EpochNotification {
                            generation: expected_gen,
                            notification,
                        });
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if gen_ref.load(Ordering::Acquire) != expected_gen {
                            break;
                        }
                        let resync = SubscriptionEvent::ResyncRequired {
                            topic: "desktop".to_string(),
                            reason: "notification_buffer_lagged".to_string(),
                        }
                        .into_notification();
                        // best-effort: zero subscribers is valid before pump attaches.
                        let _ = tx.send(EpochNotification {
                            generation: expected_gen,
                            notification: resync,
                        });
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    #[cfg(unix)]
    async fn unix_connection(
        &self,
        expected_gen: u64,
        path: &Path,
        auto_start: bool,
    ) -> Result<yunta_client::socket::UnixSocketClient, Box<ProtocolError>> {
        let desired_root = self.effective_project_root();
        // 1. Fast-path check under short-lived `unix_client` lock.
        {
            let mut slot = self.unix_client.lock().await;
            if self.generation.load(Ordering::Acquire) != expected_gen {
                return Err(Box::new(daemon_switched_err("before connecting")));
            }
            if let Some((slot_gen, existing_path, slot_root, existing)) = slot.as_ref() {
                if *slot_gen == expected_gen
                    && existing_path == path
                    && *slot_root == desired_root
                    && !existing.is_closed()
                {
                    return Ok(existing.clone());
                }
                *slot = None;
            }
        }

        // 2. Coalesce concurrent connect/handoff attempts for the same generation without
        //    blocking `switch_target` (which never acquires `unix_connect_lock`).
        let _connect_guard = self.unix_connect_lock.lock().await;

        let desired_root = self.effective_project_root();
        // 3. Re-check generation and cached slot after acquiring `unix_connect_lock`.
        {
            let mut slot = self.unix_client.lock().await;
            if self.generation.load(Ordering::Acquire) != expected_gen {
                return Err(Box::new(daemon_switched_err("before connecting")));
            }
            if let Some((slot_gen, existing_path, slot_root, existing)) = slot.as_ref() {
                if *slot_gen == expected_gen
                    && existing_path == path
                    && *slot_root == desired_root
                    && !existing.is_closed()
                {
                    return Ok(existing.clone());
                }
                *slot = None;
            }
        }

        // 4. Connect with single-shot safe idle handoff and generation-aware abort predicate.
        let opts = yunta_client::socket::LocalDaemonConnectOptions {
            socket_path: path.to_path_buf(),
            client_name: "yunta-desktop".to_string(),
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            surface: Surface::Desktop,
            auto_start,
            auto_spawn_idle_exit: self.auto_spawn_idle_exit.clone(),
            daemon_exe: self.yunta_bin.clone(),
            expected_build_id: None,
            expected_exe_path: None,
            expected_exe_fingerprint: None,
            skip_upgrade_check: self.upgrade_checked_gen.load(Ordering::Acquire) == expected_gen,
            allow_any_exe: false,
            project_root: desired_root.clone(),
        };
        let (client, outcome) =
            match yunta_client::socket::connect_local_daemon_with_handoff(&opts, || {
                self.generation.load(Ordering::Acquire) != expected_gen
            })
            .await
            {
                Ok(pair) => pair,
                Err(err) => {
                    if self.generation.load(Ordering::Acquire) != expected_gen {
                        return Err(Box::new(daemon_switched_err("during handshake")));
                    }
                    return Err(Box::new(err));
                }
            };

        // 5. Fence generation BEFORE mutating any shared state so a concurrent `switch_target`
        //    is never overwritten by a stale connect attempt.
        if self.generation.load(Ordering::Acquire) != expected_gen {
            return Err(Box::new(daemon_switched_err("during handshake")));
        }
        self.upgrade_checked_gen
            .store(expected_gen, Ordering::Release);
        if let yunta_client::socket::HandoffOutcome::SkippedWarning {
            server_build,
            reason,
            ..
        } = outcome
        {
            let msg = match server_build.as_deref() {
                Some(sb) => format!(
                    "Local daemon build '{sb}' differs from current binary ({reason}); run `yunta daemon restart` when ready."
                ),
                None => format!(
                    "Local daemon is an older daemon without build identity ({reason}); run `yunta daemon restart` when ready."
                ),
            };
            if let Ok(mut guard) = self.handoff_notice.write() {
                if self.generation.load(Ordering::Acquire) == expected_gen {
                    *guard = Some((expected_gen, msg));
                }
            }
        }
        if let Ok(mut guard) = self.connected_role.write() {
            if self.generation.load(Ordering::Acquire) == expected_gen {
                *guard = Some(client.server_info().role);
            }
        }

        self.spawn_notification_forwarder(expected_gen, client.subscribe_notifications());

        let topics: Vec<String> = self
            .subscribed_topics
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default();
        for topic in topics {
            if self.generation.load(Ordering::Acquire) != expected_gen {
                return Err(Box::new(daemon_switched_err("during subscription restore")));
            }
            // best-effort: re-attach existing subscriptions after reconnect.
            let _ = client.subscribe(&topic, None).await;
        }
        if self.generation.load(Ordering::Acquire) != expected_gen {
            return Err(Box::new(daemon_switched_err("before activation")));
        }
        {
            let mut slot = self.unix_client.lock().await;
            if self.generation.load(Ordering::Acquire) != expected_gen {
                return Err(Box::new(daemon_switched_err("before activation")));
            }
            *slot = Some((
                expected_gen,
                path.to_path_buf(),
                desired_root,
                client.clone(),
            ));
        }
        Ok(client)
    }

    async fn wss_connection(
        &self,
        expected_gen: u64,
        endpoint: &str,
        token: &str,
    ) -> Result<WssClient, Box<ProtocolError>> {
        // 1. Fast-path check under short-lived `wss_client` lock.
        {
            let mut slot = self.wss_client.lock().await;
            if self.generation.load(Ordering::Acquire) != expected_gen {
                return Err(Box::new(daemon_switched_err("before remote connect")));
            }
            if let Some((slot_gen, existing_ep, existing)) = slot.as_ref() {
                if *slot_gen == expected_gen && existing_ep == endpoint && !existing.is_closed() {
                    return Ok(existing.clone());
                }
                if let Some((_, _, old)) = slot.take() {
                    old.close();
                }
            }
        }

        // 2. Coalesce concurrent WSS handshakes without blocking `switch_target`
        //    (which never acquires `wss_connect_lock`) and abort promptly on target switch
        //    so switching from a stalled Remote A to a healthy Remote B never hangs.
        let mut gen_rx = self.gen_tx.subscribe();
        let _connect_guard = tokio::select! {
            biased;
            () = wait_for_gen_change(&mut gen_rx, expected_gen) => {
                return Err(Box::new(daemon_switched_err("while awaiting remote connect lock")));
            }
            guard = self.wss_connect_lock.lock() => guard,
        };

        // 3. Re-check generation and cached slot after acquiring `wss_connect_lock`.
        {
            let mut slot = self.wss_client.lock().await;
            if self.generation.load(Ordering::Acquire) != expected_gen {
                return Err(Box::new(daemon_switched_err("before remote connect")));
            }
            if let Some((slot_gen, existing_ep, existing)) = slot.as_ref() {
                if *slot_gen == expected_gen && existing_ep == endpoint && !existing.is_closed() {
                    return Ok(existing.clone());
                }
                if let Some((_, _, old)) = slot.take() {
                    old.close();
                }
            }
        }

        // 4. Perform the network handshake and subscription restore with `wss_client` unlocked,
        //    cancelling immediately if `switch_target` advances the generation.
        let client = tokio::select! {
            biased;
            () = wait_for_gen_change(&mut gen_rx, expected_gen) => {
                return Err(Box::new(daemon_switched_err("during remote handshake")));
            }
            res = WssClient::connect(
                endpoint,
                token,
                "yunta-desktop",
                env!("CARGO_PKG_VERSION"),
                Surface::Desktop,
            ) => res.map_err(Box::new)?,
        };

        if self.generation.load(Ordering::Acquire) != expected_gen {
            client.close();
            return Err(Box::new(daemon_switched_err("during remote handshake")));
        }
        if let Ok(mut guard) = self.connected_role.write() {
            if self.generation.load(Ordering::Acquire) == expected_gen {
                *guard = Some(client.server_info().role);
            }
        }

        self.spawn_notification_forwarder(expected_gen, client.subscribe_notifications());

        let topics: Vec<String> = self
            .subscribed_topics
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default();
        for topic in topics {
            if self.generation.load(Ordering::Acquire) != expected_gen {
                client.close();
                return Err(Box::new(daemon_switched_err("during remote subscribe")));
            }
            tokio::select! {
                biased;
                () = wait_for_gen_change(&mut gen_rx, expected_gen) => {
                    client.close();
                    return Err(Box::new(daemon_switched_err("during remote subscribe")));
                }
                res = client.subscribe(&topic, None) => {
                    // best-effort: restore subscribed topics over WSS.
                    let _ = res;
                }
            }
        }

        // 5. Commit into `wss_client` under short-lived lock, fencing generation again.
        {
            let mut slot = self.wss_client.lock().await;
            if self.generation.load(Ordering::Acquire) != expected_gen {
                client.close();
                return Err(Box::new(daemon_switched_err("before remote activation")));
            }
            *slot = Some((expected_gen, endpoint.to_string(), client.clone()));
        }
        Ok(client)
    }

    async fn http_connection(
        &self,
        expected_gen: u64,
        endpoint: &str,
        token: &str,
    ) -> Result<Arc<HttpClient>, Box<ProtocolError>> {
        // 1. Fast-path check under short-lived `http_client` lock.
        {
            let mut slot = self.http_client.lock().await;
            if self.generation.load(Ordering::Acquire) != expected_gen {
                return Err(Box::new(daemon_switched_err("before HTTP fallback")));
            }
            if let Some((slot_gen, existing_ep, existing)) = slot.as_ref() {
                if *slot_gen == expected_gen && existing_ep == endpoint {
                    return Ok(Arc::clone(existing));
                }
                *slot = None;
            }
        }

        // 2. Coalesce concurrent HTTP fallback handshakes without blocking `switch_target`
        //    and abort promptly if the active generation advances.
        let mut gen_rx = self.gen_tx.subscribe();
        let _connect_guard = tokio::select! {
            biased;
            () = wait_for_gen_change(&mut gen_rx, expected_gen) => {
                return Err(Box::new(daemon_switched_err("while awaiting HTTP connect lock")));
            }
            guard = self.http_connect_lock.lock() => guard,
        };

        {
            let mut slot = self.http_client.lock().await;
            if self.generation.load(Ordering::Acquire) != expected_gen {
                return Err(Box::new(daemon_switched_err("before HTTP fallback")));
            }
            if let Some((slot_gen, existing_ep, existing)) = slot.as_ref() {
                if *slot_gen == expected_gen && existing_ep == endpoint {
                    return Ok(Arc::clone(existing));
                }
                *slot = None;
            }
        }

        let client = tokio::select! {
            biased;
            () = wait_for_gen_change(&mut gen_rx, expected_gen) => {
                return Err(Box::new(daemon_switched_err("during HTTP handshake")));
            }
            res = HttpClient::connect(
                endpoint,
                token,
                "yunta-desktop",
                env!("CARGO_PKG_VERSION"),
                Surface::Desktop,
            ) => res.map_err(Box::new)?,
        };

        if self.generation.load(Ordering::Acquire) != expected_gen {
            return Err(Box::new(daemon_switched_err("during HTTP handshake")));
        }
        if let Ok(mut guard) = self.connected_role.write() {
            if self.generation.load(Ordering::Acquire) == expected_gen {
                *guard = Some(client.server_info().role);
            }
        }

        let pooled = Arc::new(client);
        {
            let mut slot = self.http_client.lock().await;
            if self.generation.load(Ordering::Acquire) != expected_gen {
                return Err(Box::new(daemon_switched_err("before HTTP activation")));
            }
            *slot = Some((expected_gen, endpoint.to_string(), Arc::clone(&pooled)));
        }
        Ok(pooled)
    }
}

fn daemon_switched_err(stage: &str) -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Unavailable,
        Some("daemon_switched"),
        format!("daemon target switched {stage}"),
    )
}

async fn wait_for_gen_change(rx: &mut tokio::sync::watch::Receiver<u64>, expected_gen: u64) {
    // best-effort: sender lives on `TargetDesktopTransport`, so closure means transport drop.
    let _ = rx.wait_for(|&g| g != expected_gen).await;
}

impl TargetDesktopTransport {
    async fn invoke_with_snapshot(
        &self,
        expected_gen: u64,
        target: DaemonTarget,
        method: Method,
        params: Value,
    ) -> Result<Value, ProtocolError> {
        match target {
            DaemonTarget::Unconfigured => Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("server_not_configured"),
                "No remote Yunta server configured; enter a server URL or launch with --server <url> or --preview.",
            )),
            DaemonTarget::OfflinePreview => Ok(json!({ "items": [], "next_cursor": null })),
            #[cfg(unix)]
            DaemonTarget::LocalSocket {
                path, auto_start, ..
            } => {
                let client = self
                    .unix_connection(expected_gen, &path, auto_start)
                    .await
                    .map_err(|e| *e)?;
                match client.call_raw(method.name(), params.clone()).await {
                    Ok(val) => Ok(val),
                    Err(err)
                        if self.generation.load(Ordering::Acquire) == expected_gen
                            && yunta_client::socket::should_retry_on_reconnect(method, &err) =>
                    {
                        {
                            let mut slot = self.unix_client.lock().await;
                            if slot.as_ref().is_some_and(|(g, _, _, _)| *g == expected_gen) {
                                *slot = None;
                            }
                        }
                        let fresh = self
                            .unix_connection(expected_gen, &path, auto_start)
                            .await
                            .map_err(|e| *e)?;
                        fresh.call_raw(method.name(), params).await
                    }
                    Err(err) => Err(err),
                }
            }
            DaemonTarget::RemoteHttp {
                endpoint, token, ..
            } => {
                if method == Method::PackList
                    && params.get("global").and_then(Value::as_bool) == Some(true)
                {
                    return Err(ProtocolError::new(
                        ErrorCode::Forbidden,
                        Some("remote_person_pack_forbidden"),
                        "global personal workflow packs are not available on remote servers",
                    ));
                }
                if self.generation.load(Ordering::Acquire) != expected_gen {
                    return Err(daemon_switched_err("before remote request"));
                }
                // Prefer the multiplexed WSS client so RPCs and push share one session.
                // Only fall back to HTTP `/rpc` when establishing the WebSocket fails
                // (before transmitting any RPC) so server errors and non-idempotent
                // mutations are never swallowed or re-executed.
                match self.wss_connection(expected_gen, &endpoint, &token).await {
                    Ok(ws) => return ws.call_raw(method.name(), params).await,
                    Err(connect_err) => {
                        if self.generation.load(Ordering::Acquire) != expected_gen {
                            return Err(*connect_err);
                        }
                    }
                }
                if self.generation.load(Ordering::Acquire) != expected_gen {
                    return Err(daemon_switched_err("before HTTP fallback"));
                }
                let http = self
                    .http_connection(expected_gen, &endpoint, &token)
                    .await
                    .map_err(|e| *e)?;
                let res = http.call_raw(method.name(), params).await;
                if let Err(ref err) = res {
                    if err.code == ErrorCode::Unavailable
                        && err.rule.as_deref() != Some("migration_required")
                        && self.generation.load(Ordering::Acquire) == expected_gen
                    {
                        let mut slot = self.http_client.lock().await;
                        if slot.as_ref().is_some_and(|(g, _, existing)| {
                            *g == expected_gen && Arc::ptr_eq(existing, &http)
                        }) {
                            *slot = None;
                        }
                    }
                }
                res
            }
        }
    }
}

impl DesktopTransport for TargetDesktopTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> BoxFuture<'a, Result<Value, ProtocolError>> {
        Box::pin(async move {
            let (expected_gen, target) = self.active_snapshot();
            self.invoke_with_snapshot(expected_gen, target, method, params)
                .await
        })
    }

    fn invoke_for_generation<'a>(
        &'a self,
        expected_gen: u64,
        method: Method,
        params: Value,
    ) -> BoxFuture<'a, Result<Value, ProtocolError>> {
        Box::pin(async move {
            let (cur_gen, target) = self.active_snapshot();
            if cur_gen != expected_gen {
                return Err(daemon_switched_err("before target dispatch"));
            }
            self.invoke_with_snapshot(expected_gen, target, method, params)
                .await
        })
    }

    fn subscribe<'a>(
        &'a self,
        topic: &'a str,
        since_revision: Option<u64>,
    ) -> BoxFuture<'a, Result<(), ProtocolError>> {
        let topic_s = topic.to_string();
        Box::pin(async move {
            let (expected_gen, target) = self.active_snapshot();
            if let Ok(mut guard) = self.subscribed_topics.lock() {
                if self.generation.load(Ordering::Acquire) == expected_gen {
                    guard.insert(topic_s.clone());
                }
            }
            match target {
                DaemonTarget::Unconfigured | DaemonTarget::OfflinePreview => Ok(()),
                #[cfg(unix)]
                DaemonTarget::LocalSocket {
                    path, auto_start, ..
                } => {
                    let client = self
                        .unix_connection(expected_gen, &path, auto_start)
                        .await
                        .map_err(|e| *e)?;
                    client.subscribe(&topic_s, since_revision).await?;
                    Ok(())
                }
                DaemonTarget::RemoteHttp {
                    endpoint, token, ..
                } => {
                    let ws = self
                        .wss_connection(expected_gen, &endpoint, &token)
                        .await
                        .map_err(|e| *e)?;
                    ws.subscribe(&topic_s, since_revision).await?;
                    Ok(())
                }
            }
        })
    }

    fn unsubscribe<'a>(&'a self, topic: &'a str) -> BoxFuture<'a, Result<(), ProtocolError>> {
        let topic_s = topic.to_string();
        Box::pin(async move {
            let (expected_gen, _) = self.active_snapshot();
            if let Ok(mut guard) = self.subscribed_topics.lock() {
                if self.generation.load(Ordering::Acquire) == expected_gen {
                    guard.remove(&topic_s);
                }
            }
            #[cfg(unix)]
            if let Some((_, _, _, client)) = self
                .unix_client
                .lock()
                .await
                .as_ref()
                .filter(|(g, _, _, _)| *g == expected_gen)
                .cloned()
            {
                // best-effort: release local subscription.
                let _ = client.unsubscribe(&topic_s).await;
            }
            if let Some((_, _, ws)) = self
                .wss_client
                .lock()
                .await
                .as_ref()
                .filter(|(g, _, _)| *g == expected_gen)
                .cloned()
            {
                // best-effort: release remote WSS subscription.
                let _ = ws.unsubscribe(&topic_s).await;
            }
            Ok(())
        })
    }

    fn notifications(&self) -> Option<broadcast::Receiver<EpochNotification>> {
        Some(self.notifications_tx.subscribe())
    }

    fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn connected_role(&self) -> Option<Role> {
        self.connected_role.read().ok().and_then(|g| *g)
    }

    fn handoff_notice(&self) -> Option<(u64, String)> {
        self.handoff_notice.read().ok().and_then(|g| g.clone())
    }

    fn switch_target<'a>(
        &'a self,
        target_id: &'a str,
    ) -> BoxFuture<'a, Result<(u64, DaemonOption), ProtocolError>> {
        let wanted = target_id.to_string();
        Box::pin(async move {
            let next = self
                .targets
                .read()
                .ok()
                .and_then(|list| list.iter().find(|t| t.id() == wanted).cloned())
                .ok_or_else(|| ProtocolError::not_found("daemon_target", &wanted))?;
            let opt = next.to_option();
            let next_gen = {
                let mut cur = self.active.write().map_err(|_| {
                    ProtocolError::new(
                        ErrorCode::Internal,
                        Some("lock_poisoned"),
                        "daemon target lock poisoned",
                    )
                })?;
                let g = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
                *cur = (g, next);
                let _prev = self.gen_tx.send_replace(g);
                g
            };
            if let Ok(mut topics) = self.subscribed_topics.lock() {
                topics.clear();
            }
            if let Ok(mut role_guard) = self.connected_role.write() {
                *role_guard = None;
            }
            if let Ok(mut notice_guard) = self.handoff_notice.write() {
                *notice_guard = None;
            }
            #[cfg(unix)]
            {
                self.upgrade_checked_gen
                    .store(UNCHECKED_HANDOFF_GEN, Ordering::Release);
                *self.unix_client.lock().await = None;
            }
            if let Some((_, _, old_ws)) = self.wss_client.lock().await.take() {
                old_ws.close();
            }
            *self.http_client.lock().await = None;
            Ok((next_gen, opt))
        })
    }

    fn register_and_switch_target<'a>(
        &'a self,
        target: DaemonTarget,
    ) -> BoxFuture<'a, Result<(u64, DaemonOption), ProtocolError>> {
        Box::pin(async move {
            let target_id = target.id();
            if let Ok(mut list) = self.targets.write() {
                if let Some(existing) = list.iter_mut().find(|t| t.id() == target_id) {
                    *existing = target;
                } else {
                    list.push(target);
                }
            }
            self.switch_target(&target_id).await
        })
    }

    fn set_project_root(&self, root: Option<PathBuf>) {
        let sanitized = root.filter(|p| p != Path::new("/") && p.is_dir());
        if let Ok(mut guard) = self.project_root.write() {
            *guard = sanitized;
        }
    }
}

#[derive(Debug, Default)]
struct WorktreeScanState {
    seq: u64,
    in_flight: bool,
    pending_rescan: bool,
}

struct SwitchGuard(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for SwitchGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

async fn fetch_all_runs_pages(
    transport: &dyn DesktopTransport,
) -> Result<(Vec<RunView>, bool), ProtocolError> {
    let mut all_runs: Vec<RunView> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors: BTreeSet<String> = BTreeSet::new();
    for _ in 0..MAX_RUN_LIST_PAGES {
        let val = transport
            .invoke(
                Method::RunList,
                json!(RunListParams {
                    cursor: cursor.clone(),
                    limit: None,
                    all: true,
                    project: None,
                }),
            )
            .await?;
        let page: Page<RunView> = serde_json::from_value(val)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string()))?;
        all_runs.extend(page.items);
        match page.next_cursor {
            Some(next) if !next.is_empty() => {
                if !seen_cursors.insert(next.clone()) {
                    // Repeated or cyclic cursor means enumeration stopped prematurely; do not reconcile.
                    return Ok((all_runs, false));
                }
                cursor = Some(next);
            }
            _ => return Ok((all_runs, true)),
        }
    }
    Ok((all_runs, false))
}

/// Shared GPUI entity managing one multiplexed daemon connection and subscription pump
/// across all open desktop windows.
pub struct DaemonConnection {
    transport: Arc<dyn DesktopTransport>,
    runtime: tokio::runtime::Handle,
    store: Entity<DesktopStore>,
    epoch: Arc<AtomicU64>,
    active_switches: Arc<std::sync::atomic::AtomicUsize>,
    refresh_seq: Arc<AtomicU64>,
    preflight_seq: Arc<AtomicU64>,
    migration_plan_seq: Arc<AtomicU64>,
    init_preview_seq: Arc<AtomicU64>,
    workspace_admin_seq: Arc<AtomicU64>,
    workspace_workflows_seq: Arc<AtomicU64>,
    work_list_seq: Arc<AtomicU64>,
    work_detail_seq: Arc<AtomicU64>,
    work_diagnose_seq: Arc<AtomicU64>,
    work_review_preflight_seq: Arc<AtomicU64>,
    initiative_check_seq: Arc<AtomicU64>,
    watched_run: Arc<Mutex<Option<String>>>,
    loading_decisions: Arc<Mutex<BTreeSet<DecisionId>>>,
    loading_workflows: Arc<Mutex<BTreeSet<String>>>,
    worktree_scans: Arc<Mutex<BTreeMap<String, WorktreeScanState>>>,
    _maintenance_poll_task: Option<gpui::Task<()>>,
}

impl DaemonConnection {
    /// Creates a shared [`DaemonConnection`] bound to `store` and spawns its single
    /// multiplexed push subscription pump immediately.
    pub fn new(
        transport: Arc<dyn DesktopTransport>,
        runtime: tokio::runtime::Handle,
        store: Entity<DesktopStore>,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_gen = transport.current_generation();
        let conn = Self {
            transport,
            runtime,
            store,
            epoch: Arc::new(AtomicU64::new(initial_gen)),
            active_switches: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            refresh_seq: Arc::new(AtomicU64::new(0)),
            preflight_seq: Arc::new(AtomicU64::new(0)),
            migration_plan_seq: Arc::new(AtomicU64::new(0)),
            init_preview_seq: Arc::new(AtomicU64::new(0)),
            workspace_admin_seq: Arc::new(AtomicU64::new(0)),
            workspace_workflows_seq: Arc::new(AtomicU64::new(0)),
            work_list_seq: Arc::new(AtomicU64::new(0)),
            work_detail_seq: Arc::new(AtomicU64::new(0)),
            work_diagnose_seq: Arc::new(AtomicU64::new(0)),
            work_review_preflight_seq: Arc::new(AtomicU64::new(0)),
            initiative_check_seq: Arc::new(AtomicU64::new(0)),
            watched_run: Arc::new(Mutex::new(None)),
            loading_decisions: Arc::new(Mutex::new(BTreeSet::new())),
            loading_workflows: Arc::new(Mutex::new(BTreeSet::new())),
            worktree_scans: Arc::new(Mutex::new(BTreeMap::new())),
            _maintenance_poll_task: None,
        };
        conn.start_subscription_pump(cx);
        let skip_initial_refresh = {
            let s = conn.store.read(cx);
            s.active_daemon.is_preview || s.active_daemon.is_unconfigured()
        };
        if !skip_initial_refresh {
            conn.refresh_all(cx);
        }
        conn
    }

    fn start_subscription_pump(&self, cx: &mut Context<Self>) {
        let Some(mut rx) = self.transport.notifications() else {
            return;
        };
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let store = self.store.clone();
        let (tx_ui, rx_ui) = tokio::sync::mpsc::unbounded_channel::<PumpUpdate>();

        runtime.spawn(async move {
            let mut core_epoch = epoch_ref.load(Ordering::Acquire);
            let mut core = ClientCore::new(
                "yunta-desktop",
                env!("CARGO_PKG_VERSION"),
                RunViewSurface::Desktop,
            );
            loop {
                let update = match rx.recv().await {
                    Ok(tagged) => {
                        let cur_epoch = epoch_ref.load(Ordering::Acquire);
                        if tagged.generation != cur_epoch {
                            continue;
                        }
                        if cur_epoch != core_epoch {
                            core = ClientCore::new(
                                "yunta-desktop",
                                env!("CARGO_PKG_VERSION"),
                                RunViewSurface::Desktop,
                            );
                            core_epoch = cur_epoch;
                        }
                        let Some(mut event) =
                            SubscriptionEvent::from_notification(&tagged.notification)
                        else {
                            continue;
                        };
                        // Shared notifications omit actor-specific rights. Resolve both
                        // topics against the current connection before offering a decision.
                        let refresh = match &mut event {
                            SubscriptionEvent::RunChanged { change, .. } => {
                                let gap =
                                    core.record_revision(change.run_id.as_str(), change.revision);
                                let missing = change
                                    .snapshot
                                    .decisions
                                    .iter()
                                    .any(|d| d.open && d.can_resolve.is_none());
                                (gap || missing).then_some((
                                    &change.run_id,
                                    change.revision,
                                    &mut change.snapshot.decisions,
                                ))
                            }
                            SubscriptionEvent::DecisionsChanged {
                                run_id,
                                revision,
                                decisions,
                                ..
                            } if decisions.iter().any(|d| d.open && d.can_resolve.is_none()) => {
                                Some((&*run_id, *revision, decisions))
                            }
                            _ => None,
                        };
                        let mut replacement = None;
                        if let Some((run_id, revision, decisions)) = refresh {
                            let reply = transport
                                .invoke_for_generation(
                                    cur_epoch,
                                    Method::RunGet,
                                    json!(RunIdParams {
                                        run_id: run_id.clone()
                                    }),
                                )
                                .await;
                            if epoch_ref.load(Ordering::Acquire) != cur_epoch {
                                continue;
                            }
                            if reply.as_ref().is_err_and(|err| {
                                matches!(
                                    err.code,
                                    ErrorCode::Forbidden
                                        | ErrorCode::Unauthenticated
                                        | ErrorCode::NotFound
                                )
                            }) {
                                replacement = Some(PumpUpdate::ResyncNeeded { epoch: cur_epoch });
                            } else if let Some(fresh) = reply
                                .ok()
                                .and_then(|v| serde_json::from_value::<RunView>(v).ok())
                                .filter(|run| &run.id == run_id && run.revision >= revision)
                            {
                                core.record_revision(fresh.id.as_str(), fresh.revision);
                                replacement = Some(PumpUpdate::RunRefreshed {
                                    epoch: cur_epoch,
                                    run: Box::new(fresh),
                                });
                            } else {
                                for decision in decisions
                                    .iter_mut()
                                    .filter(|d| d.open && d.can_resolve.is_none())
                                {
                                    decision.can_resolve = Some(false);
                                }
                            }
                        }
                        replacement.unwrap_or_else(|| PumpUpdate::Event {
                            epoch: cur_epoch,
                            event: Box::new(event),
                        })
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let cur_epoch = epoch_ref.load(Ordering::Acquire);
                        // Route lag recovery through the UI's fenced `refresh_all` path so
                        // `base_mutation_seq` protects concurrent local deletes/starts.
                        PumpUpdate::ResyncNeeded { epoch: cur_epoch }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                if tx_ui.send(update).is_err() {
                    break;
                }
            }
        });

        let epoch_ui = Arc::clone(&self.epoch);
        cx.spawn(async move |entity, cx| {
            let mut rx_ui = rx_ui;
            while let Some(update) = rx_ui.recv().await {
                let active_epoch = epoch_ui.load(Ordering::Acquire);
                // best-effort: UI context may be closing during shutdown.
                cx.update(|cx: &mut App| {
                    let mut applied = false;
                    let mut refresh_mq = false;
                    let mut refresh_init = false;
                    let mut refresh_worktree = false;
                    let mut resync_all = false;
                    let mut closed_tearoffs: Vec<gpui::AnyWindowHandle> = Vec::new();
                    store.update(cx, |s, cx| {
                        match update {
                            PumpUpdate::Event { epoch, event } if epoch == active_epoch => {
                                match *event {
                                    SubscriptionEvent::MergeQueueChanged { .. } => {
                                        refresh_mq = true;
                                        s.apply_subscription_event(*event);
                                    }
                                    SubscriptionEvent::InitiativesChanged { .. } => {
                                        refresh_init = true;
                                        s.apply_subscription_event(*event);
                                    }
                                    SubscriptionEvent::ResyncRequired { .. } => {
                                        resync_all = true;
                                        s.apply_subscription_event(*event);
                                    }
                                    SubscriptionEvent::RunDeleted { run_id, .. } => {
                                        closed_tearoffs = s.apply_run_deleted(&run_id);
                                    }
                                    SubscriptionEvent::RunChanged { .. } => {
                                        refresh_worktree = true;
                                        s.apply_subscription_event(*event);
                                    }
                                    other => {
                                        s.apply_subscription_event(other);
                                    }
                                }
                            }
                            PumpUpdate::RunRefreshed { epoch, run } if epoch == active_epoch => {
                                refresh_worktree = true;
                                s.apply_run_update(*run);
                            }
                            PumpUpdate::ResyncNeeded { epoch } if epoch == active_epoch => {
                                resync_all = true;
                            }
                            _ => return,
                        }
                        applied = true;
                        cx.notify();
                    });
                    if !closed_tearoffs.is_empty() {
                        cx.defer(move |cx| {
                            for handle in closed_tearoffs {
                                // best-effort: torn-off window may already have closed.
                                let _ = handle.update(cx, |_, window, _| window.remove_window());
                            }
                        });
                    }
                    if applied {
                        // best-effort: sync active run watches and review docs without clobbering open control-plane tabs.
                        let _ = entity.update(cx, |conn, cx| {
                            if resync_all {
                                conn.refresh_all(cx);
                            } else {
                                conn.sync_active_session_for_push(cx);
                                if refresh_worktree {
                                    conn.refresh_worktree_files(cx);
                                }
                                if refresh_mq {
                                    conn.load_merge_queue(cx);
                                }
                                if refresh_init {
                                    conn.load_initiatives(cx);
                                }
                            }
                        });
                    }
                });
            }
        })
        .detach();
    }

    /// Refreshes daemon status first, handling Maintenance Mode cleanly without dropping to
    /// `Disconnected`, and otherwise hydrates runs, workflows, projects, migrations, and push topics.
    pub fn refresh_all(&self, cx: &mut Context<Self>) {
        self.refresh_all_with_notice(None, cx);
    }

    fn refresh_all_with_notice(
        &self,
        preserved_notice: Option<StatusNotice>,
        cx: &mut Context<Self>,
    ) {
        let base_mutation_seq = {
            let s = self.store.read(cx);
            if s.active_daemon.is_preview || s.active_daemon.is_unconfigured() {
                return;
            }
            s.run_mutation_seq
        };
        let selected_project = self.store.read(cx).workspace_picker.project.clone();
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let refresh_seq_ref = Arc::clone(&self.refresh_seq);
        let req_refresh_seq = refresh_seq_ref.fetch_add(1, Ordering::AcqRel) + 1;
        let plan_seq_ref = Arc::clone(&self.migration_plan_seq);
        let req_plan_seq = plan_seq_ref.fetch_add(1, Ordering::AcqRel) + 1;
        let store = self.store.clone();

        cx.spawn(async move |entity, cx| {
            let started = Instant::now();
            let result = runtime
                .spawn(async move {
                    // 1. Check `daemon.status` BEFORE `run.list` so Maintenance Mode stays
                    //    `Connected` and skips run/workflow queries until `maintenance_cleared`.
                    let status_val = transport.invoke(Method::DaemonStatus, json!({})).await?;
                    let daemon_status = serde_json::from_value::<DaemonStatusView>(status_val).ok();
                    let role = transport.connected_role();
                    let handoff_notice = transport.handoff_notice();

                    if let Some(reason) = daemon_status
                        .as_ref()
                        .and_then(|st| st.maintenance_reason.clone())
                    {
                        let migration_plan =
                            fetch_migration_plan_for_role(transport.as_ref(), role).await;
                        return Ok::<_, ProtocolError>(RefreshOutcome::Maintenance {
                            daemon_status,
                            reason,
                            migration_plan,
                            role,
                            handoff_notice,
                        });
                    }

                    let (runs_items, runs_exhaustive) = if role
                        .is_none_or(|r| r.can_invoke(Method::RunList))
                    {
                        match fetch_all_runs_pages(transport.as_ref()).await {
                            Ok(pair) => pair,
                            Err(err) if err.rule.as_deref() == Some("migration_required") => {
                                let fresh_status = transport
                                    .invoke(Method::DaemonStatus, json!({}))
                                    .await
                                    .ok()
                                    .and_then(|v| {
                                        serde_json::from_value::<DaemonStatusView>(v).ok()
                                    })
                                    .or(daemon_status);
                                let reason = fresh_status
                                    .as_ref()
                                    .and_then(|st| st.maintenance_reason.clone())
                                    .unwrap_or_else(|| err.to_string());
                                let eff_role = transport.connected_role().or(role);
                                let migration_plan =
                                    fetch_migration_plan_for_role(transport.as_ref(), eff_role)
                                        .await;
                                return Ok(RefreshOutcome::Maintenance {
                                    daemon_status: fresh_status,
                                    reason,
                                    migration_plan,
                                    role: eff_role,
                                    handoff_notice: transport.handoff_notice().or(handoff_notice),
                                });
                            }
                            Err(err)
                                if err.code == ErrorCode::Forbidden
                                    && crate::workspace::is_read_only_role(
                                        transport.connected_role().or(role),
                                    ) =>
                            {
                                (Vec::new(), true)
                            }
                            Err(err) => return Err(err),
                        }
                    } else {
                        (Vec::new(), true)
                    };

                    let eff_role = transport.connected_role().or(role);
                    let workflows = if eff_role.is_none_or(|r| r.can_invoke(Method::WorkflowList)) {
                        transport
                            .invoke(Method::WorkflowList, json!({}))
                            .await
                            .ok()
                            .and_then(|v| {
                                serde_json::from_value::<Page<WorkflowSummaryView>>(v).ok()
                            })
                            .map(|p| p.items)
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };

                    let projects = if eff_role.is_none_or(|r| r.can_invoke(Method::ProjectList)) {
                        transport
                            .invoke(Method::ProjectList, json!({}))
                            .await
                            .ok()
                            .and_then(|v| serde_json::from_value::<Page<String>>(v).ok())
                            .map(|p| p.items)
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };

                    let workspaces =
                        if eff_role.is_some_and(|r| !r.can_invoke(Method::WorkspaceList)) {
                            None
                        } else {
                            transport
                                .invoke(Method::WorkspaceList, json!({}))
                                .await
                                .ok()
                                .and_then(|v| serde_json::from_value::<WorkspaceListResult>(v).ok())
                        };
                    let workspace_access_enabled = if workspaces
                        .as_ref()
                        .is_some_and(|list| !list.items.is_empty())
                    {
                        Some(true)
                    } else if workspaces.as_ref().is_some_and(|list| list.can_manage)
                        && eff_role.is_none_or(|r| r.can_invoke(Method::WorkspaceEnabled))
                    {
                        transport
                            .invoke(Method::WorkspaceEnabled, json!({}))
                            .await
                            .ok()
                            .and_then(|v| serde_json::from_value::<bool>(v).ok())
                    } else {
                        None
                    };
                    let project_workflows = if let Some(project) = selected_project.filter(|id| {
                        workspaces
                            .as_ref()
                            .is_some_and(|list| list.items.iter().any(|w| w.projects.contains(id)))
                    }) {
                        transport
                            .invoke(
                                Method::WorkflowList,
                                json!(WorkflowListParams {
                                    project: Some(project)
                                }),
                            )
                            .await
                            .ok()
                            .and_then(|v| {
                                serde_json::from_value::<Page<WorkflowSummaryView>>(v).ok()
                            })
                            .map(|p| p.items)
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };

                    let migration_plan =
                        fetch_migration_plan_for_role(transport.as_ref(), eff_role).await;

                    // Attach each global push stream only when the connected role can invoke its
                    // server-authorized topic method (`runs`->RunGet, `decisions`->DecisionList,
                    // `merge_queue`->MergeQueueStatus, `initiatives`->InitiativeList).
                    if eff_role.is_none_or(|r| r.can_invoke(Method::RunGet)) {
                        // best-effort: attach global run push stream once connected in Ready mode.
                        let _ = transport.subscribe("runs", None).await;
                    }
                    if eff_role.is_none_or(|r| r.can_invoke(Method::DecisionList)) {
                        // best-effort: attach global decision push stream.
                        let _ = transport.subscribe("decisions", None).await;
                    }
                    if eff_role.is_none_or(|r| r.can_invoke(Method::MergeQueueStatus)) {
                        // best-effort: attach merge queue push stream.
                        let _ = transport.subscribe("merge_queue", None).await;
                    }
                    if eff_role.is_none_or(|r| r.can_invoke(Method::InitiativeList)) {
                        // best-effort: attach initiatives push stream.
                        let _ = transport.subscribe("initiatives", None).await;
                    }
                    let final_role = transport.connected_role().or(eff_role);
                    let final_handoff = transport.handoff_notice().or(handoff_notice);

                    Ok::<_, ProtocolError>(RefreshOutcome::Ready {
                        runs: runs_items,
                        runs_exhaustive,
                        workflows,
                        projects,
                        workspaces,
                        workspace_access_enabled,
                        project_workflows,
                        daemon_status,
                        migration_plan,
                        role: final_role,
                        handoff_notice: final_handoff,
                    })
                })
                .await;

            let latency = started.elapsed().as_millis() as u64;
            if epoch_ref.load(Ordering::Acquire) != req_epoch
                || refresh_seq_ref.load(Ordering::Acquire) != req_refresh_seq
            {
                return;
            }
            cx.update(|cx: &mut App| {
                let mut synced_ready = false;
                let mut in_maintenance = false;
                let plan_is_latest = plan_seq_ref.load(Ordering::Acquire) == req_plan_seq;
                let closed_handles = store.update(cx, |s, cx| match result {
                    Ok(Ok(RefreshOutcome::Maintenance {
                        daemon_status,
                        reason,
                        migration_plan,
                        role,
                        handoff_notice,
                    })) => {
                        if s.connected_role != role {
                            s.invalidate_review_arm();
                        }
                        s.connection_state = ConnectionState::Connected;
                        s.latency_ms = Some(latency);
                        s.daemon_status = daemon_status;
                        s.connected_role = role;
                        s.maintenance_reason = Some(reason);
                        if plan_is_latest {
                            apply_migration_plan_fetch(s, migration_plan);
                        }
                        apply_role_operational_state(s, role);
                        if s.active_session()
                            .and_then(crate::workspace::SessionContinuity::active_tab)
                            .is_none()
                        {
                            s.open_factory_tab(FactorySection::Migrations);
                        }
                        s.status_notice = handoff_notice
                            .filter(|(g, _)| *g == req_epoch)
                            .map(|(_, message)| StatusNotice {
                                message,
                                is_error: false,
                            })
                            .or_else(|| preserved_notice.clone());
                        in_maintenance = true;
                        cx.notify();
                        Vec::new()
                    }
                    Ok(Ok(RefreshOutcome::Ready {
                        runs,
                        runs_exhaustive,
                        workflows,
                        projects,
                        workspaces,
                        workspace_access_enabled,
                        project_workflows,
                        daemon_status,
                        migration_plan,
                        role,
                        handoff_notice,
                    })) => {
                        let was_in_maintenance = s.maintenance_reason.is_some();
                        if s.connected_role != role {
                            s.invalidate_review_arm();
                        }
                        s.connection_state = ConnectionState::Connected;
                        s.latency_ms = Some(latency);
                        s.daemon_status = daemon_status;
                        s.connected_role = role;
                        s.maintenance_reason = None;
                        if was_in_maintenance {
                            s.disarm_migration_confirmation();
                        }
                        s.clear_stale_maintenance_start_state();
                        if plan_is_latest {
                            apply_migration_plan_fetch(s, migration_plan);
                        }
                        s.workflows = workflows;
                        s.apply_workspace_catalog(
                            workspaces.unwrap_or(WorkspaceListResult {
                                items: Vec::new(),
                                can_manage: false,
                            }),
                            workspace_access_enabled,
                        );
                        s.workspace_picker.workflows = project_workflows;
                        if s.start_draft().workflow.trim().is_empty() {
                            if let Some(first) = s.start_workflows().first().cloned() {
                                s.start_draft_mut().workflow = first.name;
                            }
                        }
                        s.inbox.last_sync = Some(Instant::now());
                        s.apply_projects_list(projects);
                        apply_role_operational_state(s, role);
                        let closed =
                            s.apply_runs_snapshot_from(runs, runs_exhaustive, base_mutation_seq);
                        s.status_notice = handoff_notice
                            .filter(|(g, _)| *g == req_epoch)
                            .map(|(_, message)| StatusNotice {
                                message,
                                is_error: false,
                            })
                            .or_else(|| preserved_notice.clone());
                        synced_ready = true;
                        cx.notify();
                        closed
                    }
                    Ok(Err(err)) => {
                        let closed = if matches!(
                            err.code,
                            ErrorCode::Forbidden | ErrorCode::Unauthenticated
                        ) {
                            let handles = s.apply_daemon_switched(s.active_daemon.clone());
                            s.connected_role = None;
                            handles
                        } else {
                            Vec::new()
                        };
                        let msg = err.to_string();
                        s.invalidate_review_arm();
                        s.connection_state = ConnectionState::Disconnected(msg.clone());
                        s.operational_state = OperationalState::Error(msg.clone());
                        s.status_notice = Some(StatusNotice {
                            message: msg,
                            is_error: true,
                        });
                        cx.notify();
                        closed
                    }
                    Err(join_err) => {
                        let msg = format!("daemon task failed: {join_err}");
                        s.invalidate_review_arm();
                        s.connection_state = ConnectionState::Disconnected(msg.clone());
                        s.operational_state = OperationalState::Error(msg.clone());
                        s.status_notice = Some(StatusNotice {
                            message: msg,
                            is_error: true,
                        });
                        cx.notify();
                        Vec::new()
                    }
                });
                if !closed_handles.is_empty() {
                    cx.defer(move |cx| {
                        for handle in closed_handles {
                            // best-effort: torn-off window may already have closed.
                            let _ = handle.update(cx, |_, window, _| window.remove_window());
                        }
                    });
                }
                if in_maintenance {
                    // best-effort: poll daemon status periodically so external recovery auto-clears.
                    let _ = entity.update(cx, |conn, cx| {
                        conn.schedule_maintenance_poll(req_epoch, cx);
                    });
                } else if synced_ready {
                    // best-effort: stop maintenance poll and hydrate active session data.
                    let _ = entity.update(cx, |conn, cx| {
                        conn._maintenance_poll_task = None;
                        conn.sync_active_session_data(cx);
                    });
                } else {
                    // best-effort: cancel maintenance polling when daemon refresh fails.
                    let _ = entity.update(cx, |conn, _| {
                        conn._maintenance_poll_task = None;
                    });
                }
            });
        })
        .detach();
    }

    fn schedule_maintenance_poll(&mut self, expected_epoch: u64, cx: &mut Context<Self>) {
        if self.store.read(cx).active_daemon.is_preview
            || self.store.read(cx).maintenance_reason.is_none()
        {
            self._maintenance_poll_task = None;
            return;
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let plan_seq_ref = Arc::clone(&self.migration_plan_seq);
        let store = self.store.clone();
        self._maintenance_poll_task = Some(cx.spawn(async move |entity, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(MAINTENANCE_POLL_INTERVAL_SECS))
                .await;
            if epoch_ref.load(Ordering::Acquire) != expected_epoch {
                return;
            }
            let req_plan_seq = plan_seq_ref.fetch_add(1, Ordering::AcqRel) + 1;
            let status_res = runtime
                .spawn(async move {
                    let val = transport.invoke(Method::DaemonStatus, json!({})).await?;
                    let status = serde_json::from_value::<DaemonStatusView>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })?;
                    let plan_fetch = if status.maintenance_reason.is_some() {
                        Some(
                            fetch_migration_plan_for_role(
                                transport.as_ref(),
                                transport.connected_role(),
                            )
                            .await,
                        )
                    } else {
                        None
                    };
                    Ok::<_, ProtocolError>((status, plan_fetch))
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != expected_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                match status_res {
                    Ok(Ok((status, _))) if status.maintenance_reason.is_none() => {
                        store.update(cx, |s, cx| {
                            s.daemon_status = Some(status);
                            s.maintenance_reason = None;
                            s.disarm_migration_confirmation();
                            s.clear_stale_maintenance_start_state();
                            cx.notify();
                        });
                        // best-effort: reload full workspace after maintenance clears externally.
                        let _ = entity.update(cx, |conn, cx| {
                            conn._maintenance_poll_task = None;
                            conn.refresh_all(cx);
                        });
                    }
                    Ok(Ok((status, plan_fetch))) => {
                        let plan_is_latest = plan_seq_ref.load(Ordering::Acquire) == req_plan_seq;
                        store.update(cx, |s, cx| {
                            s.maintenance_reason = status.maintenance_reason.clone();
                            s.daemon_status = Some(status);
                            if plan_is_latest {
                                if let Some(fetch) = plan_fetch {
                                    apply_migration_plan_fetch(s, fetch);
                                }
                            }
                            cx.notify();
                        });
                        // best-effort: continue polling while maintenance remains active.
                        let _ = entity.update(cx, |conn, cx| {
                            conn.schedule_maintenance_poll(expected_epoch, cx);
                        });
                    }
                    Ok(Err(err))
                        if matches!(
                            err.code,
                            ErrorCode::Unauthenticated | ErrorCode::Forbidden
                        ) =>
                    {
                        let msg = err.to_string();
                        store.update(cx, |s, cx| {
                            s.invalidate_review_arm();
                            s.connection_state = ConnectionState::Disconnected(msg.clone());
                            s.operational_state = OperationalState::Error(msg.clone());
                            s.status_notice = Some(StatusNotice {
                                message: msg,
                                is_error: true,
                            });
                            cx.notify();
                        });
                        // best-effort: stop polling on terminal authentication or role rejection.
                        let _ = entity.update(cx, |conn, _| {
                            conn._maintenance_poll_task = None;
                        });
                    }
                    _ => {
                        // best-effort: keep polling if transient status check failed.
                        let _ = entity.update(cx, |conn, cx| {
                            conn.schedule_maintenance_poll(expected_epoch, cx);
                        });
                    }
                }
            });
        }));
    }

    /// Synchronizes live subscriptions and on-demand documents (Plan Review decisions,
    /// workflow YAML sources, and factory views) for the active session and tab.
    pub fn sync_active_session_data(&self, cx: &mut Context<Self>) {
        self.sync_active_session_inner(true, cx);
    }

    /// Synchronizes live run watches and missing/stale review documents after a push event
    /// without re-hydrating open control-plane tabs (so dirty Settings drafts and in-progress
    /// Start Run edits are never overwritten or spammed).
    fn sync_active_session_for_push(&self, cx: &mut Context<Self>) {
        self.sync_active_session_inner(false, cx);
    }

    /// Hydrates the newly revealed active center tab only when its backing data is absent
    /// (for example after closing or switching away from `Migrations` once Maintenance Mode clears).
    pub fn hydrate_active_tab_if_missing(&self, cx: &mut Context<Self>) {
        if self.store.read(cx).active_daemon.is_preview {
            return;
        }
        self.sync_active_session_inner(false, cx);
        let section_to_hydrate = {
            let s = self.store.read(cx);
            match s
                .active_session()
                .and_then(crate::workspace::SessionContinuity::active_tab)
                .map(|t| &t.kind)
            {
                Some(TabKind::FactoryView { section }) => {
                    let missing = match section {
                        FactorySection::StartRun => {
                            s.start_preflight.is_none()
                                && !s.start_run_preflight_loading
                                && s.start_run_error.is_none()
                        }
                        FactorySection::Settings => {
                            s.maintenance_reason.is_none()
                                && !s.config_editors.contains_key(&s.active_settings_scope)
                        }
                        FactorySection::Migrations => {
                            s.migration_plan.is_none() && s.migration_plan_error.is_none()
                        }
                        FactorySection::Inbox
                        | FactorySection::Workflows
                        | FactorySection::Runs => false,
                        FactorySection::Delivery => {
                            s.maintenance_reason.is_none()
                                && s.merge_queue.is_none()
                                && s.work_inbox.items.is_empty()
                        }
                        FactorySection::Workspaces => {
                            s.maintenance_reason.is_none()
                                && !s.workspace_admin.loading
                                && s.workspace_admin.organizations.is_empty()
                                && s.workspace_admin.teams.is_empty()
                        }
                        FactorySection::Health => {
                            s.maintenance_reason.is_none() && s.metrics_summary.is_none()
                        }
                        FactorySection::Knowledge => {
                            s.maintenance_reason.is_none() && s.knowledge_sources.is_empty()
                        }
                        FactorySection::Packs => {
                            s.maintenance_reason.is_none() && s.packs.is_empty()
                        }
                        FactorySection::Providers => {
                            s.maintenance_reason.is_none()
                                && s.providers.is_empty()
                                && s.provider_models.is_empty()
                        }
                    };
                    missing.then_some(*section)
                }
                _ => None,
            }
        };
        if let Some(section) = section_to_hydrate {
            self.hydrate_factory_section(section, cx);
        }
    }

    fn sync_active_session_inner(&self, hydrate_factory: bool, cx: &mut Context<Self>) {
        if self.store.read(cx).active_daemon.is_preview {
            return;
        }
        let in_maintenance = self.store.read(cx).maintenance_reason.is_some();
        if in_maintenance {
            if hydrate_factory {
                let is_migrations = self
                    .store
                    .read(cx)
                    .active_session()
                    .and_then(crate::workspace::SessionContinuity::active_tab)
                    .is_some_and(|t| {
                        matches!(
                            t.kind,
                            TabKind::FactoryView {
                                section: FactorySection::Migrations
                            }
                        )
                    });
                if is_migrations {
                    self.load_migration_plan(cx);
                }
            }
            return;
        }
        let (active_run_id, decisions_to_load, missing_workflow, factory_section) = {
            let s = self.store.read(cx);
            let run_id = s.active_run().map(|r| r.id.clone());
            let tab_kind = s
                .active_session()
                .and_then(crate::workspace::SessionContinuity::active_tab)
                .map(|t| &t.kind);
            let mut decs = Vec::new();
            // Fetch just the prominent review. Merely showing a summary never records a visit.
            if matches!(
                tab_kind,
                Some(TabKind::FactoryView {
                    section: FactorySection::Inbox
                })
            ) && s.online()
                && s.connected_role
                    .is_some_and(|role| role.can_invoke(Method::DecisionGet))
            {
                if let Some(crate::inbox::InboxTarget::Decision(run, id)) = s.priority_review() {
                    if !s.loaded_decisions.contains_key(&id) || s.stale_decisions.contains(&id) {
                        decs.push((run, id));
                    }
                }
            }
            if let Some(TabKind::PlanReview {
                run_id,
                decision_id,
            }) = tab_kind
            {
                if !s.loaded_decisions.contains_key(decision_id)
                    || s.stale_decisions.contains(decision_id)
                {
                    decs.push((run_id.clone(), decision_id.clone()));
                }
            }
            if let Some(TabKind::PlanReview {
                run_id,
                decision_id,
            }) = s
                .active_session()
                .and_then(|sess| sess.split_right_tab.as_ref())
                .map(|t| &t.kind)
            {
                if (!s.loaded_decisions.contains_key(decision_id)
                    || s.stale_decisions.contains(decision_id))
                    && !decs.iter().any(|(_, id)| id == decision_id)
                {
                    decs.push((run_id.clone(), decision_id.clone()));
                }
            }
            for torn in s.torn_off_tabs.values() {
                if let TabKind::PlanReview {
                    ref run_id,
                    ref decision_id,
                } = torn.tab.kind
                {
                    if (!s.loaded_decisions.contains_key(decision_id)
                        || s.stale_decisions.contains(decision_id))
                        && !decs.iter().any(|(_, id)| id == decision_id)
                    {
                        decs.push((run_id.clone(), decision_id.clone()));
                    }
                }
            }
            let missing_wf = match tab_kind {
                Some(TabKind::Workflow { name }) if !s.workflow_editors.contains_key(name) => {
                    Some(name.clone())
                }
                _ => None,
            };
            let factory = if hydrate_factory {
                match tab_kind {
                    Some(TabKind::FactoryView { section }) => Some(*section),
                    _ => None,
                }
            } else {
                None
            };
            (run_id, decs, missing_wf, factory)
        };
        if let Some(run_id) = active_run_id {
            self.watch_run(run_id, cx);
        }
        for (run_id, decision_id) in decisions_to_load {
            self.load_decision(run_id, decision_id, cx);
        }
        if let Some(wf_name) = missing_workflow {
            self.load_workflow_source(wf_name, cx);
        }
        if let Some(section) = factory_section {
            self.hydrate_factory_section(section, cx);
        }
        if hydrate_factory {
            self.refresh_worktree_files(cx);
        }
    }

    /// Scans the active local worktree files asynchronously on tokio's blocking pool with
    /// per-session generation tracking and pending-rescan coalescing so live voice bursts never
    /// saturate the blocking pool and newer requests are never silently dropped.
    pub fn refresh_worktree_files(&self, cx: &mut Context<Self>) {
        let session_id = self.store.read(cx).active_session_id.clone();
        self.refresh_worktree_files_for_session(session_id, cx);
    }

    fn refresh_worktree_files_for_session(&self, session_id: String, cx: &mut Context<Self>) {
        let root = {
            let s = self.store.read(cx);
            if s.active_daemon.is_preview
                || s.active_daemon.is_remote
                || s.active_daemon.is_unconfigured()
            {
                return;
            }
            let Some(root) = s.worktree_for_session(&session_id) else {
                return;
            };
            root
        };
        let req_seq = match self.worktree_scans.lock() {
            Ok(mut scans) => {
                let st = scans.entry(session_id.clone()).or_default();
                if st.in_flight {
                    st.pending_rescan = true;
                    return;
                }
                st.seq = st.seq.saturating_add(1);
                st.in_flight = true;
                st.pending_rescan = false;
                st.seq
            }
            Err(_) => return,
        };
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let scans_ref = Arc::clone(&self.worktree_scans);
        let store = self.store.clone();
        let scan_root = root.clone();
        let sid_key = session_id.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn_blocking(move || crate::workspace::scan_worktree_files(&scan_root))
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            let (is_latest, should_rescan) = match scans_ref.lock() {
                Ok(mut scans) => {
                    if let Some(st) = scans.get_mut(&sid_key) {
                        if st.seq == req_seq {
                            st.in_flight = false;
                            let rescan = std::mem::take(&mut st.pending_rescan);
                            (true, rescan)
                        } else {
                            (false, false)
                        }
                    } else {
                        (false, false)
                    }
                }
                Err(_) => (false, false),
            };
            if is_latest {
                if let Ok(files) = res {
                    cx.update(|cx: &mut App| {
                        store.update(cx, |s, cx| {
                            s.apply_scanned_worktree_files(session_id, &root, files);
                            cx.notify();
                        });
                    });
                }
                if should_rescan {
                    cx.update(|cx: &mut App| {
                        // best-effort: coalesce queued worktree refresh for the originating session.
                        let _ = entity.update(cx, |conn, cx| {
                            conn.refresh_worktree_files_for_session(sid_key, cx);
                        });
                    });
                }
            }
        })
        .detach();
    }

    /// Records that the operator inspected `place` on `(run_id, decision_id)` via
    /// `Method::DecisionMarkOpened` so opened-place tracking persists across restarts and surfaces.
    pub fn mark_decision_place_opened(
        &self,
        run_id: RunId,
        decision_id: DecisionId,
        place: String,
        cx: &mut Context<Self>,
    ) {
        {
            let s = self.store.read(cx);
            if s.active_daemon.is_preview || s.active_daemon.is_unconfigured() {
                return;
            }
        }
        let transport = Arc::clone(&self.transport);
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let expected_gen = transport.current_generation();
        self.runtime.spawn(async move {
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            // best-effort: opened-place persistence is advisory; local state already recorded it.
            let _ = transport
                .invoke_for_generation(
                    expected_gen,
                    Method::DecisionMarkOpened,
                    json!(DecisionMarkOpenedParams {
                        run_id,
                        decision_id,
                        place,
                        delegated_actor: None,
                    }),
                )
                .await;
        });
    }

    /// Subscribes to a specific run's live snapshot and ephemeral voice stream, releasing
    /// the previously watched run subscription cleanly.
    pub fn watch_run(&self, run_id: RunId, cx: &mut Context<Self>) {
        if self.store.read(cx).active_daemon.is_preview {
            return;
        }
        let id_str = run_id.as_str().to_string();
        let prev = match self.watched_run.lock() {
            Ok(mut guard) => {
                if guard.as_deref() == Some(id_str.as_str()) {
                    return;
                }
                guard.replace(id_str.clone())
            }
            Err(_) => return,
        };
        let transport = Arc::clone(&self.transport);
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        self.runtime.spawn(async move {
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            if let Some(old_id) = prev {
                // best-effort: release previous run snapshot subscription.
                let _ = transport.unsubscribe(&format!("run:{old_id}")).await;
                // best-effort: release previous run voice subscription.
                let _ = transport.unsubscribe(&format!("run:{old_id}/voice")).await;
            }
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            // best-effort: subscribe to live run updates.
            let _ = transport.subscribe(&format!("run:{id_str}"), None).await;
            // best-effort: subscribe to live agent voice frames.
            let _ = transport
                .subscribe(&format!("run:{id_str}/voice"), None)
                .await;
        });
    }

    /// Loads the full [`DecisionView`] for `(run_id, decision_id)` from the daemon, reading once
    /// more when it lands if a newer run snapshot invalidated the decision, or the decision was
    /// asked for again, while the RPC was in flight.
    pub fn load_decision(&self, run_id: RunId, decision_id: DecisionId, cx: &mut Context<Self>) {
        let req_inval_seq = {
            let s = self.store.read(cx);
            if s.active_daemon.is_preview {
                return;
            }
            s.decision_invalidation_seq(&decision_id)
        };
        let asked_in_flight = self
            .loading_decisions
            .lock()
            .is_ok_and(|mut in_flight| !in_flight.insert(decision_id.clone()));
        if asked_in_flight {
            self.store
                .update(cx, |s, _| s.owe_decision_read(&decision_id));
            return;
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        let loading_ref = Arc::clone(&self.loading_decisions);
        let expected_run = run_id.clone();
        let dec_key = decision_id.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke(
                            Method::DecisionGet,
                            json!(DecisionGetParams {
                                run_id,
                                decision_id,
                            }),
                        )
                        .await?;
                    serde_json::from_value::<DecisionView>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) == req_epoch {
                if let Ok(mut in_flight) = loading_ref.lock() {
                    in_flight.remove(&dec_key);
                }
            } else {
                return;
            }
            let mut needs_reload = false;
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(dec)) => {
                            if dec.id != dec_key || dec.run != expected_run {
                                s.status_notice = Some(StatusNotice {
                                    message: "decision.get returned mismatched decision payload"
                                        .to_string(),
                                    is_error: true,
                                });
                            } else if !s.runs.iter().any(|r| r.id == dec.run) {
                                // Run was deleted while decision.get was in flight; discard.
                            } else if s.decision_invalidation_seq(&dec_key) > req_inval_seq {
                                // A newer snapshot invalidated this decision mid-flight; reload.
                                needs_reload = true;
                            } else {
                                s.apply_decision_loaded(dec);
                            }
                        }
                        Ok(Err(err)) => {
                            s.forget_withheld_ask(&dec_key);
                            if matches!(
                                err.code,
                                ErrorCode::Forbidden
                                    | ErrorCode::Unauthenticated
                                    | ErrorCode::NotFound
                            ) {
                                s.loaded_decisions.remove(&dec_key);
                                if s.armed_confirmation
                                    .as_ref()
                                    .is_some_and(|a| a.decision_id == dec_key)
                                {
                                    s.disarm_confirmation();
                                }
                            }
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(_) => s.forget_withheld_ask(&dec_key),
                    }
                    cx.notify();
                });
                if needs_reload {
                    // best-effort: hydrate the fresh decision revision after mid-flight invalidation.
                    let _ = entity.update(cx, |conn, cx| {
                        conn.load_decision(expected_run, dec_key, cx);
                    });
                }
            });
        })
        .detach();
    }

    /// Reads again every open decision `origin` shows. A window calls it when it regains focus:
    /// what a decision offers can change while it waits (a person edits the configuration
    /// `rebind` applies in another window) and no event says so.
    pub fn read_shown_decisions_again(&self, origin: WindowOrigin, cx: &mut Context<Self>) {
        let shown = self.store.read(cx).open_decisions_shown_in(origin);
        for (run_id, decision_id) in shown {
            self.load_decision(run_id, decision_id, cx);
        }
    }

    fn reject_if_switching(&self, action: &str, cx: &mut Context<Self>) -> bool {
        if self.active_switches.load(Ordering::Acquire) > 0
            || self.transport.current_generation() != self.epoch.load(Ordering::Acquire)
        {
            self.store.update(cx, |s, cx| {
                s.status_notice = Some(StatusNotice {
                    message: format!("Daemon switch in progress; retry `{action}` once connected."),
                    is_error: true,
                });
                cx.notify();
            });
            return true;
        }
        false
    }

    fn reject_if_read_only(&self, action: &str, cx: &mut Context<Self>) -> bool {
        if self.reject_if_switching(action, cx) {
            return true;
        }
        if self.store.read(cx).is_read_only() {
            self.store.update(cx, |s, cx| {
                s.status_notice = Some(StatusNotice {
                    message: format!("Read-only role: `{action}` is disabled."),
                    is_error: true,
                });
                cx.notify();
            });
            return true;
        }
        false
    }

    /// A workspace grant can change after a menu opens but before the person confirms.
    fn allow_run_action(&self, method: Method, run: &RunId, cx: &mut Context<Self>) -> bool {
        if self.reject_if_read_only(method.name(), cx) {
            return false;
        }
        let s = self.store.read(cx);
        let allowed = if method == Method::RunDelete {
            s.can_delete_run(run)
        } else {
            s.can_control_run(run)
        };
        if !allowed {
            self.store.update(cx, |s, cx| {
                s.status_notice = Some(StatusNotice {
                    message: format!(
                        "You need more access to use {} on r/{}. Check Workspaces.",
                        method.name(),
                        run.short_id()
                    ),
                    is_error: true,
                });
                cx.notify();
            });
        }
        allowed
    }

    fn require_admin(&self, action: &str, cx: &mut Context<Self>) -> bool {
        if self.reject_if_switching(action, cx) {
            return false;
        }
        if self.store.read(cx).is_admin() {
            return true;
        }
        self.store.update(cx, |s, cx| {
            s.status_notice = Some(StatusNotice {
                message: format!("Administrator role is required for `{action}`."),
                is_error: true,
            });
            cx.notify();
        });
        false
    }

    fn selected_agent(
        &self,
        run_id: &RunId,
        cx: &mut Context<Self>,
    ) -> Option<(yunta_domain::id::SessionId, u32)> {
        let s = self.store.read(cx);
        let target = s
            .runs
            .iter()
            .find(|r| &r.id == run_id)
            .and_then(|r| s.live_agent(r))
            .map(|a| (a.id.clone(), a.visit));
        let Some((id, visit)) = target else {
            self.store.update(cx, |s, cx| {
                s.status_notice = Some(StatusNotice {
                    message: "Select an active agent in the run map. Your draft stays here.".into(),
                    is_error: true,
                });
                cx.notify();
            });
            return None;
        };
        self.store.update(cx, |s, _| {
            if let Some(state) = s.sessions.get_mut(run_id.as_str()) {
                state.live_target = Some((id.clone(), visit));
            }
        });
        Some((id, visit))
    }

    /// Sends an operator steer message to the active run session via `session.steer`.
    pub fn steer_session(&self, run_id: RunId, message: String, cx: &mut Context<Self>) {
        if message.trim().is_empty() || !self.allow_run_action(Method::SessionSteer, &run_id, cx) {
            return;
        }
        let Some(target) = self.selected_agent(&run_id, cx) else {
            return;
        };
        let session_id = target.0.clone();
        let next_seq = self
            .store
            .read(cx)
            .voice_streams
            .get(&run_id)
            .and_then(|v| v.last().map(|e| e.seq + 1))
            .unwrap_or(1);
        self.store.update(cx, |s, cx| {
            let mut echo = crate::workspace::VoiceEntry::steer(next_seq, message.clone());
            echo.source = Some(session_id.clone());
            s.append_voice_entry(run_id.clone(), echo);
            s.set_steer_draft_for_run(&run_id, String::new());
            cx.notify();
        });
        if self.store.read(cx).active_daemon.is_preview {
            return;
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let expected_gen = transport.current_generation();
        let store = self.store.clone();
        let run_id_for_rollback = run_id.clone();
        let msg_for_rollback = message.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::SessionSteer,
                            json!(SessionMessageParams {
                                run_id,
                                session_id: Some(session_id),
                                message: Some(message),
                                delegated_actor: None,
                            }),
                        )
                        .await?;
                    serde_json::from_value::<AckResult>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(ack)) if ack.ok => {
                            if let Some(detail) = ack.detail.filter(|d| !d.trim().is_empty()) {
                                s.status_notice = Some(StatusNotice {
                                    message: detail,
                                    is_error: false,
                                });
                            }
                        }
                        Ok(Ok(ack)) => {
                            s.rollback_optimistic_steer(
                                &run_id_for_rollback,
                                &target,
                                next_seq,
                                &msg_for_rollback,
                            );
                            s.status_notice = Some(StatusNotice {
                                message: ack
                                    .detail
                                    .unwrap_or_else(|| "Session steer was rejected".to_string()),
                                is_error: true,
                            });
                        }
                        Ok(Err(err)) => {
                            s.rollback_optimistic_steer(
                                &run_id_for_rollback,
                                &target,
                                next_seq,
                                &msg_for_rollback,
                            );
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(join_err) => {
                            s.rollback_optimistic_steer(
                                &run_id_for_rollback,
                                &target,
                                next_seq,
                                &msg_for_rollback,
                            );
                            s.status_notice = Some(StatusNotice {
                                message: format!("session steer failed: {join_err}"),
                                is_error: true,
                            });
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Interrupts the active run's live session via `session.interrupt`.
    pub fn interrupt_session(&self, run_id: RunId, cx: &mut Context<Self>) {
        if !self.allow_run_action(Method::SessionInterrupt, &run_id, cx) {
            return;
        }
        let Some((session_id, _)) = self.selected_agent(&run_id, cx) else {
            return;
        };
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                s.status_notice = Some(StatusNotice {
                    message: format!("Interrupted preview session r/{}", run_id.short_id()),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let expected_gen = transport.current_generation();
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::SessionInterrupt,
                            json!(SessionMessageParams {
                                run_id,
                                session_id: Some(session_id),
                                message: None,
                                delegated_actor: None,
                            }),
                        )
                        .await
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    s.status_notice = Some(match res {
                        Ok(Ok(_)) => StatusNotice {
                            message: "Session interrupt sent".to_string(),
                            is_error: false,
                        },
                        Ok(Err(err)) => StatusNotice {
                            message: err.to_string(),
                            is_error: true,
                        },
                        Err(err) => StatusNotice {
                            message: format!("interrupt failed: {err}"),
                            is_error: true,
                        },
                    });
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Invokes a run lifecycle mutation (`run.stop`, `run.resume`, `run.close`, `run.delete`).
    pub fn run_lifecycle_action(&self, method: Method, run_id: RunId, cx: &mut Context<Self>) {
        if !self.allow_run_action(method, &run_id, cx) {
            return;
        }
        if self.store.read(cx).active_daemon.is_preview {
            let closed_handles = self.store.update(cx, |s, cx| {
                let handles = if method == Method::RunDelete {
                    s.apply_run_deleted(&run_id)
                } else {
                    Vec::new()
                };
                s.status_notice = Some(StatusNotice {
                    message: format!(
                        "Preview action `{}` on r/{}",
                        method.name(),
                        run_id.short_id()
                    ),
                    is_error: false,
                });
                cx.notify();
                handles
            });
            if !closed_handles.is_empty() {
                cx.defer(move |cx| {
                    for handle in closed_handles {
                        // best-effort: torn-off window may already have closed.
                        let _ = handle.update(cx, |_, window, _| window.remove_window());
                    }
                });
            }
            return;
        }
        let force_delete = method == Method::RunDelete
            && self
                .store
                .read(cx)
                .runs
                .iter()
                .any(|r| r.id == run_id && r.status == RunStatus::Stopped);
        let run_id_for_result = run_id.clone();
        let params = match method {
            Method::RunResume => json!(RunResumeParams {
                run_id,
                grant_tokens: None,
                runner_override: None,
                delegated_actor: None,
            }),
            Method::RunDelete => json!(RunDeleteParams {
                run_id,
                force: force_delete,
            }),
            _ => json!(RunActionParams {
                run_id,
                delegated_actor: None,
            }),
        };
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let switches_ref = Arc::clone(&self.active_switches);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let expected_gen = transport.current_generation();
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let epoch_check = Arc::clone(&epoch_ref);
            let res = runtime
                .spawn(async move {
                    if switches_ref.load(Ordering::Acquire) > 0
                        || epoch_check.load(Ordering::Acquire) != req_epoch
                    {
                        return Err(daemon_switched_err("before lifecycle action"));
                    }
                    transport
                        .invoke_for_generation(expected_gen, method, params)
                        .await
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                let mut closed_handles: Vec<gpui::AnyWindowHandle> = Vec::new();
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(val)) => {
                            if method == Method::RunDelete {
                                match serde_json::from_value::<RunDeleteResult>(val) {
                                    Ok(del) if del.deleted => {
                                        closed_handles = s.apply_run_deleted(&del.run_id);
                                        s.status_notice = Some(StatusNotice {
                                            message: format!(
                                                "Deleted run r/{}",
                                                del.run_id.short_id()
                                            ),
                                            is_error: false,
                                        });
                                    }
                                    Ok(_) => {
                                        s.status_notice = Some(StatusNotice {
                                            message: format!(
                                                "Run r/{} was not deleted",
                                                run_id_for_result.short_id()
                                            ),
                                            is_error: true,
                                        });
                                    }
                                    Err(err) => {
                                        s.status_notice = Some(StatusNotice {
                                            message: format!("failed decoding run.delete: {err}"),
                                            is_error: true,
                                        });
                                    }
                                }
                            } else {
                                if let Ok(updated) = serde_json::from_value::<RunView>(val) {
                                    s.apply_existing_run_update(updated);
                                }
                                s.status_notice = Some(StatusNotice {
                                    message: format!("Completed {}", method.name()),
                                    is_error: false,
                                });
                            }
                        }
                        Ok(Err(err)) => {
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(join_err) => {
                            s.status_notice = Some(StatusNotice {
                                message: format!("{} failed: {join_err}", method.name()),
                                is_error: true,
                            });
                        }
                    }
                    cx.notify();
                });
                for handle in closed_handles {
                    // best-effort: torn-off window may already have closed.
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                }
            });
        })
        .detach();
    }

    /// Resolves a decision after Layer 2 confirmation gates have been verified.
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_decision(
        &self,
        run_id: RunId,
        decision_id: DecisionId,
        option: OptionId,
        text: Option<String>,
        answers: BTreeMap<String, Value>,
        expected_revision: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if self.reject_if_read_only("decision.resolve", cx) {
            self.store.update(cx, |s, cx| {
                s.cancel_submit_confirmation();
                cx.notify();
            });
            return;
        }
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                s.disarm_confirmation();
                if let Some(open) = s.open_decisions.get_mut(&run_id) {
                    open.retain(|d| d.id != decision_id);
                    if open.is_empty() {
                        s.open_decisions.remove(&run_id);
                    }
                }
                let mut words = option.to_string();
                if let Some(dec) = s.loaded_decisions.get_mut(&decision_id) {
                    if let Some(entry) = dec.menu.iter().find(|entry| entry.option == option) {
                        words = option_label(entry).to_string();
                    }
                    dec.open = false;
                    dec.resolved_option = Some(option.clone());
                    dec.operation_inputs.clear();
                }
                if let Some(run) = s.runs.iter_mut().find(|r| r.id == run_id) {
                    run.status = yunta_domain::event::RunStatus::Running;
                    for d in &mut run.decisions {
                        if d.id == decision_id {
                            d.open = false;
                            d.resolved_option = Some(option.clone());
                        }
                    }
                }
                s.say_about_decision(
                    decision_id,
                    DecisionWords::Said(vec![format!(
                        "Signed `{words}` on r/{}",
                        run_id.short_id()
                    )]),
                );
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let expected_gen = transport.current_generation();
        let store = self.store.clone();
        let opt_clone = option.clone();
        let dec_id_clone = decision_id.clone();
        let read_target = (run_id.clone(), decision_id.clone());
        let short = run_id.short_id().to_string();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::DecisionResolve,
                            json!(yunta_protocol::methods::DecisionSubmission {
                                return_after_commit: true,
                                supports_criterion_scopes: true,
                                answer: DecisionResolveParams {
                                    run_id,
                                    decision_id,
                                    option,
                                    text,
                                    answers,
                                    delegated_actor: None,
                                    expected_revision,
                                }
                            }),
                        )
                        .await
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                let refresh = matches!(&res,Ok(Err(error)) if matches!(error.code,ErrorCode::Conflict | ErrorCode::Forbidden | ErrorCode::Unauthenticated));
                let refused = store.update(cx, |s, cx| {
                    let refused = match res {
                        Ok(Ok(val)) => {
                            s.disarm_confirmation();
                            let mut words = opt_clone.to_string();
                            if let Some(dec) = s.loaded_decisions.get_mut(&dec_id_clone) {
                                if let Some(entry) =
                                    dec.menu.iter().find(|entry| entry.option == opt_clone)
                                {
                                    words = option_label(entry).to_string();
                                }
                                dec.open = false;
                                dec.resolved_option = Some(opt_clone);
                                dec.operation_inputs.clear();
                            }
                            let resolved =
                                serde_json::from_value::<DecisionResolveResult>(val).ok();
                            let mut applied =
                                resolved.as_ref().map(applied_lines).unwrap_or_default();
                            if let Some(resolved) = resolved {
                                s.apply_existing_run_update(resolved.run);
                            }
                            if applied.is_empty() {
                                applied.push(format!("Signed `{words}` on r/{short}"));
                            }
                            s.say_about_decision(dec_id_clone, DecisionWords::Said(applied));
                            false
                        }
                        Ok(Err(err)) => {
                            if refresh {
                                s.invalidate_review_arm();
                                s.mark_decision_stale(dec_id_clone.clone());
                            }
                            // The engine's refusal shows in the confirmation it refused, else on
                            // the decision's place.
                            if !s.refuse_submitted_confirmation(&dec_id_clone, err.fix.clone()) {
                                s.say_about_decision(dec_id_clone, DecisionWords::Refused(err.fix));
                            }
                            true
                        }
                        Err(_) => {
                            s.cancel_submit_confirmation();
                            false
                        }
                    };
                    cx.notify();
                    refused
                });
                if refresh {
                    if let Some(connection) = entity.upgrade() {
                        connection.update(cx, |conn, cx| {
                            let notice = StatusNotice {
                                message: "Decision or access changed. Review the current state before confirming again.".into(),
                                is_error: true,
                            };
                            conn.refresh_all_with_notice(Some(notice), cx)
                        });
                    }
                } else if refused {
                    let (run_id, decision_id) = read_target;
                    // best-effort: the connection is gone when its window closed meanwhile.
                    let _ = entity.update(cx, |conn, cx| {
                        conn.load_decision(run_id, decision_id, cx);
                    });
                }
            });
        })
        .detach();
    }

    /// Attaches a note to a decision via `decision.note`, clearing `draft_key` strictly on RPC success.
    pub fn add_decision_note(
        &self,
        params: DecisionNoteParams,
        draft_key: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.add_decision_note_with_raw_draft(params, draft_key, None, cx);
    }

    /// Attaches a note with the submitting composer's exact raw draft text so a split pane
    /// submitting its own text can never discard a newer draft written in another pane.
    pub fn add_decision_note_with_raw_draft(
        &self,
        params: DecisionNoteParams,
        draft_key: Option<String>,
        raw_draft: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.reject_if_read_only("decision.note", cx) {
            return;
        }
        let submitted_raw_draft = raw_draft.unwrap_or_else(|| {
            draft_key
                .as_ref()
                .and_then(|key| {
                    self.store
                        .read(cx)
                        .sessions
                        .get(params.run_id.as_str())
                        .and_then(|se| se.note_drafts.get(key))
                        .cloned()
                })
                .unwrap_or_else(|| params.text.clone())
        });
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                if let Some(dec) = s.loaded_decisions.get_mut(&params.decision_id) {
                    let next_idx = dec.notes.len() + 1;
                    dec.notes.push(yunta_protocol::views::NoteView {
                        index: next_idx,
                        author: "operator".to_string(),
                        part: params.part.clone(),
                        passage: params.passage,
                        quoted_lines: Vec::new(),
                        text: params.text.clone(),
                        state: yunta_protocol::views::NoteState::Pending,
                        answers: Vec::new(),
                        passage_status: None,
                    });
                }
                if let Some(ref key) = draft_key {
                    let matches_current = s
                        .sessions
                        .get(params.run_id.as_str())
                        .and_then(|se| se.note_drafts.get(key))
                        .is_some_and(|cur| cur == &submitted_raw_draft);
                    if matches_current {
                        s.remove_note_draft_for_run(&params.run_id, key);
                    }
                    s.committed_note_seq = s.committed_note_seq.saturating_add(1);
                    s.last_committed_note = Some((
                        params.run_id.clone(),
                        params.decision_id.clone(),
                        key.clone(),
                        submitted_raw_draft.clone(),
                        s.committed_note_seq,
                    ));
                }
                s.invalidate_review_arm();
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let expected_gen = transport.current_generation();
        let req_inval_seq = self
            .store
            .read(cx)
            .decision_invalidation_seq(&params.decision_id);
        let store = self.store.clone();
        let run_id_for_draft = params.run_id.clone();
        let dec_id_for_draft = params.decision_id.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(expected_gen, Method::DecisionNote, json!(params))
                        .await?;
                    serde_json::from_value::<DecisionView>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                let mut needs_reload = false;
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(updated_dec)) => {
                            if updated_dec.run != run_id_for_draft
                                || updated_dec.id != dec_id_for_draft
                            {
                                s.status_notice = Some(StatusNotice {
                                    message: "decision.note returned mismatched decision payload"
                                        .to_string(),
                                    is_error: true,
                                });
                            } else {
                                if s.runs.iter().any(|r| r.id == updated_dec.run) {
                                    if s.decision_invalidation_seq(&dec_id_for_draft)
                                        > req_inval_seq
                                    {
                                        // A newer push invalidated this decision mid-flight; do not
                                        // clear staleness with an older note response.
                                        needs_reload = true;
                                    } else {
                                        s.apply_decision_loaded(updated_dec);
                                    }
                                }
                                if let Some(ref key) = draft_key {
                                    let matches_current = s
                                        .sessions
                                        .get(run_id_for_draft.as_str())
                                        .and_then(|se| se.note_drafts.get(key))
                                        .is_some_and(|cur| cur == &submitted_raw_draft);
                                    if matches_current {
                                        s.remove_note_draft_for_run(&run_id_for_draft, key);
                                    }
                                    s.committed_note_seq = s.committed_note_seq.saturating_add(1);
                                    s.last_committed_note = Some((
                                        run_id_for_draft.clone(),
                                        dec_id_for_draft.clone(),
                                        key.clone(),
                                        submitted_raw_draft.clone(),
                                        s.committed_note_seq,
                                    ));
                                }
                            }
                        }
                        Ok(Err(err)) => {
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(join_err) => {
                            s.status_notice = Some(StatusNotice {
                                message: format!("decision.note failed: {join_err}"),
                                is_error: true,
                            });
                        }
                    }
                    cx.notify();
                });
                if needs_reload {
                    // best-effort: hydrate the newer decision revision after mid-flight push.
                    let _ = entity.update(cx, |conn, cx| {
                        conn.load_decision(run_id_for_draft, dec_id_for_draft, cx);
                    });
                }
            });
        })
        .detach();
    }

    /// Validate the current receipt on its daemon. A response for a replaced digest
    /// cannot mark a later delivery verified.
    pub fn verify_receipt(&self, run_id: RunId, cx: &mut Context<Self>) {
        let s = self.store.read(cx);
        let Some(run) = s.runs.iter().find(|r| r.id == run_id) else {
            return;
        };
        let Some(digest) = run.receipt.clone() else {
            return;
        };
        if !s.online()
            || s.active_daemon.is_preview
            || !s
                .connected_role
                .is_some_and(|role| role.can_invoke(Method::RunVerify))
            || matches!(
                s.inbox.check(run),
                Some(crate::inbox::ReceiptCheck::Checking)
            )
        {
            return;
        }
        self.store.update(cx, |s, cx| {
            s.inbox.begin_check(run_id.clone(), digest.clone());
            cx.notify();
        });
        let transport = self.transport.clone();
        let epoch = self.epoch.clone();
        let expected = epoch.load(Ordering::Acquire);
        let params = json!(RunIdParams {
            run_id: run_id.clone()
        });
        let task = self.runtime.spawn(async move {
            let value = transport
                .invoke_for_generation(expected, Method::RunVerify, params)
                .await
                .map_err(|error| error.to_string())?;
            serde_json::from_value(value).map_err(|error| error.to_string())
        });
        let store = self.store.clone();
        cx.spawn(async move |_, cx| {
            let result = task
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            if epoch.load(Ordering::Acquire) == expected {
                cx.update(|cx| {
                    store.update(cx, |s, cx| {
                        s.inbox.finish_check(&run_id, &digest, result);
                        cx.notify();
                    })
                });
            }
        })
        .detach();
    }

    /// Invalidates both reads before a reply for the previous project can repaint the form.
    pub fn select_workspace(
        &self,
        id: Option<String>,
        project: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let changed = self.store.update(cx, |s, cx| {
            let changed = s.select_workspace(id, project);
            if changed {
                cx.notify();
            }
            changed
        });
        if !changed {
            return;
        }
        self.preflight_seq.fetch_add(1, Ordering::AcqRel);
        self.init_preview_seq.fetch_add(1, Ordering::AcqRel);
        if self.store.read(cx).active_daemon.is_preview {
            self.run_preflight(String::new(), cx);
        } else {
            self.refresh_all(cx);
        }
    }

    /// Refreshes whether server-wide workspace access checks are active before creating the
    /// first organization or workspace.
    pub fn refresh_workspace_access_state(&self, cx: &mut Context<Self>) {
        let s = self.store.read(cx);
        let can_bootstrap = s
            .workspace_admin
            .can_create_organization(s.connected_role, false)
            || s.workspace_admin
                .can_create_workspace(s.connected_role, false)
            || (s.is_admin() && s.workspace_picker.can_manage);
        if s.active_daemon.is_preview
            || s.active_daemon.is_unconfigured()
            || !can_bootstrap
            || !s.workspace_picker.items.is_empty()
            || !s.workspace_admin.organizations.is_empty()
            || s.maintenance_reason.is_some()
        {
            return;
        }
        let transport = Arc::clone(&self.transport);
        let expected_gen = transport.current_generation();
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        cx.spawn(async move |entity, cx| {
            let enabled = runtime
                .spawn(async move {
                    transport
                        .invoke_for_generation(expected_gen, Method::WorkspaceEnabled, json!({}))
                        .await
                        .ok()
                        .and_then(|v| serde_json::from_value::<bool>(v).ok())
                })
                .await
                .ok()
                .flatten();
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            // best-effort: a closed desktop window no longer needs the notice state update.
            let _ = entity.update(cx, |conn, cx| {
                conn.store.update(cx, |s, cx| {
                    if s.workspace_picker.items.is_empty()
                        && s.workspace_admin.organizations.is_empty()
                    {
                        s.workspace_picker.access_checks_enabled = enabled;
                        cx.notify();
                    }
                });
            });
        })
        .detach();
    }

    /// Creates a workspace on the selected daemon from the Start Run quick-create card.
    pub fn create_workspace(&self, cx: &mut Context<Self>) {
        let s = self.store.read(cx);
        if !s
            .workspace_admin
            .can_create_unbound_workspace(s.connected_role, s.maintenance_reason.is_some())
            || s.workspace_picker.saving
            || s.maintenance_reason.is_some()
            || s.start_in_flight()
            || s.init_submitting
        {
            return;
        }
        let mut draft = match s.workspace_picker.new_workspace() {
            Ok(draft) => draft,
            Err(message) => {
                self.store.update(cx, |s, cx| {
                    s.workspace_picker.error = Some(message);
                    cx.notify();
                });
                return;
            }
        };
        draft.clear_derived();
        let preview = s.active_daemon.is_preview;
        let transport = Arc::clone(&self.transport);
        let expected_gen = transport.current_generation();
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        self.store.update(cx, |s, cx| {
            s.workspace_picker.saving = true;
            s.workspace_picker.error = None;
            cx.notify();
        });
        cx.spawn(async move |entity, cx| {
            let result = if preview {
                let mut saved = draft;
                saved.revision = saved.revision.saturating_add(1);
                saved.can_manage = Some(true);
                saved.can_configure = Some(true);
                saved.project_access = Some(
                    saved
                        .projects
                        .iter()
                        .map(|p| (p.clone(), Access::Approve))
                        .collect(),
                );
                Ok(saved)
            } else {
                runtime
                    .spawn(async move {
                        let val = transport
                            .invoke_for_generation(
                                expected_gen,
                                Method::WorkspaceSave,
                                json!(WorkspaceSaveParams { workspace: draft }),
                            )
                            .await
                            .map_err(|e| e.to_string())?;
                        serde_json::from_value::<Workspace>(val).map_err(|e| e.to_string())
                    })
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|r| r)
            };
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            // best-effort: a closed desktop window no longer needs the selection update.
            let _ = entity.update(cx, |conn, cx| {
                let id = conn.store.update(cx, |s, cx| {
                    s.workspace_picker.saving = false;
                    cx.notify();
                    match result {
                        Ok(workspace) => {
                            let id = workspace.id.clone();
                            s.workspace_admin.workspaces.retain(|item| item.id != id);
                            s.workspace_admin.workspaces.push(workspace.clone());
                            s.workspace_picker.items.retain(|item| item.id != id);
                            s.workspace_picker.items.push(workspace);
                            s.workspace_picker.access_checks_enabled = Some(true);
                            Some(id)
                        }
                        Err(message) => {
                            s.workspace_picker.error = Some(message);
                            None
                        }
                    }
                });
                if let Some(id) = id {
                    conn.select_workspace(Some(id), None, cx);
                }
            });
        })
        .detach();
    }

    /// Registers a dropped local folder as a Yunta project via `project.add`.
    pub fn add_project_folder(&self, path: PathBuf, cx: &mut Context<Self>) {
        if self.reject_if_read_only("project.add", cx) {
            return;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("project")
            .to_string();
        let path_str = path.display().to_string();
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                if !s.projects.iter().any(|p| p.path == path_str) {
                    s.projects.push(crate::workspace::ProjectEntry {
                        name: name.clone(),
                        path: path_str.clone(),
                    });
                }
                s.status_notice = Some(StatusNotice {
                    message: format!("Added project `{name}` ({path_str})"),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let transport_for_root = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let expected_gen = transport.current_generation();
        let store = self.store.clone();
        let name_clone = name.clone();
        let path_clone = path_str.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::ProjectAdd,
                            json!(ProjectParams {
                                name: Some(name_clone),
                                path: Some(path_clone),
                                force: false,
                            }),
                        )
                        .await
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(_)) => {
                            if !s.projects.iter().any(|p| p.path == path_str) {
                                s.projects.push(crate::workspace::ProjectEntry {
                                    name: name.clone(),
                                    path: path_str.clone(),
                                });
                            }
                            let added_root = PathBuf::from(&path_str);
                            s.record_last_project_root(&added_root);
                            transport_for_root.set_project_root(Some(added_root));
                            s.status_notice = Some(StatusNotice {
                                message: format!("Added project `{name}`"),
                                is_error: false,
                            });
                        }
                        Ok(Err(err)) => {
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Switch between a correction and the ordinary draft. A change of source
    /// invalidates pending readiness and setup answers, even for the same workflow.
    pub fn prepare_correction(&self, source: Option<RunId>, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        if store.start_in_flight() || store.init_submitting || store.workspace_picker.saving {
            return;
        }
        if let Some(id) = &source {
            if !store.online()
                || !store
                    .runs
                    .iter()
                    .any(|run| &run.id == id && store.can_prepare_correction(run))
            {
                return;
            }
        }
        self.preflight_seq.fetch_add(1, Ordering::AcqRel);
        self.init_preview_seq.fetch_add(1, Ordering::AcqRel);
        self.store.update(cx, |s, cx| {
            s.start_correction = source;
            s.reset_start_readiness();
            s.open_factory_tab(FactorySection::StartRun);
            cx.notify();
        });
        self.run_preflight(String::new(), cx);
    }

    /// Updates the Start Run workflow text and invalidates any stale or in-flight preflight
    /// check so an unvalidated workflow can never be launched. Nothing while a start is in
    /// flight, since the form then holds still.
    pub fn invalidate_preflight_for_workflow_edit(&self, workflow: String, cx: &mut Context<Self>) {
        if self.store.read(cx).start_in_flight() || self.store.read(cx).start_correction.is_some() {
            return;
        }
        self.preflight_seq.fetch_add(1, Ordering::AcqRel);
        self.store.update(cx, |s, cx| {
            s.start_draft_mut().workflow = workflow;
            s.start_run_preflight_loading = false;
            s.start_preflight = None;
            s.start_run_asked = None;
            s.start_run_error = None;
            cx.notify();
        });
    }

    /// The person committed a field of the Start Run form (left it, or picked a choice): asks
    /// `run.preflight` again when what the form holds differs from what the last one carried,
    /// so a keystroke alone never asks. Maintenance Mode asks nothing, as opening the form
    /// there does not.
    pub fn commit_start_field(&self, cx: &mut Context<Self>) {
        let workflow = {
            let s = self.store.read(cx);
            let workflow = s.effective_start_workflow();
            if s.maintenance_reason.is_some()
                || s.start_run_asked.as_ref() == Some(&s.start_run_request_for(&workflow))
            {
                return;
            }
            workflow
        };
        self.run_preflight(workflow, cx);
    }

    /// Runs generation-fenced `run.preflight` in `readiness` mode for `workflow`, carrying what
    /// the Start Run form holds, and triggers an inline `project.init` dry-run preview
    /// automatically for administrators when uninitialized. While a start of the form is in
    /// flight it asks nothing and moves the form to no workflow: every way to the form (its
    /// workflow chips, Recheck, opening it, a refresh) meets a form that holds still.
    ///
    /// What the form holds reads each input's default from the report on hand, so the report
    /// that lands can change it with no edit: a text the form asked with can turn out to be the
    /// default, or a default can have changed. When it does and nobody edited the form since
    /// the ask, the form asks again with what it holds under that report, so Start is never
    /// withheld for an edit nobody made. An edit typed since the ask waits for its field to be
    /// left, which asks.
    pub fn run_preflight(&self, workflow: String, cx: &mut Context<Self>) {
        {
            let s = self.store.read(cx);
            if s.start_in_flight() || !s.start_target_allows_run() {
                return;
            }
        }
        let trimmed = workflow.trim();
        let target_workflow =
            if trimmed.is_empty() || self.store.read(cx).start_correction.is_some() {
                self.store.read(cx).effective_start_workflow()
            } else {
                trimmed.to_string()
            };
        if self.store.read(cx).active_daemon.is_preview {
            self.preflight_seq.fetch_add(1, Ordering::AcqRel);
            self.store.update(cx, |s, cx| {
                s.start_draft_mut().workflow = target_workflow.clone();
                s.start_run_preflight_loading = false;
                s.start_run_error = None;
                s.start_run_asked = Some(s.start_run_request_for(&target_workflow));
                s.take_start_report(preview_readiness_report(s, target_workflow));
                cx.notify();
            });
            return;
        }
        if self.store.read(cx).maintenance_reason.is_some() {
            self.preflight_seq.fetch_add(1, Ordering::AcqRel);
            self.store.update(cx, |s, cx| {
                s.start_draft_mut().workflow = target_workflow;
                s.start_run_preflight_loading = false;
                s.start_preflight = None;
                s.start_run_asked = None;
                s.start_run_error = None;
                cx.notify();
            });
            return;
        }
        if self
            .store
            .read(cx)
            .connected_role
            .is_none_or(|r| !r.can_invoke(Method::RunPreflight))
            || self.store.read(cx).is_read_only()
        {
            self.preflight_seq.fetch_add(1, Ordering::AcqRel);
            self.store.update(cx, |s, cx| {
                s.start_draft_mut().workflow = target_workflow;
                s.start_run_preflight_loading = false;
                s.start_preflight = None;
                s.start_run_asked = None;
                s.start_run_error = None;
                cx.notify();
            });
            return;
        }

        let seq = self.preflight_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let seq_ref = Arc::clone(&self.preflight_seq);
        let run = self.store.update(cx, |s, cx| {
            s.start_draft_mut().workflow = target_workflow.clone();
            s.start_run_preflight_loading = true;
            s.start_probe = None;
            let run = s.start_run_request_for(&target_workflow);
            s.start_run_asked = Some(run.clone());
            cx.notify();
            run
        });

        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke(
                            Method::RunPreflight,
                            json!(RunPreflightParams {
                                run,
                                mode: PreflightMode::Readiness,
                            }),
                        )
                        .await?;
                    serde_json::from_value::<PreflightReport>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch
                || seq_ref.load(Ordering::Acquire) != seq
            {
                return;
            }
            cx.update(|cx: &mut App| {
                let mut should_preview_init = false;
                let mut should_refresh_maintenance = false;
                let mut ask_again = None;
                store.update(cx, |s, cx| {
                    s.start_run_preflight_loading = false;
                    match res {
                        Ok(Ok(report)) => {
                            let workflow = report.workflow.clone();
                            let holds = |s: &DesktopStore| s.start_run_request_for(&workflow);
                            let unedited = s.start_run_asked.as_ref() == Some(&holds(s));
                            should_preview_init = s.take_start_report(report);
                            if unedited && s.start_run_asked.as_ref() != Some(&holds(s)) {
                                ask_again = Some(workflow);
                            }
                        }
                        Ok(Err(err)) => {
                            if err.rule.as_deref() == Some("migration_required") {
                                should_refresh_maintenance = true;
                            }
                            s.start_preflight = None;
                            s.start_run_asked = None;
                            s.start_run_error = Some(err.clone());
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                });
                if should_refresh_maintenance {
                    // best-effort: synchronize maintenance status and migration plan.
                    let _ = entity.update(cx, |conn, cx| conn.refresh_all(cx));
                } else if should_preview_init {
                    // best-effort: load inline dry-run init preview for administrators.
                    let _ = entity.update(cx, |conn, cx| conn.preview_project_init(cx));
                }
                if let Some(workflow) = ask_again {
                    // best-effort: the form asks again with what it holds under this report.
                    let _ = entity.update(cx, |conn, cx| conn.run_preflight(workflow, cx));
                }
            });
        })
        .detach();
    }

    /// Runs generation-fenced `project.init { dry_run: true }` for administrators to preview
    /// detected providers, test command, and starter `.yunta/config.yaml`.
    pub fn preview_project_init(&self, cx: &mut Context<Self>) {
        if !self.store.read(cx).is_admin() || self.store.read(cx).maintenance_reason.is_some() {
            return;
        }
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                s.init_preview_loading = false;
                s.init_preview = Some(ProjectInitView {
                    ok: true,
                    dry_run: true,
                    wrote_config: false,
                    project_root: "/tmp/yunta-preview/payments-api".to_string(),
                    primary_provider: "claude".to_string(),
                    secondary_provider: Some("codex".to_string()),
                    detected_providers: vec!["claude".to_string(), "codex".to_string()],
                    test_command: "cargo test".to_string(),
                    read_allow: vec![".".to_string()],
                    config_yaml: "runners:\n  builder:\n    provider: claude\n    effort: medium\n"
                        .to_string(),
                    starter_pack: Some("fragua".to_string()),
                    detail: Some("Preview starter configuration ready.".to_string()),
                });
                cx.notify();
            });
            return;
        }
        let preview_seq_ref = Arc::clone(&self.init_preview_seq);
        let req_preview_seq = preview_seq_ref.fetch_add(1, Ordering::AcqRel) + 1;
        self.store.update(cx, |s, cx| {
            s.init_preview_loading = true;
            cx.notify();
        });
        let project = self.store.read(cx).start_destination().project;
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke(
                            Method::ProjectInit,
                            json!(ProjectInitParams {
                                force: false,
                                dry_run: true,
                                project: project.clone(),
                            }),
                        )
                        .await?;
                    serde_json::from_value::<ProjectInitView>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch
                || preview_seq_ref.load(Ordering::Acquire) != req_preview_seq
            {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    s.init_preview_loading = false;
                    match res {
                        Ok(Ok(view)) => {
                            s.init_preview = Some(view);
                        }
                        Ok(Err(err)) => {
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Runs generation-fenced `project.init { dry_run: false }` (Admin-only) and immediately
    /// reloads workflows, project config, migration plan, and `run.preflight` in place.
    pub fn init_project(&self, force: bool, cx: &mut Context<Self>) {
        if !self.require_admin("project.init", cx) {
            return;
        }
        if self.store.read(cx).maintenance_reason.is_some() {
            self.store.update(cx, |s, cx| {
                s.status_notice = Some(StatusNotice {
                    message:
                        "Daemon is in maintenance mode; apply blocking migrations before initializing project configuration."
                            .to_string(),
                    is_error: true,
                });
                cx.notify();
            });
            return;
        }
        if self.store.read(cx).init_submitting {
            return;
        }
        self.init_preview_seq.fetch_add(1, Ordering::AcqRel);
        if self.store.read(cx).active_daemon.is_preview {
            let wf = self.store.read(cx).effective_start_workflow();
            self.store.update(cx, |s, cx| {
                s.init_submitting = false;
                s.start_run_error = None;
                let yaml = s
                    .init_preview
                    .as_ref()
                    .map(|p| p.config_yaml.clone())
                    .unwrap_or_else(|| {
                        "runners:\n  builder:\n    provider: claude\n    effort: medium\n"
                            .to_string()
                    });
                s.bump_config_scope_seq(ConfigScope::Project);
                s.config_editors.insert(
                    ConfigScope::Project,
                    ConfigScopeEditorState::from_source_view(
                        ConfigScope::Project,
                        ConfigSourceView {
                            scope: "project".to_string(),
                            source: yaml,
                            revision: Some("rev-project-init-preview".to_string()),
                        },
                    ),
                );
                s.start_run_asked = Some(s.start_run_request_for(&wf));
                s.take_start_report(preview_readiness_report(s, wf));
                s.status_notice = Some(StatusNotice {
                    message: "Initialized preview .yunta/config.yaml".to_string(),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }

        let initial_workflow = self.store.read(cx).effective_start_workflow();
        self.store.update(cx, |s, cx| {
            s.init_submitting = true;
            s.start_run_error = None;
            cx.notify();
        });
        let project = self.store.read(cx).start_destination().project;
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let expected_gen = transport.current_generation();
        let store = self.store.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::ProjectInit,
                            json!(ProjectInitParams {
                                force,
                                dry_run: false,
                                project: project.clone(),
                            }),
                        )
                        .await?;
                    let init_view =
                        serde_json::from_value::<ProjectInitView>(val).map_err(|e| {
                            ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                        })?;

                    let workflows = transport
                        .invoke(
                            Method::WorkflowList,
                            json!(WorkflowListParams {
                                project: project.clone()
                            }),
                        )
                        .await
                        .ok()
                        .and_then(|v| serde_json::from_value::<Page<WorkflowSummaryView>>(v).ok())
                        .map(|p| p.items);
                    let projects = transport
                        .invoke(Method::ProjectList, json!({}))
                        .await
                        .ok()
                        .and_then(|v| serde_json::from_value::<Page<String>>(v).ok())
                        .map(|p| p.items);
                    let project_config = transport
                        .invoke(
                            Method::ConfigGet,
                            json!(ConfigGetParams {
                                scope: Some("project".to_string()),
                                project,
                            }),
                        )
                        .await
                        .ok()
                        .and_then(|v| serde_json::from_value::<ConfigGetResult>(v).ok())
                        .and_then(|r| match r {
                            ConfigGetResult::Source(src) => Some(src),
                            ConfigGetResult::Resolved(_) => None,
                        });
                    let migration_plan = transport
                        .invoke(Method::MigrationPlan, json!(MigrationPlanParams::default()))
                        .await
                        .ok()
                        .and_then(|v| serde_json::from_value::<MigrationPlanView>(v).ok());

                    Ok::<_, ProtocolError>((
                        init_view,
                        workflows,
                        projects,
                        project_config,
                        migration_plan,
                    ))
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                let mut recheck_workflow: Option<String> = None;
                store.update(cx, |s, cx| {
                    s.init_submitting = false;
                    match res {
                        Ok(Ok((
                            init_view,
                            workflows_opt,
                            projects_opt,
                            project_cfg_opt,
                            plan_opt,
                        ))) => {
                            if let Some(wfs) =
                                workflows_opt.filter(|_| s.start_correction.is_none())
                            {
                                if s.workspace_picker.selected.is_some() {
                                    s.workspace_picker.workflows = wfs;
                                } else {
                                    s.workflows = wfs;
                                }
                            }
                            if let Some(projs) = projects_opt {
                                s.apply_projects_list(projs);
                            }
                            if let Some(cfg) = project_cfg_opt.filter(|_| {
                                s.config_project_available()
                                    && s.config_editors
                                        .get(&ConfigScope::Project)
                                        .is_none_or(|ed| !ed.is_dirty() && !ed.saving)
                            }) {
                                s.bump_config_scope_seq(ConfigScope::Project);
                                s.config_editors.insert(
                                    ConfigScope::Project,
                                    ConfigScopeEditorState::from_source_view(
                                        ConfigScope::Project,
                                        cfg,
                                    ),
                                );
                            }
                            if let Some(plan) = plan_opt {
                                s.apply_migration_plan(Some(plan));
                            }
                            let next_wf = if !initial_workflow.is_empty()
                                && (s.start_workflows().is_empty()
                                    || s.start_workflows()
                                        .iter()
                                        .any(|w| w.name == initial_workflow))
                            {
                                initial_workflow.clone()
                            } else {
                                s.start_workflows()
                                    .first()
                                    .map(|w| w.name.clone())
                                    .unwrap_or_default()
                            };
                            s.start_draft_mut().workflow = next_wf.clone();
                            s.start_run_error = None;
                            s.status_notice = Some(StatusNotice {
                                message: init_view.detail.clone().unwrap_or_else(|| {
                                    "Initialized .yunta/config.yaml".to_string()
                                }),
                                is_error: false,
                            });
                            s.init_preview = Some(init_view);
                            recheck_workflow = Some(next_wf);
                        }
                        Ok(Err(err)) => {
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                });
                if let Some(wf) = recheck_workflow {
                    // best-effort: re-run preflight immediately so user can launch right away.
                    let _ = entity.update(cx, |conn, cx| conn.run_preflight(wf, cx));
                }
            });
        })
        .detach();
    }

    /// Loads the current storage, projection, policy, and config migration plan via `migration.plan`.
    pub fn load_migration_plan(&self, cx: &mut Context<Self>) {
        if self.store.read(cx).active_daemon.is_preview {
            return;
        }
        if self
            .store
            .read(cx)
            .connected_role
            .is_some_and(|r| !r.can_invoke(Method::MigrationPlan))
        {
            self.store.update(cx, |s, cx| {
                s.migration_plan_error = Some(
                    "Current role cannot inspect migration plans; ask an administrator to run `yunta migrate --plan`."
                        .to_string(),
                );
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let plan_seq_ref = Arc::clone(&self.migration_plan_seq);
        let req_plan_seq = plan_seq_ref.fetch_add(1, Ordering::AcqRel) + 1;
        let store = self.store.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke(Method::MigrationPlan, json!(MigrationPlanParams::default()))
                        .await?;
                    serde_json::from_value::<MigrationPlanView>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch
                || plan_seq_ref.load(Ordering::Acquire) != req_plan_seq
            {
                return;
            }
            cx.update(|cx: &mut App| {
                let mut cleared_externally = false;
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(plan)) => {
                            if !plan.maintenance_mode && s.maintenance_reason.is_some() {
                                cleared_externally = true;
                                s.disarm_migration_confirmation();
                                s.clear_stale_maintenance_start_state();
                            }
                            s.apply_migration_plan(Some(plan));
                        }
                        Ok(Err(err)) => {
                            let msg = err.to_string();
                            s.migration_plan_error = Some(msg.clone());
                            s.status_notice = Some(StatusNotice {
                                message: msg,
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                });
                if cleared_externally {
                    // best-effort: hydrate full workspace now that maintenance cleared.
                    let _ = entity.update(cx, |conn, cx| conn.refresh_all(cx));
                }
            });
        })
        .detach();
    }

    /// Applies selected or blocking migrations via `migration.apply` (Admin-only) after Layer 2
    /// confirmation, refreshing the entire workspace automatically when `maintenance_cleared` holds.
    pub fn apply_migrations(
        &self,
        ids: Vec<String>,
        include_advisory: bool,
        expected_revisions: BTreeMap<String, String>,
        cx: &mut Context<Self>,
    ) {
        if !self.require_admin("migration.apply", cx) {
            self.store.update(cx, |s, cx| {
                s.cancel_submit_migration_confirmation();
                cx.notify();
            });
            return;
        }
        if self.store.read(cx).migration_applying {
            return;
        }
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                s.migration_applying = false;
                s.disarm_migration_confirmation();
                let applied_count = if let Some(ref mut plan) = s.migration_plan {
                    let before = plan.items.len();
                    if ids.is_empty() {
                        plan.items.retain(|item| {
                            !include_advisory
                                && item.severity
                                    != yunta_protocol::views::MigrationSeverity::Blocking
                        });
                    } else {
                        plan.items.retain(|item| !ids.contains(&item.id));
                    }
                    plan.maintenance_mode = false;
                    plan.ready = true;
                    before.saturating_sub(plan.items.len())
                } else {
                    0
                };
                s.maintenance_reason = None;
                let noun = if applied_count == 1 {
                    "migration"
                } else {
                    "migrations"
                };
                s.status_notice = Some(StatusNotice {
                    message: format!("Applied {applied_count} preview {noun}."),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }

        self.store.update(cx, |s, cx| {
            s.migration_applying = true;
            cx.notify();
        });
        self.migration_plan_seq.fetch_add(1, Ordering::AcqRel);
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let expected_gen = transport.current_generation();
        let plan_seq_ref = Arc::clone(&self.migration_plan_seq);
        let store = self.store.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::MigrationApply,
                            json!(MigrationApplyParams {
                                ids,
                                include_advisory,
                                expected_revisions,
                            }),
                        )
                        .await?;
                    serde_json::from_value::<MigrationApplyResult>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            plan_seq_ref.fetch_add(1, Ordering::AcqRel);
            cx.update(|cx: &mut App| {
                let mut should_refresh_all = false;
                let mut cleared_notice: Option<StatusNotice> = None;
                let mut should_reload_plan = false;
                let mut reload_project_cfg = false;
                let mut reload_person_cfg = false;
                let mut preflight_wf: Option<String> = None;
                store.update(cx, |s, cx| {
                    s.migration_applying = false;
                    match res {
                        Ok(Ok(applied)) => {
                            s.disarm_migration_confirmation();
                            if let Some(ref mut plan) = s.migration_plan {
                                plan.items = applied.remaining.clone();
                                if applied.maintenance_cleared {
                                    plan.maintenance_mode = false;
                                    plan.ready = true;
                                }
                            }
                            let count = applied.applied.len();
                            let noun = if count == 1 {
                                "migration"
                            } else {
                                "migrations"
                            };
                            if applied.maintenance_cleared {
                                s.maintenance_reason = None;
                                s.clear_stale_maintenance_start_state();
                                should_refresh_all = true;
                                let notice = StatusNotice {
                                    message: format!(
                                        "Applied {count} {noun}; maintenance mode cleared."
                                    ),
                                    is_error: false,
                                };
                                cleared_notice = Some(notice.clone());
                                s.status_notice = Some(notice);
                            } else {
                                let still_in_maintenance = s.maintenance_reason.is_some();
                                should_reload_plan = true;
                                if !still_in_maintenance {
                                    reload_project_cfg = s
                                        .config_editors
                                        .get(&ConfigScope::Project)
                                        .is_none_or(|ed| !ed.is_dirty());
                                    reload_person_cfg = !s.active_daemon.is_remote
                                        && s.config_editors
                                            .get(&ConfigScope::Person)
                                            .is_none_or(|ed| !ed.is_dirty());
                                    if s.start_preflight.is_some() {
                                        preflight_wf = Some(s.effective_start_workflow());
                                    }
                                }
                                s.status_notice = Some(StatusNotice {
                                    message: format!("Applied {count} {noun}."),
                                    is_error: false,
                                });
                            }
                        }
                        Ok(Err(err)) => {
                            if err.code == ErrorCode::Conflict {
                                s.disarm_migration_confirmation();
                            } else {
                                s.cancel_submit_migration_confirmation();
                            }
                            should_reload_plan = true;
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(err) => {
                            s.cancel_submit_migration_confirmation();
                            s.status_notice = Some(StatusNotice {
                                message: format!("migration apply failed: {err}"),
                                is_error: true,
                            });
                        }
                    }
                    cx.notify();
                });
                if should_refresh_all {
                    // best-effort: refresh full workspace now that maintenance cleared.
                    let _ = entity.update(cx, |conn, cx| {
                        conn._maintenance_poll_task = None;
                        conn.refresh_all_with_notice(cleared_notice, cx);
                    });
                } else if should_reload_plan {
                    // best-effort: refresh migration plan and, in Ready mode, clean config layers.
                    let _ = entity.update(cx, |conn, cx| {
                        conn.load_migration_plan(cx);
                        if reload_project_cfg {
                            conn.load_config_scope(ConfigScope::Project, cx);
                        }
                        if reload_person_cfg {
                            conn.load_config_scope(ConfigScope::Person, cx);
                        }
                        if let Some(wf) = preflight_wf {
                            conn.run_preflight(wf, cx);
                        }
                    });
                }
            });
        })
        .detach();
    }

    /// Starts `run` via `run.start`, holding the form of the active daemon still until the
    /// answer lands. The start asks for the answer as soon as the run exists, so the form holds
    /// still for the checks and the write, and a started run opens while it runs. A start
    /// refused with a report puts that report on the form, each issue where a preflight's would
    /// paint, and moves the focus to the first field an issue names; any other refusal shows as
    /// the form's start error.
    ///
    /// A reply opens the run or shows its blockers only at the originating destination.
    /// Elsewhere, a success still clears the submitted draft. Every other draft stays intact.
    pub fn start_run(&self, run: RunRequest, cx: &mut Context<Self>) {
        if self.reject_if_read_only("run.start", cx) {
            return;
        }
        if self.store.read(cx).maintenance_reason.is_some() {
            self.store.update(cx, |s, cx| {
                let err = ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("migration_required"),
                    "Daemon is in maintenance mode; apply blocking migrations before starting runs.",
                );
                s.start_run_error = Some(err.clone());
                s.status_notice = Some(StatusNotice {
                    message: err.to_string(),
                    is_error: true,
                });
                cx.notify();
            });
            return;
        }
        if self.store.read(cx).start_in_flight() {
            return;
        }
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                s.status_notice = Some(StatusNotice {
                    message: format!(
                        "Preview mode: connect to a daemon to start `{}`",
                        run.workflow
                    ),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        let store = self.store.read(cx);
        if !store.start_target_allows_run() || store.workspace_picker.draft.is_some() {
            return;
        }
        let destination = store.start_destination();
        if (run.project.is_some() && run.project != destination.project)
            || (run.workspace.is_some() && run.workspace != destination.workspace)
        {
            return;
        }
        if destination.corrects.is_some()
            && (!store.start_offered()
                || run != store.start_run_request_for(&store.effective_start_workflow()))
        {
            return;
        }
        let mut run = run;
        run.workspace = destination.workspace.clone();
        run.project = destination.project.clone();
        let corrects = destination.corrects.clone();
        let wf_for_recheck = run.workflow.clone();
        self.store.update(cx, |s, cx| {
            s.start_runs_in_flight.insert(destination.daemon.clone());
            s.start_run_error = None;
            cx.notify();
        });
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let expected_gen = transport.current_generation();
        let store = self.store.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::RunStart,
                            json!(RunStartParams {
                                corrects,
                                run,
                                return_after_commit: true,
                            }),
                        )
                        .await?;
                    serde_json::from_value::<RunView>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            cx.update(|cx: &mut App| {
                let mut started_ok = false;
                let mut preview_init = false;
                let mut recheck_preflight = false;
                let mut refresh_maint = false;
                let mut maint_notice: Option<StatusNotice> = None;
                store.update(cx, |s, cx| {
                    s.start_runs_in_flight.remove(&destination.daemon);
                    if s.start_destination() != destination {
                        if matches!(res, Ok(Ok(_))) {
                            s.clear_started_start_draft(&destination, &wf_for_recheck);
                        }
                        cx.notify();
                        return;
                    }
                    match res {
                        Ok(Ok(run)) => {
                            let id_s = run.id.as_str().to_string();
                            s.start_run_error = None;
                            s.clear_started_start_draft(&destination, &wf_for_recheck);
                            if s.start_correction.take().is_some() {
                                s.reset_start_readiness();
                            }
                            s.apply_run_update(run);
                            s.switch_session(&id_s);
                            started_ok = true;
                        }
                        Ok(Err(err)) => match PreflightReport::of_refusal(&err) {
                            Some(report) => {
                                s.start_run_error = None;
                                preview_init = s.take_start_report(report);
                                s.focus_first_start_issue();
                            }
                            None => {
                                let notice = StatusNotice {
                                    message: err.to_string(),
                                    is_error: true,
                                };
                                match err.rule.as_deref() {
                                    Some("project_not_initialized" | "config_invalid") => {
                                        s.start_preflight = None;
                                        recheck_preflight = true;
                                    }
                                    Some("migration_required") => {
                                        s.start_preflight = None;
                                        refresh_maint = true;
                                        maint_notice = Some(notice.clone());
                                    }
                                    _ => {}
                                }
                                s.start_run_error = Some(err);
                                s.status_notice = Some(notice);
                            }
                        },
                        Err(join_err) => {
                            s.status_notice = Some(StatusNotice {
                                message: format!("run start task failed: {join_err}"),
                                is_error: true,
                            });
                        }
                    }
                    cx.notify();
                });
                if started_ok {
                    // best-effort: watch the newly started run immediately.
                    let _ = entity.update(cx, |conn, cx| conn.sync_active_session_data(cx));
                } else if refresh_maint {
                    // best-effort: sync maintenance mode status and migration plan.
                    let _ = entity.update(cx, |conn, cx| {
                        conn.refresh_all_with_notice(maint_notice, cx);
                    });
                } else if preview_init {
                    // best-effort: load inline dry-run init preview for administrators.
                    let _ = entity.update(cx, |conn, cx| conn.preview_project_init(cx));
                } else if recheck_preflight {
                    // best-effort: re-run preflight so stale green status clears and init preview loads.
                    let _ = entity.update(cx, |conn, cx| conn.run_preflight(wf_for_recheck, cx));
                }
            });
        })
        .detach();
    }

    /// Switches to another daemon target at runtime with strict epoch fencing, closing
    /// stale tear-off windows and immediately disarming any armed confirmation before the
    /// transport switch begins.
    pub fn switch_daemon(&mut self, target_id: String, cx: &mut Context<Self>) {
        // Immediately disarm any pending confirmation synchronously so a confirmation armed
        // against the previous daemon can never submit while switch_target is in flight.
        if let Ok(mut g) = self.worktree_scans.lock() {
            g.clear();
        }
        self._maintenance_poll_task = None;
        self.preflight_seq.fetch_add(1, Ordering::AcqRel);
        self.migration_plan_seq.fetch_add(1, Ordering::AcqRel);
        self.init_preview_seq.fetch_add(1, Ordering::AcqRel);
        self.workspace_admin_seq.fetch_add(1, Ordering::AcqRel);
        self.workspace_workflows_seq.fetch_add(1, Ordering::AcqRel);
        self.work_list_seq.fetch_add(1, Ordering::AcqRel);
        self.work_detail_seq.fetch_add(1, Ordering::AcqRel);
        self.work_diagnose_seq.fetch_add(1, Ordering::AcqRel);
        self.work_review_preflight_seq
            .fetch_add(1, Ordering::AcqRel);
        self.initiative_check_seq.fetch_add(1, Ordering::AcqRel);
        self.store.update(cx, |s, cx| {
            s.invalidate_review_arm();
            s.disarm_migration_confirmation();
            s.daemon_popover_open = false;
            s.context_menu_run = None;
            cx.notify();
        });
        self.active_switches.fetch_add(1, Ordering::AcqRel);
        let switch_guard = SwitchGuard(Arc::clone(&self.active_switches));
        let transport = Arc::clone(&self.transport);
        let transport_check = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let refresh_seq_ref = Arc::clone(&self.refresh_seq);
        let watched = Arc::clone(&self.watched_run);
        let loading_ref = Arc::clone(&self.loading_decisions);
        let loading_wf_ref = Arc::clone(&self.loading_workflows);
        let store = self.store.clone();

        cx.spawn(async move |entity, cx| {
            let _guard = switch_guard;
            let res = runtime
                .spawn(async move { transport.switch_target(&target_id).await })
                .await;

            match res {
                Ok(Ok((new_gen, opt))) => {
                    // Guard against overlapping daemon switches completing out of order:
                    // only commit if this generation is still the latest active transport epoch.
                    if new_gen != transport_check.current_generation() {
                        return;
                    }
                    let prev = epoch_ref.fetch_max(new_gen, Ordering::AcqRel);
                    if prev > new_gen {
                        return;
                    }
                    refresh_seq_ref.fetch_add(1, Ordering::AcqRel);
                    if let Ok(mut g) = watched.lock() {
                        *g = None;
                    }
                    if let Ok(mut g) = loading_ref.lock() {
                        g.clear();
                    }
                    if let Ok(mut g) = loading_wf_ref.lock() {
                        g.clear();
                    }
                    // best-effort: UI context may be closing during shutdown.
                    cx.update(|cx: &mut App| {
                        let handles = store.update(cx, |s, cx| {
                            let h = s.apply_daemon_switched(opt.clone());
                            cx.notify();
                            h
                        });
                        for handle in handles {
                            // best-effort: torn-off window may already have closed.
                            let _ = handle.update(cx, |_, window, _| window.remove_window());
                        }
                        if !opt.is_preview && !opt.is_unconfigured() {
                            // best-effort: refresh newly selected daemon state.
                            let _ = entity.update(cx, |conn, cx| conn.refresh_all(cx));
                        }
                    });
                }
                Ok(Err(err)) => {
                    let msg = err.to_string();
                    // best-effort: UI context may be closing during shutdown.
                    cx.update(|cx: &mut App| {
                        let notice = StatusNotice {
                            message: msg,
                            is_error: true,
                        };
                        let still_maintenance = store.update(cx, |s, cx| {
                            s.start_run_preflight_loading = false;
                            s.status_notice = Some(notice.clone());
                            cx.notify();
                            s.maintenance_reason.is_some()
                        });
                        if still_maintenance {
                            // best-effort: re-arm maintenance polling on the unchanged daemon.
                            let _ = entity.update(cx, |conn, cx| {
                                conn.refresh_all_with_notice(Some(notice), cx);
                            });
                        }
                    });
                }
                Err(join_err) => {
                    let msg = format!("daemon switch failed: {join_err}");
                    // best-effort: UI context may be closing during shutdown.
                    cx.update(|cx: &mut App| {
                        let notice = StatusNotice {
                            message: msg,
                            is_error: true,
                        };
                        let still_maintenance = store.update(cx, |s, cx| {
                            s.start_run_preflight_loading = false;
                            s.status_notice = Some(notice.clone());
                            cx.notify();
                            s.maintenance_reason.is_some()
                        });
                        if still_maintenance {
                            // best-effort: re-arm maintenance polling on the unchanged daemon.
                            let _ = entity.update(cx, |conn, cx| {
                                conn.refresh_all_with_notice(Some(notice), cx);
                            });
                        }
                    });
                }
            }
        })
        .detach();
    }

    /// Registers a remote HTTPS/WSS server entered in the connect prompt and switches to it.
    pub fn connect_remote(&mut self, endpoint: String, token: String, cx: &mut Context<Self>) {
        let endpoint = endpoint.trim().to_string();
        let token = token.trim().to_string();
        if endpoint.is_empty() {
            self.store.update(cx, |s, cx| {
                s.status_notice = Some(StatusNotice {
                    message: "Enter a remote server URL (for example, https://yunta.example.com)."
                        .to_string(),
                    is_error: true,
                });
                cx.notify();
            });
            return;
        }
        let label = endpoint
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_string();
        let target = DaemonTarget::RemoteHttp {
            endpoint,
            token,
            label: if label.is_empty() {
                "remote".to_string()
            } else {
                label
            },
        };
        self.register_and_switch_daemon(target, cx);
    }

    /// Explicitly switches into offline preview mode with seeded sample data.
    pub fn switch_to_preview(&mut self, cx: &mut Context<Self>) {
        self.register_and_switch_daemon(DaemonTarget::OfflinePreview, cx);
    }

    /// Returns to the remote-server connect prompt (for editing URL/token after a failed connect).
    pub fn switch_to_unconfigured(&mut self, cx: &mut Context<Self>) {
        self.register_and_switch_daemon(DaemonTarget::Unconfigured, cx);
    }

    fn register_and_switch_daemon(&mut self, target: DaemonTarget, cx: &mut Context<Self>) {
        if let Ok(mut g) = self.worktree_scans.lock() {
            g.clear();
        }
        self._maintenance_poll_task = None;
        self.preflight_seq.fetch_add(1, Ordering::AcqRel);
        self.migration_plan_seq.fetch_add(1, Ordering::AcqRel);
        self.init_preview_seq.fetch_add(1, Ordering::AcqRel);
        self.workspace_admin_seq.fetch_add(1, Ordering::AcqRel);
        self.workspace_workflows_seq.fetch_add(1, Ordering::AcqRel);
        self.work_list_seq.fetch_add(1, Ordering::AcqRel);
        self.work_detail_seq.fetch_add(1, Ordering::AcqRel);
        self.work_diagnose_seq.fetch_add(1, Ordering::AcqRel);
        self.work_review_preflight_seq
            .fetch_add(1, Ordering::AcqRel);
        self.initiative_check_seq.fetch_add(1, Ordering::AcqRel);
        self.store.update(cx, |s, cx| {
            s.invalidate_review_arm();
            s.disarm_migration_confirmation();
            s.daemon_popover_open = false;
            s.context_menu_run = None;
            cx.notify();
        });
        self.active_switches.fetch_add(1, Ordering::AcqRel);
        let switch_guard = SwitchGuard(Arc::clone(&self.active_switches));
        let transport = Arc::clone(&self.transport);
        let transport_check = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let refresh_seq_ref = Arc::clone(&self.refresh_seq);
        let watched = Arc::clone(&self.watched_run);
        let loading_ref = Arc::clone(&self.loading_decisions);
        let loading_wf_ref = Arc::clone(&self.loading_workflows);
        let store = self.store.clone();

        cx.spawn(async move |entity, cx| {
            let _guard = switch_guard;
            let res = runtime
                .spawn(async move { transport.register_and_switch_target(target).await })
                .await;

            match res {
                Ok(Ok((new_gen, opt))) => {
                    if new_gen != transport_check.current_generation() {
                        return;
                    }
                    let prev = epoch_ref.fetch_max(new_gen, Ordering::AcqRel);
                    if prev > new_gen {
                        return;
                    }
                    refresh_seq_ref.fetch_add(1, Ordering::AcqRel);
                    if let Ok(mut g) = watched.lock() {
                        *g = None;
                    }
                    if let Ok(mut g) = loading_ref.lock() {
                        g.clear();
                    }
                    if let Ok(mut g) = loading_wf_ref.lock() {
                        g.clear();
                    }
                    cx.update(|cx: &mut App| {
                        let handles = store.update(cx, |s, cx| {
                            if !opt.is_unconfigured() {
                                s.available_daemons
                                    .retain(|d| d.id != DaemonOption::UNCONFIGURED_ID);
                            }
                            if !s.available_daemons.iter().any(|d| d.id == opt.id) {
                                s.available_daemons.push(opt.clone());
                            }
                            let h = s.apply_daemon_switched(opt.clone());
                            cx.notify();
                            h
                        });
                        for handle in handles {
                            // best-effort: torn-off window may already have closed.
                            let _ = handle.update(cx, |_, window, _| window.remove_window());
                        }
                        if !opt.is_preview && !opt.is_unconfigured() {
                            // best-effort: refresh newly connected daemon state.
                            let _ = entity.update(cx, |conn, cx| conn.refresh_all(cx));
                        }
                    });
                }
                Ok(Err(err)) => {
                    let msg = err.to_string();
                    cx.update(|cx: &mut App| {
                        store.update(cx, |s, cx| {
                            s.status_notice = Some(StatusNotice {
                                message: msg,
                                is_error: true,
                            });
                            cx.notify();
                        });
                    });
                }
                Err(join_err) => {
                    let msg = format!("daemon connect failed: {join_err}");
                    cx.update(|cx: &mut App| {
                        store.update(cx, |s, cx| {
                            s.status_notice = Some(StatusNotice {
                                message: msg,
                                is_error: true,
                            });
                            cx.notify();
                        });
                    });
                }
            }
        })
        .detach();
    }

    /// Opens a local worktree file in `$VISUAL` / `$EDITOR` (reusing `yunta-client`) off the UI thread.
    ///
    /// On Unix, terminal editors (`vim`, `nvim`, `nano`, `hx`, `emacs -nw`, etc.) are intercepted
    /// before calling `open_in_local_editor` and routed directly into the embedded PTY dock so they
    /// receive an interactive terminal instead of exiting immediately with `Stdio::null()`.
    pub fn open_local_file(&self, path: PathBuf, line: Option<u32>, cx: &mut Context<Self>) {
        self.open_local_file_in_worktree(path, line, None, cx);
    }

    /// Opens a local file with an explicit originating worktree preference for nested-repo
    /// disambiguation when launching a terminal editor from tear-off or review panes.
    #[cfg_attr(not(unix), allow(unused_variables))]
    pub fn open_local_file_in_worktree(
        &self,
        path: PathBuf,
        line: Option<u32>,
        preferred_worktree: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if self.store.read(cx).active_daemon.is_remote {
            self.store.update(cx, |s, cx| {
                s.status_notice = Some(StatusNotice {
                    message: "Read-only remote worktree: opened in-window inspector".to_string(),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        enum OpenLocalOutcome {
            External(String),
            #[cfg(unix)]
            Terminal(TerminalLaunchRequest, String),
        }
        #[cfg(unix)]
        let candidate_worktrees: Vec<PathBuf> = {
            let s = self.store.read(cx);
            let mut list: Vec<PathBuf> = Vec::new();
            for run in &s.runs {
                for tree in &run.trees {
                    let p = PathBuf::from(&tree.path);
                    if !list.contains(&p) {
                        list.push(p);
                    }
                }
            }
            for sess in s.sessions.values() {
                if let Some(ref p) = sess.worktree_path {
                    if !list.contains(p) {
                        list.push(p.clone());
                    }
                }
            }
            // Prefer the most specific (deepest) ancestor when worktrees are nested.
            list.sort_by_key(|p| std::cmp::Reverse(p.as_os_str().len()));
            list
        };
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn_blocking(move || {
                    #[cfg(unix)]
                    {
                        if !path.exists() {
                            return Err(Box::new(ProtocolError::not_found(
                                "path",
                                &format!("path does not exist: {}", path.display()),
                            )));
                        }
                        let canonical =
                            std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                        if let Some((program, args)) =
                            crate::terminal::detect_env_terminal_editor(&canonical, line)
                        {
                            let explicit_cwd = preferred_worktree
                                .filter(|wt| wt.is_dir())
                                .map(|wt| std::fs::canonicalize(&wt).unwrap_or(wt))
                                .filter(|can_wt| canonical.starts_with(can_wt));
                            let matching_worktree = explicit_cwd.or_else(|| {
                                candidate_worktrees.into_iter().find_map(|wt| {
                                    if !wt.is_dir() {
                                        return None;
                                    }
                                    let can_wt = std::fs::canonicalize(&wt).unwrap_or(wt);
                                    canonical.starts_with(&can_wt).then_some(can_wt)
                                })
                            });
                            let cwd = matching_worktree.unwrap_or_else(|| {
                                if canonical.is_dir() {
                                    canonical.clone()
                                } else {
                                    canonical
                                        .parent()
                                        .map(Path::to_path_buf)
                                        .unwrap_or_else(|| canonical.clone())
                                }
                            });
                            let msg = format!(
                                "Opened {} in embedded terminal ({program})",
                                canonical.display()
                            );
                            return Ok(OpenLocalOutcome::Terminal(
                                TerminalLaunchRequest { program, args, cwd },
                                msg,
                            ));
                        }
                        transport
                            .open_local_file(&canonical, line)
                            .map(OpenLocalOutcome::External)
                    }
                    #[cfg(not(unix))]
                    {
                        transport
                            .open_local_file(&path, line)
                            .map(OpenLocalOutcome::External)
                    }
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        #[cfg(unix)]
                        Ok(Ok(OpenLocalOutcome::Terminal(req, msg))) => {
                            s.pending_terminal_launch = Some(req);
                            s.bottom_dock_open = true;
                            s.focused_pane = FocusedPane::Terminal;
                            s.status_notice = Some(StatusNotice {
                                message: msg,
                                is_error: false,
                            });
                        }
                        Ok(Ok(OpenLocalOutcome::External(msg))) => {
                            s.status_notice = Some(StatusNotice {
                                message: msg,
                                is_error: false,
                            });
                        }
                        Ok(Err(err)) => {
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(err) => {
                            s.status_notice = Some(StatusNotice {
                                message: format!("editor handoff failed: {err}"),
                                is_error: true,
                            });
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Loads the exact YAML source and SHA-256 revision for workflow `name`.
    pub fn load_workflow_source(&self, name: String, cx: &mut Context<Self>) {
        if self.store.read(cx).active_daemon.is_preview {
            return;
        }
        if let Ok(mut in_flight) = self.loading_workflows.lock() {
            if !in_flight.insert(name.clone()) {
                return;
            }
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        let loading_wf_ref = Arc::clone(&self.loading_workflows);
        let wf_key = name.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke(
                            Method::WorkflowGet,
                            json!(WorkflowGetParams { name, place: None }),
                        )
                        .await?;
                    serde_json::from_value::<WorkflowSourceView>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) == req_epoch {
                if let Ok(mut in_flight) = loading_wf_ref.lock() {
                    in_flight.remove(&wf_key);
                }
            } else {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(view)) => {
                            // A draft can open while this source request is still in flight.
                            if !s
                                .workflow_editors
                                .get(&wf_key)
                                .is_some_and(|ed| ed.is_dirty())
                            {
                                s.workflow_editors
                                    .insert(wf_key, WorkflowEditorState::from_source_view(view));
                            }
                        }
                        Ok(Err(err)) => {
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Validates draft workflow YAML `source` via daemon `workflow.check`.
    pub fn check_workflow_source(&self, name: String, source: String, cx: &mut Context<Self>) {
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                if let Some(ed) = s.workflow_editors.get_mut(&name) {
                    ed.run_local_check();
                }
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        let wf_key = name.clone();
        let checked_source = source.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke(
                            Method::WorkflowCheck,
                            json!(WorkflowCheckParams {
                                name: Some(name),
                                source: Some(source),
                                profile: None,
                                project: None,
                            }),
                        )
                        .await?;
                    serde_json::from_value::<WorkflowCheckView>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(check)) => {
                            if let Some(ed) = s.workflow_editors.get_mut(&wf_key) {
                                ed.apply_server_check(checked_source, check);
                            }
                        }
                        Ok(Err(err)) => {
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Saves `source` to `workflow.save` with compare-and-swap revision checking, surfacing
    /// CAS conflicts directly on the originating workflow editor.
    pub fn save_workflow_source(
        &self,
        name: String,
        place: WorkflowPlace,
        source: String,
        expected: ExpectedRevision,
        cx: &mut Context<Self>,
    ) {
        if self.reject_if_read_only("workflow.save", cx) {
            return;
        }
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                if let Some(ed) = s.workflow_editors.get_mut(&name) {
                    ed.saved_source = source.clone();
                    ed.draft_source = source;
                    ed.clear_conflict();
                    ed.run_local_check();
                    if !s.workflows.iter().any(|wf| wf.name == name) {
                        if let Ok(wf) = yunta_domain::workflow::parse_workflow(&ed.saved_source) {
                            s.workflows.push(WorkflowSummaryView {
                                has_agents: true,
                                inputs: Vec::new(),
                                name: name.clone(),
                                place: ed.place.clone(),
                                description: wf.description.unwrap_or_default(),
                                node_count: wf.nodes.len(),
                            });
                        }
                    }
                }
                s.status_notice = Some(StatusNotice {
                    message: format!("Saved preview workflow `{name}`"),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let expected_gen = transport.current_generation();
        let store = self.store.clone();
        let wf_key = name.clone();
        let saved_copy = source.clone();
        let creating = matches!(expected, ExpectedRevision::Absent);
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::WorkflowSave,
                            json!(WorkflowSaveParams {
                                name,
                                place,
                                source,
                                expected,
                            }),
                        )
                        .await?;
                    serde_json::from_value::<WorkflowSaveResult>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            let refresh_catalog = creating && matches!(res, Ok(Ok(_)));
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(saved)) => {
                            if let Some(ed) = s.workflow_editors.get_mut(&wf_key) {
                                ed.saved_source = saved_copy;
                                ed.revision = Some(saved.revision);
                                ed.place = saved.place;
                                ed.clear_conflict();
                            }
                            s.status_notice = Some(StatusNotice {
                                message: format!("Saved workflow `{wf_key}`"),
                                is_error: false,
                            });
                        }
                        Ok(Err(err)) => {
                            let msg = err.to_string();
                            if err.code == ErrorCode::Conflict {
                                let found = err
                                    .data
                                    .get("found")
                                    .and_then(Value::as_str)
                                    .map(str::to_string);
                                if let Some(ed) = s.workflow_editors.get_mut(&wf_key) {
                                    ed.conflict_notice = Some(msg.clone());
                                    ed.conflict_found_revision = Some(found);
                                }
                            }
                            s.status_notice = Some(StatusNotice {
                                message: msg,
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                });
                if refresh_catalog {
                    // best-effort: the daemon determines when a new definition is available to run.
                    let _ = entity.update(cx, |conn, cx| conn.refresh_all(cx));
                }
            });
        })
        .detach();
    }

    /// Resolve a draft for display only. Even a daemon with a newer parser
    /// cannot replace the source, revision or unsaved values in the editor.
    pub(crate) fn preview_settings(&self, scope: ConfigScope, cx: &mut Context<Self>) {
        use yunta_protocol::methods::ConfigEditParams;
        let s = self.store.read(cx);
        let Some(editor) = s.config_editors.get(&scope) else {
            return;
        };
        if editor.read_only
            || s.active_daemon.is_preview
            || s.maintenance_reason.is_some()
            || editor.fields.is_err()
            || scope == ConfigScope::Organization
            || !s
                .connected_role
                .is_some_and(|role| role.can_invoke(Method::ConfigEdit))
        {
            return;
        }
        let seq = s.config_scope_seq(scope);
        let params = ConfigEditParams {
            scope: scope.api_scope().into(),
            project: s.config_target(scope),
            source: editor.draft_source.clone(),
            edits: Vec::new(),
        };
        let store = self.store.clone();
        let epoch = self.epoch.clone();
        let at = epoch.load(Ordering::Acquire);
        let transport = self.transport.clone();
        let generation = transport.current_generation();
        let runtime = self.runtime.clone();
        cx.spawn(async move |_, cx| {
            let reply = runtime
                .spawn(async move {
                    transport
                        .invoke_for_generation(generation, Method::ConfigEdit, json!(params))
                        .await
                })
                .await;
            if epoch.load(Ordering::Acquire) != at {
                return;
            }
            cx.update(|cx| {
                store.update(cx, |s, cx| {
                    if s.config_scope_seq(scope) != seq {
                        return;
                    }
                    let Some(editor) = s.config_editors.get_mut(&scope) else {
                        return;
                    };
                    match reply {
                        Ok(Ok(value)) => {
                            if let (Ok(local), Ok(remote)) = (
                                &mut editor.fields,
                                serde_json::from_value::<yunta_domain::settings::ConfigForm>(value),
                            ) {
                                if local.source == remote.source && local.values == remote.values {
                                    local.fields = remote.fields;
                                    local.catalog = remote.catalog;
                                    editor.preview_error = None;
                                }
                            }
                        }
                        Ok(Err(err)) => editor.preview_error = Some(err.fix),
                        Err(err) => editor.preview_error = Some(err.to_string()),
                    }
                    cx.notify();
                })
            });
        })
        .detach();
    }

    /// Loads one configuration layer (`Person`, `Project`, or `Organization`).
    ///
    /// `Organization` fetches authoritative signed policy status via `policy.status`
    /// rather than unscoped `config.get`.
    pub fn load_config_scope(&self, scope: ConfigScope, cx: &mut Context<Self>) {
        if self.store.read(cx).active_daemon.is_preview
            || self.store.read(cx).maintenance_reason.is_some()
        {
            return;
        }
        if scope == ConfigScope::Person && self.store.read(cx).active_daemon.is_remote {
            self.store.update(cx, |s, cx| {
                s.bump_config_scope_seq(ConfigScope::Person);
                let mut ed = ConfigScopeEditorState::from_source_view(
                    ConfigScope::Person,
                    ConfigSourceView {
                        scope: "person".to_string(),
                        source: "# Remote servers do not expose personal host configuration.\n"
                            .to_string(),
                        revision: None,
                    },
                );
                ed.read_only = true;
                s.config_editors.insert(ConfigScope::Person, ed);
                cx.notify();
            });
            return;
        }
        self.store.update(cx, |s, _| s.sync_config_project());
        let s = self.store.read(cx);
        if (scope == ConfigScope::Project && !s.config_project_available())
            || s.config_editors.get(&scope).is_some_and(|ed| ed.saving)
        {
            return;
        }
        let project = s.config_target(scope);
        let req_seq = self.store.update(cx, |s, _| s.bump_config_scope_seq(scope));
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |entity, cx| {
            let res: Result<Result<ConfigSourceView, ProtocolError>, _> = runtime
                .spawn(async move {
                    if scope == ConfigScope::Organization {
                        let val = transport.invoke(Method::PolicyStatus, json!({})).await?;
                        let source = match serde_json::from_value::<PolicyStatusView>(val.clone()) {
                            Ok(status) => serde_json::to_string_pretty(&status).unwrap_or_default(),
                            Err(_) => serde_json::to_string_pretty(&val).unwrap_or_default(),
                        };
                        return Ok(ConfigSourceView {
                            scope: scope.api_scope().to_string(),
                            source,
                            revision: None,
                        });
                    }
                    let params = json!(ConfigGetParams {
                        scope: Some(scope.api_scope().to_string()),
                        project,
                    });
                    let val = transport.invoke(Method::ConfigGet, params).await?;
                    match serde_json::from_value::<ConfigGetResult>(val) {
                        Ok(ConfigGetResult::Source(src)) if src.scope == scope.api_scope() => Ok(src),
                        _ => Err(ProtocolError::new(ErrorCode::Internal, Some("decode"),
                            "The daemon did not return the requested configuration layer. Reload settings.")),
                    }
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                let mut should_preview_init = false;
                let mut loaded = false;
                store.update(cx, |s, cx| {
                    // Drop stale or superseded config refreshes so edits started after dispatch
                    // (or newer saves/reloads) are never overwritten.
                    if s.config_scope_seq(scope) != req_seq {
                        return;
                    }
                    match res {
                        Ok(Ok(view)) => {
                            loaded = true;
                            if scope == ConfigScope::Project
                                && view.revision.is_none()
                                && s.is_admin()
                                && s.init_preview.is_none()
                                && s.maintenance_reason.is_none()
                            {
                                should_preview_init = true;
                            }
                            s.config_editors.insert(
                                scope,
                                ConfigScopeEditorState::from_source_view(scope, view),
                            );
                        }
                        Ok(Err(err)) => {
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                });
                if loaded {
                    if let Some(connection) = entity.upgrade() {
                        connection.update(cx, |conn, cx| {
                            conn.preview_settings(scope, cx);
                            if should_preview_init {
                                conn.preview_project_init(cx);
                            }
                        });
                    }
                }
            });
        })
        .detach();
    }

    /// Saves an editable configuration layer (`Person` or `Project`) via CAS `config.save` (Admin-only).
    pub fn save_config_scope(
        &self,
        scope: ConfigScope,
        source: String,
        expected: ExpectedRevision,
        cx: &mut Context<Self>,
    ) {
        if scope == ConfigScope::Organization || !self.require_admin("config.save", cx) {
            return;
        }
        if self.store.read(cx).maintenance_reason.is_some() {
            self.store.update(cx, |s, cx| {
                s.status_notice = Some(StatusNotice {
                    message:
                        "Daemon is in maintenance mode; apply blocking migrations before saving settings."
                            .to_string(),
                    is_error: true,
                });
                cx.notify();
            });
            return;
        }
        if scope == ConfigScope::Person && self.store.read(cx).active_daemon.is_remote {
            self.store.update(cx, |s, cx| {
                s.status_notice = Some(StatusNotice {
                    message: "Personal host configuration cannot be modified on a remote server."
                        .to_string(),
                    is_error: true,
                });
                cx.notify();
            });
            return;
        }
        let s = self.store.read(cx);
        if !s.can_edit_config(scope)
            || s.config_editors.get(&scope).is_none_or(|ed| {
                ed.read_only || ed.saving || ed.draft_source != source || ed.fields.is_err()
            })
        {
            return;
        }
        let project = s.config_target(scope);
        let saved_project = project.clone();
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                s.bump_config_scope_seq(scope);
                if let Some(ed) = s.config_editors.get_mut(&scope) {
                    ed.saved_source = source.clone();
                    ed.draft_source = source;
                    ed.conflict_notice = None;
                    ed.conflict_found_revision = None;
                }
                s.status_notice = Some(StatusNotice {
                    message: format!("Saved preview {} settings", scope.label()),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        self.store.update(cx, |s, cx| {
            s.bump_config_scope_seq(scope);
            if let Some(ed) = s.config_editors.get_mut(&scope) {
                ed.saving = true;
            }
            cx.notify();
        });
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let expected_gen = transport.current_generation();
        let store = self.store.clone();
        let saved_copy = source.clone();
        cx.spawn(async move |entity, cx| {
            let res: Result<Result<Option<String>, ProtocolError>, _> = runtime
                .spawn(async move {
                    save_checked_layer(
                        transport.as_ref(),
                        expected_gen,
                        ConfigSaveParams {
                            scope: scope.api_scope().into(),
                            source,
                            expected,
                            project,
                        },
                    )
                    .await
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                let mut saved_ok = false;
                let mut preflight_wf: Option<String> = None;
                store.update(cx, |s, cx| {
                    if let Some(ed) = s.saving_editor(scope, &saved_project) {
                        ed.saving = false;
                    }
                    match res {
                        Ok(Ok(new_rev)) => {
                            let verified = new_rev.is_some();
                            if let Some(ed) = s.saving_editor(scope, &saved_project) {
                                if let Some(rev) = new_rev {
                                    ed.saved_source = saved_copy;
                                    ed.revision = Some(rev);
                                    ed.conflict_notice = None;
                                } else {
                                    ed.conflict_notice = Some(
                                        "Check the revision on disk before saving again.".into(),
                                    );
                                }
                                ed.conflict_found_revision = None;
                            }
                            if s.start_preflight.is_some()
                                && (scope == ConfigScope::Person
                                    || s.config_target(scope) == saved_project)
                            {
                                preflight_wf = Some(s.effective_start_workflow());
                            }
                            saved_ok = true;
                            s.status_notice = Some(StatusNotice {
                                message: if verified {
                                    format!("Saved {} settings", scope.label())
                                } else {
                                    "Save accepted. Unable to confirm the revision on disk.".into()
                                },
                                is_error: !verified,
                            });
                        }
                        Ok(Err(err)) => {
                            let msg = err.to_string();
                            if err.code == ErrorCode::Conflict {
                                let found = err
                                    .data
                                    .get("found")
                                    .and_then(Value::as_str)
                                    .map(str::to_string);
                                if let Some(ed) = s.saving_editor(scope, &saved_project) {
                                    ed.conflict_notice = Some(msg.clone());
                                    ed.conflict_found_revision = Some(found);
                                }
                            }
                            s.status_notice = Some(StatusNotice {
                                message: msg,
                                is_error: true,
                            });
                        }
                        Err(err) => {
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            })
                        }
                    }
                    cx.notify();
                });
                if saved_ok {
                    // best-effort: refresh advisory config migration plan and any active preflight.
                    let _ = entity.update(cx, |conn, cx| {
                        conn.load_migration_plan(cx);
                        if conn.store.read(cx).config_target(scope) == saved_project {
                            conn.preview_settings(scope, cx);
                        }
                        if let Some(wf) = preflight_wf {
                            conn.run_preflight(wf, cx);
                        }
                    });
                }
            });
        })
        .detach();
    }

    /// Loads the data an on-demand view needs beyond the shared live snapshot.
    pub fn hydrate_factory_section(&self, section: FactorySection, cx: &mut Context<Self>) {
        if section == FactorySection::StartRun {
            // A form that opens has no field the person is on, even one they left by switching
            // daemon, whose blur reached the daemon switched to.
            self.store.update(cx, |s, _| s.leave_start_fields());
        }
        if self.store.read(cx).active_daemon.is_preview {
            if section == FactorySection::StartRun {
                let wf = self.store.read(cx).effective_start_workflow();
                self.run_preflight(wf, cx);
            }
            return;
        }
        let in_maintenance = self.store.read(cx).maintenance_reason.is_some();
        match section {
            FactorySection::Migrations => self.load_migration_plan(cx),
            FactorySection::StartRun => {
                let wf = self.store.read(cx).effective_start_workflow();
                self.run_preflight(wf, cx);
            }
            _ if in_maintenance => {}
            FactorySection::Inbox | FactorySection::Workflows | FactorySection::Runs => {}
            FactorySection::Delivery => {
                self.load_work_items(None, cx);
                self.load_merge_queue(cx);
                self.load_initiatives(cx);
            }
            FactorySection::Workspaces => {
                self.load_workspace_admin_data(cx);
            }
            FactorySection::Health => self.load_health_metrics(cx),
            FactorySection::Knowledge => self.load_knowledge_data(cx),
            FactorySection::Settings => {
                let (active, preserve_local_draft) = {
                    let s = self.store.read(cx);
                    let sc = s.active_settings_scope;
                    let keep = s
                        .config_editors
                        .get(&sc)
                        .is_some_and(|ed| ed.is_dirty() || ed.conflict_notice.is_some());
                    (sc, keep)
                };
                if !preserve_local_draft {
                    self.load_config_scope(active, cx);
                }
                self.load_migration_plan(cx);
            }
            FactorySection::Packs => self.load_packs(cx),
            FactorySection::Providers => self.load_providers(cx),
        }
    }

    /// Fetches four-quadrant organization telemetry via `metrics.summary`.
    pub fn load_health_metrics(&self, cx: &mut Context<Self>) {
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport.invoke(Method::MetricsSummary, json!({})).await?;
                    serde_json::from_value::<MetricsSummaryView>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(summary)) => {
                            s.metrics_summary = Some(summary);
                            s.health_policy_off = None;
                        }
                        Ok(Err(err)) if err.code == ErrorCode::Refused => {
                            s.health_policy_off = Some(err.to_string());
                        }
                        Ok(Err(err)) => {
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Loads federated knowledge sources and learning Draft PR proposals.
    pub fn load_knowledge_data(&self, cx: &mut Context<Self>) {
        let project_id = self.store.read(cx).workspace_picker.project.clone();
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let sources_res = transport
                        .invoke(Method::KnowledgeSources, json!({"project_id":project_id}))
                        .await
                        .and_then(|v| {
                            serde_json::from_value::<KnowledgeSourcesResult>(v).map_err(|e| {
                                ProtocolError::new(
                                    ErrorCode::Internal,
                                    Some("decode"),
                                    e.to_string(),
                                )
                            })
                        });
                    let proposals_res = transport
                        .invoke(Method::LearningProposals, json!({}))
                        .await
                        .and_then(|v| {
                            serde_json::from_value::<LearningProposalsResult>(v).map_err(|e| {
                                ProtocolError::new(
                                    ErrorCode::Internal,
                                    Some("decode"),
                                    e.to_string(),
                                )
                            })
                        });
                    (sources_res, proposals_res)
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        Ok((sources_res, proposals_res)) => {
                            let mut errors: Vec<String> = Vec::new();
                            match sources_res {
                                Ok(r) => s.knowledge_sources = r.sources,
                                Err(err) => {
                                    errors.push(format!("knowledge.sources: {err}"));
                                }
                            }
                            match proposals_res {
                                Ok(r) => s.learning_proposals = r.proposals,
                                Err(err) => {
                                    errors.push(format!("learning.proposals: {err}"));
                                }
                            }
                            if errors.is_empty() {
                                s.knowledge_error = None;
                            } else {
                                let msg = errors.join("; ");
                                s.knowledge_error = Some(msg.clone());
                                s.status_notice = Some(StatusNotice {
                                    message: msg,
                                    is_error: true,
                                });
                            }
                        }
                        Err(join_err) => {
                            let msg = format!("knowledge refresh failed: {join_err}");
                            s.knowledge_error = Some(msg.clone());
                            s.status_notice = Some(StatusNotice {
                                message: msg,
                                is_error: true,
                            });
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Searches authorized knowledge sources via `knowledge.search`.
    pub fn search_knowledge(&self, query: String, cx: &mut Context<Self>) {
        if query.trim().is_empty() {
            self.store.update(cx, |s, cx| {
                s.knowledge_hits.clear();
                cx.notify();
            });
            return;
        }
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                let q = query.to_ascii_lowercase();
                s.knowledge_hits = s
                    .knowledge_sources
                    .iter()
                    .filter(|src| {
                        src.source_id.to_ascii_lowercase().contains(&q)
                            || src.location.to_ascii_lowercase().contains(&q)
                    })
                    .map(|src| yunta_protocol::methods::KnowledgeSearchHit {
                        source_id: src.source_id.clone(),
                        path: src.location.clone(),
                        precedence: src.precedence,
                        pinned_sha: src.pinned_sha.clone(),
                        snippet: format!("Matched preview knowledge source `{}`", src.source_id),
                        score: 100,
                    })
                    .collect();
                cx.notify();
            });
            return;
        }
        let project_id = self.store.read(cx).workspace_picker.project.clone();
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke(
                            Method::KnowledgeSearch,
                            json!(KnowledgeSearchParams {
                                project_id,
                                query,
                                limit: Some(20),
                                ..KnowledgeSearchParams::default()
                            }),
                        )
                        .await?;
                    serde_json::from_value::<KnowledgeSearchResult>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(found)) => s.knowledge_hits = found.hits,
                        Ok(Err(err)) => {
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Syncs a knowledge mirror (or all mirrors when `source_id` is `None`) via `knowledge.sync`.
    pub fn sync_knowledge(&self, source_id: Option<String>, cx: &mut Context<Self>) {
        if self.reject_if_read_only("knowledge.sync", cx) {
            return;
        }
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                s.status_notice = Some(StatusNotice {
                    message: "Preview knowledge mirrors are up to date".to_string(),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        let project_id = self.store.read(cx).workspace_picker.project.clone();
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let expected_gen = transport.current_generation();
        let store = self.store.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::KnowledgeSync,
                            json!(KnowledgeSyncParams {
                                source_id,
                                project_id
                            }),
                        )
                        .await
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                let mut ok = false;
                store.update(cx, |s, cx| {
                    s.status_notice = Some(match res {
                        Ok(Ok(_)) => {
                            ok = true;
                            StatusNotice {
                                message: "Synced knowledge sources".to_string(),
                                is_error: false,
                            }
                        }
                        Ok(Err(err)) => StatusNotice {
                            message: err.to_string(),
                            is_error: true,
                        },
                        Err(err) => StatusNotice {
                            message: format!("knowledge sync failed: {err}"),
                            is_error: true,
                        },
                    });
                    cx.notify();
                });
                if ok {
                    // best-effort: refresh knowledge sources list after sync.
                    let _ = entity.update(cx, |conn, cx| conn.load_knowledge_data(cx));
                }
            });
        })
        .detach();
    }

    /// Dismisses a learning proposal via `learning.dismiss`.
    pub fn dismiss_learning_proposal(&self, proposal_id: String, cx: &mut Context<Self>) {
        if self.reject_if_read_only("learning.dismiss", cx) {
            return;
        }
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                s.learning_proposals
                    .retain(|p| p.proposal_id != proposal_id);
                s.status_notice = Some(StatusNotice {
                    message: format!("Dismissed proposal `{proposal_id}`"),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let expected_gen = transport.current_generation();
        let store = self.store.clone();
        let pid_clone = proposal_id.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    transport
                        .invoke_for_generation(
                            expected_gen,
                            Method::LearningDismiss,
                            json!(LearningDismissParams {
                                proposal_id,
                                cooldown_ms: None,
                            }),
                        )
                        .await
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(_)) => {
                            s.learning_proposals.retain(|p| p.proposal_id != pid_clone);
                            s.status_notice = Some(StatusNotice {
                                message: format!("Dismissed proposal `{pid_clone}`"),
                                is_error: false,
                            });
                        }
                        Ok(Err(err)) => {
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Fetches merge queue status via `merge_queue.status`.
    pub fn load_merge_queue(&self, cx: &mut Context<Self>) {
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke(
                            Method::MergeQueueStatus,
                            json!(MergeQueueStatusParams::default()),
                        )
                        .await?;
                    serde_json::from_value::<MergeQueueStatusView>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(mq)) => s.merge_queue = Some(mq),
                        Ok(Err(err)) => {
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Executes a merge queue item lifecycle action (`pause`, `resume`, `evict`).
    pub fn merge_queue_action(&self, method: Method, item_id: String, cx: &mut Context<Self>) {
        if self.reject_if_read_only(method.name(), cx) {
            return;
        }
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                s.status_notice = Some(StatusNotice {
                    message: format!("Preview `{}` on queue item `{item_id}`", method.name()),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        let params = if method == Method::MergeQueueEvict {
            json!(MergeQueueEvictParams {
                item_id,
                reason: "evicted from desktop workstation".to_string(),
            })
        } else {
            json!(MergeQueueItemIdParams { item_id })
        };
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let expected_gen = transport.current_generation();
        let store = self.store.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    transport
                        .invoke_for_generation(expected_gen, method, params)
                        .await
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                let mut ok = false;
                store.update(cx, |s, cx| {
                    s.status_notice = Some(match res {
                        Ok(Ok(_)) => {
                            ok = true;
                            StatusNotice {
                                message: format!("Completed {}", method.name()),
                                is_error: false,
                            }
                        }
                        Ok(Err(err)) => StatusNotice {
                            message: err.to_string(),
                            is_error: true,
                        },
                        Err(err) => StatusNotice {
                            message: format!("merge queue action failed: {err}"),
                            is_error: true,
                        },
                    });
                    cx.notify();
                });
                if ok {
                    // best-effort: reload queue snapshot after mutation.
                    let _ = entity.update(cx, |conn, cx| conn.load_merge_queue(cx));
                }
            });
        })
        .detach();
    }

    /// Fetches multi-repository initiatives via `initiative.list`.
    pub fn load_initiatives(&self, cx: &mut Context<Self>) {
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport.invoke(Method::InitiativeList, json!({})).await?;
                    serde_json::from_value::<InitiativeListResult>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(list)) => s.initiatives = list.initiatives,
                        Ok(Err(err)) => {
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Executes an initiative lifecycle action (`initiative.abort` / `initiative.resume`).
    pub fn initiative_action(&self, method: Method, id: String, cx: &mut Context<Self>) {
        if self.reject_if_read_only(method.name(), cx) {
            return;
        }
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                s.status_notice = Some(StatusNotice {
                    message: format!("Preview `{}` on initiative `{id}`", method.name()),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let expected_gen = transport.current_generation();
        let store = self.store.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    transport
                        .invoke_for_generation(
                            expected_gen,
                            method,
                            json!(InitiativeIdParams { id }),
                        )
                        .await
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                let mut ok = false;
                store.update(cx, |s, cx| {
                    s.status_notice = Some(match res {
                        Ok(Ok(_)) => {
                            ok = true;
                            StatusNotice {
                                message: format!("Completed {}", method.name()),
                                is_error: false,
                            }
                        }
                        Ok(Err(err)) => StatusNotice {
                            message: err.to_string(),
                            is_error: true,
                        },
                        Err(err) => StatusNotice {
                            message: format!("initiative action failed: {err}"),
                            is_error: true,
                        },
                    });
                    cx.notify();
                });
                if ok {
                    // best-effort: refresh initiative list after mutation.
                    let _ = entity.update(cx, |conn, cx| conn.load_initiatives(cx));
                }
            });
        })
        .detach();
    }

    /// Loads installed project and (on local daemons) global workflow packs via `pack.list`.
    pub fn load_packs(&self, cx: &mut Context<Self>) {
        let is_remote = self.store.read(cx).active_daemon.is_remote;
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let project_res = transport
                        .invoke(
                            Method::PackList,
                            json!(PackParams {
                                global: false,
                                ..PackParams::default()
                            }),
                        )
                        .await
                        .and_then(|val| {
                            serde_json::from_value::<Page<PackSummary>>(val).map_err(|e| {
                                ProtocolError::new(
                                    ErrorCode::Internal,
                                    Some("decode"),
                                    e.to_string(),
                                )
                            })
                        });
                    let global_res = if is_remote || transport.current_generation() != req_epoch {
                        None
                    } else {
                        Some(
                            transport
                                .invoke(
                                    Method::PackList,
                                    json!(PackParams {
                                        global: true,
                                        ..PackParams::default()
                                    }),
                                )
                                .await
                                .and_then(|val| {
                                    serde_json::from_value::<Page<PackSummary>>(val).map_err(|e| {
                                        ProtocolError::new(
                                            ErrorCode::Internal,
                                            Some("decode"),
                                            e.to_string(),
                                        )
                                    })
                                }),
                        )
                    };
                    (project_res, global_res)
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    if let Ok((project_res, global_res)) = res {
                        match project_res {
                            Ok(page) => s.packs = page.items,
                            Err(err) => {
                                s.status_notice = Some(StatusNotice {
                                    message: err.to_string(),
                                    is_error: true,
                                });
                            }
                        }
                        match global_res {
                            Some(Ok(page)) => s.global_packs = page.items,
                            Some(Err(err)) => {
                                s.status_notice = Some(StatusNotice {
                                    message: err.to_string(),
                                    is_error: true,
                                });
                            }
                            None => s.global_packs.clear(),
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Probes how `provider` would launch on the daemon's machine (`provider.probe`) and keeps the
    /// typed answer for the provider's card; no turn is sent.
    pub fn probe_provider(&self, provider: String, cx: &mut Context<Self>) {
        self.launch_probe(provider, None, false, cx);
    }

    /// A paid turn only follows the explicit second action in the launch sheet.
    pub(crate) fn probe_start_provider(
        &self,
        provider: String,
        turn: bool,
        cx: &mut Context<Self>,
    ) {
        let s = self.store.read(cx);
        let Some(report) = s.start_settled_report() else {
            return;
        };
        if s.active_daemon.is_preview
            || !s
                .connected_role
                .is_some_and(|r| r.can_invoke(Method::ProviderProbe))
            || !s.start_form_takes_edits()
            || !s.start_target_matches(report)
            || s.start_run_asked.as_ref() != Some(&s.start_run_request_for(&report.workflow))
            || matches!(s.start_probe, Some((_, ProviderProbe::Running)))
            || !report
                .execution
                .choices
                .iter()
                .any(|r| r.provider == provider && r.blocked.is_none())
        {
            return;
        }
        self.launch_probe(provider, Some(s.start_destination()), turn, cx);
    }

    fn launch_probe(
        &self,
        provider: String,
        destination: Option<crate::workspace::StartDestination>,
        turn: bool,
        cx: &mut Context<Self>,
    ) {
        let preflight = self.preflight_seq.clone();
        let seq = preflight.load(Ordering::Acquire);
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        store.update(cx, |s, cx| {
            if destination.is_some() {
                s.start_probe = Some((provider.clone(), ProviderProbe::Running));
            } else {
                s.provider_probes
                    .insert(provider.clone(), ProviderProbe::Running);
            }
            cx.notify();
        });
        let params = json!(ProviderProbeParams {
            provider: provider.clone(),
            project: destination.as_ref().and_then(|d| d.project.clone()),
            loads: None,
            turn,
        });
        let generation = transport.current_generation();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    transport
                        .invoke_for_generation(generation, Method::ProviderProbe, params)
                        .await
                        .and_then(|val| {
                            serde_json::from_value::<ProviderProbeResult>(val).map_err(|e| {
                                ProtocolError::new(
                                    ErrorCode::Internal,
                                    Some("decode"),
                                    e.to_string(),
                                )
                            })
                        })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            let probe = match res {
                Ok(Ok(result)) => ProviderProbe::Answered(Box::new(result)),
                Ok(Err(err)) => ProviderProbe::Failed(err.fix),
                Err(join) => ProviderProbe::Failed(join.to_string()),
            };
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    if let Some(destination) = destination {
                        if preflight.load(Ordering::Acquire) != seq
                            || destination != s.start_destination()
                        {
                            return;
                        }
                        s.start_probe = Some((provider, probe));
                    } else {
                        s.provider_probes.insert(provider, probe);
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Loads configured provider CLI statuses (`provider.status`) and truthful model catalogs
    /// (`provider.models`).
    pub fn load_providers(&self, cx: &mut Context<Self>) {
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let status_res = transport
                        .invoke(Method::ProviderStatus, json!({}))
                        .await
                        .and_then(|val| {
                            serde_json::from_value::<Vec<ProviderStatusView>>(val).map_err(|e| {
                                ProtocolError::new(
                                    ErrorCode::Internal,
                                    Some("decode"),
                                    e.to_string(),
                                )
                            })
                        });
                    let models_res = transport
                        .invoke(Method::ProviderModels, json!({}))
                        .await
                        .and_then(|val| {
                            serde_json::from_value::<Vec<ProviderModelCatalogView>>(val).map_err(
                                |e| {
                                    ProtocolError::new(
                                        ErrorCode::Internal,
                                        Some("decode"),
                                        e.to_string(),
                                    )
                                },
                            )
                        });
                    (status_res, models_res)
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    if let Ok((status_res, models_res)) = res {
                        match status_res {
                            Ok(list) => s.providers = list,
                            Err(err) => {
                                s.status_notice = Some(StatusNotice {
                                    message: err.to_string(),
                                    is_error: true,
                                });
                            }
                        }
                        match models_res {
                            Ok(catalogs) => s.provider_models = catalogs,
                            Err(err) => {
                                s.status_notice = Some(StatusNotice {
                                    message: err.to_string(),
                                    is_error: true,
                                });
                            }
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }
}

/// A save acknowledges the write without a revision. Only adopt the revision
/// from a read of the exact same source, since a second writer can race that read.
async fn save_checked_layer(
    transport: &dyn DesktopTransport,
    generation: u64,
    layer: ConfigSaveParams,
) -> Result<Option<String>, ProtocolError> {
    let check = transport
        .invoke_for_generation(
            generation,
            Method::ConfigCheck,
            json!(yunta_protocol::methods::ConfigCheckParams {
                path: None,
                source: Some(layer.source.clone()),
                scope: Some(layer.scope.clone()),
                project: layer.project.clone()
            }),
        )
        .await?;
    let check = serde_json::from_value::<WorkflowCheckView>(check)
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string()))?;
    if !check.ok {
        let message = check
            .diagnostics
            .first()
            .map(|d| {
                format!(
                    "{}{}  {}",
                    d.line.map(|n| format!("Line {n} · ")).unwrap_or_default(),
                    d.message,
                    d.fix
                )
            })
            .unwrap_or_else(|| "Check this configuration layer and try again.".to_string());
        return Err(ProtocolError::invalid("config_check", message));
    }
    transport
        .invoke_for_generation(generation, Method::ConfigSave, json!(layer))
        .await?;
    let read = transport
        .invoke_for_generation(
            generation,
            Method::ConfigGet,
            json!(ConfigGetParams {
                scope: Some(layer.scope.clone()),
                project: layer.project
            }),
        )
        .await;
    Ok(
        match read
            .ok()
            .and_then(|v| serde_json::from_value::<ConfigGetResult>(v).ok())
        {
            Some(ConfigGetResult::Source(s))
                if s.scope == layer.scope && s.source == layer.source =>
            {
                s.revision
            }
            _ => None,
        },
    )
}

/// The report the offline preview answers every Start Run check with: a readiness report with
/// no issue, since no engine runs to judge the form.
fn preview_readiness_report(s: &DesktopStore, workflow: String) -> PreflightReport {
    PreflightReport {
        outline: Default::default(),
        execution: s
            .config_editors
            .get(&ConfigScope::Project)
            .map(|editor| crate::preview::execution(&editor.saved_source, &workflow))
            .unwrap_or_default(),
        mode: PreflightMode::Readiness,
        target: None,
        workflow,
        base_sha: "4a91c8e".to_string(),
        warnings: Vec::new(),
        issues: Vec::new(),
        project_initialized: true,
        inputs: Vec::new(),
    }
}

fn apply_role_operational_state(store: &mut DesktopStore, role: Option<Role>) {
    if let Some(msg) = role.and_then(read_only_role_notice) {
        store.operational_state = OperationalState::ReadOnly(msg);
    } else if matches!(
        store.operational_state,
        OperationalState::Error(_) | OperationalState::ReadOnly(_) | OperationalState::Loading
    ) {
        store.operational_state = OperationalState::Normal;
    }
    store.revalidate_workspace_and_work_permissions();
}

enum MigrationPlanFetch {
    Loaded(MigrationPlanView),
    RoleDenied(String),
    TransientError(String),
}

fn apply_migration_plan_fetch(store: &mut DesktopStore, fetch: MigrationPlanFetch) {
    match fetch {
        MigrationPlanFetch::Loaded(plan) => {
            store.apply_migration_plan(Some(plan));
        }
        MigrationPlanFetch::RoleDenied(msg) => {
            store.apply_migration_plan(None);
            store.migration_plan_error = Some(msg);
        }
        MigrationPlanFetch::TransientError(msg) => {
            // Preserve the last valid plan and any open confirmation sheet across transient RPC errors.
            store.migration_plan_error = Some(msg);
        }
    }
}

async fn fetch_migration_plan_for_role(
    transport: &dyn DesktopTransport,
    role: Option<Role>,
) -> MigrationPlanFetch {
    if role.is_some_and(|r| !r.can_invoke(Method::MigrationPlan)) {
        return MigrationPlanFetch::RoleDenied(
            "Current role cannot inspect migration plans; ask an administrator to run `yunta migrate --plan`."
                .to_string(),
        );
    }
    match transport
        .invoke(Method::MigrationPlan, json!(MigrationPlanParams::default()))
        .await
    {
        Ok(val) => match serde_json::from_value::<MigrationPlanView>(val) {
            Ok(plan) => MigrationPlanFetch::Loaded(plan),
            Err(err) => {
                MigrationPlanFetch::TransientError(format!("failed decoding migration plan: {err}"))
            }
        },
        Err(err) if err.code == ErrorCode::Forbidden => {
            MigrationPlanFetch::RoleDenied(err.to_string())
        }
        Err(err) => MigrationPlanFetch::TransientError(err.to_string()),
    }
}

enum RefreshOutcome {
    Maintenance {
        daemon_status: Option<DaemonStatusView>,
        reason: String,
        migration_plan: MigrationPlanFetch,
        role: Option<Role>,
        handoff_notice: Option<(u64, String)>,
    },
    Ready {
        runs: Vec<RunView>,
        runs_exhaustive: bool,
        workflows: Vec<WorkflowSummaryView>,
        projects: Vec<String>,
        workspaces: Option<WorkspaceListResult>,
        workspace_access_enabled: Option<bool>,
        project_workflows: Vec<WorkflowSummaryView>,
        daemon_status: Option<DaemonStatusView>,
        migration_plan: MigrationPlanFetch,
        role: Option<Role>,
        handoff_notice: Option<(u64, String)>,
    },
}

enum PumpUpdate {
    Event {
        epoch: u64,
        event: Box<SubscriptionEvent>,
    },
    RunRefreshed {
        epoch: u64,
        run: Box<RunView>,
    },
    ResyncNeeded {
        epoch: u64,
    },
}
