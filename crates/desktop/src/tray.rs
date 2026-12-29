//! Cross-OS system tray companion (`tray-icon` with `ksni` on Linux) and OS-abstracted
//! [`NotificationService`].
//!
//! Safety and portability invariants:
//! - `TrayHandle::try_init` runs strictly on the main GPUI UI thread inside `Application::run`.
//! - Headless environments (such as `xvfb-run` without a D-Bus StatusNotifierWatcher) degrade
//!   gracefully without panicking or failing startup.
//! - Neither the tray menu nor any OS notification ever approves a decision in one click:
//!   every decision action brings the workstation forward, to the window of the run that asks.

use crate::inbox::{cases_in_words, Alert, InboxTarget};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};
use yunta_domain::breakdown::Breakdown;

/// Environment flag disabling OS tray creation for headless smoke tests.
pub const DISABLE_TRAY_ENV: &str = "YUNTA_DESKTOP_DISABLE_TRAY";

/// Safe, non-destructive actions emitted by the system tray menu or icon click.
///
/// Decision approval is intentionally excluded so operators always confirm through Layer 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    ShowMainWindow,
    OpenInbox,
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
    shows: Breakdown,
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

        let icon = build_tray_icon(false)?;
        let menu = Menu::new();
        let show_item = MenuItem::new("Show Yunta Workstation", true, None);
        let pending_item = MenuItem::new("Inbox", true, None);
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
                shows: Breakdown::default(),
            }),
            Err(err) => {
                eprintln!("yunta-desktop: system tray unavailable in this session ({err}); continuing without tray");
                None
            }
        }
    }

    /// Says in the menu, in the tooltip and with a dot how many cases need the person.
    pub fn show(&mut self, needs_you: &Breakdown) {
        if self.shows == *needs_you {
            return;
        }
        self.shows = needs_you.clone();
        let is_idle = needs_you.total() == 0;
        let (label, tip) = if is_idle {
            ("Inbox".to_owned(), "Yunta Workstation".to_owned())
        } else {
            let tip = format!("Yunta Workstation · {}", cases_in_words(needs_you));
            (format!("Inbox {}", needs_you.total()), tip)
        };
        self.pending_item.set_text(label);
        // best-effort: tray daemon may restart independently of the workstation.
        let _ = self.tray.set_tooltip(Some(tip));
        if let Some(icon) = build_tray_icon(!is_idle) {
            #[cfg(target_os = "macos")]
            {
                // Preserve template rendering when idle so macOS auto-tints for light/dark bars;
                // disable template only when showing the colored amber pending dot.
                if is_idle {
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
                out.push(TrayCommand::OpenInbox);
            } else if ev.id == self.palette_id {
                out.push(TrayCommand::OpenPalette);
            } else if ev.id == self.quit_id {
                out.push(TrayCommand::QuitApp);
            }
        }
        #[cfg(not(target_os = "macos"))]
        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            if matches!(
                ev,
                TrayIconEvent::Click {
                    button: tray_icon::MouseButton::Left,
                    button_state: tray_icon::MouseButtonState::Up,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: tray_icon::MouseButton::Left,
                    ..
                }
            ) {
                out.push(TrayCommand::ShowMainWindow);
            }
        }
        #[cfg(target_os = "macos")]
        while TrayIconEvent::receiver().try_recv().is_ok() {
            // On macOS, clicking the NSStatusItem opens the attached dropdown menu natively;
            // raising the main window on that same click steals focus away from the menu.
        }
        out
    }
}

/// Keeps the small mark available without a resource directory beside the binary.
fn tray_image(has_pending: bool) -> Option<image::RgbaImage> {
    let mut mark =
        image::load_from_memory_with_format(include_bytes!("buey.png"), image::ImageFormat::Png)
            .ok()?
            .into_rgba8();
    if has_pending {
        // Keep the amber badge clear of the right horn on the 16-pixel canvas.
        for (x, y, pixel) in mark.enumerate_pixels_mut() {
            if x >= 11 && y < 5 {
                *pixel = match (x, y) {
                    (13..=14, 0..=3) | (12..=15, 1..=2) => image::Rgba([245, 165, 36, 255]),
                    _ => image::Rgba([0, 0, 0, 0]),
                };
            }
        }
    }
    Some(mark)
}

fn build_tray_icon(has_pending: bool) -> Option<Icon> {
    let mark = tray_image(has_pending)?;
    let (width, height) = mark.dimensions();
    Icon::from_rgba(mark.into_raw(), width, height).ok()
}

/// Emits a single passive alert for a newly actionable case. Only an explicit
/// click opens Yunta. [`DesktopStore::alert`] says what crosses the OS boundary.
///
/// [`DesktopStore::alert`]: crate::workspace::DesktopStore::alert
pub trait NotificationService: Send + Sync {
    fn notify_case(&self, alert: &Alert) -> Result<bool, String>;
}

#[derive(Debug, Default)]
pub struct NoopNotificationService;

impl NotificationService for NoopNotificationService {
    fn notify_case(&self, _alert: &Alert) -> Result<bool, String> {
        Ok(false)
    }
}

#[derive(Debug, Default)]
pub struct OsNotificationService;

impl NotificationService for OsNotificationService {
    fn notify_case(&self, alert: &Alert) -> Result<bool, String> {
        #[cfg(target_os = "macos")]
        if !std::env::current_exe()
            .is_ok_and(|p| p.to_string_lossy().contains(".app/Contents/MacOS"))
        {
            return Err("Desktop alerts require a packaged app on macOS.".into());
        }
        let handle = notify_rust::Notification::new()
            .summary(&format!("Yunta · {}", alert.title))
            .body(&alert.text)
            .action("review", "Review")
            .show()
            .map_err(|err| {
                eprintln!("yunta-desktop: desktop notification failed: {err}");
                "Desktop notification could not be displayed.".to_string()
            })?;
        let mut open = false;
        handle.wait_for_action(|action| open = matches!(action, "default" | "review" | "Review"));
        Ok(open)
    }
}

#[derive(Default)]
pub(crate) struct NotificationTracker {
    daemon: Option<String>,
    live: std::collections::BTreeSet<InboxTarget>,
}

impl NotificationTracker {
    pub fn reconcile(&mut self, daemon: &str, targets: &[InboxTarget]) -> Vec<InboxTarget> {
        let fresh = if self.daemon.as_deref() == Some(daemon) {
            targets
                .iter()
                .filter(|target| !self.live.contains(*target))
                .cloned()
                .collect()
        } else {
            self.daemon = Some(daemon.to_owned());
            Vec::new()
        };
        self.live = targets.iter().cloned().collect();
        fresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_attention_badge_leaves_the_face_intact() -> Result<(), &'static str> {
        let idle = tray_image(false).ok_or("missing idle icon")?;
        let pending = tray_image(true).ok_or("missing pending icon")?;
        assert_eq!(idle.dimensions(), (16, 16));
        assert_eq!(pending.dimensions(), idle.dimensions());
        assert_ne!(idle.get_pixel(13, 1), pending.get_pixel(13, 1));
        for (x, y, pixel) in idle.enumerate_pixels() {
            if x < 11 || y >= 5 {
                assert_eq!(pixel, pending.get_pixel(x, y));
            }
        }
        assert!(build_tray_icon(false).is_some());
        assert!(build_tray_icon(true).is_some());
        Ok(())
    }

    #[test]
    fn noop_notification_service_succeeds_silently_without_os_side_effects() {
        let svc = NoopNotificationService;
        let alert = Alert {
            title: "Run stopped".to_owned(),
            text: String::new(),
        };
        assert_eq!(svc.notify_case(&alert), Ok(false));
    }

    #[test]
    fn repeated_alerts_are_quiet_and_recovery_rearms_the_next_stop() {
        use yunta_domain::id::{DecisionId, RunId};
        let mut tracker = NotificationTracker::default();
        let stop = InboxTarget::Run(RunId::example());
        let decision = InboxTarget::Decision(RunId::example(), DecisionId::example());
        let open = std::slice::from_ref(&decision);
        let stopped = std::slice::from_ref(&stop);
        assert!(tracker.reconcile("local", open).is_empty());
        assert_eq!(tracker.reconcile("local", stopped), stopped);
        assert!(tracker.reconcile("local", stopped).is_empty());
        assert!(tracker.reconcile("local", &[]).is_empty());
        assert_eq!(tracker.reconcile("local", stopped), stopped);
        assert_eq!(tracker.reconcile("local", open), open);
        assert!(tracker.reconcile("team", stopped).is_empty());
    }
}
