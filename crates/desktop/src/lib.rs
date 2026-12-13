//! Native GPUI desktop engineering workstation for Yunta across macOS, Linux,
//! and Windows.
//!
//! Its map:
//!
//! - `actions`: Native GPUI actions, cross-platform keybindings, and OS menu bars.
//! - `connection`: Shared multi-window daemon client (`Unix` + authenticated `WSS` push) with epoch fencing.
//! - `geometry`: Atomic persistence for window bounds, dock widths, zoom, theme, and session tabs.
//! - `preview`: Deterministic offline seeded preview dataset used only with `--preview`.
//! - `terminal`: Embedded `cfg(unix)` worktree PTY terminal (`portable-pty` + `vt100`) and remote/Windows fallback.
//! - `theme`: Direct `surco-tokens` to GPUI color, typography, shadow, spacing, and ANSI palette mapper.
//! - `views`: IME `TextInput`, virtualized Agent voice stream + steer composer, Raycast `Cmd+K` switcher, and Layer 2 confirmation sheet.
//! - `windows`: Focus-first 5-dock main workstation window and true multi-window tear-off manager.
//! - `workspace`: Shared reactive `DesktopStore` preserving continuity, canonical tear-offs, and confirmation safety gates.

pub mod actions;
pub mod connection;
pub mod geometry;
pub mod preview;
pub mod terminal;
pub mod theme;
pub mod views;
pub mod windows;
pub mod workspace;

use std::path::PathBuf;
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
pub use geometry::{
    default_geometry_path, load_workspace_geometry, save_workspace_geometry,
    PersistedWorkspaceGeometry, WindowGeometry,
};
pub use windows::{FrameStats, MainWindow, TearOffWindow};
pub use workspace::{
    ConfirmationBlockReason, DaemonOption, DesktopStore, EditorTab, FocusedPane, OperationalState,
    PaletteCommand, PaletteGroup, PaletteItem, PaletteTarget, SessionContinuity, TabKind,
    TearOffToggleOutcome, WindowOrigin,
};

/// Minimum window width enforced by the OS window manager (`728px` Focus Frame floor).
const WINDOW_MIN_WIDTH_PX: f32 = 728.0;

/// Minimum window height enforced by the OS window manager (`520px`).
const WINDOW_MIN_HEIGHT_PX: f32 = 520.0;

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
        let target = DaemonTarget::OfflinePreview;
        Self {
            available_targets: vec![target.clone()],
            target,
            geometry_path: Some(default_geometry_path()),
            yunta_bin: None,
        }
    }
}

/// Launches the native GPUI Yunta desktop workstation.
pub fn launch_desktop(config: DesktopConfig, runtime: tokio::runtime::Handle) {
    let geometry_path = config
        .geometry_path
        .or_else(|| Some(default_geometry_path()));
    let persisted = geometry_path
        .as_deref()
        .map(load_workspace_geometry)
        .unwrap_or_default();

    let mut targets = config.available_targets;
    if !targets.iter().any(|t| t.id() == config.target.id()) {
        targets.insert(0, config.target.clone());
    }
    let daemon_options: Vec<DaemonOption> = targets.iter().map(DaemonTarget::to_option).collect();
    let active_option = config.target.to_option();

    let transport: Arc<dyn DesktopTransport> = Arc::new(TargetDesktopTransport::with_targets(
        config.target,
        targets,
        config.yunta_bin,
    ));

    let hold_ms = std::env::var(QUIT_AFTER_MS_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok());
    let ready_file = std::env::var(READY_FILE_ENV).ok();

    gpui_platform::application().run(move |cx: &mut GpuiApp| {
        cx.bind_keys(build_keybindings());
        cx.set_menus(build_app_menus());
        cx.on_action(|_: &actions::QuitApp, cx: &mut GpuiApp| {
            cx.quit();
        });
        cx.on_window_closed(|cx: &mut GpuiApp, _window_id| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);

        let store = cx.new(|_| {
            DesktopStore::new(
                active_option,
                daemon_options,
                persisted.clone(),
                geometry_path,
            )
        });
        let connection = cx.new(|cx| DaemonConnection::new(transport, runtime, store.clone(), cx));

        let main_geom = persisted.main_window;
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
        let open_task = cx.open_window(options, move |window, cx| {
            let main_view = cx.new(|cx| MainWindow::new(store_for_win, conn_for_win, window, cx));
            let focus = main_view.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
            main_view
        });

        let store_for_quit = store.clone();
        cx.spawn(async move |cx: &mut gpui::AsyncApp| match open_task.await {
            Ok(handle) => {
                if let Some(path) = ready_file {
                    // blocking: tiny readiness marker written once after window creation.
                    if std::fs::write(path, "ready\n").is_err() {}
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
