//! Native GPUI desktop engineering workstation for Yunta across macOS, Linux,
//! and Windows.
//!
//! Its map:
//!
//! - `actions`: Native GPUI actions, cross-platform keybindings, and OS menu bars.
//! - `clock`: The time of day the screens read, which a test can drive.
//! - `connection`: Shared multi-window daemon client (`Unix` + authenticated `WSS` push) with epoch fencing.
//! - `errors`: Typed daemon error classification (`DaemonProblem`) and plain-English presentation helpers.
//! - `geometry`: Atomic persistence for window bounds, dock widths, zoom, theme, and session tabs.
//! - `inbox` selects actionable decisions and stops, tracks return focus and binds receipt checks to a delivery.
//! - `new_run`: the New run screens the app holds, one per daemon, workspace and project, and one per correction.
//! - `plans_and_prices`: what the Providers page knows of the plans of a person's accounts and the prices of their models.
//! - `preview`: Deterministic offline seeded preview dataset used only with `--preview`.
//! - `run_window`: the windows of the runs, one per run and daemon, and what lies open in each.
//! - `syntax`: Tree-sitter multi-language syntax highlighter and unified/split diff engine mapped to `surco-tokens`.
//! - `terminal`: Embedded `cfg(unix)` worktree PTY terminal (`portable-pty` + `vt100`) and remote/Windows fallback.
//! - `theme`: Direct `surco-tokens` to GPUI color, typography, shadow, spacing, syntax, and ANSI palette mapper.
//! - `tray`: Main-thread OS system tray (`tray-icon` + `ksni`) and non-destructive [`NotificationService`].
//! - `views`: IME `TextInput`, the New run screen, the window of a run, Raycast `Cmd+K` switcher, 120fps Workflow Canvas, and on-demand control-plane views.
//! - `windows` owns the navigation rail, resizable docks and detached windows.
//! - `workspace`: Shared reactive `DesktopStore` preserving continuity and canonical tear-offs.
//! - `workspaces_model`: Wire models, validation, delegated permission evaluation, and UI state for workspace administration and the Work Items inbox.

pub mod actions;
pub mod clock;
pub mod connection;
pub mod errors;
pub mod geometry;
pub mod inbox;
pub mod new_run;
mod plans_and_prices;
pub mod preview;
pub mod run_window;
pub mod syntax;
pub mod terminal;
pub mod theme;
pub mod tray;
pub mod views;
pub mod windows;
pub mod workspace;
pub mod workspaces_model;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    point, px, size, App as GpuiApp, AppContext as _, Bounds, Focusable as _, SharedString,
    TitlebarOptions, WindowBounds, WindowOptions,
};

pub use actions::{build_app_menus, build_keybindings, PRIMARY_MOD_LABEL};
pub use connection::{
    DaemonConnection, DaemonTarget, DesktopTransport, EpochNotification, TargetDesktopTransport,
};
pub use errors::{DaemonProblem, ProblemInfo};
pub use geometry::{
    default_geometry_path, load_workspace_geometry, save_workspace_geometry,
    PersistedWorkspaceGeometry, WindowGeometry,
};
pub use tray::{
    NoopNotificationService, NotificationService, OsNotificationService, TrayCommand, TrayHandle,
};
pub use windows::{FrameStats, MainWindow, TearOffWindow};
pub use workspace::{
    ArmedMigrationConfirmation, ConfigScope, ConfirmationBlockReason, DaemonOption, DesktopStore,
    DiffViewMode, EditorTab, FactorySection, FocusedPane, OperationalState, PaletteCommand,
    PaletteGroup, PaletteItem, PaletteTarget, SessionContinuity, TabKind, TearOffToggleOutcome,
    WindowOrigin, WorkSubtab,
};
pub use workspaces_model::{
    effective_project_access, format_operation_inputs_for_display, operation_contract,
    runnable_projects, sanitize_operation_input_text, AdminEditorMode, AutomationRule,
    DisplayOperationInput, InitiativeEditorDraft, InitiativePanelState, Operation,
    OperationContract, Organization, OrganizationEditorDraft, OrganizationListResult, Team,
    TeamEditorDraft, TeamListResult, WorkDiagnoseResult, WorkDiagnosisSuggestion, WorkHistoryEntry,
    WorkInboxState, WorkItem, WorkRunSummary, WorkSubmitDraft, Workspace, WorkspaceAdminState,
    WorkspaceAdminTab, WorkspaceEditorDraft, WorkspaceListResult, WorkspaceWorkflowEntry,
    WorkspaceWorkflowsResult,
};

/// Minimum window width enforced by the OS window manager (`728px` Focus Frame floor).
const WINDOW_MIN_WIDTH_PX: f32 = 728.0;

/// Minimum window height enforced by the OS window manager (`520px`).
const WINDOW_MIN_HEIGHT_PX: f32 = 520.0;

/// Polling cadence in milliseconds for draining main-thread OS tray events (`150ms`).
const TRAY_EVENT_POLL_MS: u64 = 150;

/// Environment variable specifying an automatic clean quit timer in milliseconds
/// for headless Xvfb and live runtime verification gates.
pub const QUIT_AFTER_MS_ENV: &str = "YUNTA_DESKTOP_QUIT_AFTER_MS";

/// Environment variable specifying a readiness marker file written once the main
/// workstation window finishes opening.
pub const READY_FILE_ENV: &str = "YUNTA_DESKTOP_READY_FILE";

/// Complete launch configuration for `yunta-desktop`.
#[derive(Debug, Clone)]
pub struct DesktopConfig {
    pub target: DaemonTarget,
    pub available_targets: Vec<DaemonTarget>,
    pub geometry_path: Option<PathBuf>,
    pub yunta_bin: Option<PathBuf>,
}

impl Default for DesktopConfig {
    fn default() -> Self {
        #[cfg(unix)]
        let target = DaemonTarget::LocalSocket {
            path: yunta_client::socket::default_socket_path(),
            label: "local".to_string(),
            auto_start: true,
        };
        #[cfg(not(unix))]
        let target = DaemonTarget::Unconfigured;
        Self {
            available_targets: vec![target.clone()],
            target,
            geometry_path: Some(default_geometry_path()),
            yunta_bin: None,
        }
    }
}

/// Resolves the initial local project root on startup.
///
/// When launched from macOS Finder or Dock (`cwd == /`), falls back to the last
/// opened project directory saved in `desktop-geometry.json` if it still exists,
/// returning `(None, true)` when the user needs to select a project in Inbox.
#[must_use]
pub fn resolve_launch_project_root(
    cwd: Option<&Path>,
    persisted_last_project: Option<&str>,
) -> (Option<PathBuf>, bool) {
    let cwd_is_root_or_missing = cwd.is_none_or(|p| p == Path::new("/") || !p.is_dir());
    if !cwd_is_root_or_missing {
        return (None, false);
    }
    if let Some(saved) = persisted_last_project
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let p = PathBuf::from(saved);
        if p != Path::new("/") && p.is_dir() {
            return (Some(p), false);
        }
    }
    (None, true)
}

/// Stills what moves for its looks alone when the person asked their system for less motion.
#[cfg(target_os = "macos")]
fn follow_reduced_motion(cx: &mut GpuiApp) {
    let system = objc2_app_kit::NSWorkspace::sharedWorkspace();
    cx.set_reduce_motion(system.accessibilityDisplayShouldReduceMotion());
}

/// The framework reads no such setting of this system.
#[cfg(not(target_os = "macos"))]
fn follow_reduced_motion(_: &mut GpuiApp) {}

/// Launches the native GPUI Yunta desktop workstation.
pub fn launch_desktop(config: DesktopConfig, runtime: tokio::runtime::Handle) {
    let geometry_path = config
        .geometry_path
        .or_else(|| Some(default_geometry_path()));
    let persisted = geometry_path
        .as_deref()
        .map(load_workspace_geometry)
        .unwrap_or_default();

    let cwd = std::env::current_dir().ok();
    let (launch_project_root, _) =
        resolve_launch_project_root(cwd.as_deref(), persisted.last_project_root.as_deref());

    let mut targets = config.available_targets;
    if !targets.iter().any(|t| t.id() == config.target.id()) {
        targets.insert(0, config.target.clone());
    }
    let daemon_options: Vec<DaemonOption> = targets.iter().map(DaemonTarget::to_option).collect();
    let active_option = config.target.to_option();

    let transport: Arc<dyn DesktopTransport> = Arc::new(
        TargetDesktopTransport::with_targets(config.target, targets, config.yunta_bin)
            .with_project_root(launch_project_root),
    );

    let hold_ms = std::env::var(QUIT_AFTER_MS_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok());
    let ready_file = std::env::var(READY_FILE_ENV).ok();

    gpui_platform::application().run(move |cx: &mut GpuiApp| {
        cx.bind_keys(build_keybindings());
        cx.set_menus(build_app_menus());
        cx.on_window_closed(|cx: &mut GpuiApp, _window_id| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);

        // Initialize OS system tray strictly on the GPUI main thread (gracefully returns None on headless CI).
        let tray_handle = TrayHandle::try_init();
        let notifier: Arc<dyn NotificationService> = if hold_ms.is_some() {
            Arc::new(NoopNotificationService)
        } else {
            Arc::new(OsNotificationService)
        };

        let store = cx.new(|_| {
            let mut st = DesktopStore::new(
                active_option,
                daemon_options,
                persisted.clone(),
                geometry_path,
            );
            st.open_inbox();
            st.inbox.return_to = None;
            st
        });
        let store_for_app_quit = store.clone();
        cx.on_action(move |_: &actions::QuitApp, cx: &mut GpuiApp| {
            store_for_app_quit.read(cx).persist_geometry();
            cx.quit();
        });
        let connection = cx.new(|cx| DaemonConnection::new(transport, runtime, store.clone(), cx));

        let display_rects: Vec<(f32, f32, f32, f32)> = cx
            .displays()
            .into_iter()
            .map(|d| {
                let b = d.bounds();
                (
                    f32::from(b.origin.x),
                    f32::from(b.origin.y),
                    f32::from(b.size.width),
                    f32::from(b.size.height),
                )
            })
            .collect();
        let main_geom = persisted.main_window.validated_for_displays(
            WINDOW_MIN_WIDTH_PX,
            WINDOW_MIN_HEIGHT_PX,
            WindowGeometry::default(),
            &display_rects,
        );
        let bounds = match (main_geom.x, main_geom.y) {
            (Some(x), Some(y)) => Bounds::new(
                point(px(x), px(y)),
                size(px(main_geom.width), px(main_geom.height)),
            ),
            _ => Bounds::centered(None, size(px(main_geom.width), px(main_geom.height)), cx),
        };
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(SharedString::from("Yunta")),
                appears_transparent: true,
                traffic_light_position: Some(point(px(12.0), px(12.0))),
            }),
            window_min_size: Some(size(px(WINDOW_MIN_WIDTH_PX), px(WINDOW_MIN_HEIGHT_PX))),
            focus: true,
            show: true,
            ..Default::default()
        };

        let store_for_win = store.clone();
        let conn_for_win = connection.clone();
        follow_reduced_motion(cx);
        let open_task = cx.open_window(options, move |window, cx| {
            let main_view = cx.new(|cx| MainWindow::new(store_for_win, conn_for_win, window, cx));
            main_view.update(cx, |_, cx| {
                // Whoever changes the setting comes back to the app from the system's own.
                cx.observe_window_activation(window, |_, _, cx| follow_reduced_motion(cx))
                    .detach();
            });
            let focus = main_view.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
            main_view
        });

        let store_for_loop = store.clone();
        let store_for_quit = store.clone();

        cx.spawn(async move |cx: &mut gpui::AsyncApp| match open_task.await {
            Ok(handle) => {
                if let Some(path) = ready_file {
                    // blocking: tiny readiness marker written once after window creation.
                    if std::fs::write(path, "ready\n").is_err() {}
                }

                // Native notification callbacks may wait for a user indefinitely. Keep
                // them outside the UI thread and the daemon runtime shutdown path.
                {
                    let mut tray_opt = tray_handle;
                    let store_tray = store_for_loop.clone();
                    let main_handle = handle;
                    let mut tracker = tray::NotificationTracker::default();
                    let (tx, rx) = std::sync::mpsc::channel();
                    cx.spawn(async move |cx: &mut gpui::AsyncApp| loop {
                        cx.background_executor()
                            .timer(Duration::from_millis(TRAY_EVENT_POLL_MS))
                            .await;
                        let mut should_break = false;
                        cx.update(|cx: &mut GpuiApp| {
                            if cx.windows().is_empty() {
                                should_break = true;
                                return;
                            }
                            let s = store_tray.read(cx);
                            let daemon = s.active_daemon.id.clone();
                            let live = s.online() && !s.active_daemon.is_preview;
                            let targets = s.attention();
                            if let Some(ref mut tray) = tray_opt {
                                tray.show(&s.needs_you());
                            }
                            if live {
                                let fresh = tracker.reconcile(&daemon, &targets);
                                if !fresh.is_empty()
                                    || s.inbox
                                        .notice
                                        .as_ref()
                                        .is_some_and(|notice| !targets.contains(notice))
                                {
                                    store_tray.update(cx, |s, cx| {
                                        // A run on show says itself what it asks.
                                        let shown = s.runs_on_show();
                                        let mut elsewhere = fresh.iter();
                                        s.inbox.notice = elsewhere
                                            .find(|target| !shown.contains(target.run()))
                                            .cloned();
                                        cx.notify();
                                    });
                                }
                                for target in fresh {
                                    let notifier = notifier.clone();
                                    let tx = tx.clone();
                                    let daemon = daemon.clone();
                                    let alert = store_tray.read(cx).alert(&target);
                                    let spawned = std::thread::Builder::new()
                                        .name("yunta-alert".into())
                                        .spawn(move || {
                                            let outcome = notifier.notify_case(&alert);
                                            tx.send((daemon, target, outcome))
                                        });
                                    if spawned.is_err() {
                                        store_tray.update(cx, |s, cx| {
                                            s.inbox.alert_error = true;
                                            cx.notify();
                                        });
                                    }
                                }
                            }
                            for (source, target, result) in rx.try_iter() {
                                if source != daemon || !live {
                                    continue;
                                }
                                match result {
                                    Ok(true) => {
                                        cx.activate(true);
                                        if main_handle
                                            .update(cx, |view, window, cx| {
                                                window.activate_window();
                                                view.show_inbox(Some(target), window, cx);
                                                view.connection
                                                    .update(cx, |c, cx| c.refresh_all(cx));
                                            })
                                            .is_err()
                                        {
                                            should_break = true;
                                            return;
                                        }
                                    }
                                    Ok(false) => {}
                                    Err(_) => store_tray.update(cx, |s, cx| {
                                        s.inbox.alert_error = true;
                                        cx.notify();
                                    }),
                                }
                            }
                            if let Some(ref mut tray) = tray_opt {
                                for cmd in tray.drain_commands() {
                                    match cmd {
                                        TrayCommand::ShowMainWindow => {
                                            cx.activate(true);
                                            // best-effort: main window may be closing.
                                            let _ = main_handle.update(cx, |_, window, _| {
                                                window.activate_window();
                                            });
                                        }
                                        TrayCommand::OpenInbox => {
                                            cx.activate(true);
                                            if main_handle
                                                .update(cx, |view, window, cx| {
                                                    window.activate_window();
                                                    view.show_inbox(None, window, cx);
                                                })
                                                .is_err()
                                            {
                                                should_break = true;
                                                return;
                                            }
                                        }
                                        TrayCommand::OpenPalette => {
                                            cx.activate(true);
                                            // best-effort: open Cmd+K continuity switcher on main window.
                                            let _ = main_handle.update(cx, |view, window, cx| {
                                                window.activate_window();
                                                view.open_palette(window, cx);
                                            });
                                        }
                                        TrayCommand::QuitApp => {
                                            store_tray.read(cx).persist_geometry();
                                            cx.quit();
                                            should_break = true;
                                        }
                                    }
                                }
                            }
                        });
                        if should_break {
                            break;
                        }
                    })
                    .detach();
                }

                if let Some(ms) = hold_ms {
                    cx.background_executor()
                        .timer(Duration::from_millis(ms))
                        .await;
                    if let Ok(stats) = handle.update(cx, |view, _, _| view.frame_stats()) {
                        println!(
                            "desktop_frames={} p50_us={} p95_us={} max_us={}",
                            stats.count,
                            stats.median.as_micros(),
                            stats.p95.as_micros(),
                            stats.max.as_micros(),
                        );
                    }
                    cx.update(|cx| {
                        store_for_quit.read(cx).persist_geometry();
                        cx.quit();
                    });
                }
            }
            Err(err) => {
                eprintln!("yunta-desktop: failed to open main window: {err:#}");
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
    });
}
