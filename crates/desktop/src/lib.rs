//! Thin native desktop host mounting [`yunta_ui::app::YuntaApp`] over [`surco_desktop::run`].
//!
//! Configures the application menu bar, optional system tray (always routing to Layer 2
//! evidence rather than 1-click approval), persisted window geometry, and multi-daemon
//! protocol transport (local Unix socket on Unix, cross-platform HTTP on all platforms).

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use surco_core::{Mailbox, Mark, Performs, Route, Stroke};
use surco_desktop::{Menu, MenuItem, Tray, TrayAction, TrayItem, Window, WindowGeometry};
use yunta_client::http::HttpClient;
use yunta_domain::event::Surface;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    KnowledgeSourcesResult, Method, PolicyStatusView, WorkflowSaveResult,
};
use yunta_protocol::views::{
    ConfigSourceView, DaemonStatusView, DecisionView, Page, ProviderStatusView, RunView,
    WorkflowSourceView, WorkflowSummaryView,
};
use yunta_ui::app::YuntaApp;
use yunta_ui::desktop_state::DesktopContinuityState;
use yunta_ui::intent::{Effect, News};

/// Default logical desktop window width in points (`1280`).
pub const DEFAULT_WINDOW_WIDTH: u32 = 1280;

/// Default logical desktop window height in points (`820`).
pub const DEFAULT_WINDOW_HEIGHT: u32 = 820;

/// Maximum per-frame render budget on desktop in milliseconds (`16` ms for 60 fps).
pub const DESKTOP_FRAME_BUDGET_MS: u64 = 16;

/// Target daemon connection selected in the desktop multi-daemon selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonTarget {
    /// Offline preview mode backed by seeded sample data when no daemon is attached.
    OfflinePreview,
    /// Local Unix-domain socket daemon (macOS and Linux).
    #[cfg(unix)]
    LocalSocket { path: PathBuf, label: String },
    /// Cross-platform remote HTTP team server (macOS, Linux, Windows).
    RemoteHttp {
        endpoint: String,
        token: String,
        label: String,
    },
}

impl DaemonTarget {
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

/// Loads persisted window geometry from `path`, falling back to default 1280x820 geometry.
#[must_use]
pub fn load_window_geometry(path: &Path) -> WindowGeometry {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<PersistedWindowGeometry>(&s).ok())
        .map(WindowGeometry::from)
        .unwrap_or_default()
}

/// Saves updated window geometry to `path` so subsequent launches reopen at the same size and position.
pub fn save_window_geometry(path: &Path, geometry: WindowGeometry) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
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
    pub geometry_path: Option<PathBuf>,
    pub initial_session: String,
}

impl Default for DesktopConfig {
    fn default() -> Self {
        Self {
            target: DaemonTarget::OfflinePreview,
            geometry_path: None,
            initial_session: "Today".to_string(),
        }
    }
}

/// Builds the configured Surco [`Window`] with Yunta menus, non-destructive system tray
/// (always navigating to Layer 2 evidence, never approving in 1 click), and geometry persistence.
#[must_use]
pub fn build_desktop_window(
    continuity: &DesktopContinuityState,
    geometry: WindowGeometry,
    geometry_path: Option<PathBuf>,
) -> Window {
    let view_menu = Menu::new(
        "View",
        [
            MenuItem::new("Today", Stroke::Char('1')),
            MenuItem::new("Work", Stroke::Char('2')),
            MenuItem::new("Health", Stroke::Char('3')),
            MenuItem::new("Knowledge", Stroke::Char('4')),
            MenuItem::new("Settings", Stroke::Char('5')),
        ],
    );
    let workflow_menu = Menu::new(
        "Workflow",
        [
            MenuItem::new("Open Workflow Editor", Stroke::Char('e')),
            MenuItem::new("Refresh", Stroke::Char('r')),
        ],
    );

    let tray_mark = if continuity.pending_decisions > 0 {
        Mark::NeedsYou
    } else {
        Mark::Done
    };
    let tray = Tray::new(
        tray_mark,
        format!("Yunta ({} pending decisions)", continuity.pending_decisions),
    )
    .with_item(TrayItem::new(
        "Open Today",
        TrayAction::Navigate(Route::push("/today")),
    ))
    .with_item(TrayItem::new(
        "Review Pending Decisions (Layer 2)",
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
}

/// Transport backed by a configured [`DaemonTarget`] (Unix socket or cross-platform HTTP).
pub struct TargetDesktopTransport {
    target: DaemonTarget,
}

impl TargetDesktopTransport {
    /// Creates a transport targeting `target`.
    #[must_use]
    pub const fn new(target: DaemonTarget) -> Self {
        Self { target }
    }
}

impl DesktopTransport for TargetDesktopTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProtocolError>> + Send + 'a>> {
        Box::pin(async move {
            match &self.target {
                DaemonTarget::OfflinePreview => Ok(json!({ "items": [] })),
                #[cfg(unix)]
                DaemonTarget::LocalSocket { path, .. } => {
                    let client = yunta_client::socket::UnixSocketClient::connect(
                        path,
                        "yunta-desktop",
                        env!("CARGO_PKG_VERSION"),
                        Surface::Desktop,
                    )
                    .await?;
                    client.call_raw(method.name(), params).await
                }
                DaemonTarget::RemoteHttp {
                    endpoint, token, ..
                } => {
                    let mut client = HttpClient::connect(
                        endpoint,
                        token,
                        "yunta-desktop",
                        env!("CARGO_PKG_VERSION"),
                        Surface::Desktop,
                    )
                    .await?;
                    client.call_raw(method.name(), params).await
                }
            }
        })
    }
}

/// Bridges [`yunta_ui::intent::Effect`] requests to any [`DesktopTransport`] over Surco's [`Mailbox`].
pub struct DesktopPerformer<T: DesktopTransport + 'static> {
    transport: Arc<T>,
    runtime: tokio::runtime::Handle,
}

impl<T: DesktopTransport + 'static> DesktopPerformer<T> {
    /// Creates a new desktop performer backed by `transport` and `runtime`.
    #[must_use]
    pub const fn new(transport: Arc<T>, runtime: tokio::runtime::Handle) -> Self {
        Self { transport, runtime }
    }

    /// Executes `effect` asynchronously on `runtime` and delivers the resulting [`News`] to `mailbox`.
    pub fn dispatch_effect(&self, effect: Effect, mailbox: Mailbox<News>) {
        let tx = Arc::clone(&self.transport);
        self.runtime.spawn(async move {
            let news = execute_desktop_effect(tx.as_ref(), effect).await;
            // best-effort: mailbox may be closed during window shutdown.
            let _ = mailbox.send(news);
        });
    }
}

impl<T: DesktopTransport + 'static> Performs<YuntaApp> for DesktopPerformer<T> {
    fn perform(&mut self, effect: Effect, news: &Mailbox<News>) {
        self.dispatch_effect(effect, news.clone());
    }
}

/// Executes one [`Effect`] against `transport` and decodes the protocol response into [`News`].
pub async fn execute_desktop_effect(transport: &dyn DesktopTransport, effect: Effect) -> News {
    let method = effect.method();
    match effect {
        Effect::ListRuns { all } => match transport.invoke(method, json!({ "all": all })).await {
            Ok(val) => decode_news::<Page<RunView>>(val, |p| News::RunsLoaded(p.items)),
            Err(e) => News::Error(e),
        },
        Effect::ListWorkflows => match transport.invoke(method, json!({})).await {
            Ok(val) => {
                decode_news::<Page<WorkflowSummaryView>>(val, |p| News::WorkflowsLoaded(p.items))
            }
            Err(e) => News::Error(e),
        },
        Effect::GetWorkflow { name } => match transport
            .invoke(method, json!({ "name": name, "place": null }))
            .await
        {
            Ok(val) => decode_news::<WorkflowSourceView>(val, News::WorkflowLoaded),
            Err(e) => News::Error(e),
        },
        Effect::GetRun { run_id } => {
            match transport.invoke(method, json!({ "run_id": run_id })).await {
                Ok(val) => decode_news::<RunView>(val, News::RunLoaded),
                Err(e) => News::Error(e),
            }
        }
        Effect::StartRun(req) => {
            let params = serde_json::to_value(req).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(val) => decode_news::<RunView>(val, News::RunStarted),
                Err(e) => News::Error(e),
            }
        }
        Effect::GetDecision(p) => {
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(val) => decode_news::<DecisionView>(val, News::DecisionLoaded),
                Err(e) => News::Error(e),
            }
        }
        Effect::LeaveNote(p) => {
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(val) => decode_news::<DecisionView>(val, News::NoteSaved),
                Err(e) => News::Error(e),
            }
        }
        Effect::ResolveDecision(p) => {
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(val) => decode_news::<RunView>(val, News::DecisionResolved),
                Err(e) => News::Error(e),
            }
        }
        Effect::SteerSession(p) => {
            let run_id = p.run_id.clone();
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(_) => News::SessionSteered {
                    run_id,
                    interrupted: false,
                },
                Err(e) => News::Error(e),
            }
        }
        Effect::InterruptSession(p) => {
            let run_id = p.run_id.clone();
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(_) => News::SessionSteered {
                    run_id,
                    interrupted: true,
                },
                Err(e) => News::Error(e),
            }
        }
        Effect::GrantRun(p) => {
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(val) => decode_news::<RunView>(val, News::RunLoaded),
                Err(e) => News::Error(e),
            }
        }
        Effect::StopRun { run_id } | Effect::CloseRun { run_id } | Effect::SyncRun { run_id } => {
            match transport.invoke(method, json!({ "run_id": run_id })).await {
                Ok(val) => decode_news::<RunView>(val, News::RunLoaded),
                Err(e) => News::Error(e),
            }
        }
        Effect::ResumeRun(p) => {
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(val) => decode_news::<RunView>(val, News::RunLoaded),
                Err(e) => News::Error(e),
            }
        }
        Effect::GetDaemonStatus => match transport.invoke(method, json!({})).await {
            Ok(val) => decode_news::<DaemonStatusView>(val, News::DaemonStatusLoaded),
            Err(e) => News::Error(e),
        },
        Effect::GetProviderStatus => match transport.invoke(method, json!({})).await {
            Ok(val) => decode_news::<Vec<ProviderStatusView>>(val, News::ProvidersLoaded),
            Err(e) => News::Error(e),
        },
        Effect::GetConfig { scope } => {
            let scope_name = scope.unwrap_or_else(|| "project".to_string());
            match transport
                .invoke(method, json!({ "scope": scope_name }))
                .await
            {
                Ok(val) => decode_news::<ConfigSourceView>(val, News::ConfigLoaded),
                Err(e) => News::Error(e),
            }
        }
        Effect::SaveWorkflow(p) => {
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(val) => decode_news::<WorkflowSaveResult>(val, News::WorkflowSaved),
                Err(e) => News::Error(e),
            }
        }
        Effect::SaveConfig(p) => {
            let scope = p.scope.clone();
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(_) => News::ConfigSaved { scope },
                Err(e) => News::Error(e),
            }
        }
        Effect::GetPolicyStatus => match transport.invoke(method, json!({})).await {
            Ok(val) => {
                decode_news::<PolicyStatusView>(val, |p| News::PolicyStatusLoaded(Box::new(p)))
            }
            Err(e) => News::Error(e),
        },
        Effect::SavePolicy(p) => {
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(val) => {
                    decode_news::<PolicyStatusView>(val, |p| News::PolicyStatusLoaded(Box::new(p)))
                }
                Err(e) => News::Error(e),
            }
        }
        Effect::ListKnowledgeSources => match transport.invoke(method, json!({})).await {
            Ok(val) => decode_news::<KnowledgeSourcesResult>(val, |r| {
                News::KnowledgeSourcesLoaded(r.sources)
            }),
            Err(e) => News::Error(e),
        },
    }
}

fn decode_news<T: serde::de::DeserializeOwned>(val: Value, wrap: impl FnOnce(T) -> News) -> News {
    match serde_json::from_value::<T>(val) {
        Ok(parsed) => wrap(parsed),
        Err(err) => News::Error(ProtocolError::new(
            yunta_protocol::error::ErrorCode::Internal,
            Some("decode"),
            err.to_string(),
        )),
    }
}

/// Launches the native Yunta desktop window over [`surco_desktop::run`].
pub fn launch_desktop(config: DesktopConfig, runtime: tokio::runtime::Handle) {
    let geometry = config
        .geometry_path
        .as_deref()
        .map(load_window_geometry)
        .unwrap_or_default();
    let continuity = DesktopContinuityState::new(config.target.label(), &config.initial_session);
    let window = build_desktop_window(&continuity, geometry, config.geometry_path);
    let app = if matches!(config.target, DaemonTarget::OfflinePreview) {
        yunta_ui::stories::seeded_app()
    } else {
        YuntaApp::new()
    };
    let transport = Arc::new(TargetDesktopTransport::new(config.target));
    let performer = DesktopPerformer::new(transport, runtime);
    surco_desktop::run(app, performer, window);
}
