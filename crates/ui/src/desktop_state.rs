//! Host-independent desktop continuity state for `Posture::Desktop`:
//! - Single-foreground session/worktree focus (`Payments -> API -> Payments` continuity
//!   via `Cmd+K` switcher preserving open file, scroll offset, focused `PartId`, and
//!   unsent draft across live incoming `News`).
//! - Evidence drawer invocation with exact origin `PartId` focus restoration.
//! - Non-destructive notification routing (`Ask::Notify` ALWAYS opens Layer 2 evidence
//!   confirmation and never approves a decision directly).
//! - Unobtrusive title-bar pending-decision count and local vs remote `Link::file` handoff.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use surco_core::components::{Fields, Heading, Prose};
use surco_core::{Doc, PartId, Route};

/// Per-session UI continuity snapshot preserved when switching foreground worktrees/sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopSessionFocus {
    pub session_id: String,
    pub worktree_label: String,
    #[serde(default)]
    pub open_file: Option<String>,
    #[serde(default)]
    pub scroll_offset: usize,
    #[serde(default)]
    pub focused_part_id: Option<String>,
    #[serde(default)]
    pub unsent_draft: String,
}

/// Active invoked evidence drawer state tracking the exact triggering [`PartId`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopDrawerState {
    pub title: String,
    pub origin_part_id: PartId,
    pub split_ratio_pct: u8,
}

/// Action returned when activating a native OS notification or system-tray decision item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationActivation {
    pub route: Route,
    pub decision_id: String,
    pub requires_layer2_confirmation: bool,
}

/// Target for opening a file link from the desktop window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileHandoff {
    /// Local daemon connection: launch `$EDITOR` or terminal at `path:line`.
    LocalEditor { path: String, line: Option<u32> },
    /// Remote team server connection: open read-only file drawer inside the window.
    RemoteReadOnlyDrawer { path: String, line: Option<u32> },
}

/// Desktop continuity manager preserving single-foreground session state across switches and live updates.
#[derive(Debug, Clone, Default)]
pub struct DesktopContinuityState {
    pub active_session: String,
    pub sessions: BTreeMap<String, DesktopSessionFocus>,
    pub drawer: Option<DesktopDrawerState>,
    pub pending_decisions: usize,
    pub active_daemon_label: String,
    pub live_news_received: u64,
}

impl DesktopContinuityState {
    /// Initializes desktop continuity state with `daemon_label` and an initial foreground session.
    #[must_use]
    pub fn new(daemon_label: impl Into<String>, initial_session: impl Into<String>) -> Self {
        let sid = initial_session.into();
        let mut sessions = BTreeMap::new();
        sessions.insert(
            sid.clone(),
            DesktopSessionFocus {
                session_id: sid.clone(),
                worktree_label: sid.clone(),
                ..Default::default()
            },
        );
        Self {
            active_session: sid,
            sessions,
            drawer: None,
            pending_decisions: 0,
            active_daemon_label: daemon_label.into(),
            live_news_received: 0,
        }
    }

    /// Returns a reference to the active foreground session's preserved continuity state.
    #[must_use]
    pub fn current(&self) -> Option<&DesktopSessionFocus> {
        self.sessions.get(&self.active_session)
    }

    /// Returns a mutable reference to the active foreground session's preserved continuity state.
    pub fn current_mut(&mut self) -> &mut DesktopSessionFocus {
        let key = self.active_session.clone();
        self.sessions
            .entry(key.clone())
            .or_insert_with(|| DesktopSessionFocus {
                session_id: key.clone(),
                worktree_label: key,
                ..Default::default()
            })
    }

    /// Switches foreground focus to `target_session` (`Cmd+K` switcher), preserving the previous
    /// session's open file, scroll offset, focused `PartId`, and unsent draft intact.
    pub fn switch_session(&mut self, target_session: impl Into<String>) -> &DesktopSessionFocus {
        let target = target_session.into();
        self.sessions
            .entry(target.clone())
            .or_insert_with(|| DesktopSessionFocus {
                session_id: target.clone(),
                worktree_label: target.clone(),
                ..Default::default()
            });
        self.active_session = target;
        self.current_mut()
    }

    /// Records arrival of background live `News` without disturbing any session's draft, scroll, or focus.
    pub fn record_live_news(&mut self, pending_decisions: usize) {
        self.live_news_received = self.live_news_received.saturating_add(1);
        self.pending_decisions = pending_decisions;
    }

    /// Opens an invoked evidence drawer while recording the exact `origin_part_id` for focus restoration.
    pub fn open_drawer(&mut self, title: impl Into<String>, origin_part_id: PartId) {
        self.drawer = Some(DesktopDrawerState {
            title: title.into(),
            origin_part_id,
            split_ratio_pct: 42,
        });
    }

    /// Closes the evidence drawer and returns the exact [`PartId`] that must regain focus.
    pub fn close_drawer(&mut self) -> Option<PartId> {
        self.drawer.take().map(|d| d.origin_part_id)
    }

    /// Formats the unobtrusive title-bar label including pending decision count when non-zero.
    #[must_use]
    pub fn window_title(&self) -> String {
        if self.pending_decisions > 0 {
            format!(
                "Yunta - {} ({} pending) [{}]",
                self.active_session, self.pending_decisions, self.active_daemon_label
            )
        } else {
            format!(
                "Yunta - {} [{}]",
                self.active_session, self.active_daemon_label
            )
        }
    }

    /// Routes an activated OS notification (`Ask::Notify`) or tray decision entry strictly to
    /// Layer 2 evidence confirmation; never approves a decision directly.
    #[must_use]
    pub fn activate_notification(&self, decision_id: &str) -> NotificationActivation {
        NotificationActivation {
            route: Route::push(format!("/decisions/{decision_id}")),
            decision_id: decision_id.to_string(),
            requires_layer2_confirmation: true,
        }
    }
}

/// Resolves a desktop `Link::file` handoff depending on whether the client is connected
/// to a local daemon or a remote team server.
#[must_use]
pub fn build_desktop_file_handoff(
    path: &str,
    line: Option<u32>,
    is_remote_server: bool,
) -> FileHandoff {
    if is_remote_server {
        FileHandoff::RemoteReadOnlyDrawer {
            path: path.to_string(),
            line,
        }
    } else {
        FileHandoff::LocalEditor {
            path: path.to_string(),
            line,
        }
    }
}

/// Renders a summary Surco [`Doc`] of the active desktop session focus and pending queue.
#[must_use]
pub fn render_desktop_session_doc(state: &DesktopContinuityState) -> Doc {
    let mut fields = Fields::new()
        .push_if("Daemon", state.active_daemon_label.clone())
        .push_if("Foreground session", state.active_session.clone())
        .push_if("Pending decisions", state.pending_decisions.to_string());
    if let Some(cur) = state.current() {
        if let Some(ref file) = cur.open_file {
            fields = fields.push_if(
                "Open file",
                format!("{file} (scroll {})", cur.scroll_offset),
            );
        }
        if !cur.unsent_draft.is_empty() {
            fields = fields.push_if("Draft", cur.unsent_draft.clone());
        }
    }
    let mut doc = Doc::new()
        .with(Heading::new("Desktop Workspace"))
        .with(fields);
    if let Some(ref drawer) = state.drawer {
        doc = doc.with(Prose::new(format!(
            "Evidence drawer open: {} (split {}%)",
            drawer.title, drawer.split_ratio_pct
        )));
    }
    doc
}

#[cfg(test)]
mod tests {
    use super::*;
    use surco_test::check_plain;

    #[test]
    fn switching_sessions_a_to_b_to_a_under_live_news_preserves_file_scroll_focus_and_draft() {
        let mut desk = DesktopContinuityState::new("local-daemon", "Payments");
        {
            let cur = desk.current_mut();
            cur.open_file = Some("crates/payments/src/charge.rs".into());
            cur.scroll_offset = 148;
            cur.focused_part_id = Some("part:plan:task-charge".into());
            cur.unsent_draft = "Check idempotency key header".into();
        }

        // Switch Payments -> API via Cmd+K.
        desk.switch_session("API");
        {
            let api = desk.current_mut();
            api.open_file = Some("crates/api/src/routes.rs".into());
            api.scroll_offset = 32;
            api.unsent_draft = "Verify rate limiter".into();
        }

        // Background live News arrive while viewing API!
        desk.record_live_news(2);
        assert!(desk.window_title().contains("(2 pending)"));

        // Switch back API -> Payments and confirm EVERY field survived intact!
        let restored = desk.switch_session("Payments").clone();
        assert_eq!(
            restored.open_file.as_deref(),
            Some("crates/payments/src/charge.rs")
        );
        assert_eq!(restored.scroll_offset, 148);
        assert_eq!(
            restored.focused_part_id.as_deref(),
            Some("part:plan:task-charge")
        );
        assert_eq!(restored.unsent_draft, "Check idempotency key header");
    }

    #[test]
    fn evidence_drawer_restores_exact_origin_part_and_notify_routes_to_layer2() {
        let mut desk = DesktopContinuityState::new("team-server", "Payments");
        let origin = PartId::new("decision:plan:4-6");
        desk.open_drawer("Plan Diff Evidence", origin.clone());
        let doc = render_desktop_session_doc(&desk);
        assert!(check_plain(&doc).is_ok());

        let restored_focus = desk.close_drawer();
        assert_eq!(restored_focus, Some(origin));

        // Activating Ask::Notify routes strictly to Layer 2 confirmation (never direct approve).
        let act = desk.activate_notification("DEC-99");
        assert_eq!(act.route.path, "/decisions/DEC-99");
        assert!(act.requires_layer2_confirmation);

        // Local vs remote file handoff.
        assert_eq!(
            build_desktop_file_handoff("src/lib.rs", Some(42), false),
            FileHandoff::LocalEditor {
                path: "src/lib.rs".into(),
                line: Some(42),
            }
        );
        assert_eq!(
            build_desktop_file_handoff("src/lib.rs", Some(42), true),
            FileHandoff::RemoteReadOnlyDrawer {
                path: "src/lib.rs".into(),
                line: Some(42),
            }
        );
    }
}
