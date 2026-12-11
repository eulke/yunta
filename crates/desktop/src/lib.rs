//! Thin native desktop host mounting [`yunta_ui::app::YuntaApp`] over [`surco_desktop::run`].
//!
//! Configures native command-chord menus, non-destructive system tray state
//! (always routing to evidence review rather than 1-click approval), persisted
//! window geometry, local `$EDITOR` file handoff, live push subscriptions, and
//! runtime multi-daemon switching (auto-starting local Unix socket on Unix,
//! cross-platform HTTP on all platforms).

use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use surco_core::{Key, Mailbox, Mark, Mods, Performs, Route, Stroke};
use surco_desktop::{Menu, MenuItem, Tray, TrayAction, TrayItem, Window, WindowGeometry};
use tokio::sync::broadcast;
use yunta_client::core::ClientCore;
use yunta_client::http::HttpClient;
use yunta_domain::event::Surface;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::Method;
use yunta_protocol::rpc::RpcNotification;
use yunta_protocol::views::{RunView, RunViewSurface};
use yunta_ui::app::YuntaApp;
use yunta_ui::desktop_state::{DesktopContinuityState, DesktopDaemonOption};
use yunta_ui::intent::{decode_push_notification, Effect, News, PushOutcome};

/// Capacity of the desktop transport's broadcast channel for server-pushed notifications.
const DESKTOP_NOTIFICATION_CAPACITY: usize = 256;

/// Minimum valid persisted desktop window width in logical points (`320.0`).
const MIN_WINDOW_WIDTH: f32 = 320.0;

/// Minimum valid persisted desktop window height in logical points (`240.0`).
const MIN_WINDOW_HEIGHT: f32 = 240.0;

/// Primary menu shortcut modifier (`Cmd` on macOS, `Ctrl` on Linux and Windows).
#[cfg(target_os = "macos")]
pub const PRIMARY_MENU_MOD: Mods = Mods::CMD;

/// Primary menu shortcut modifier (`Cmd` on macOS, `Ctrl` on Linux and Windows).
#[cfg(not(target_os = "macos"))]
pub const PRIMARY_MENU_MOD: Mods = Mods::CTRL;

/// Target daemon connection selected in the desktop multi-daemon selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonTarget {
    /// Offline preview mode backed by seeded sample data when `--preview` is passed explicitly.
    OfflinePreview,
    /// Local Unix-domain socket daemon (macOS and Linux) with optional on-demand auto-start.
    #[cfg(unix)]
    LocalSocket {
        path: PathBuf,
        label: String,
        auto_start: bool,
    },
    /// Cross-platform remote HTTP team server (macOS, Linux, Windows).
    RemoteHttp {
        endpoint: String,
        token: String,
        label: String,
    },
}

impl DaemonTarget {
    /// Stable identifier used by the desktop daemon-switcher popover.
    #[must_use]
    pub fn id(&self) -> String {
        match self {
            Self::OfflinePreview => "preview".to_string(),
            #[cfg(unix)]
            Self::LocalSocket { path, .. } => format!("local:{}", path.display()),
            Self::RemoteHttp { endpoint, .. } => format!("remote:{endpoint}"),
        }
    }

    /// Human-readable label shown in the window title and daemon selector.
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::OfflinePreview => "preview",
            #[cfg(unix)]
            Self::LocalSocket { label, .. } => label.as_str(),
            Self::RemoteHttp { label, .. } => label.as_str(),
        }
    }

    /// Returns `true` when connected to a remote team server.
    #[must_use]
    pub fn is_remote(&self) -> bool {
        matches!(self, Self::RemoteHttp { .. })
    }

    /// Converts this target into a UI [`DesktopDaemonOption`] for the title-bar switcher popover.
    #[must_use]
    pub fn to_option(&self) -> DesktopDaemonOption {
        DesktopDaemonOption {
            id: self.id(),
            label: self.label().to_string(),
            is_remote: self.is_remote(),
        }
    }
}

/// Live system-tray badge and title snapshot updated whenever pending decisions change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTrayState {
    pub pending_decisions: usize,
    pub mark: Mark,
    pub title: String,
    pub tooltip: String,
}

impl LiveTrayState {
    /// Builds a tray state snapshot for `pending_decisions` and window `title`.
    #[must_use]
    pub fn for_pending(pending_decisions: usize, title: impl Into<String>) -> Self {
        let mark = if pending_decisions > 0 {
            Mark::NeedsYou
        } else {
            Mark::Done
        };
        let tooltip = format!("Yunta ({pending_decisions} pending decisions)");
        Self {
            pending_decisions,
            mark,
            title: title.into(),
            tooltip,
        }
    }
}

/// Serializable window geometry persisted between desktop launches.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PersistedWindowGeometry {
    #[serde(default)]
    pub x: Option<f32>,
    #[serde(default)]
    pub y: Option<f32>,
    pub width: f32,
    pub height: f32,
}

impl PersistedWindowGeometry {
    fn is_valid(self) -> bool {
        self.width.is_finite()
            && self.height.is_finite()
            && self.width >= MIN_WINDOW_WIDTH
            && self.height >= MIN_WINDOW_HEIGHT
            && self.x.is_none_or(f32::is_finite)
            && self.y.is_none_or(f32::is_finite)
    }
}

impl From<WindowGeometry> for PersistedWindowGeometry {
    fn from(g: WindowGeometry) -> Self {
        Self {
            x: g.x,
            y: g.y,
            width: g.width,
            height: g.height,
        }
    }
}

impl From<PersistedWindowGeometry> for WindowGeometry {
    fn from(p: PersistedWindowGeometry) -> Self {
        Self {
            x: p.x,
            y: p.y,
            width: p.width,
            height: p.height,
        }
    }
}

/// Default path for persisting native desktop window size and placement across launches.
#[must_use]
pub fn default_geometry_path() -> PathBuf {
    if let Ok(data_dir) = std::env::var("YUNTA_DATA_DIR") {
        if !data_dir.is_empty() {
            return PathBuf::from(data_dir).join("desktop-geometry.json");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home)
                .join(".yunta")
                .join("desktop-geometry.json");
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        if !profile.is_empty() {
            return PathBuf::from(profile)
                .join(".yunta")
                .join("desktop-geometry.json");
        }
    }
    std::env::temp_dir().join("yunta-desktop-geometry.json")
}

/// Loads persisted window geometry from `path`, falling back to default 1280x820 geometry
/// when missing, corrupted, or outside finite minimum bounds (`320x240`).
#[must_use]
pub fn load_window_geometry(path: &Path) -> WindowGeometry {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<PersistedWindowGeometry>(&s).ok())
        .filter(|p| p.is_valid())
        .map(WindowGeometry::from)
        .unwrap_or_default()
}

/// Saves updated window geometry to `path` so subsequent launches reopen at the same size and position.
pub fn save_window_geometry(path: &Path, geometry: WindowGeometry) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let payload = serde_json::to_string_pretty(&PersistedWindowGeometry::from(geometry))
        .unwrap_or_else(|_| "{}".to_string());
    std::fs::write(path, payload)
}

/// Complete launch configuration for `yunta-desktop`.
#[derive(Debug, Clone)]
pub struct DesktopConfig {
    pub target: DaemonTarget,
    pub available_targets: Vec<DaemonTarget>,
    pub geometry_path: Option<PathBuf>,
    pub initial_session: String,
    pub yunta_bin: Option<PathBuf>,
}

impl Default for DesktopConfig {
    fn default() -> Self {
        #[cfg(unix)]
        let target = DaemonTarget::LocalSocket {
            path: yunta_client::socket::default_socket_path(),
            label: "local-daemon".to_string(),
            auto_start: true,
        };
        #[cfg(not(unix))]
        let target = DaemonTarget::OfflinePreview;
        Self {
            available_targets: vec![target.clone()],
            target,
            geometry_path: Some(default_geometry_path()),
            initial_session: "Today".to_string(),
            yunta_bin: None,
        }
    }
}

/// Builds the configured Surco [`Window`] with command-chord menus (never colliding with
/// `PlanReview` option digits or draft inputs), non-destructive system tray (always routing
/// to evidence review, never approving in 1 click), and geometry persistence.
#[must_use]
pub fn build_desktop_window(
    continuity: &DesktopContinuityState,
    geometry: WindowGeometry,
    geometry_path: Option<PathBuf>,
) -> Window {
    let view_menu = Menu::new(
        "View",
        [
            MenuItem::new(
                "Switch Session / Jump...",
                Stroke::Chord(PRIMARY_MENU_MOD, Key::Char('k')),
            ),
            MenuItem::new("Today", Stroke::Chord(PRIMARY_MENU_MOD, Key::Char('1'))),
            MenuItem::new("Work", Stroke::Chord(PRIMARY_MENU_MOD, Key::Char('2'))),
            MenuItem::new("Health", Stroke::Chord(PRIMARY_MENU_MOD, Key::Char('3'))),
            MenuItem::new("Knowledge", Stroke::Chord(PRIMARY_MENU_MOD, Key::Char('4'))),
            MenuItem::new("Settings", Stroke::Chord(PRIMARY_MENU_MOD, Key::Char(','))),
        ],
    );
    let workflow_menu = Menu::new(
        "Workflow",
        [
            MenuItem::new(
                "Open Workflow Editor",
                Stroke::Chord(PRIMARY_MENU_MOD, Key::Char('e')),
            ),
            MenuItem::new("Refresh", Stroke::Chord(PRIMARY_MENU_MOD, Key::Char('r'))),
        ],
    );

    let tray_state =
        LiveTrayState::for_pending(continuity.pending_decisions, continuity.window_title());
    let tray = Tray::new(tray_state.mark, tray_state.tooltip)
        .with_item(TrayItem::new(
            "Open Today",
            TrayAction::Navigate(Route::push("/today")),
        ))
        .with_item(TrayItem::new(
            "Review Pending Decisions",
            TrayAction::Navigate(Route::push("/decisions")),
        ));

    let mut win = Window::new(continuity.window_title())
        .geometry(geometry)
        .menu(view_menu)
        .menu(workflow_menu)
        .tray(tray);

    if let Some(path) = geometry_path {
        win = win.on_geometry(move |g| {
            // best-effort: persisting window bounds is optional on read-only paths.
            let _ = save_window_geometry(&path, g);
        });
    }
    win
}

/// Async protocol transport consumed by [`DesktopPerformer`].
pub trait DesktopTransport: Send + Sync {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProtocolError>> + Send + 'a>>;

    /// Subscribes the underlying transport to live server push notifications on `topic`.
    fn subscribe<'a>(
        &'a self,
        _topic: &'a str,
        _since_revision: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = Result<(), ProtocolError>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }

    /// Unsubscribes the underlying transport from `topic`.
    fn unsubscribe<'a>(
        &'a self,
        _topic: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), ProtocolError>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }

    /// Returns a live notification broadcast receiver when the transport supports push events.
    fn notifications(&self) -> Option<broadcast::Receiver<RpcNotification>> {
        None
    }

    /// Switches the active daemon target at runtime to `target_id`.
    fn switch_target<'a>(
        &'a self,
        target_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<DesktopDaemonOption, ProtocolError>> + Send + 'a>> {
        let id = target_id.to_string();
        Box::pin(async move {
            Err(ProtocolError::not_found(
                "daemon_target",
                &format!("daemon target `{id}` is not configured"),
            ))
        })
    }

    /// Opens `path` (at optional `line`) in the local `$EDITOR` / terminal when supported.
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

/// Persistent, auto-starting, runtime-switchable transport backed by [`DaemonTarget`]s
/// (multiplexed Unix socket on Unix, cross-platform HTTP on all platforms).
pub struct TargetDesktopTransport {
    active: RwLock<(u64, DaemonTarget)>,
    targets: RwLock<Vec<DaemonTarget>>,
    #[cfg(unix)]
    yunta_bin: Option<PathBuf>,
    #[cfg(unix)]
    auto_spawn_idle_exit: String,
    #[cfg(unix)]
    unix_client: tokio::sync::Mutex<UnixSlot>,
    subscribed_topics: Mutex<BTreeSet<String>>,
    notifications_tx: broadcast::Sender<RpcNotification>,
    generation: Arc<AtomicU64>,
}

impl TargetDesktopTransport {
    /// Creates a transport targeting `target` with `target` registered as the sole daemon option.
    #[must_use]
    pub fn new(target: DaemonTarget) -> Self {
        Self::with_targets(target.clone(), vec![target], None)
    }

    /// Creates a multi-daemon transport initialized on `target`, able to switch at runtime
    /// across any daemon in `available_targets`.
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
            subscribed_topics: Mutex::new(BTreeSet::new()),
            notifications_tx,
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Atomically snapshots `(generation, active_target)` so concurrent RPCs cannot bind
    /// an old target path under a new daemon generation.
    #[must_use]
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

    #[cfg(unix)]
    async fn unix_connection(
        &self,
        expected_gen: u64,
        path: &Path,
        auto_start: bool,
    ) -> Result<yunta_client::socket::UnixSocketClient, Box<ProtocolError>> {
        let mut slot = self.unix_client.lock().await;
        if self.generation.load(Ordering::Acquire) != expected_gen {
            return Err(Box::new(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("daemon_switched"),
                "daemon target switched before connecting",
            )));
        }
        if let Some((slot_gen, existing_path, existing)) = slot.as_ref() {
            if *slot_gen == expected_gen && existing_path == path && !existing.is_closed() {
                return Ok(existing.clone());
            }
            *slot = None;
        }
        if auto_start {
            yunta_client::socket::ensure_local_daemon_running(
                path,
                self.yunta_bin.as_deref(),
                &self.auto_spawn_idle_exit,
            )
            .await
            .map_err(Box::new)?;
        }
        if self.generation.load(Ordering::Acquire) != expected_gen {
            return Err(Box::new(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("daemon_switched"),
                "daemon target switched during auto-start",
            )));
        }
        let client = yunta_client::socket::UnixSocketClient::connect(
            path,
            "yunta-desktop",
            env!("CARGO_PKG_VERSION"),
            Surface::Desktop,
        )
        .await
        .map_err(Box::new)?;

        // Re-verify generation after handshake before installing the client or forwarding push frames.
        if self.generation.load(Ordering::Acquire) != expected_gen {
            return Err(Box::new(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("daemon_switched"),
                "daemon target switched during handshake",
            )));
        }

        // Forward live server push frames into the shared desktop broadcast bus,
        // exiting immediately if a runtime daemon switch advances `generation`.
        let mut rx = client.subscribe_notifications();
        let tx = self.notifications_tx.clone();
        let gen_ref = Arc::clone(&self.generation);
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(notif) => {
                        if gen_ref.load(Ordering::Acquire) != expected_gen {
                            break;
                        }
                        // best-effort: zero subscribers is valid before performer pump attaches.
                        let _ = tx.send(notif);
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

        let topics: Vec<String> = self
            .subscribed_topics
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default();
        for topic in topics {
            if self.generation.load(Ordering::Acquire) != expected_gen {
                return Err(Box::new(ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("daemon_switched"),
                    "daemon target switched during subscription restore",
                )));
            }
            // best-effort: re-attach existing subscriptions after reconnect.
            let _ = client.subscribe(&topic, None).await;
        }
        if self.generation.load(Ordering::Acquire) != expected_gen {
            return Err(Box::new(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("daemon_switched"),
                "daemon target switched before connection activation",
            )));
        }
        *slot = Some((expected_gen, path.to_path_buf(), client.clone()));
        Ok(client)
    }
}

impl DesktopTransport for TargetDesktopTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProtocolError>> + Send + 'a>> {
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
                        return Err(ProtocolError::new(
                            ErrorCode::Unavailable,
                            Some("daemon_switched"),
                            "daemon target switched before remote request",
                        ));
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
                        return Err(ProtocolError::new(
                            ErrorCode::Unavailable,
                            Some("daemon_switched"),
                            "daemon target switched during remote handshake",
                        ));
                    }
                    client.call_raw(method.name(), params).await
                }
            }
        })
    }

    #[cfg_attr(not(unix), allow(unused_variables))]
    fn subscribe<'a>(
        &'a self,
        topic: &'a str,
        since_revision: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = Result<(), ProtocolError>> + Send + 'a>> {
        let topic_s = topic.to_string();
        Box::pin(async move {
            let (expected_gen, target) = self.active_snapshot();
            if let Ok(mut guard) = self.subscribed_topics.lock() {
                if self.generation.load(Ordering::Acquire) == expected_gen {
                    guard.insert(topic_s.clone());
                }
            }
            #[cfg(unix)]
            if let DaemonTarget::LocalSocket {
                path, auto_start, ..
            } = target
            {
                let client = self
                    .unix_connection(expected_gen, &path, auto_start)
                    .await
                    .map_err(|e| *e)?;
                client.subscribe(&topic_s, since_revision).await?;
            }
            #[cfg(not(unix))]
            drop(target);
            Ok(())
        })
    }

    fn unsubscribe<'a>(
        &'a self,
        topic: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), ProtocolError>> + Send + 'a>> {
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
                // best-effort: unsubscribe if persistent local socket for this generation is open.
                let _ = client.unsubscribe(&topic_s).await;
            }
            Ok(())
        })
    }

    fn notifications(&self) -> Option<broadcast::Receiver<RpcNotification>> {
        Some(self.notifications_tx.subscribe())
    }

    fn switch_target<'a>(
        &'a self,
        target_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<DesktopDaemonOption, ProtocolError>> + Send + 'a>> {
        let wanted = target_id.to_string();
        Box::pin(async move {
            let next = self
                .targets
                .read()
                .ok()
                .and_then(|list| list.iter().find(|t| t.id() == wanted).cloned())
                .ok_or_else(|| ProtocolError::not_found("daemon_target", &wanted))?;
            let opt = next.to_option();
            {
                // Update generation and active target together under `active.write()` so
                // `active_snapshot()` can never observe a torn `(gen, target)` pair.
                if let Ok(mut cur) = self.active.write() {
                    let next_gen = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
                    *cur = (next_gen, next);
                }
            }
            if let Ok(mut topics) = self.subscribed_topics.lock() {
                topics.clear();
            }
            #[cfg(unix)]
            {
                *self.unix_client.lock().await = None;
            }
            Ok(opt)
        })
    }
}

/// Bridges [`yunta_ui::intent::Effect`] requests to any [`DesktopTransport`] over Surco's
/// [`Mailbox`], pumping live server push notifications (`runs`, `decisions`, `run:<id>`,
/// `run:<id>/voice`) and synchronizing live system tray badge state.
pub struct DesktopPerformer<T: DesktopTransport + 'static> {
    transport: Arc<T>,
    runtime: tokio::runtime::Handle,
    pump_started: AtomicBool,
    watched_run: Arc<Mutex<Option<String>>>,
    tray_state: Arc<Mutex<LiveTrayState>>,
    epoch: Arc<AtomicU64>,
}

impl<T: DesktopTransport + 'static> DesktopPerformer<T> {
    /// Creates a new desktop performer backed by `transport` and `runtime`.
    #[must_use]
    pub fn new(transport: Arc<T>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            transport,
            runtime,
            pump_started: AtomicBool::new(false),
            watched_run: Arc::new(Mutex::new(None)),
            tray_state: Arc::new(Mutex::new(LiveTrayState::for_pending(0, "Yunta"))),
            epoch: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Returns a snapshot of the live system-tray badge state.
    #[must_use]
    pub fn tray_snapshot(&self) -> LiveTrayState {
        self.tray_state
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| LiveTrayState::for_pending(0, "Yunta"))
    }

    fn ensure_subscription_pump(&self, mailbox: &Mailbox<News>) {
        if self
            .pump_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let Some(mut rx) = self.transport.notifications() else {
            return;
        };
        let tx = Arc::clone(&self.transport);
        let mail = mailbox.clone();
        let epoch_ref = Arc::clone(&self.epoch);
        self.runtime.spawn(async move {
            // best-effort: attach global run and decision topics when daemon supports push.
            let _ = tx.subscribe("runs", None).await;
            // best-effort: attach decision updates when daemon supports push.
            let _ = tx.subscribe("decisions", None).await;

            let mut core_epoch = epoch_ref.load(Ordering::Acquire);
            let mut core = ClientCore::new(
                "yunta-desktop",
                env!("CARGO_PKG_VERSION"),
                RunViewSurface::Desktop,
            );
            loop {
                match rx.recv().await {
                    Ok(notif) => {
                        let cur_epoch = epoch_ref.load(Ordering::Acquire);
                        if cur_epoch != core_epoch {
                            core = ClientCore::new(
                                "yunta-desktop",
                                env!("CARGO_PKG_VERSION"),
                                RunViewSurface::Desktop,
                            );
                            core_epoch = cur_epoch;
                        }
                        forward_desktop_notification(tx.as_ref(), &mut core, &mail, notif).await;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let cur_epoch = epoch_ref.load(Ordering::Acquire);
                        if let Ok(val) = tx.invoke(Method::RunList, json!({ "all": true })).await {
                            if epoch_ref.load(Ordering::Acquire) == cur_epoch {
                                let news = Effect::ListRuns { all: true }.decode_response(val);
                                // best-effort: mailbox may be closed during shutdown.
                                let _ = mail.send(news);
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    fn watch_run_topics(&self, run_id: String, expected_epoch: u64) {
        let prev = match self.watched_run.lock() {
            Ok(mut guard) => {
                if guard.as_deref() == Some(run_id.as_str()) {
                    return;
                }
                guard.replace(run_id.clone())
            }
            Err(_) => return,
        };
        let tx = Arc::clone(&self.transport);
        let epoch_ref = Arc::clone(&self.epoch);
        self.runtime.spawn(async move {
            if epoch_ref.load(Ordering::Acquire) != expected_epoch {
                return;
            }
            if let Some(old_id) = prev {
                // best-effort: release previous run subscription.
                let _ = tx.unsubscribe(&format!("run:{old_id}")).await;
                // best-effort: release previous run voice subscription.
                let _ = tx.unsubscribe(&format!("run:{old_id}/voice")).await;
            }
            if epoch_ref.load(Ordering::Acquire) != expected_epoch {
                return;
            }
            // best-effort: subscribe to live run snapshots.
            let _ = tx.subscribe(&format!("run:{run_id}"), None).await;
            // best-effort: subscribe to ephemeral voice stream.
            let _ = tx.subscribe(&format!("run:{run_id}/voice"), None).await;
        });
    }

    /// Executes `effect` asynchronously on `runtime` and delivers the resulting [`News`] to `mailbox`.
    pub fn dispatch_effect(&self, effect: Effect, mailbox: Mailbox<News>) {
        match effect {
            Effect::SyncTray {
                pending_decisions,
                title,
            } => {
                if let Ok(mut guard) = self.tray_state.lock() {
                    *guard = LiveTrayState::for_pending(pending_decisions, title);
                }
                return;
            }
            Effect::OpenLocalFile { path, line } => {
                let tx = Arc::clone(&self.transport);
                self.runtime.spawn_blocking(move || {
                    let news = match tx.open_local_file(Path::new(&path), line) {
                        Ok(summary) => News::LocalFileOpened { path, summary },
                        Err(err) => News::Error(*err),
                    };
                    // best-effort: mailbox may be closed during window shutdown.
                    let _ = mailbox.send(news);
                });
                return;
            }
            Effect::SwitchDaemon { target_id } => {
                self.ensure_subscription_pump(&mailbox);
                let switch_epoch = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
                let tx = Arc::clone(&self.transport);
                let watched = Arc::clone(&self.watched_run);
                let epoch_ref = Arc::clone(&self.epoch);
                self.runtime.spawn(async move {
                    if let Ok(mut g) = watched.lock() {
                        *g = None;
                    }
                    let news = match tx.switch_target(&target_id).await {
                        Ok(opt) => {
                            if epoch_ref.load(Ordering::Acquire) != switch_epoch {
                                return;
                            }
                            // best-effort: attach live push topics on the newly selected daemon.
                            let _ = tx.subscribe("runs", None).await;
                            // best-effort: attach decision topic on the newly selected daemon.
                            let _ = tx.subscribe("decisions", None).await;
                            News::DaemonSwitched {
                                target_id: opt.id,
                                label: opt.label,
                                is_remote: opt.is_remote,
                            }
                        }
                        Err(err) => News::Error(err),
                    };
                    if epoch_ref.load(Ordering::Acquire) == switch_epoch {
                        // best-effort: mailbox may be closed during window shutdown.
                        let _ = mailbox.send(news);
                    }
                });
                return;
            }
            _ => {}
        }

        self.ensure_subscription_pump(&mailbox);
        let req_epoch = self.epoch.load(Ordering::Acquire);
        if let Some(run_id) = effect.target_run_id() {
            self.watch_run_topics(run_id.as_str().to_string(), req_epoch);
        }
        let tx = Arc::clone(&self.transport);
        let watched = Arc::clone(&self.watched_run);
        let epoch_ref = Arc::clone(&self.epoch);
        self.runtime.spawn(async move {
            let news = execute_desktop_effect(tx.as_ref(), effect).await;
            // Discard stale RPC responses belonging to a daemon switched away from mid-flight.
            if epoch_ref.load(Ordering::Acquire) != req_epoch {
                return;
            }
            if let News::RunStarted(ref run) | News::RunLoaded(ref run) = news {
                let new_id = run.id.as_str().to_string();
                let transition = watched.lock().ok().and_then(|mut g| {
                    if g.as_deref() == Some(new_id.as_str()) {
                        None
                    } else {
                        Some(g.replace(new_id.clone()))
                    }
                });
                if let Some(prev) = transition {
                    if let Some(old_id) = prev {
                        // best-effort: release previous run subscription.
                        let _ = tx.unsubscribe(&format!("run:{old_id}")).await;
                        // best-effort: release previous run voice subscription.
                        let _ = tx.unsubscribe(&format!("run:{old_id}/voice")).await;
                    }
                    if epoch_ref.load(Ordering::Acquire) != req_epoch {
                        return;
                    }
                    // best-effort: subscribe to live run updates.
                    let _ = tx
                        .subscribe(&format!("run:{new_id}"), Some(run.revision))
                        .await;
                    // best-effort: subscribe to ephemeral voice updates.
                    let _ = tx.subscribe(&format!("run:{new_id}/voice"), None).await;
                }
            }
            if epoch_ref.load(Ordering::Acquire) == req_epoch {
                // best-effort: mailbox may be closed during window shutdown.
                let _ = mailbox.send(news);
            }
        });
    }
}

impl<T: DesktopTransport + 'static> Performs<YuntaApp> for DesktopPerformer<T> {
    fn perform(&mut self, effect: Effect, news: &Mailbox<News>) {
        self.dispatch_effect(effect, news.clone());
    }
}

async fn forward_desktop_notification(
    transport: &dyn DesktopTransport,
    core: &mut ClientCore,
    mailbox: &Mailbox<News>,
    notif: RpcNotification,
) {
    let Some(outcome) = decode_push_notification(core, notif) else {
        return;
    };
    match outcome {
        PushOutcome::Deliver(news) => {
            // best-effort: mailbox may be closed during shutdown.
            let _ = mailbox.send(*news);
        }
        PushOutcome::RefreshRun { run_id, fallback } => {
            let run = match transport
                .invoke(Method::RunGet, json!({ "run_id": run_id }))
                .await
                .ok()
                .and_then(|v| serde_json::from_value::<RunView>(v).ok())
            {
                Some(fresh) => {
                    // best-effort: refresh revision baseline after recovery snapshot.
                    let _ = core.record_revision(fresh.id.as_str(), fresh.revision);
                    fresh
                }
                None => *fallback,
            };
            // best-effort: mailbox may be closed during shutdown.
            let _ = mailbox.send(News::RunUpdated(run));
        }
    }
}

/// Executes one protocol [`Effect`] against `transport` and decodes its response into [`News`].
pub async fn execute_desktop_effect(transport: &dyn DesktopTransport, effect: Effect) -> News {
    let Some(method) = effect.method() else {
        return News::Error(ProtocolError::new(
            ErrorCode::Invalid,
            Some("unsupported_host_effect"),
            "host-local desktop effect is handled directly by DesktopPerformer",
        ));
    };
    let params = effect.to_rpc_params();
    match transport.invoke(method, params).await {
        Ok(val) => effect.decode_response(val),
        Err(e) => News::Error(e),
    }
}

/// Launches the native Yunta desktop window over [`surco_desktop::run`].
pub fn launch_desktop(config: DesktopConfig, runtime: tokio::runtime::Handle) {
    let geometry_path = config
        .geometry_path
        .or_else(|| Some(default_geometry_path()));
    let geometry = geometry_path
        .as_deref()
        .map(load_window_geometry)
        .unwrap_or_default();

    let mut targets = config.available_targets;
    if !targets.iter().any(|t| t.id() == config.target.id()) {
        targets.insert(0, config.target.clone());
    }
    let daemon_options: Vec<DesktopDaemonOption> =
        targets.iter().map(DaemonTarget::to_option).collect();

    let mut app = if matches!(config.target, DaemonTarget::OfflinePreview) {
        let mut seeded = yunta_ui::stories::seeded_app();
        seeded.posture = surco_core::Posture::Desktop;
        seeded.screen = yunta_ui::app::ScreenId::Today;
        seeded.current_route = "/today".to_string();
        let mut desk = DesktopContinuityState::new(config.target.label(), &config.initial_session);
        desk.set_active_daemon(config.target.id(), config.target.label());
        seeded.desktop = desk;
        seeded.desktop_is_remote = false;
        seeded.available_daemons = daemon_options;
        seeded
    } else {
        YuntaApp::new_desktop(
            config.target.label(),
            config.target.is_remote(),
            daemon_options,
        )
    };
    if config.initial_session != "Today" {
        app.desktop.switch_session(&config.initial_session);
    }

    let window = build_desktop_window(&app.desktop, geometry, geometry_path);
    let transport = Arc::new(TargetDesktopTransport::with_targets(
        config.target,
        targets,
        config.yunta_bin,
    ));
    let performer = DesktopPerformer::new(transport, runtime);
    surco_desktop::run(app, performer, window);
}
