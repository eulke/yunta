//! Cross-OS system tray companion (`tray-icon` with `ksni` on Linux) and OS-abstracted
//! [`NotificationService`].
//!
//! Safety and portability invariants:
//! - `TrayHandle::try_init` runs strictly on the main GPUI UI thread inside `Application::run`.
//! - Headless environments (such as `xvfb-run` without a D-Bus StatusNotifierWatcher) degrade
//!   gracefully without panicking or failing startup.
//! - Neither the tray menu nor any OS notification ever approves a decision in one click:
//!   every decision action brings the workstation forward and routes to Layer 2 confirmation.

use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// Icon width and height in RGBA pixels (`16x16` monochrome status glyph).
const TRAY_ICON_SIZE_PX: u32 = 16;

/// Bytes per RGBA pixel (`4` channels: R, G, B, A).
const RGBA_BYTES_PER_PIXEL: usize = 4;

/// Environment flag disabling OS tray creation for headless smoke tests.
pub const DISABLE_TRAY_ENV: &str = "YUNTA_DESKTOP_DISABLE_TRAY";

/// Safe, non-destructive actions emitted by the system tray menu or icon click.
///
/// Decision approval is intentionally excluded so operators always confirm through Layer 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    ShowMainWindow,
    OpenPendingDecisions,
    OpenPalette,
    QuitApp,
}

/// Main-thread handle to the native OS system tray icon (`StatusItem` on macOS, `ksni`
/// StatusNotifierItem on Linux, `Shell_NotifyIcon` on Windows).
pub struct TrayHandle {
    tray: TrayIcon,
    _menu: Menu,
    pending_item: MenuItem,
    show_id: MenuId,
    pending_id: MenuId,
    palette_id: MenuId,
    quit_id: MenuId,
    last_pending: usize,
}

impl TrayHandle {
    /// Initializes the OS tray icon on the calling main thread, returning `None` cleanly in
    /// headless environments where no status-notifier daemon or window server is reachable.
    #[must_use]
    pub fn try_init() -> Option<Self> {
        if std::env::var(DISABLE_TRAY_ENV)
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        {
            return None;
        }

        let icon = build_monochrome_tray_icon(false).ok()?;
        let menu = Menu::new();
        let show_item = MenuItem::new("Show Yunta Workstation", true, None);
        let pending_item = MenuItem::new("Pending Decisions (0)", true, None);
        let palette_item = MenuItem::new("Switch Session...", true, None);
        let quit_item = MenuItem::new("Quit Yunta", true, None);

        let show_id = show_item.id().clone();
        let pending_id = pending_item.id().clone();
        let palette_id = palette_item.id().clone();
        let quit_id = quit_item.id().clone();

        if menu
            .append_items(&[
                &show_item,
                &pending_item,
                &palette_item,
                &PredefinedMenuItem::separator(),
                &quit_item,
            ])
            .is_err()
        {
            return None;
        }

        let builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu.clone()))
            .with_tooltip("Yunta Workstation");

        #[cfg(target_os = "macos")]
        let builder = builder.with_icon_templated(icon);
        #[cfg(not(target_os = "macos"))]
        let builder = builder.with_icon(icon);

        match builder.build() {
            Ok(tray) => Some(Self {
                tray,
                _menu: menu,
                pending_item,
                show_id,
                pending_id,
                palette_id,
                quit_id,
                last_pending: 0,
            }),
            Err(err) => {
                eprintln!("yunta-desktop: system tray unavailable in this session ({err}); continuing without tray");
                None
            }
        }
    }

    /// Updates tray tooltip, icon attention dot, and pending decision count when `count` changes.
    pub fn update_pending(&mut self, count: usize) {
        if count == self.last_pending {
            return;
        }
        self.last_pending = count;
        let label = format!("Pending Decisions ({count})");
        self.pending_item.set_text(label);
        let tip = if count == 0 {
            "Yunta Workstation".to_string()
        } else if count == 1 {
            "Yunta Workstation: 1 decision waiting".to_string()
        } else {
            format!("Yunta Workstation: {count} decisions waiting")
        };
        // best-effort: tray daemon may restart independently of the workstation.
        let _ = self.tray.set_tooltip(Some(tip));
        if let Ok(icon) = build_monochrome_tray_icon(count > 0) {
            #[cfg(target_os = "macos")]
            {
                // Preserve template rendering when idle so macOS auto-tints for light/dark bars;
                // disable template only when showing the colored amber pending dot.
                if count == 0 {
                    // best-effort: icon update is purely cosmetic.
                    let _ = self.tray.set_icon_templated(Some(icon));
                } else {
                    // best-effort: icon update is purely cosmetic.
                    let _ = self.tray.set_icon(Some(icon));
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                // best-effort: icon update is purely cosmetic.
                let _ = self.tray.set_icon(Some(icon));
            }
        }
    }

    /// Drains pending tray menu and click events without blocking the UI thread.
    #[must_use]
    pub fn drain_commands(&self) -> Vec<TrayCommand> {
        let mut out = Vec::new();
        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if ev.id == self.show_id {
                out.push(TrayCommand::ShowMainWindow);
            } else if ev.id == self.pending_id {
                out.push(TrayCommand::OpenPendingDecisions);
            } else if ev.id == self.palette_id {
                out.push(TrayCommand::OpenPalette);
            } else if ev.id == self.quit_id {
                out.push(TrayCommand::QuitApp);
            }
        }
        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            if matches!(
                ev,
                TrayIconEvent::Click { .. } | TrayIconEvent::DoubleClick { .. }
            ) {
                out.push(TrayCommand::ShowMainWindow);
            }
        }
        out
    }
}

/// Builds a crisp `16x16` RGBA glyph representing Yunta (plus an upper-right attention dot when
/// `has_pending` is true).
fn build_monochrome_tray_icon(has_pending: bool) -> Result<Icon, tray_icon::BadIcon> {
    let total = (TRAY_ICON_SIZE_PX as usize)
        .saturating_mul(TRAY_ICON_SIZE_PX as usize)
        .saturating_mul(RGBA_BYTES_PER_PIXEL);
    let mut rgba = vec![0u8; total];

    let mut set_px = |x: u32, y: u32, r: u8, g: u8, b: u8, a: u8| {
        if x >= TRAY_ICON_SIZE_PX || y >= TRAY_ICON_SIZE_PX {
            return;
        }
        let base = ((y * TRAY_ICON_SIZE_PX + x) as usize) * RGBA_BYTES_PER_PIXEL;
        if let Some(slice) = rgba.get_mut(base..base + RGBA_BYTES_PER_PIXEL) {
            slice.copy_from_slice(&[r, g, b, a]);
        }
    };

    // Draw a dark subtle outline behind the Y monogram so non-template icons stay
    // legible on both light and dark taskbars/menu bars across all OSes.
    for step in 0..5u32 {
        set_px(2 + step, 3 + step, 28, 32, 38, 220);
        set_px(5 + step, 3 + step, 28, 32, 38, 220);
        set_px(13 - step, 3 + step, 28, 32, 38, 220);
        set_px(10 - step, 3 + step, 28, 32, 38, 220);
    }
    for y in 8..15u32 {
        set_px(6, y, 28, 32, 38, 220);
        set_px(9, y, 28, 32, 38, 220);
    }
    // Draw a geometric Y monogram centered inside the 16x16 canvas.
    for step in 0..5u32 {
        set_px(3 + step, 3 + step, 235, 238, 244, 255);
        set_px(4 + step, 3 + step, 235, 238, 244, 255);
        set_px(12 - step, 3 + step, 235, 238, 244, 255);
        set_px(11 - step, 3 + step, 235, 238, 244, 255);
    }
    for y in 8..14u32 {
        set_px(7, y, 235, 238, 244, 255);
        set_px(8, y, 235, 238, 244, 255);
    }
    if has_pending {
        for y in 1..5u32 {
            for x in 11..15u32 {
                set_px(x, y, 245, 165, 36, 255);
            }
        }
    }

    Icon::from_rgba(rgba, TRAY_ICON_SIZE_PX, TRAY_ICON_SIZE_PX)
}

/// OS-abstracted desktop notification service routing attention strictly to Layer 2 confirmation.
pub trait NotificationService: Send + Sync {
    /// Emits an informational OS notification when a new decision awaits review.
    ///
    /// Never exposes a 1-click approve button; clicking or interacting focuses Yunta to review.
    fn notify_decision_waiting(
        &self,
        run_short: &str,
        node: &str,
        question: &str,
    ) -> Result<(), String>;
}

/// No-op notification service used in headless tests and timed smoke runs.
#[derive(Debug, Default)]
pub struct NoopNotificationService;

impl NotificationService for NoopNotificationService {
    fn notify_decision_waiting(
        &self,
        _run_short: &str,
        _node: &str,
        _question: &str,
    ) -> Result<(), String> {
        Ok(())
    }
}

/// Cross-platform OS notification service backed by `notify-rust` (`zbus` on Linux, native OS
/// notifications on macOS and Windows) with graceful fallback when unbundled or headless.
#[derive(Debug, Default)]
pub struct OsNotificationService;

impl NotificationService for OsNotificationService {
    fn notify_decision_waiting(
        &self,
        run_short: &str,
        node: &str,
        question: &str,
    ) -> Result<(), String> {
        // On macOS, raw unbundled binaries outside a `.app` bundle cannot safely query
        // NSUserNotificationCenter bundle identifiers without macOS logging errors; skip cleanly.
        #[cfg(target_os = "macos")]
        {
            let in_app_bundle = std::env::current_exe()
                .ok()
                .is_some_and(|p| p.to_string_lossy().contains(".app/Contents/MacOS"));
            if !in_app_bundle {
                return Ok(());
            }
        }

        let summary = format!("Yunta decision waiting: r/{run_short} ({node})");
        let body = format!("{question}\nOpen Yunta to review and confirm.");
        notify_rust::Notification::new()
            .summary(&summary)
            .body(&body)
            .show()
            .map(|_| ())
            .map_err(|err| err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_icon_rgba_builder_produces_valid_16x16_icons_for_idle_and_pending() {
        assert!(build_monochrome_tray_icon(false).is_ok());
        assert!(build_monochrome_tray_icon(true).is_ok());
    }

    #[test]
    fn noop_notification_service_succeeds_silently_without_os_side_effects() {
        let svc = NoopNotificationService;
        assert!(svc
            .notify_decision_waiting("69G5FA", "plan-gate", "Approve plan?")
            .is_ok());
    }
}
