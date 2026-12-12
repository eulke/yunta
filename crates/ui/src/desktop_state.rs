//! Host-independent desktop continuity state for `Posture::Desktop`:
//! - Single-foreground session/worktree focus (`Payments -> API -> Payments` continuity
//!   via `Cmd+K` switcher preserving open file, scroll offset, focused `PartId`, and
//!   unsent draft across live incoming `News`).
//! - Non-destructive notification routing (`Ask::Notify` always opens evidence review
//!   and never approves a decision directly).
//! - Unobtrusive title-bar pending-decision count, multi-daemon selector popover, and
//!   local `$EDITOR` vs remote read-only file handoff.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use surco_core::components::Prose;
use surco_core::{Doc, Route, Stroke, Tone};
use yunta_protocol::views::RunView;

use crate::controls::{ActionBar, ActionButton, NamedField, PickItem, PickList};
use crate::fuzzy::fuzzy_rank;

/// One selectable daemon target surfaced in the desktop title-bar daemon switcher popover.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopDaemonOption {
    pub id: String,
    pub label: String,
    pub is_remote: bool,
}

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
    #[serde(default)]
    pub route: Option<String>,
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

/// One selectable entry produced by the `Cmd+K` session/destination switcher so rendering
/// and keyboard `Enter` execution share the exact same ordered list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitcherTarget {
    Session(String),
    Destination {
        part_id: &'static str,
        label: &'static str,
        route: &'static str,
    },
}

/// Desktop continuity manager preserving single-foreground session state across switches and live updates.
#[derive(Debug, Clone, Default)]
pub struct DesktopContinuityState {
    pub active_session: String,
    pub sessions: BTreeMap<String, DesktopSessionFocus>,
    pub pending_decisions: usize,
    pub active_daemon_id: String,
    pub active_daemon_label: String,
    pub live_news_received: u64,
}

impl DesktopContinuityState {
    /// Initializes desktop continuity state with `daemon_label` and an initial foreground session.
    #[must_use]
    pub fn new(daemon_label: impl Into<String>, initial_session: impl Into<String>) -> Self {
        let label = daemon_label.into();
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
            pending_decisions: 0,
            active_daemon_id: label.clone(),
            active_daemon_label: label,
            live_news_received: 0,
        }
    }

    /// Sets the active daemon identifier and human-readable label.
    pub fn set_active_daemon(&mut self, id: impl Into<String>, label: impl Into<String>) {
        self.active_daemon_id = id.into();
        self.active_daemon_label = label.into();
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
    /// evidence confirmation; never approves a decision directly.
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

/// Renders the calm focus-first desktop title-bar `Screen.chrome`:
/// active foreground session switcher (`Cmd+K`), unobtrusive pending-decision count,
/// daemon selector popover anchor, and quick workspace access.
#[must_use]
pub fn render_desktop_chrome(
    desktop: &DesktopContinuityState,
    active_route: &str,
    metrics_allowed: bool,
) -> Doc {
    let today_label = if desktop.pending_decisions > 0 {
        format!("Today ({} pending)", desktop.pending_decisions)
    } else {
        "Today".to_string()
    };
    let mut buttons = vec![
        ActionButton::new(
            "desktop-open-switcher",
            format!("{} (Cmd+K)", desktop.active_session),
            Stroke::Char('k'),
        )
        .primary(true),
        ActionButton::new("desktop-pending-decisions", today_label, Stroke::Char('1'))
            .primary(active_route == "/today" || active_route == "/"),
        ActionButton::new("nav-work", "Work", Stroke::Char('2'))
            .primary(active_route == "/work" || active_route.starts_with("/runs")),
    ];
    if metrics_allowed {
        buttons.push(
            ActionButton::new("nav-health", "Health", Stroke::Char('3'))
                .primary(active_route == "/health"),
        );
    }
    buttons.push(
        ActionButton::new("nav-knowledge", "Knowledge", Stroke::Char('4'))
            .primary(active_route == "/knowledge"),
    );
    buttons.push(
        ActionButton::new("nav-editor", "Editor", Stroke::Char('e'))
            .primary(active_route == "/editor"),
    );
    buttons.push(ActionButton::new(
        "desktop-daemon-anchor",
        format!("Daemon: {}", desktop.active_daemon_label),
        Stroke::Char('d'),
    ));
    buttons.push(
        ActionButton::new("nav-settings", "Settings", Stroke::Char(','))
            .primary(active_route == "/settings"),
    );
    Doc::new().with(ActionBar::new(buttons))
}

/// Returns the filtered ordered session/run ids shown in the `Cmd+K` switcher so both
/// rendering and indexed pick resolution (`desktop-session-{idx}`) agree identically.
///
/// Preserves canonical ordering when `query` is empty and ranks non-empty queries with
/// `nucleo-matcher` fuzzy scoring.
#[must_use]
pub fn switcher_session_targets(
    desktop: &DesktopContinuityState,
    runs: &[RunView],
    query: &str,
) -> Vec<String> {
    let mut candidates: Vec<(String, Vec<String>)> = Vec::new();
    for (sid, focus) in &desktop.sessions {
        candidates.push((sid.clone(), vec![sid.clone(), focus.worktree_label.clone()]));
    }
    for run in runs {
        let sid = run.id.as_str();
        if desktop.sessions.contains_key(sid) {
            continue;
        }
        let title = format!("Run: {} ({})", run.workflow, sid);
        let mut fields = vec![sid.to_string(), run.workflow.as_str().to_string(), title];
        if let Some(branch) = &run.branch {
            fields.push(branch.clone());
        }
        candidates.push((sid.to_string(), fields));
    }
    fuzzy_rank(candidates, query, |(_, fields)| fields.clone())
        .into_iter()
        .map(|(sid, _)| sid)
        .collect()
}

/// Returns the complete ordered `Cmd+K` switcher candidate list (matching sessions/runs first,
/// followed by matching destinations) so `render_session_switcher_doc` and keyboard `Enter`
/// always agree identically.
#[must_use]
pub fn switcher_targets(
    desktop: &DesktopContinuityState,
    runs: &[RunView],
    query: &str,
    metrics_allowed: bool,
) -> Vec<SwitcherTarget> {
    let mut targets: Vec<SwitcherTarget> = switcher_session_targets(desktop, runs, query)
        .into_iter()
        .map(SwitcherTarget::Session)
        .collect();

    let destinations: &[(&str, &str, &str, bool)] = &[
        (
            "nav-today",
            "Today (Glance & waiting decisions)",
            "/today",
            true,
        ),
        (
            "nav-work",
            "Work (Runs, Merge Queue, Initiatives)",
            "/work",
            true,
        ),
        (
            "nav-health",
            "Health (Metrics & flaky tests)",
            "/health",
            metrics_allowed,
        ),
        (
            "nav-knowledge",
            "Knowledge & learning proposals",
            "/knowledge",
            true,
        ),
        (
            "nav-editor",
            "Workflow editor (Canvas & YAML)",
            "/editor",
            true,
        ),
        (
            "nav-settings",
            "Settings (Person, Project, Organization)",
            "/settings",
            true,
        ),
    ];
    let allowed_dests: Vec<(&'static str, &'static str, &'static str)> = destinations
        .iter()
        .filter(|&&(_, _, _, allowed)| allowed)
        .map(|&(part_id, label, route, _)| (part_id, label, route))
        .collect();
    for (part_id, label, route) in fuzzy_rank(allowed_dests, query, |&(_, label, route)| {
        vec![label.to_string(), route.to_string()]
    }) {
        targets.push(SwitcherTarget::Destination {
            part_id,
            label,
            route,
        });
    }
    targets
}

/// Renders the `Cmd+K` session/worktree switcher and destination jump palette overlay.
#[must_use]
pub fn render_session_switcher_doc(
    desktop: &DesktopContinuityState,
    runs: &[RunView],
    query: &str,
    metrics_allowed: bool,
) -> Doc {
    let mut items = Vec::new();
    let mut session_idx = 0usize;
    for target in switcher_targets(desktop, runs, query, metrics_allowed) {
        match target {
            SwitcherTarget::Session(sid) => {
                if let Some(focus) = desktop.sessions.get(&sid) {
                    let detail = if !focus.unsent_draft.is_empty() {
                        format!("draft saved ({})", focus.unsent_draft)
                    } else if let Some(ref f) = focus.open_file {
                        format!("{f} (scroll {})", focus.scroll_offset)
                    } else {
                        "foreground session".to_string()
                    };
                    items.push(
                        PickItem::new(
                            format!("desktop-session-{session_idx}"),
                            format!("Session: {}", focus.worktree_label),
                            detail,
                            desktop.active_session == sid,
                        )
                        .tone(Tone::Running),
                    );
                } else if let Some(run) = runs.iter().find(|r| r.id.as_str() == sid) {
                    let detail = run
                        .branch
                        .clone()
                        .unwrap_or_else(|| format!("rev {}", run.revision));
                    items.push(PickItem::new(
                        format!("desktop-session-{session_idx}"),
                        format!("Run: {} ({})", run.workflow, sid),
                        detail,
                        desktop.active_session == sid,
                    ));
                }
                session_idx += 1;
            }
            SwitcherTarget::Destination { part_id, label, .. } => {
                items.push(PickItem::new(part_id, label, "destination", false));
            }
        }
    }

    let mut doc = Doc::new()
        .with(NamedField::new(
            "desktop-switcher-query",
            "Filter",
            query,
            "Type session, worktree, run, or destination",
        ))
        .with(ActionBar::new([ActionButton::new(
            "desktop-switcher-close",
            "Close",
            Stroke::Decline,
        )]));
    if items.is_empty() {
        doc = doc.with(Prose::new("No sessions or destinations match the query."));
    } else {
        doc = doc.with(PickList::new(items));
    }
    doc
}

/// Renders the multi-daemon selector popover anchored to the title bar daemon control.
#[must_use]
pub fn render_daemon_popover_doc(
    daemons: &[DesktopDaemonOption],
    active_daemon_id: &str,
    active_label: &str,
) -> Doc {
    let items: Vec<PickItem> = daemons
        .iter()
        .enumerate()
        .map(|(idx, opt)| {
            let kind = if opt.is_remote { "remote" } else { "local" };
            PickItem::new(
                format!("desktop-daemon-pick-{idx}"),
                opt.label.clone(),
                kind,
                opt.id == active_daemon_id,
            )
            .tone(if opt.is_remote {
                Tone::Muted
            } else {
                Tone::Done
            })
        })
        .collect();
    let mut doc = Doc::new();
    if items.is_empty() {
        doc = doc.with(Prose::new(format!("Connected to `{active_label}`.")));
    } else {
        doc = doc.with(PickList::new(items));
    }
    doc.with(ActionBar::new([ActionButton::new(
        "desktop-daemon-close",
        "Close",
        Stroke::Decline,
    )]))
}

#[cfg(test)]
mod tests {
    use super::*;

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

        desk.switch_session("API");
        {
            let api = desk.current_mut();
            api.open_file = Some("crates/api/src/routes.rs".into());
            api.scroll_offset = 32;
            api.unsent_draft = "Verify rate limiter".into();
        }

        desk.record_live_news(2);
        assert!(desk.window_title().contains("(2 pending)"));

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
    fn notification_activation_and_file_handoff_rules_hold() {
        let desk = DesktopContinuityState::new("team-server", "Payments");
        let act = desk.activate_notification("DEC-99");
        assert_eq!(act.route.path, "/decisions/DEC-99");
        assert!(act.requires_layer2_confirmation);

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

    #[test]
    fn switcher_targets_include_filtered_destinations_and_sessions() {
        let desk = DesktopContinuityState::new("local-daemon", "Payments");
        let hits = switcher_targets(&desk, &[], "health", true);
        assert!(hits.iter().any(|t| matches!(
            t,
            SwitcherTarget::Destination {
                route: "/health",
                ..
            }
        )));
        let hidden = switcher_targets(&desk, &[], "health", false);
        assert!(hidden.is_empty());
    }
}
