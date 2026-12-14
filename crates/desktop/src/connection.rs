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

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use futures_util::future::BoxFuture;
use gpui::{App, Context, Entity};
use serde_json::{json, Value};
use tokio::sync::broadcast;
use yunta_client::core::ClientCore;
use yunta_client::http::HttpClient;
use yunta_client::ws::WssClient;
use yunta_domain::event::Surface;
use yunta_domain::id::{DecisionId, OptionId, RunId};
use yunta_domain::metrics::MetricsSummaryView;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    ConfigGetParams, ConfigSaveParams, DecisionGetParams, DecisionNoteParams,
    DecisionResolveParams, InitiativeIdParams, InitiativeListResult, KnowledgeSearchParams,
    KnowledgeSearchResult, KnowledgeSourcesResult, KnowledgeSyncParams, LearningDismissParams,
    LearningProposalsResult, MergeQueueEvictParams, MergeQueueItemIdParams, MergeQueueStatusParams,
    MergeQueueStatusView, Method, ProjectParams, Role, RunActionParams, RunDeleteParams,
    RunIdParams, RunListParams, RunRequest, RunResumeParams, SessionMessageParams,
    WorkflowCheckParams, WorkflowGetParams, WorkflowSaveParams, WorkflowSaveResult,
};
use yunta_protocol::rpc::RpcNotification;
use yunta_protocol::views::{
    ConfigGetResult, ConfigSourceView, DaemonStatusView, DecisionView, ExpectedRevision,
    PackSummary, Page, ProviderStatusView, RunView, RunViewSurface, SubscriptionEvent,
    WorkflowCheckView, WorkflowPlace, WorkflowSourceView, WorkflowSummaryView,
};

use crate::workspace::{
    ConfigScope, ConfigScopeEditorState, ConnectionState, DaemonOption, DesktopStore,
    FactorySection, OperationalState, StatusNotice, TabKind, WorkflowEditorState,
};

/// Capacity of the epoch-tagged broadcast bus carrying daemon push notifications.
const DESKTOP_NOTIFICATION_CAPACITY: usize = 256;

/// Sentinel generation indicating stale-daemon handoff has not yet completed for the active target.
#[cfg(unix)]
const UNCHECKED_HANDOFF_GEN: u64 = u64::MAX;

/// Target daemon endpoint selectable at launch or at runtime in the titlebar switcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonTarget {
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
type UnixSlot = Option<(u64, PathBuf, yunta_client::socket::UnixSocketClient)>;

type WssSlot = Option<(u64, String, WssClient)>;

/// Persistent, epoch-fenced desktop transport supporting local Unix sockets (with
/// auto-start) and authenticated remote WSS push subscriptions (with HTTP fallback).
pub struct TargetDesktopTransport {
    active: RwLock<(u64, DaemonTarget)>,
    targets: RwLock<Vec<DaemonTarget>>,
    #[cfg(unix)]
    yunta_bin: Option<PathBuf>,
    #[cfg(unix)]
    auto_spawn_idle_exit: String,
    #[cfg(unix)]
    unix_client: tokio::sync::Mutex<UnixSlot>,
    #[cfg(unix)]
    unix_connect_lock: tokio::sync::Mutex<()>,
    #[cfg(unix)]
    upgrade_checked_gen: AtomicU64,
    wss_client: tokio::sync::Mutex<WssSlot>,
    subscribed_topics: Mutex<BTreeSet<String>>,
    connected_role: RwLock<Option<Role>>,
    handoff_notice: RwLock<Option<(u64, String)>>,
    notifications_tx: broadcast::Sender<EpochNotification>,
    generation: Arc<AtomicU64>,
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
        Self {
            active: RwLock::new((0, target)),
            targets: RwLock::new(available_targets),
            #[cfg(unix)]
            yunta_bin,
            #[cfg(unix)]
            auto_spawn_idle_exit: yunta_client::default_auto_spawn_idle_exit(),
            #[cfg(unix)]
            unix_client: tokio::sync::Mutex::new(None),
            #[cfg(unix)]
            unix_connect_lock: tokio::sync::Mutex::new(()),
            #[cfg(unix)]
            upgrade_checked_gen: AtomicU64::new(UNCHECKED_HANDOFF_GEN),
            wss_client: tokio::sync::Mutex::new(None),
            subscribed_topics: Mutex::new(BTreeSet::new()),
            connected_role: RwLock::new(None),
            handoff_notice: RwLock::new(None),
            notifications_tx,
            generation: Arc::new(AtomicU64::new(0)),
        }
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
        // 1. Fast-path check under short-lived `unix_client` lock.
        {
            let mut slot = self.unix_client.lock().await;
            if self.generation.load(Ordering::Acquire) != expected_gen {
                return Err(Box::new(daemon_switched_err("before connecting")));
            }
            if let Some((slot_gen, existing_path, existing)) = slot.as_ref() {
                if *slot_gen == expected_gen && existing_path == path && !existing.is_closed() {
                    return Ok(existing.clone());
                }
                *slot = None;
            }
        }

        // 2. Coalesce concurrent connect/handoff attempts for the same generation without
        //    blocking `switch_target` (which never acquires `unix_connect_lock`).
        let _connect_guard = self.unix_connect_lock.lock().await;

        // 3. Re-check generation and cached slot after acquiring `unix_connect_lock`.
        {
            let mut slot = self.unix_client.lock().await;
            if self.generation.load(Ordering::Acquire) != expected_gen {
                return Err(Box::new(daemon_switched_err("before connecting")));
            }
            if let Some((slot_gen, existing_path, existing)) = slot.as_ref() {
                if *slot_gen == expected_gen && existing_path == path && !existing.is_closed() {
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
            *slot = Some((expected_gen, path.to_path_buf(), client.clone()));
        }
        Ok(client)
    }

    async fn wss_connection(
        &self,
        expected_gen: u64,
        endpoint: &str,
        token: &str,
    ) -> Result<WssClient, Box<ProtocolError>> {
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

        let client = WssClient::connect(
            endpoint,
            token,
            "yunta-desktop",
            env!("CARGO_PKG_VERSION"),
            Surface::Desktop,
        )
        .await
        .map_err(Box::new)?;

        if self.generation.load(Ordering::Acquire) != expected_gen {
            client.close();
            return Err(Box::new(daemon_switched_err("during remote handshake")));
        }
        if let Ok(mut guard) = self.connected_role.write() {
            *guard = Some(client.server_info().role);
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
            // best-effort: restore subscribed topics over WSS.
            let _ = client.subscribe(&topic, None).await;
        }

        *slot = Some((expected_gen, endpoint.to_string(), client.clone()));
        Ok(client)
    }
}

fn daemon_switched_err(stage: &str) -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Unavailable,
        Some("daemon_switched"),
        format!("daemon target switched {stage}"),
    )
}

impl DesktopTransport for TargetDesktopTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> BoxFuture<'a, Result<Value, ProtocolError>> {
        Box::pin(async move {
            let (expected_gen, target) = self.active_snapshot();
            match target {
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
                                && yunta_client::socket::should_retry_on_reconnect(
                                    method, &err,
                                ) =>
                        {
                            {
                                let mut slot = self.unix_client.lock().await;
                                if slot.as_ref().is_some_and(|(g, _, _)| *g == expected_gen) {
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
                    let mut client = HttpClient::connect(
                        &endpoint,
                        &token,
                        "yunta-desktop",
                        env!("CARGO_PKG_VERSION"),
                        Surface::Desktop,
                    )
                    .await?;
                    if self.generation.load(Ordering::Acquire) != expected_gen {
                        return Err(daemon_switched_err("during HTTP handshake"));
                    }
                    client.call_raw(method.name(), params).await
                }
            }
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
                DaemonTarget::OfflinePreview => Ok(()),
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
            if let Some((_, _, client)) = self
                .unix_client
                .lock()
                .await
                .as_ref()
                .filter(|(g, _, _)| *g == expected_gen)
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
            Ok((next_gen, opt))
        })
    }
}

/// Shared GPUI entity managing one multiplexed daemon connection and subscription pump
/// across all open desktop windows.
pub struct DaemonConnection {
    transport: Arc<dyn DesktopTransport>,
    runtime: tokio::runtime::Handle,
    store: Entity<DesktopStore>,
    epoch: Arc<AtomicU64>,
    watched_run: Arc<Mutex<Option<String>>>,
    loading_decisions: Arc<Mutex<BTreeSet<DecisionId>>>,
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
            watched_run: Arc::new(Mutex::new(None)),
            loading_decisions: Arc::new(Mutex::new(BTreeSet::new())),
        };
        conn.start_subscription_pump(cx);
        if !conn.store.read(cx).active_daemon.is_preview {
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
                match rx.recv().await {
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
                        let Some(event) =
                            SubscriptionEvent::from_notification(&tagged.notification)
                        else {
                            continue;
                        };
                        if let SubscriptionEvent::RunChanged { ref change, .. } = event {
                            let gap = core.record_revision(change.run_id.as_str(), change.revision);
                            if gap {
                                if let Ok(val) = transport
                                    .invoke(
                                        Method::RunGet,
                                        json!(RunIdParams {
                                            run_id: change.run_id.clone()
                                        }),
                                    )
                                    .await
                                {
                                    if epoch_ref.load(Ordering::Acquire) != cur_epoch {
                                        continue;
                                    }
                                    if let Ok(fresh) = serde_json::from_value::<RunView>(val) {
                                        // best-effort: realign revision tracker after gap resync.
                                        let _ =
                                            core.record_revision(fresh.id.as_str(), fresh.revision);
                                        // best-effort: UI receiver drops on window shutdown.
                                        let _ = tx_ui.send(PumpUpdate::RunRefreshed {
                                            epoch: cur_epoch,
                                            run: Box::new(fresh),
                                        });
                                        continue;
                                    }
                                }
                            }
                            if epoch_ref.load(Ordering::Acquire) != cur_epoch {
                                continue;
                            }
                        }
                        // best-effort: UI receiver drops on window shutdown.
                        let _ = tx_ui.send(PumpUpdate::Event {
                            epoch: cur_epoch,
                            event: Box::new(event),
                        });
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let cur_epoch = epoch_ref.load(Ordering::Acquire);
                        if let Ok(val) = transport
                            .invoke(
                                Method::RunList,
                                json!(RunListParams {
                                    cursor: None,
                                    limit: None,
                                    all: true,
                                }),
                            )
                            .await
                        {
                            if epoch_ref.load(Ordering::Acquire) == cur_epoch {
                                if let Ok(page) = serde_json::from_value::<Page<RunView>>(val) {
                                    // best-effort: UI receiver drops on window shutdown.
                                    let _ = tx_ui.send(PumpUpdate::RunsSnapshot {
                                        epoch: cur_epoch,
                                        runs: page.items,
                                    });
                                }
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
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
                    store.update(cx, |s, cx| {
                        match update {
                            PumpUpdate::Event { epoch, event } if epoch == active_epoch => {
                                if matches!(*event, SubscriptionEvent::MergeQueueChanged { .. }) {
                                    refresh_mq = true;
                                } else if matches!(
                                    *event,
                                    SubscriptionEvent::InitiativesChanged { .. }
                                ) {
                                    refresh_init = true;
                                }
                                s.apply_subscription_event(*event);
                            }
                            PumpUpdate::RunRefreshed { epoch, run } if epoch == active_epoch => {
                                s.apply_run_update(*run);
                            }
                            PumpUpdate::RunsSnapshot { epoch, runs } if epoch == active_epoch => {
                                s.apply_runs_snapshot(runs);
                            }
                            _ => return,
                        }
                        applied = true;
                        cx.notify();
                    });
                    if applied {
                        // best-effort: auto-load newly active waiting decision or voice stream.
                        let _ = entity.update(cx, |conn, cx| {
                            conn.sync_active_session_data(cx);
                            if refresh_mq {
                                conn.load_merge_queue(cx);
                            }
                            if refresh_init {
                                conn.load_initiatives(cx);
                            }
                        });
                    }
                });
            }
        })
        .detach();
    }

    /// Refreshes projects, runs, workflows, daemon status, and attaches global push topics.
    pub fn refresh_all(&self, cx: &mut Context<Self>) {
        if self.store.read(cx).active_daemon.is_preview {
            return;
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();

        cx.spawn(async move |entity, cx| {
            let started = Instant::now();
            let result = runtime
                .spawn(async move {
                    let runs_val = transport
                        .invoke(
                            Method::RunList,
                            json!(RunListParams {
                                cursor: None,
                                limit: None,
                                all: true,
                            }),
                        )
                        .await?;
                    let runs: Page<RunView> = serde_json::from_value(runs_val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })?;

                    let workflows = transport
                        .invoke(Method::WorkflowList, json!({}))
                        .await
                        .ok()
                        .and_then(|v| serde_json::from_value::<Page<WorkflowSummaryView>>(v).ok())
                        .map(|p| p.items)
                        .unwrap_or_default();

                    let projects = transport
                        .invoke(Method::ProjectList, json!({}))
                        .await
                        .ok()
                        .and_then(|v| serde_json::from_value::<Page<String>>(v).ok())
                        .map(|p| p.items)
                        .unwrap_or_default();

                    let daemon_status = transport
                        .invoke(Method::DaemonStatus, json!({}))
                        .await
                        .ok()
                        .and_then(|v| serde_json::from_value::<DaemonStatusView>(v).ok());

                    // best-effort: attach global push streams once connected.
                    let _ = transport.subscribe("runs", None).await;
                    // best-effort: attach global decision push stream.
                    let _ = transport.subscribe("decisions", None).await;
                    // best-effort: attach merge queue push stream.
                    let _ = transport.subscribe("merge_queue", None).await;
                    // best-effort: attach initiatives push stream.
                    let _ = transport.subscribe("initiatives", None).await;
                    let role = transport.connected_role();
                    let handoff_notice = transport.handoff_notice();

                    Ok::<_, ProtocolError>((
                        runs.items,
                        workflows,
                        projects,
                        daemon_status,
                        role,
                        handoff_notice,
                    ))
                })
                .await;

            let latency = started.elapsed().as_millis() as u64;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                let mut synced = false;
                store.update(cx, |s, cx| match result {
                    Ok(Ok((runs, workflows, projects, status, role, handoff_notice))) => {
                        s.connection_state = ConnectionState::Connected;
                        s.latency_ms = Some(latency);
                        s.daemon_status = status;
                        s.workflows = workflows;
                        s.apply_projects_list(projects);
                        if matches!(role, Some(Role::Viewer)) {
                            s.operational_state = OperationalState::ReadOnly(
                                "Read-only role (viewer): mutations are disabled.".to_string(),
                            );
                        } else if matches!(s.operational_state, OperationalState::Error(_)) {
                            s.operational_state = OperationalState::Normal;
                        }
                        s.apply_runs_snapshot(runs);
                        s.status_notice =
                            handoff_notice
                                .filter(|(g, _)| *g == req_epoch)
                                .map(|(_, message)| StatusNotice {
                                    message,
                                    is_error: false,
                                });
                        synced = true;
                        cx.notify();
                    }
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        s.connection_state = ConnectionState::Disconnected(msg.clone());
                        s.operational_state = OperationalState::Error(msg.clone());
                        s.status_notice = Some(StatusNotice {
                            message: msg,
                            is_error: true,
                        });
                        cx.notify();
                    }
                    Err(join_err) => {
                        let msg = format!("daemon task failed: {join_err}");
                        s.connection_state = ConnectionState::Disconnected(msg.clone());
                        s.operational_state = OperationalState::Error(msg.clone());
                        s.status_notice = Some(StatusNotice {
                            message: msg,
                            is_error: true,
                        });
                        cx.notify();
                    }
                });
                if synced {
                    // best-effort: hydrate active session voice stream and plan decision.
                    let _ = entity.update(cx, |conn, cx| conn.sync_active_session_data(cx));
                }
            });
        })
        .detach();
    }

    /// Synchronizes live subscriptions and on-demand documents (Plan Review decisions,
    /// workflow YAML sources, and factory views) for the active session and tab.
    pub fn sync_active_session_data(&self, cx: &mut Context<Self>) {
        if self.store.read(cx).active_daemon.is_preview {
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
            let factory = match tab_kind {
                Some(TabKind::FactoryView { section }) => Some(*section),
                _ => None,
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

    /// Loads the full [`DecisionView`] for `(run_id, decision_id)` from the daemon.
    pub fn load_decision(&self, run_id: RunId, decision_id: DecisionId, cx: &mut Context<Self>) {
        if self.store.read(cx).active_daemon.is_preview {
            return;
        }
        if let Ok(mut in_flight) = self.loading_decisions.lock() {
            if !in_flight.insert(decision_id.clone()) {
                return;
            }
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        let loading_ref = Arc::clone(&self.loading_decisions);
        let dec_key = decision_id.clone();
        cx.spawn(async move |_entity, cx| {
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
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(dec)) => s.apply_decision_loaded(dec),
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

    fn reject_if_read_only(&self, action: &str, cx: &mut Context<Self>) -> bool {
        if matches!(
            self.store.read(cx).operational_state,
            OperationalState::ReadOnly(_)
        ) {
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

    /// Sends an operator steer message to the active run session via `session.steer`.
    pub fn steer_session(&self, run_id: RunId, message: String, cx: &mut Context<Self>) {
        if message.trim().is_empty() || self.reject_if_read_only("session.steer", cx) {
            return;
        }
        let next_seq = self
            .store
            .read(cx)
            .voice_streams
            .get(&run_id)
            .and_then(|v| v.last().map(|e| e.seq + 1))
            .unwrap_or(1);
        self.store.update(cx, |s, cx| {
            s.append_voice_entry(
                run_id.clone(),
                crate::workspace::VoiceEntry::steer(next_seq, message.clone()),
            );
            s.set_steer_draft(String::new());
            cx.notify();
        });
        if self.store.read(cx).active_daemon.is_preview {
            return;
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    transport
                        .invoke(
                            Method::SessionSteer,
                            json!(SessionMessageParams {
                                run_id,
                                session_id: None,
                                message: Some(message),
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
                    match res {
                        Ok(Ok(val)) => {
                            if let Ok(updated_dec) = serde_json::from_value::<DecisionView>(val) {
                                s.apply_decision_loaded(updated_dec);
                            } else {
                                s.invalidate_review_arm();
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

    /// Interrupts the active run's live session via `session.interrupt`.
    pub fn interrupt_session(&self, run_id: RunId, cx: &mut Context<Self>) {
        if self.reject_if_read_only("session.interrupt", cx) {
            return;
        }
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
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    transport
                        .invoke(
                            Method::SessionInterrupt,
                            json!(SessionMessageParams {
                                run_id,
                                session_id: None,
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
        if self.reject_if_read_only(method.name(), cx) {
            return;
        }
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                s.status_notice = Some(StatusNotice {
                    message: format!(
                        "Preview action `{}` on r/{}",
                        method.name(),
                        run_id.short_id()
                    ),
                    is_error: false,
                });
                cx.notify();
            });
            return;
        }
        let params = match method {
            Method::RunResume => json!(RunResumeParams {
                run_id,
                grant_tokens: None,
                runner_override: None,
                delegated_actor: None,
            }),
            Method::RunDelete => json!(RunDeleteParams {
                run_id,
                force: false,
            }),
            _ => json!(RunActionParams {
                run_id,
                delegated_actor: None,
            }),
        };
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move { transport.invoke(method, params).await })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(val)) => {
                            if let Ok(updated) = serde_json::from_value::<RunView>(val) {
                                s.apply_run_update(updated);
                            }
                            s.status_notice = Some(StatusNotice {
                                message: format!("Completed {}", method.name()),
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
                s.open_decisions.remove(&run_id);
                if let Some(dec) = s.loaded_decisions.get_mut(&decision_id) {
                    dec.open = false;
                    dec.resolved_option = Some(option.clone());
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
                s.status_notice = Some(StatusNotice {
                    message: format!("Signed `{option}` on r/{}", run_id.short_id()),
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
        let store = self.store.clone();
        let opt_clone = option.clone();
        let dec_id_clone = decision_id.clone();
        let opt_label = option.to_string();
        let short = run_id.short_id().to_string();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    transport
                        .invoke(
                            Method::DecisionResolve,
                            json!(DecisionResolveParams {
                                run_id,
                                decision_id,
                                option,
                                text,
                                answers,
                                delegated_actor: None,
                                expected_revision,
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
                        Ok(Ok(val)) => {
                            s.disarm_confirmation();
                            if let Some(dec) = s.loaded_decisions.get_mut(&dec_id_clone) {
                                dec.open = false;
                                dec.resolved_option = Some(opt_clone);
                            }
                            if let Ok(updated) = serde_json::from_value::<RunView>(val) {
                                s.apply_run_update(updated);
                            }
                            s.status_notice = Some(StatusNotice {
                                message: format!("Signed `{opt_label}` on r/{short}"),
                                is_error: false,
                            });
                        }
                        Ok(Err(err)) => {
                            s.cancel_submit_confirmation();
                            s.status_notice = Some(StatusNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                        Err(_) => {
                            s.cancel_submit_confirmation();
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Attaches a note to a decision via `decision.note`.
    pub fn add_decision_note(&self, params: DecisionNoteParams, cx: &mut Context<Self>) {
        if self.reject_if_read_only("decision.note", cx) {
            return;
        }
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
                s.invalidate_review_arm();
                cx.notify();
            });
            return;
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move { transport.invoke(Method::DecisionNote, json!(params)).await })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(val)) => {
                            if let Ok(updated_dec) = serde_json::from_value::<DecisionView>(val) {
                                s.apply_decision_loaded(updated_dec);
                            } else {
                                s.invalidate_review_arm();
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
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        let name_clone = name.clone();
        let path_clone = path_str.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    transport
                        .invoke(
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

    /// Starts a new run via `run.start`.
    pub fn start_run(&self, workflow: String, request: String, cx: &mut Context<Self>) {
        if self.reject_if_read_only("run.start", cx) {
            return;
        }
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
                s.status_notice = Some(StatusNotice {
                    message: format!("Preview mode: connect to a daemon to start `{workflow}`"),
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
        let store = self.store.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke(
                            Method::RunStart,
                            json!(RunRequest {
                                workflow,
                                request: Some(request),
                                ..RunRequest::default()
                            }),
                        )
                        .await?;
                    serde_json::from_value::<RunView>(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    })
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                let mut started_ok = false;
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(run)) => {
                            let id_s = run.id.as_str().to_string();
                            s.apply_run_update(run);
                            s.switch_session(&id_s);
                            started_ok = true;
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
                if started_ok {
                    // best-effort: watch the newly started run immediately.
                    let _ = entity.update(cx, |conn, cx| conn.sync_active_session_data(cx));
                }
            });
        })
        .detach();
    }

    /// Switches to another daemon target at runtime with strict epoch fencing, closing
    /// stale tear-off windows and immediately disarming any armed confirmation before the
    /// transport switch begins.
    pub fn switch_daemon(&self, target_id: String, cx: &mut Context<Self>) {
        // Immediately disarm any pending confirmation synchronously so a confirmation armed
        // against the previous daemon can never submit while switch_target is in flight.
        self.store.update(cx, |s, cx| {
            s.invalidate_review_arm();
            s.daemon_popover_open = false;
            cx.notify();
        });
        let transport = Arc::clone(&self.transport);
        let transport_check = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let watched = Arc::clone(&self.watched_run);
        let loading_ref = Arc::clone(&self.loading_decisions);
        let store = self.store.clone();

        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move { transport.switch_target(&target_id).await })
                .await;

            if let Ok(Ok((new_gen, opt))) = res {
                // Guard against overlapping daemon switches completing out of order:
                // only commit if this generation is still the latest active transport epoch.
                if new_gen != transport_check.current_generation() {
                    return;
                }
                let prev = epoch_ref.fetch_max(new_gen, Ordering::AcqRel);
                if prev > new_gen {
                    return;
                }
                if let Ok(mut g) = watched.lock() {
                    *g = None;
                }
                if let Ok(mut g) = loading_ref.lock() {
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
                    if !opt.is_preview {
                        // best-effort: refresh newly selected daemon state.
                        let _ = entity.update(cx, |conn, cx| conn.refresh_all(cx));
                    }
                });
            } else if let Ok(Err(err)) = res {
                // best-effort: UI context may be closing during shutdown.
                cx.update(|cx: &mut App| {
                    store.update(cx, |s, cx| {
                        s.status_notice = Some(StatusNotice {
                            message: err.to_string(),
                            is_error: true,
                        });
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }

    /// Opens a local worktree file in `$VISUAL` / `$EDITOR` (reusing `yunta-client`) off the UI thread.
    pub fn open_local_file(&self, path: PathBuf, line: Option<u32>, cx: &mut Context<Self>) {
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
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn_blocking(move || transport.open_local_file(&path, line))
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    s.status_notice = Some(match res {
                        Ok(Ok(msg)) => StatusNotice {
                            message: msg,
                            is_error: false,
                        },
                        Ok(Err(err)) => StatusNotice {
                            message: err.to_string(),
                            is_error: true,
                        },
                        Err(err) => StatusNotice {
                            message: format!("editor handoff failed: {err}"),
                            is_error: true,
                        },
                    });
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
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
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
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(view)) => {
                            s.workflow_editors
                                .insert(wf_key, WorkflowEditorState::from_source_view(view));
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
                                ed.check_view = Some(check);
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
        let store = self.store.clone();
        let wf_key = name.clone();
        let saved_copy = source.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport
                        .invoke(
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
            });
        })
        .detach();
    }

    /// Loads one configuration layer (`Person`, `Project`, or `Organization`) via `config.get`.
    pub fn load_config_scope(&self, scope: ConfigScope, cx: &mut Context<Self>) {
        if self.store.read(cx).active_daemon.is_preview {
            return;
        }
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res: Result<Result<ConfigSourceView, ProtocolError>, _> = runtime
                .spawn(async move {
                    let params = if scope == ConfigScope::Organization {
                        json!(ConfigGetParams { scope: None })
                    } else {
                        json!(ConfigGetParams {
                            scope: Some(scope.api_scope().to_string()),
                        })
                    };
                    let val = transport.invoke(Method::ConfigGet, params).await?;
                    let view = match serde_json::from_value::<ConfigGetResult>(val.clone()) {
                        Ok(ConfigGetResult::Source(src)) => src,
                        Ok(ConfigGetResult::Resolved(cfg)) => ConfigSourceView {
                            scope: scope.api_scope().to_string(),
                            source: serde_json::to_string_pretty(&cfg).unwrap_or_default(),
                            revision: None,
                        },
                        Err(_) => ConfigSourceView {
                            scope: scope.api_scope().to_string(),
                            source: serde_json::to_string_pretty(&val).unwrap_or_default(),
                            revision: None,
                        },
                    };
                    Ok::<ConfigSourceView, ProtocolError>(view)
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(view)) => {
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
            });
        })
        .detach();
    }

    /// Saves an editable configuration layer (`Person` or `Project`) via CAS `config.save`.
    pub fn save_config_scope(
        &self,
        scope: ConfigScope,
        source: String,
        expected: ExpectedRevision,
        cx: &mut Context<Self>,
    ) {
        if scope == ConfigScope::Organization || self.reject_if_read_only("config.save", cx) {
            return;
        }
        if self.store.read(cx).active_daemon.is_preview {
            self.store.update(cx, |s, cx| {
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
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        let saved_copy = source.clone();
        cx.spawn(async move |_entity, cx| {
            let res: Result<Result<Option<String>, ProtocolError>, _> = runtime
                .spawn(async move {
                    transport
                        .invoke(
                            Method::ConfigSave,
                            json!(ConfigSaveParams {
                                scope: scope.api_scope().to_string(),
                                source,
                                expected,
                            }),
                        )
                        .await?;
                    // `config.save` returns `AckResult` without a revision hash; immediately
                    // read back the authoritative revision via `config.get` so consecutive saves
                    // never hit stale CAS revisions.
                    let refreshed_rev = transport
                        .invoke(
                            Method::ConfigGet,
                            json!(ConfigGetParams {
                                scope: Some(scope.api_scope().to_string()),
                            }),
                        )
                        .await
                        .ok()
                        .and_then(|v| serde_json::from_value::<ConfigGetResult>(v).ok())
                        .and_then(|r| match r {
                            ConfigGetResult::Source(s) => s.revision,
                            ConfigGetResult::Resolved(_) => None,
                        });
                    Ok(refreshed_rev)
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            cx.update(|cx: &mut App| {
                store.update(cx, |s, cx| {
                    match res {
                        Ok(Ok(new_rev)) => {
                            if let Some(ed) = s.config_editors.get_mut(&scope) {
                                ed.saved_source = saved_copy;
                                if new_rev.is_some() {
                                    ed.revision = new_rev;
                                }
                                ed.conflict_notice = None;
                                ed.conflict_found_revision = None;
                            }
                            s.status_notice = Some(StatusNotice {
                                message: format!("Saved {} settings", scope.label()),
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
                                if let Some(ed) = s.config_editors.get_mut(&scope) {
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
            });
        })
        .detach();
    }

    /// Hydrates live daemon data for an on-demand factory view (`Work`, `Health`,
    /// `Knowledge`, `Settings`, `Packs`, or `Providers`).
    pub fn hydrate_factory_section(&self, section: FactorySection, cx: &mut Context<Self>) {
        if self.store.read(cx).active_daemon.is_preview {
            return;
        }
        match section {
            FactorySection::Work => {
                self.load_merge_queue(cx);
                self.load_initiatives(cx);
            }
            FactorySection::Health => self.load_health_metrics(cx),
            FactorySection::Knowledge => self.load_knowledge_data(cx),
            FactorySection::Settings => {
                let active = self.store.read(cx).active_settings_scope;
                self.load_config_scope(active, cx);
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
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let src_val = transport.invoke(Method::KnowledgeSources, json!({})).await;
                    let prop_val = transport.invoke(Method::LearningProposals, json!({})).await;
                    let sources = src_val
                        .ok()
                        .and_then(|v| serde_json::from_value::<KnowledgeSourcesResult>(v).ok())
                        .map(|r| r.sources)
                        .unwrap_or_default();
                    let proposals = prop_val
                        .ok()
                        .and_then(|v| serde_json::from_value::<LearningProposalsResult>(v).ok())
                        .map(|r| r.proposals)
                        .unwrap_or_default();
                    (sources, proposals)
                })
                .await;
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            if let Ok((sources, proposals)) = res {
                cx.update(|cx: &mut App| {
                    store.update(cx, |s, cx| {
                        s.knowledge_sources = sources;
                        s.learning_proposals = proposals;
                        cx.notify();
                    });
                });
            }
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
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    transport
                        .invoke(
                            Method::KnowledgeSync,
                            json!(KnowledgeSyncParams { source_id }),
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
        let store = self.store.clone();
        let pid_clone = proposal_id.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    transport
                        .invoke(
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
        let store = self.store.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move { transport.invoke(method, params).await })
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
        let store = self.store.clone();
        cx.spawn(async move |entity, cx| {
            let res = runtime
                .spawn(async move {
                    transport
                        .invoke(method, json!(InitiativeIdParams { id }))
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

    /// Loads installed workflow packs via `pack.list`.
    pub fn load_packs(&self, cx: &mut Context<Self>) {
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport.invoke(Method::PackList, json!({})).await?;
                    serde_json::from_value::<Page<PackSummary>>(val).map_err(|e| {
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
                        Ok(Ok(page)) => s.packs = page.items,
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

    /// Loads configured provider CLI statuses via `provider.status`.
    pub fn load_providers(&self, cx: &mut Context<Self>) {
        let transport = Arc::clone(&self.transport);
        let runtime = self.runtime.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        let req_epoch = epoch_ref.load(Ordering::Acquire);
        let store = self.store.clone();
        cx.spawn(async move |_entity, cx| {
            let res = runtime
                .spawn(async move {
                    let val = transport.invoke(Method::ProviderStatus, json!({})).await?;
                    serde_json::from_value::<Vec<ProviderStatusView>>(val).map_err(|e| {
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
                        Ok(Ok(list)) => s.providers = list,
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
    RunsSnapshot {
        epoch: u64,
        runs: Vec<RunView>,
    },
}
