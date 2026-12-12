//! Desktop continuity, `Cmd+K` session switcher, non-destructive OS notification
//! routing, tray synchronization, and local vs remote file handoff for [`YuntaApp`].

use std::collections::BTreeSet;

use surco_core::{Ask, NotifyAction, Posture, Step, Stroke};
use yunta_domain::id::RunId;
use yunta_protocol::views::RunView;

use super::{ScreenId, YuntaApp};
use crate::desktop_state::{
    build_desktop_file_handoff, switcher_targets, DesktopContinuityState, DesktopDaemonOption,
    FileHandoff, SwitcherTarget,
};
use crate::intent::Effect;
use crate::plan_review::PlanReviewState;

/// Per-session live UI snapshot preserved alongside [`crate::desktop_state::DesktopSessionFocus`]
/// so switching between real runs (`Run A -> Run B -> Run A`) keeps active `PlanReview` drafts,
/// scroll positions, and screens intact across live updates.
#[derive(Debug, Clone)]
pub(super) struct DesktopSessionViewSnapshot {
    pub screen: ScreenId,
    pub route: String,
    pub active_run: Option<RunView>,
    pub plan_review: Option<PlanReviewState>,
}

impl YuntaApp {
    /// Creates a new application configured for native [`Posture::Desktop`] starting on `Today`
    /// with live [`DesktopContinuityState`] and configured multi-daemon targets.
    #[must_use]
    pub fn new_desktop(
        daemon_label: impl Into<String>,
        is_remote: bool,
        available_daemons: Vec<DesktopDaemonOption>,
    ) -> Self {
        let label = daemon_label.into();
        let active_id = available_daemons
            .iter()
            .find(|d| d.label == label && d.is_remote == is_remote)
            .map(|d| d.id.clone())
            .unwrap_or_else(|| label.clone());
        let mut app = Self::new();
        app.posture = Posture::Desktop;
        app.screen = ScreenId::Today;
        app.current_route = "/today".to_string();
        let mut desktop = DesktopContinuityState::new(&label, "Today");
        desktop.set_active_daemon(active_id, label);
        app.desktop = desktop;
        app.desktop_is_remote = is_remote;
        app.available_daemons = available_daemons;
        app
    }

    /// Saves the active foreground session's open file, scroll offset, focused `PartId`,
    /// unsent draft, and live `PlanReview` state into [`Self::desktop`] before switching.
    pub fn save_desktop_session_snapshot(&mut self) {
        let active_key = self.desktop.active_session.clone();
        let focused = self.focused_part_id.clone();
        let draft = self.live_session.draft.clone();
        let scroll = self
            .plan_review
            .as_ref()
            .map(|pr| pr.scroll)
            .unwrap_or(self.main_scroll);
        let route = self.current_route.clone();
        let cur = self.desktop.current_mut();
        if focused.is_some() {
            cur.focused_part_id = focused;
        }
        cur.unsent_draft = draft;
        cur.scroll_offset = scroll;
        cur.route = Some(route.clone());

        self.desktop_session_views.insert(
            active_key,
            DesktopSessionViewSnapshot {
                screen: self.screen.clone(),
                route,
                active_run: self.active_run.clone(),
                plan_review: self.plan_review.clone(),
            },
        );
    }

    /// Switches foreground desktop focus to `target_session` (`Cmd+K` switcher), preserving
    /// the departing session's state and restoring the target session's open file, scroll
    /// offset, focused `PartId`, `PlanReview` draft, and unsent live-session draft.
    pub fn switch_desktop_session(&mut self, target_session: &str) -> Step<Effect> {
        self.save_desktop_session_snapshot();
        let restored = self.desktop.switch_session(target_session).clone();
        self.live_session.draft = restored.unsent_draft;
        self.focused_part_id = restored.focused_part_id.clone();
        self.restore_focus_part = restored.focused_part_id.clone();
        self.main_scroll = restored.scroll_offset;
        self.session_switcher_open = false;
        self.session_switcher_query.clear();
        self.daemon_popover_anchor = None;
        self.drawer = None;

        let saved_view = self.desktop_session_views.get(target_session).cloned();
        let mut step = Step::handled().with_effect(Effect::SyncTray {
            pending_decisions: self.desktop.pending_decisions,
            title: self.desktop.window_title(),
        });

        if let Some(snapshot) = saved_view {
            self.pending_open_run = None;
            self.screen = snapshot.screen;
            self.current_route = snapshot.route;
            self.active_run = snapshot.active_run;
            self.plan_review = snapshot.plan_review;
            if let Some(pr) = self.plan_review.as_mut() {
                pr.scroll = restored.scroll_offset;
            }
            if let Some(run) = self.active_run.as_ref() {
                step = step.with_effect(Effect::GetRun {
                    run_id: run.id.clone(),
                });
            }
        } else if let Some(run) = self
            .runs
            .iter()
            .find(|r| r.id.as_str() == target_session)
            .cloned()
        {
            let run_id = run.id.clone();
            self.active_run = Some(run);
            self.plan_review = None;
            self.screen = ScreenId::RunMap;
            self.current_route = format!("/runs/{run_id}");
            self.pending_open_run = Some(run_id.clone());
            step = step.with_effect(Effect::GetRun { run_id });
        } else if let Some(pr) = self.plan_review.as_mut() {
            pr.scroll = restored.scroll_offset;
        }
        step
    }

    /// Handles keys while the `Cmd+K` session/destination switcher overlay is open.
    pub(super) fn handle_session_switcher_key(&mut self, stroke: Stroke) -> Step<Effect> {
        match stroke {
            Stroke::Decline => {
                self.session_switcher_open = false;
                self.session_switcher_query.clear();
                if let Some(orig) = self.focused_part_id.clone() {
                    self.restore_focus_part = Some(orig);
                }
                Step::handled()
            }
            Stroke::Backspace => {
                crate::text_edit::pop_last_grapheme(&mut self.session_switcher_query);
                Step::handled()
            }
            Stroke::Char(c) => {
                self.session_switcher_query.push(c);
                Step::handled()
            }
            Stroke::Enter => {
                let metrics_allowed = self.metrics_allowed();
                let targets = switcher_targets(
                    &self.desktop,
                    &self.runs,
                    &self.session_switcher_query,
                    metrics_allowed,
                );
                match targets.first() {
                    Some(SwitcherTarget::Session(sid)) => self.switch_desktop_session(sid),
                    Some(SwitcherTarget::Destination { route, .. }) => {
                        self.navigate_with_effects(route, true)
                    }
                    None => Step::handled(),
                }
            }
            _ => Step::ignored(),
        }
    }

    /// Handles a desktop file-link click: launches `$EDITOR` via [`Effect::OpenLocalFile`]
    /// on a local daemon, or opens a read-only file drawer on a remote server.
    pub fn trigger_desktop_file_handoff(
        &mut self,
        path: &str,
        line: Option<u32>,
        origin_part_id: String,
    ) -> Step<Effect> {
        match build_desktop_file_handoff(path, line, self.desktop_is_remote) {
            FileHandoff::LocalEditor { path, line } => {
                self.desktop.current_mut().open_file = Some(path.clone());
                Step::handled().with_effect(Effect::OpenLocalFile { path, line })
            }
            FileHandoff::RemoteReadOnlyDrawer { path, line } => {
                self.desktop.current_mut().open_file = Some(path.clone());
                let body = self
                    .plan_review
                    .as_ref()
                    .and_then(|pr| pr.decision.proof_files.get(&path))
                    .cloned()
                    .unwrap_or_else(|| {
                        let line_suffix = line.map_or(String::new(), |l| format!(":{l}"));
                        format!(
                            "Remote read-only view for `{path}{line_suffix}` (connected to remote server `{}`).",
                            self.desktop.active_daemon_label
                        )
                    });
                let title = match line {
                    Some(l) => format!("Read-only: {path}:{l}"),
                    None => format!("Read-only: {path}"),
                };
                self.open_drawer(title, origin_part_id, body);
                Step::handled()
            }
        }
    }

    pub(super) fn sync_desktop_pending_and_notify(
        &mut self,
        mut step: Step<Effect>,
    ) -> Step<Effect> {
        let mut waiting_runs: BTreeSet<RunId> = self
            .runs
            .iter()
            .filter(|r| r.decisions.iter().any(|d| d.open))
            .map(|r| r.id.clone())
            .collect();
        for run_id in self.pushed_open_decisions.values() {
            waiting_runs.insert(run_id.clone());
        }
        let pending = waiting_runs.len();
        self.desktop.record_live_news(pending);
        if self.posture != Posture::Desktop {
            return step;
        }
        let mut new_notifications = Vec::new();
        for run in &self.runs {
            for dec in &run.decisions {
                if dec.open && self.notified_decisions.insert(dec.id.clone()) {
                    let act = self.desktop.activate_notification(dec.id.as_str());
                    new_notifications.push(Ask::Notify {
                        id: dec.id.to_string(),
                        title: format!("Decision waiting: {}", run.workflow),
                        body: format!(
                            "{} on {}: inspect evidence before confirming",
                            run.workflow, dec.node
                        ),
                        action: Some(NotifyAction::Navigate(act.route)),
                    });
                }
            }
        }
        for ask in new_notifications {
            step = step.with_ask(ask);
        }
        step.with_effect(Effect::SyncTray {
            pending_decisions: pending,
            title: self.desktop.window_title(),
        })
    }

    pub(super) fn metrics_allowed(&self) -> bool {
        self.policy_status
            .as_ref()
            .is_none_or(|p| !p.active || p.policy.metrics_allowed)
    }
}
