//! Focus-first 5-dock native GPUI main workstation window.
//!
//! Layout silhouette:
//! - Unified `38px` custom transparent titlebar holding session tabs, quiet
//!   Inbox, multi-daemon switcher popover, and tear-off toggle.
//! - Left dock (`256px`, `Cmd+B`): repo/session tree with right-click context
//!   menu, worktree Files tree, and native `ExternalPaths` folder drag-and-drop.
//! - Center pane group (`surface_base`): `32px` tab strip, `24px` breadcrumb
//!   with local `$EDITOR` handoff, active buffer + optional `Cmd+\` right split,
//!   and bottom embedded PTY dock (`Ctrl+\``).
//! - Right dock (`384px`, `Alt+Cmd+B`): virtualized Agent voice stream and
//!   persistent Steer Composer.
//! - Status bar (`24px`): daemon connection health, latency, branch, pending
//!   count, cursor location, zoom %, and theme mode toggle.
//!
//! Auto-adapts cleanly at narrow widths (`< 1024px`, such as `728px` Focus Frame)
//! by keeping the center pane legible while docks remain one chord away.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{
    div, prelude::*, px, uniform_list, Context, Entity, ExternalPaths, FocusHandle, Focusable,
    KeyDownEvent, MouseButton, MouseMoveEvent, MouseUpEvent, Render, SharedString,
    UniformListScrollHandle, Window, WindowControlArea,
};
use surco_tokens::{RadiusStep, Space, TypeRole};
use yunta_domain::event::RunStatus;
use yunta_protocol::methods::Method;
use yunta_protocol::views::RunView;

use crate::actions::{
    ArmAdjust, ArmApprove, CloseTab, CycleTheme, DismissOverlay, FocusAgent, FocusComposer,
    FocusFiles, FocusSessions, InterruptSession, MaximizeTerminal, NewSession, NextTab,
    OpenInEditor, OpenInbox, OpenPalette, OpenSettings, PrevTab, QuitApp, RefreshDaemon,
    ReturnToWork, SplitRight, ToggleDiffMode, ToggleLeftDock, ToggleProofFold, ToggleRightDock,
    ToggleTearOff, ToggleTerminal, VerifyReceipt, ZoomIn, ZoomOut, ZoomReset, PRIMARY_MOD_LABEL,
};
use crate::connection::DaemonConnection;
use crate::geometry::{
    FOCUS_FRAME_BREAKPOINT_PX, MAX_BOTTOM_DOCK_PX, MAX_LEFT_DOCK_PX, MAX_RIGHT_DOCK_PX,
    MIN_BOTTOM_DOCK_PX, MIN_LEFT_DOCK_PX, MIN_RIGHT_DOCK_PX,
};
use crate::terminal::TerminalPane;
use crate::theme::{mono_font_family, ui_font_family, ZOOM_STEP};
use crate::views::canvas::WorkflowCanvasView;
use crate::views::confirmation::ConfirmationSheet;
use crate::views::diff_and_plan::{FileInspectorView, PlanReviewView};
use crate::views::factory_views::FactoryWorkspaceView;
use crate::views::palette::PaletteOverlay;
use crate::views::session_view::AgentDockView;
use crate::views::text_input::{TextInput, TextInputEvent};
use crate::windows::tearoff::{execute_canonical_tear_off, render_tab_body, TabViewHosts};
use crate::workspace::{
    run_status_glyph, DesktopStore, FactorySection, FocusedPane, ProjectEntry, TabKind,
    WindowOrigin, WorktreeFileStatus, CONFIRMATION_ARM_LOCK_MS,
};

/// Unified custom titlebar height in logical pixels (`38px`).
const TITLEBAR_HEIGHT_PX: f32 = 38.0;

/// Left inset reserved on macOS for native window traffic lights (`76px`).
#[cfg(target_os = "macos")]
const MACOS_TRAFFIC_LIGHT_INSET_PX: f32 = 76.0;

/// Center pane tab strip height in logical pixels (`32px`).
const PANE_TAB_STRIP_PX: f32 = 32.0;

/// Breadcrumb row height in logical pixels (`24px`).
const BREADCRUMB_HEIGHT_PX: f32 = 24.0;

/// Status bar height in logical pixels (`24px`).
const STATUS_BAR_HEIGHT_PX: f32 = 24.0;

/// Maximum number of frame durations retained in the ring buffer (`1,000`).
const FRAME_RING_CAP: usize = 1000;

/// Trailing debounce interval in milliseconds before writing resized main window bounds to disk (`250ms`).
const BOUNDS_PERSIST_DEBOUNCE_MS: u64 = 250;

/// Summary percentiles computed across rendered frames for runtime performance checks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameStats {
    pub count: usize,
    pub median: Duration,
    pub p95: Duration,
    pub max: Duration,
}

impl FrameStats {
    /// Computes count, median (p50), p95, and max over `samples`.
    #[must_use]
    pub fn from_samples(samples: &[Duration]) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let n = sorted.len();
        let median = sorted.get(n / 2).copied().unwrap_or(Duration::ZERO);
        let p95_idx = (n.saturating_mul(95) / 100).min(n.saturating_sub(1));
        let p95 = sorted.get(p95_idx).copied().unwrap_or(Duration::ZERO);
        let max = sorted.last().copied().unwrap_or(Duration::ZERO);
        Self {
            count: n,
            median,
            p95,
            max,
        }
    }
}

/// Logical width/height of dock drag-resize splitter grab zones (`4px`).
const DOCK_SPLITTER_PX: f32 = 4.0;

/// Active dock boundary drag state tracked inside [`MainWindow`].
#[derive(Debug, Clone, Copy, PartialEq)]
enum DockResizeDrag {
    Left { start_x: f32, start_px: f32 },
    Right { start_x: f32, start_px: f32 },
    Bottom { start_y: f32, start_px: f32 },
}

/// Groups `runs` under their owning [`ProjectEntry`] by matching `run.project`
/// (exact path or name) and falling back to worktree path containment. Unmatched
/// runs are returned in the trailing overflow vector so no run is ever dropped.
#[must_use]
pub fn group_runs_by_project<'a>(
    projects: &'a [ProjectEntry],
    runs: &'a [RunView],
) -> (Vec<(&'a ProjectEntry, Vec<&'a RunView>)>, Vec<&'a RunView>) {
    let mut grouped: Vec<(&'a ProjectEntry, Vec<&'a RunView>)> =
        projects.iter().map(|p| (p, Vec::new())).collect();
    let mut unmatched: Vec<&'a RunView> = Vec::new();

    for run in runs {
        let mut matched_idx = run
            .project
            .as_deref()
            .and_then(|rp| projects.iter().position(|p| p.path == rp || p.name == rp));
        if matched_idx.is_none() {
            matched_idx = run.trees.iter().find_map(|tree| {
                let wt_path = Path::new(&tree.path);
                projects
                    .iter()
                    .position(|p| !p.path.is_empty() && wt_path.starts_with(Path::new(&p.path)))
            });
        }
        if matched_idx.is_none() && projects.len() == 1 && run.project.is_none() {
            matched_idx = Some(0);
        }
        if let Some(idx) = matched_idx {
            if let Some((_, bucket)) = grouped.get_mut(idx) {
                bucket.push(run);
            }
        } else {
            unmatched.push(run);
        }
    }
    (grouped, unmatched)
}

/// Root GPUI view of the primary Yunta engineering workstation window.
pub struct MainWindow {
    pub store: Entity<DesktopStore>,
    pub connection: Entity<DaemonConnection>,
    pub agent_dock: Entity<AgentDockView>,
    pub terminal_pane: Entity<TerminalPane>,
    pub palette: Entity<PaletteOverlay>,
    pub confirmation: Entity<ConfirmationSheet>,
    pub plan_review: Entity<PlanReviewView>,
    pub file_inspector: Entity<FileInspectorView>,
    pub workflow_canvas: Entity<WorkflowCanvasView>,
    pub factory_view: Entity<FactoryWorkspaceView>,
    split_plan_review: Entity<PlanReviewView>,
    split_file_inspector: Entity<FileInspectorView>,
    split_workflow_canvas: Entity<WorkflowCanvasView>,
    split_factory_view: Entity<FactoryWorkspaceView>,
    files_scroll: UniformListScrollHandle,
    interrupted_focus: Option<FocusHandle>,
    reviews: std::collections::BTreeMap<String, Entity<PlanReviewView>>,
    focus: FocusHandle,
    sessions_focus: FocusHandle,
    files_focus: FocusHandle,
    connect_url_input: Entity<TextInput>,
    connect_token_input: Entity<TextInput>,
    project_path_input: Entity<TextInput>,
    frame_times: Vec<Duration>,
    was_compact: bool,
    active_drag: Option<DockResizeDrag>,
    tab_overflow_open: bool,
    armed_delete_run: Option<(yunta_domain::id::RunId, String, Instant)>,
    _delete_unlock_task: Option<gpui::Task<()>>,
    _bounds_persist_task: Option<gpui::Task<()>>,
}

impl Focusable for MainWindow {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl MainWindow {
    /// Constructs the main workstation window and wires appearance, bounds, and child entities.
    pub fn new(
        store: Entity<DesktopStore>,
        connection: Entity<DaemonConnection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_appearance = window.appearance();
        let initial_compact = f32::from(window.bounds().size.width) < FOCUS_FRAME_BREAKPOINT_PX;
        store.update(cx, |s, _| {
            s.last_appearance = initial_appearance;
            s.theme.sync_appearance(initial_appearance);
            if initial_compact {
                s.left_dock_open = false;
                s.right_dock_open = false;
            }
        });

        let agent_dock = cx.new(|cx| AgentDockView::new(store.clone(), connection.clone(), cx));
        let terminal_pane = cx.new(|cx| TerminalPane::new(store.clone(), cx));
        let confirmation = cx.new(|cx| {
            ConfirmationSheet::new(store.clone(), connection.clone(), WindowOrigin::Main, cx)
        });
        let plan_review = cx.new(|cx| {
            PlanReviewView::new(
                store.clone(),
                connection.clone(),
                Some(confirmation.clone()),
                WindowOrigin::Main,
                cx,
            )
        });
        let file_inspector = cx.new(|cx| FileInspectorView::new(store.clone(), cx));
        let workflow_canvas =
            cx.new(|cx| WorkflowCanvasView::new(store.clone(), connection.clone(), cx));
        let factory_view = cx.new(|cx| {
            FactoryWorkspaceView::new(store.clone(), connection.clone(), cx)
                .with_confirmation(confirmation.clone(), WindowOrigin::Main)
        });
        let split_plan_review = cx.new(|cx| {
            PlanReviewView::new(
                store.clone(),
                connection.clone(),
                Some(confirmation.clone()),
                WindowOrigin::Main,
                cx,
            )
        });
        let split_file_inspector = cx.new(|cx| FileInspectorView::new(store.clone(), cx));
        let split_workflow_canvas =
            cx.new(|cx| WorkflowCanvasView::new(store.clone(), connection.clone(), cx));
        let split_factory_view = cx.new(|cx| {
            FactoryWorkspaceView::new(store.clone(), connection.clone(), cx)
                .with_confirmation(confirmation.clone(), WindowOrigin::Main)
        });
        let initial_theme = store.read(cx).theme;
        let connect_url_input = cx.new(|cx| {
            TextInput::new(
                "https://yunta.example.com (remote team server URL)",
                false,
                initial_theme,
                cx,
            )
        });
        let connect_token_input = cx.new(|cx| {
            TextInput::new(
                "Bearer token (optional for local dev)",
                false,
                initial_theme,
                cx,
            )
        });
        let project_path_input = cx.new(|cx| {
            TextInput::new(
                "/path/to/git/repository (or drop folder onto left dock)",
                false,
                initial_theme,
                cx,
            )
        });

        let conn_submit_url = connection.clone();
        let token_for_url = connect_token_input.clone();
        cx.subscribe(&connect_url_input, move |_, _, ev, cx| {
            if let TextInputEvent::Submitted(url) = ev {
                let token = token_for_url.read(cx).text().to_string();
                let url = url.clone();
                conn_submit_url.update(cx, |c, cx| c.connect_remote(url, token, cx));
            }
        })
        .detach();
        let conn_submit_tok = connection.clone();
        let url_for_tok = connect_url_input.clone();
        cx.subscribe(&connect_token_input, move |_, _, ev, cx| {
            if let TextInputEvent::Submitted(token) = ev {
                let url = url_for_tok.read(cx).text().to_string();
                let token = token.clone();
                conn_submit_tok.update(cx, |c, cx| c.connect_remote(url, token, cx));
            }
        })
        .detach();
        let conn_submit_proj = connection.clone();
        cx.subscribe(&project_path_input, move |_, _, ev, cx| {
            if let TextInputEvent::Submitted(raw) = ev {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    conn_submit_proj.update(cx, |c, cx| {
                        c.add_project_folder(PathBuf::from(trimmed), cx);
                    });
                }
            }
        })
        .detach();

        let store_for_tear = store.clone();
        let conn_for_tear = connection.clone();
        let palette = cx.new(|cx| {
            PaletteOverlay::new(
                store.clone(),
                connection.clone(),
                WindowOrigin::Main,
                move |cx| {
                    execute_canonical_tear_off(
                        None,
                        WindowOrigin::Main,
                        &store_for_tear,
                        &conn_for_tear,
                        cx,
                    );
                },
                cx,
            )
        });

        cx.observe(&store, |this, store, cx| {
            let (theme, ctx_run, daemon_id) = {
                let s = store.read(cx);
                (
                    s.theme,
                    s.context_menu_run.clone(),
                    s.active_daemon.id.clone(),
                )
            };
            if this
                .armed_delete_run
                .as_ref()
                .is_some_and(|(id, armed_daemon, _)| {
                    ctx_run.as_ref() != Some(id) || armed_daemon != &daemon_id
                })
            {
                this.disarm_delete_run();
            }
            this.connect_url_input.update(cx, |i, _| i.set_theme(theme));
            this.connect_token_input
                .update(cx, |i, _| i.set_theme(theme));
            this.project_path_input
                .update(cx, |i, _| i.set_theme(theme));
            cx.notify();
        })
        .detach();

        let store_for_close = store.clone();
        window.on_window_should_close(cx, move |_window, cx| {
            store_for_close.read(cx).persist_geometry();
            true
        });

        let store_bounds = store.clone();
        cx.observe_window_bounds(window, move |this, window, cx| {
            let b = window.bounds();
            let now_compact = f32::from(b.size.width) < FOCUS_FRAME_BREAKPOINT_PX;
            let entered_compact = now_compact && !this.was_compact;
            this.was_compact = now_compact;
            store_bounds.update(cx, |s, cx| {
                s.main_window_geometry = crate::geometry::WindowGeometry {
                    x: Some(f32::from(b.origin.x)),
                    y: Some(f32::from(b.origin.y)),
                    width: f32::from(b.size.width),
                    height: f32::from(b.size.height),
                };
                if entered_compact {
                    s.left_dock_open = false;
                    s.right_dock_open = false;
                    cx.notify();
                }
            });
            let store_save = store_bounds.clone();
            this._bounds_persist_task = Some(cx.spawn(async move |_entity, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(BOUNDS_PERSIST_DEBOUNCE_MS))
                    .await;
                cx.update(|cx: &mut gpui::App| {
                    store_save.read(cx).persist_geometry();
                });
            }));
        })
        .detach();

        cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.connection.update(cx, |conn, cx| {
                    conn.read_shown_decisions_again(WindowOrigin::Main, cx);
                });
            }
        })
        .detach();

        let store_appearance = store.clone();
        cx.observe_window_appearance(window, move |_, window, cx| {
            let app = window.appearance();
            store_appearance.update(cx, |s, cx| {
                s.last_appearance = app;
                s.theme.sync_appearance(app);
                cx.notify();
            });
        })
        .detach();

        Self {
            store,
            connection,
            agent_dock,
            terminal_pane,
            palette,
            confirmation,
            plan_review,
            file_inspector,
            workflow_canvas,
            factory_view,
            split_plan_review,
            split_file_inspector,
            split_workflow_canvas,
            split_factory_view,
            files_scroll: UniformListScrollHandle::new(),
            interrupted_focus: None,
            reviews: Default::default(),
            focus: cx.focus_handle(),
            sessions_focus: cx.focus_handle(),
            files_focus: cx.focus_handle(),
            connect_url_input,
            connect_token_input,
            project_path_input,
            frame_times: Vec::with_capacity(64),
            was_compact: initial_compact,
            active_drag: None,
            tab_overflow_open: false,
            armed_delete_run: None,
            _delete_unlock_task: None,
            _bounds_persist_task: None,
        }
    }

    fn arm_delete_run(&mut self, run_id: yunta_domain::id::RunId, cx: &mut Context<Self>) {
        let daemon_id = self.store.read(cx).active_daemon.id.clone();
        self.armed_delete_run = Some((run_id, daemon_id, Instant::now()));
        self._delete_unlock_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(CONFIRMATION_ARM_LOCK_MS + 10))
                .await;
            // best-effort: main window may have closed before the arm-lock delay elapsed.
            let _ = this.update(cx, |_, cx| cx.notify());
        }));
        cx.notify();
    }

    fn disarm_delete_run(&mut self) {
        self.armed_delete_run = None;
        self._delete_unlock_task = None;
    }

    fn try_confirm_delete_run(
        &mut self,
        expected: &yunta_domain::id::RunId,
        now: Instant,
        cx: &mut Context<Self>,
    ) {
        let Some((ref armed_id, ref armed_daemon, armed_at)) = self.armed_delete_run else {
            return;
        };
        if armed_id != expected {
            return;
        }
        if now.saturating_duration_since(armed_at) < Duration::from_millis(CONFIRMATION_ARM_LOCK_MS)
        {
            return;
        }
        let target_still_deletable = {
            let s = self.store.read(cx);
            s.active_daemon.id == *armed_daemon
                && s.can_delete_run(expected)
                && s.runs.iter().any(|r| {
                    &r.id == expected
                        && matches!(
                            r.status,
                            RunStatus::Stopped | RunStatus::Finished | RunStatus::Closed
                        )
                })
        };
        let target_id = expected.clone();
        self.disarm_delete_run();
        self.store.update(cx, |st, cx| {
            st.context_menu_run = None;
            cx.notify();
        });
        if target_still_deletable {
            self.connection.update(cx, |c, cx| {
                c.run_lifecycle_action(Method::RunDelete, target_id, cx);
            });
        }
        cx.notify();
    }

    fn handle_dock_drag_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self.active_drag else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.active_drag = None;
            self.store.read(cx).persist_geometry();
            return;
        }
        let mx = f32::from(event.position.x);
        let my = f32::from(event.position.y);
        self.store.update(cx, |s, cx| {
            match drag {
                DockResizeDrag::Left { start_x, start_px } => {
                    s.left_dock_px =
                        (start_px + (mx - start_x)).clamp(MIN_LEFT_DOCK_PX, MAX_LEFT_DOCK_PX);
                }
                DockResizeDrag::Right { start_x, start_px } => {
                    s.right_dock_px =
                        (start_px - (mx - start_x)).clamp(MIN_RIGHT_DOCK_PX, MAX_RIGHT_DOCK_PX);
                }
                DockResizeDrag::Bottom { start_y, start_px } => {
                    s.bottom_dock_px =
                        (start_px - (my - start_y)).clamp(MIN_BOTTOM_DOCK_PX, MAX_BOTTOM_DOCK_PX);
                }
            }
            cx.notify();
        });
    }

    fn handle_dock_drag_end(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_drag.take().is_some() {
            self.store.read(cx).persist_geometry();
            cx.notify();
        }
    }

    /// Returns computed frame render duration percentiles.
    #[must_use]
    pub fn frame_stats(&self) -> FrameStats {
        FrameStats::from_samples(&self.frame_times)
    }

    /// Opens and focuses the `Cmd+K` continuity switcher (used by both shortcut and system tray).
    pub fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette
            .update(cx, |p, cx| p.open_and_focus(window, cx));
    }

    pub fn show_inbox(
        &mut self,
        target: Option<crate::inbox::InboxTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.store.read(cx).inbox.return_to.is_none() {
            self.interrupted_focus = window.focused(cx);
        }
        self.store.update(cx, |s, cx| {
            s.open_inbox();
            s.needs_project_picker = false;
            s.bottom_dock_maximized = false;
            s.close_palette();
            if let Some(target) = target {
                s.open_case(&target);
            }
            cx.notify();
        });
        window.focus(&self.focus, cx);
        self.connection
            .update(cx, |c, cx| c.sync_active_session_data(cx));
    }

    fn return_to_work(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.store.update(cx, |s, cx| {
            let restored = s.return_from_inbox();
            cx.notify();
            restored
        }) {
            let focus = self
                .interrupted_focus
                .take()
                .unwrap_or_else(|| self.focus.clone());
            window.focus(&focus, cx);
            self.connection
                .update(cx, |c, cx| c.sync_active_session_data(cx));
        }
    }

    fn handle_workspace_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let s = self.store.read(cx);
        let key = &event.keystroke;
        if self.focus.is_focused(window)
            && !s.palette_open
            && s.armed_confirmation.is_none()
            && matches!(
                s.active_session()
                    .and_then(|session| session.active_tab())
                    .map(|tab| &tab.kind),
                Some(TabKind::Workflow { .. })
            )
        {
            self.workflow_canvas
                .update(cx, |view, cx| view.handle_key_down(event, window, cx));
            return;
        }
        if self.focus.is_focused(window)
            && !s.palette_open
            && s.armed_confirmation.is_none()
            && matches!(
                s.active_session()
                    .and_then(|session| session.active_tab())
                    .map(|tab| &tab.kind),
                Some(TabKind::PlanReview { .. })
            )
        {
            self.plan_review
                .update(cx, |view, cx| view.handle_key_down(event, window, cx));
            return;
        }
        if !self.focus.is_focused(window)
            || key.modifiers.modified()
            || s.palette_open
            || s.armed_confirmation.is_some()
            || s.armed_migration_confirmation.is_some()
            || !matches!(
                s.active_session()
                    .and_then(|session| session.active_tab())
                    .map(|tab| &tab.kind),
                Some(TabKind::FactoryView {
                    section: FactorySection::Inbox
                })
            )
        {
            return;
        }
        let cases = s.inbox_targets();
        let ix = s
            .inbox
            .selection
            .as_ref()
            .and_then(|selected| cases.iter().position(|target| target == selected))
            .unwrap_or(0);
        let next = match key.key.as_str() {
            "up" | "k" => ix.saturating_sub(1),
            "down" | "j" => (ix + 1).min(cases.len().saturating_sub(1)),
            "enter" if !event.is_held => {
                if let Some(target) = cases.get(ix) {
                    self.show_inbox(Some(target.clone()), window, cx);
                }
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        self.store.update(cx, |s, cx| {
            s.inbox.selection = cases.get(next).cloned();
            cx.notify();
        });
        self.factory_view.read(cx).inbox_scroll.scroll_to_item(next);
        cx.stop_propagation();
    }

    fn toggle_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_open = self.store.read(cx).is_palette_open_in(WindowOrigin::Main);
        if is_open {
            self.store.update(cx, |s, cx| {
                s.palette_actions_open = !s.palette_actions_open;
                cx.notify();
            });
        } else {
            self.palette
                .update(cx, |p, cx| p.open_and_focus(window, cx));
        }
    }

    fn toggle_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now_open = self.store.update(cx, |s, cx| {
            s.bottom_dock_open = !s.bottom_dock_open;
            if !s.bottom_dock_open {
                s.bottom_dock_maximized = false;
            }
            s.persist_geometry();
            cx.notify();
            s.bottom_dock_open
        });
        if now_open {
            self.terminal_pane.update(cx, |pane, cx| {
                pane.sync_worktree_if_open(cx);
                let fh = pane.focus_handle(cx);
                window.focus(&fh, cx);
            });
        }
    }

    fn open_active_file_in_editor(&mut self, cx: &mut Context<Self>) {
        let target = {
            let s = self.store.read(cx);
            let worktree = s.active_local_worktree();
            let active_tab = s.active_session().and_then(|sess| sess.active_tab());
            match active_tab.map(|t| &t.kind) {
                Some(TabKind::File { path, line }) => {
                    let full = worktree
                        .as_ref()
                        .map(|w| w.join(path))
                        .unwrap_or_else(|| PathBuf::from(path));
                    Some((full, *line, worktree))
                }
                _ => worktree.map(|w| (w.clone(), None, Some(w))),
            }
        };
        if let Some((path, line, preferred_wt)) = target {
            self.connection.update(cx, |c, cx| {
                c.open_local_file_in_worktree(path, line, preferred_wt, cx)
            });
        }
    }

    fn arm_active_decision(
        &mut self,
        want_adjust: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = {
            let s = self.store.read(cx);
            s.active_session().and_then(|sess| {
                sess.active_tab().and_then(|tab| match tab.kind {
                    TabKind::PlanReview {
                        ref run_id,
                        ref decision_id,
                    } => {
                        let opt = s.preferred_arm_option(decision_id, want_adjust)?;
                        Some((run_id.clone(), decision_id.clone(), opt))
                    }
                    _ => None,
                })
            })
        };
        let Some((run_id, decision_id, opt)) = target else {
            return;
        };
        let armed = self.store.update(cx, |s, cx| {
            s.arm_confirmation(
                run_id,
                decision_id.clone(),
                opt,
                WindowOrigin::Main,
                Instant::now(),
            );
            cx.notify();
            s.armed_confirmation.as_ref().is_some_and(|a| {
                a.source_window == WindowOrigin::Main && a.decision_id == decision_id
            })
        });
        if armed {
            self.confirmation
                .update(cx, |sheet, cx| sheet.focus_dialog(window, cx));
        }
    }

    fn render_titlebar(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let s = self.store.read(cx);
        let theme = s.theme;
        let pending_count = s.pending_decision_count();
        let active_daemon = s.active_daemon.clone();
        let active_session_id = s.active_session_id.clone();
        let session_tabs = s.session_tabs.clone();
        let runs = s.runs.clone();

        let mut tabs_row = div()
            .flex()
            .flex_row()
            .items_center()
            .h_full()
            .gap(theme.space(surco_tokens::Space::Xxs))
            .overflow_hidden();

        for sid in &session_tabs {
            let is_active = sid == &active_session_id;
            let run_opt = runs.iter().find(|r| r.id.as_str() == sid.as_str());
            let glyph = run_opt.map_or("●", |r| run_status_glyph(r.status));
            let glyph_col = match run_opt.map(|r| r.status) {
                Some(RunStatus::Waiting) => theme.tone_warning_fg(),
                Some(RunStatus::Running) => theme.tone_info_fg(),
                Some(RunStatus::Finished) => theme.tone_success_fg(),
                _ => theme.ink_muted(),
            };
            let label = run_opt
                .map(|r| format!("{} r/{}", r.workflow, r.id.short_id()))
                .unwrap_or_else(|| sid.clone());
            let sid_click = sid.clone();
            let sid_close = sid.clone();

            tabs_row = tabs_row.child(
                div()
                    .id(SharedString::from(format!("title-session-tab-{sid}")))
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(surco_tokens::Space::Sm))
                    .h(theme.scaled(28.0))
                    .px(theme.space(surco_tokens::Space::Md))
                    .bg(if is_active {
                        theme.surface_base()
                    } else {
                        gpui::transparent_black()
                    })
                    .border_t_1()
                    .border_color(if is_active {
                        theme.control_selected_border()
                    } else {
                        gpui::transparent_black()
                    })
                    .hover(|st| st.bg(theme.control_highlight()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.store.update(cx, |st, cx| {
                            st.switch_session(&sid_click);
                            cx.notify();
                        });
                        this.connection
                            .update(cx, |c, cx| c.sync_active_session_data(cx));
                    }))
                    .child(
                        div()
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(glyph_col)
                            .child(glyph),
                    )
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.scaled(12.0))
                            .text_color(if is_active {
                                theme.ink_primary()
                            } else {
                                theme.ink_muted()
                            })
                            .child(SharedString::from(label)),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("title-session-close-{sid}")))
                            .cursor_pointer()
                            .pl(theme.space(surco_tokens::Space::Xs))
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_disabled())
                            .hover(|st| st.text_color(theme.ink_primary()))
                            .child("×")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.store.update(cx, |st, cx| {
                                    st.close_session_tab(&sid_close);
                                    cx.notify();
                                });
                                this.connection
                                    .update(cx, |c, cx| c.sync_active_session_data(cx));
                            })),
                    ),
            );
        }

        tabs_row = tabs_row.child(
            div()
                .id("titlebar-open-palette-btn")
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .w(theme.scaled(24.0))
                .h(theme.scaled(24.0))
                .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                .hover(|st| st.bg(theme.control_highlight()))
                .text_size(theme.scaled(13.0))
                .text_color(theme.ink_muted())
                .child("+")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_palette(window, cx);
                })),
        );

        let right_controls = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(theme.space(surco_tokens::Space::Sm))
            .flex_shrink_0()
            .when_some(s.inbox.return_to.as_ref(), |row, (session, _)| {
                let label = s
                    .runs
                    .iter()
                    .find(|run| run.id.as_str() == session)
                    .map(|run| format!("Back to r/{}", run.id.short_id()))
                    .unwrap_or_else(|| "Back to work".into());
                row.child(
                    div()
                        .id("inbox-return")
                        .cursor_pointer()
                        .text_size(theme.scaled(12.0))
                        .text_color(theme.tone_info_fg())
                        .px(theme.space(Space::Sm))
                        .child(label)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.return_to_work(window, cx)),
                        ),
                )
            })
            .child(
                div()
                    .id("titlebar-inbox")
                    .cursor_pointer()
                    .px(theme.space(Space::Sm))
                    .py(theme.space(Space::Xs))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .hover(|st| st.bg(theme.control_highlight()))
                    .text_size(theme.scaled(12.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(if pending_count > 0 {
                        theme.tone_warning_fg()
                    } else {
                        theme.ink_primary()
                    })
                    .child(format!(
                        "Inbox  {pending_count}{}",
                        if !s.online() && s.inbox.last_sync.is_some() {
                            " · stale"
                        } else {
                            ""
                        }
                    ))
                    .on_click(cx.listener(|this, _, window, cx| this.show_inbox(None, window, cx))),
            )
            .child(
                div()
                    .id("titlebar-daemon-chip")
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(surco_tokens::Space::Xs))
                    .px(theme.space(surco_tokens::Space::Sm))
                    .py(theme.space(surco_tokens::Space::Xs))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                    .hover(|st| st.bg(theme.control_highlight()))
                    .text_size(theme.scaled(12.0))
                    .text_color(theme.ink_body())
                    .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(
                        if active_daemon.is_unconfigured() {
                            theme.ink_disabled()
                        } else if active_daemon.is_remote {
                            theme.tone_info_fg()
                        } else {
                            theme.tone_success_fg()
                        },
                    ))
                    .child(SharedString::from(format!("{} ▾", active_daemon.label)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.store.update(cx, |st, cx| {
                            st.daemon_popover_open = !st.daemon_popover_open;
                            cx.notify();
                        });
                    })),
            )
            .child(
                div()
                    .id("titlebar-tearoff-btn")
                    .cursor_pointer()
                    .px(theme.space(surco_tokens::Space::Sm))
                    .py(theme.space(surco_tokens::Space::Xs))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                    .hover(|st| st.bg(theme.control_highlight()))
                    .text_size(theme.scaled(12.5))
                    .text_color(theme.ink_muted())
                    .child("⧉")
                    .on_click(cx.listener(|this, _, _, cx| {
                        execute_canonical_tear_off(
                            None,
                            WindowOrigin::Main,
                            &this.store,
                            &this.connection,
                            cx,
                        );
                    })),
            );

        let left_inset = {
            #[cfg(target_os = "macos")]
            {
                px(MACOS_TRAFFIC_LIGHT_INSET_PX)
            }
            #[cfg(not(target_os = "macos"))]
            {
                px(10.0)
            }
        };

        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(theme.scaled(TITLEBAR_HEIGHT_PX))
            .pl(left_inset)
            .pr(theme.space(surco_tokens::Space::Md))
            .bg(theme.surface_subtle())
            .border_b_1()
            .border_color(theme.border_subtle())
            .window_control_area(WindowControlArea::Drag)
            .child(tabs_row.flex_1().min_w_0())
            .child(right_controls)
            .into_any_element()
    }

    fn render_left_dock(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let s = self.store.read(cx);
        let theme = s.theme;
        let width = s.left_dock_px;
        let active = s.workspace_picker.active();
        let mut runs = s.runs.clone();
        let mut projects = s.projects.clone();
        if let Some(workspace) = active {
            projects.retain(|p| workspace.projects.contains(&p.name));
            runs.retain(|run| {
                if let Some(id) = run
                    .target
                    .as_ref()
                    .and_then(|target| target.workspace.as_ref())
                {
                    id == &workspace.id
                } else {
                    run.project
                        .as_ref()
                        .is_some_and(|p| workspace.projects.contains(p))
                }
            });
        }
        let picker_label = active
            .map(|w| w.name.clone())
            .unwrap_or_else(|| "Workspaces".into());
        let show_picker = s.maintenance_reason.is_none()
            && (s.workspace_picker.can_manage
                || !s.workspace_picker.items.is_empty()
                || s.workspace_admin
                    .has_any_management_scope(s.connected_role, false));
        let active_session_id = s.active_session_id.clone();
        let files = s
            .file_trees
            .get(&active_session_id)
            .cloned()
            .unwrap_or_default();
        let active_file = s.active_session().and_then(|sess| sess.open_file.clone());
        let ctx_menu_run = s.context_menu_run.clone();
        let render_run_row = |run: &RunView,
                              sessions_list: gpui::Div,
                              active_session_id: &str,
                              ctx_menu_run: &Option<yunta_domain::id::RunId>,
                              cx: &mut Context<Self>|
         -> gpui::Div {
            let rid = run.id.clone();
            let rid_str = rid.as_str().to_string();
            let is_sel = active_session_id == rid_str;
            let glyph = run_status_glyph(run.status);
            let glyph_col = match run.status {
                RunStatus::Waiting => theme.tone_warning_fg(),
                RunStatus::Running => theme.tone_info_fg(),
                RunStatus::Finished => theme.tone_success_fg(),
                _ => theme.ink_muted(),
            };
            let rid_click = rid.clone();
            let rid_ctx = rid.clone();
            let show_ctx = ctx_menu_run.as_ref() == Some(&rid);
            let is_deletable = matches!(
                run.status,
                RunStatus::Stopped | RunStatus::Finished | RunStatus::Closed
            );

            let mut list = sessions_list.child(
                div()
                    .id(SharedString::from(format!("left-run-row-{rid_str}")))
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .h(theme.scaled(24.0))
                    .pl(theme.space(surco_tokens::Space::Lg))
                    .pr(theme.space(surco_tokens::Space::Sm))
                    .bg(if is_sel {
                        theme.control_selected()
                    } else {
                        gpui::transparent_black()
                    })
                    .hover(|st| st.bg(theme.control_highlight()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let id_str = rid_click.as_str().to_string();
                        this.store.update(cx, |st, cx| {
                            st.switch_session(&id_str);
                            st.focused_pane = FocusedPane::Sessions;
                            cx.notify();
                        });
                        this.connection
                            .update(cx, |c, cx| c.sync_active_session_data(cx));
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |st, cx| {
                                st.context_menu_run = Some(rid_ctx.clone());
                                cx.notify();
                            });
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(theme.space(surco_tokens::Space::Sm))
                            .child(
                                div()
                                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                    .text_color(glyph_col)
                                    .child(glyph),
                            )
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.mono_compact_px())
                                    .text_color(theme.ink_primary())
                                    .child(SharedString::from(format!("r/{}", run.id.short_id()))),
                            ),
                    )
                    .child(
                        div()
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(run.workflow.clone())),
                    ),
            );

            if show_ctx {
                let is_readonly = !self.store.read(cx).can_control_run(&run.id);
                let can_delete = self.store.read(cx).can_delete_run(&run.id);
                let rid_tear = rid.clone();
                let rid_stop = rid.clone();
                let rid_resume = rid.clone();
                let rid_close = rid.clone();
                let rid_delete = rid.clone();
                list = list.child(
                    div()
                        .mx(theme.space(surco_tokens::Space::Md))
                        .my(theme.space(surco_tokens::Space::Xxs))
                        .p(theme.space(surco_tokens::Space::Xs))
                        .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                        .bg(theme.surface_overlay())
                        .border_1()
                        .border_color(theme.border_default())
                        .shadow(theme.shadow(theme.tokens.shadows.sm))
                        .flex()
                        .flex_col()
                        .gap(theme.space(surco_tokens::Space::Xxs))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            div()
                                .id(SharedString::from(format!("ctx-tear-{rid_str}")))
                                .cursor_pointer()
                                .px(theme.space(surco_tokens::Space::Sm))
                                .py(theme.space(surco_tokens::Space::Xs))
                                .hover(|st| st.bg(theme.control_highlight()))
                                .text_size(theme.scaled(12.0))
                                .text_color(theme.ink_primary())
                                .child("Open in Tear-Off Window")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let target_sid = rid_tear.as_str().to_string();
                                    this.store.update(cx, |st, cx| {
                                        st.context_menu_run = None;
                                        st.switch_session(&target_sid);
                                        cx.notify();
                                    });
                                    this.connection
                                        .update(cx, |c, cx| c.sync_active_session_data(cx));
                                    execute_canonical_tear_off(
                                        None,
                                        WindowOrigin::Main,
                                        &this.store,
                                        &this.connection,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("ctx-stop-{rid_str}")))
                                .when(!is_readonly, |el| {
                                    el.cursor_pointer()
                                        .hover(|st| st.bg(theme.control_highlight()))
                                })
                                .px(theme.space(surco_tokens::Space::Sm))
                                .py(theme.space(surco_tokens::Space::Xs))
                                .text_size(theme.scaled(12.0))
                                .text_color(if is_readonly {
                                    theme.ink_disabled()
                                } else {
                                    theme.ink_body()
                                })
                                .child("Stop Run")
                                .when(!is_readonly, |el| {
                                    el.on_click(cx.listener(move |this, _, _, cx| {
                                        this.store.update(cx, |st, cx| {
                                            st.context_menu_run = None;
                                            cx.notify();
                                        });
                                        this.connection.update(cx, |c, cx| {
                                            c.run_lifecycle_action(
                                                Method::RunStop,
                                                rid_stop.clone(),
                                                cx,
                                            );
                                        });
                                    }))
                                }),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("ctx-resume-{rid_str}")))
                                .when(!is_readonly, |el| {
                                    el.cursor_pointer()
                                        .hover(|st| st.bg(theme.control_highlight()))
                                })
                                .px(theme.space(surco_tokens::Space::Sm))
                                .py(theme.space(surco_tokens::Space::Xs))
                                .text_size(theme.scaled(12.0))
                                .text_color(if is_readonly {
                                    theme.ink_disabled()
                                } else {
                                    theme.ink_body()
                                })
                                .child("Resume Run")
                                .when(!is_readonly, |el| {
                                    el.on_click(cx.listener(move |this, _, _, cx| {
                                        this.store.update(cx, |st, cx| {
                                            st.context_menu_run = None;
                                            cx.notify();
                                        });
                                        this.connection.update(cx, |c, cx| {
                                            c.run_lifecycle_action(
                                                Method::RunResume,
                                                rid_resume.clone(),
                                                cx,
                                            );
                                        });
                                    }))
                                }),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("ctx-close-{rid_str}")))
                                .when(!is_readonly, |el| {
                                    el.cursor_pointer()
                                        .hover(|st| st.bg(theme.control_highlight()))
                                })
                                .px(theme.space(surco_tokens::Space::Sm))
                                .py(theme.space(surco_tokens::Space::Xs))
                                .text_size(theme.scaled(12.0))
                                .text_color(if is_readonly {
                                    theme.ink_disabled()
                                } else {
                                    theme.tone_danger_fg()
                                })
                                .child("Close Run")
                                .when(!is_readonly, |el| {
                                    el.on_click(cx.listener(move |this, _, _, cx| {
                                        this.store.update(cx, |st, cx| {
                                            st.context_menu_run = None;
                                            cx.notify();
                                        });
                                        this.connection.update(cx, |c, cx| {
                                            c.run_lifecycle_action(
                                                Method::RunClose,
                                                rid_close.clone(),
                                                cx,
                                            );
                                        });
                                    }))
                                }),
                        )
                        .when(is_deletable, |menu| {
                            let cur_daemon_id = self.store.read(cx).active_daemon.id.clone();
                            let armed_for_run = self
                                .armed_delete_run
                                .as_ref()
                                .filter(|(id, d, _)| id == &rid_delete && d == &cur_daemon_id)
                                .map(|(_, _, at)| {
                                    at.elapsed() >= Duration::from_millis(CONFIRMATION_ARM_LOCK_MS)
                                });
                            if let Some(unlocked) = armed_for_run {
                                let rid_confirm = rid_delete.clone();
                                menu.child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(theme.space(surco_tokens::Space::Xs))
                                        .px(theme.space(surco_tokens::Space::Sm))
                                        .py(theme.space(surco_tokens::Space::Xs))
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "ctx-delete-cancel-{rid_str}"
                                                )))
                                                .cursor_pointer()
                                                .px(theme.space(surco_tokens::Space::Xs))
                                                .py(theme.space(surco_tokens::Space::Xxs))
                                                .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                                                .border_1()
                                                .border_color(theme.border_default())
                                                .hover(|st| st.bg(theme.control_highlight()))
                                                .text_size(
                                                    theme.type_px(surco_tokens::TypeRole::Caption),
                                                )
                                                .text_color(theme.ink_primary())
                                                .child("Cancel")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.disarm_delete_run();
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "ctx-delete-confirm-{rid_str}"
                                                )))
                                                .when(can_delete && unlocked, |el| {
                                                    el.cursor_pointer().hover(|st| {
                                                        st.bg(theme.control_highlight())
                                                    })
                                                })
                                                .px(theme.space(surco_tokens::Space::Xs))
                                                .py(theme.space(surco_tokens::Space::Xxs))
                                                .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                                                .border_1()
                                                .border_color(theme.tone_danger_fg())
                                                .text_size(
                                                    theme.type_px(surco_tokens::TypeRole::Caption),
                                                )
                                                .text_color(if can_delete && unlocked {
                                                    theme.tone_danger_fg()
                                                } else {
                                                    theme.ink_disabled()
                                                })
                                                .child(if unlocked {
                                                    "Confirm Delete"
                                                } else {
                                                    "Wait 0.4s..."
                                                })
                                                .when(can_delete && unlocked, |el| {
                                                    el.on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.try_confirm_delete_run(
                                                                &rid_confirm,
                                                                Instant::now(),
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                }),
                                        ),
                                )
                            } else {
                                menu.child(
                                    div()
                                        .id(SharedString::from(format!("ctx-delete-{rid_str}")))
                                        .when(can_delete, |el| {
                                            el.cursor_pointer()
                                                .hover(|st| st.bg(theme.control_highlight()))
                                        })
                                        .px(theme.space(surco_tokens::Space::Sm))
                                        .py(theme.space(surco_tokens::Space::Xs))
                                        .text_size(theme.scaled(12.0))
                                        .text_color(if !can_delete {
                                            theme.ink_disabled()
                                        } else {
                                            theme.tone_danger_fg()
                                        })
                                        .child("Delete Run...")
                                        .when(can_delete, |el| {
                                            el.on_click(cx.listener(move |this, _, _, cx| {
                                                this.arm_delete_run(rid_delete.clone(), cx);
                                            }))
                                        }),
                                )
                            }
                        }),
                );
            }
            list
        };

        let mut sessions_list = div()
            .flex()
            .flex_col()
            .py(theme.space(surco_tokens::Space::Xs));
        if projects.is_empty() && runs.is_empty() {
            sessions_list = sessions_list.child(
                div()
                    .px(theme.space(surco_tokens::Space::Md))
                    .py(theme.space(surco_tokens::Space::Sm))
                    .text_size(theme.scaled(12.0))
                    .text_color(theme.ink_muted())
                    .child("Drop a git repository folder here to add a project."),
            );
        } else {
            let (grouped, unmatched) = group_runs_by_project(&projects, &runs);
            for (proj, proj_runs) in grouped {
                sessions_list = sessions_list.child(
                    div()
                        .h(theme.scaled(24.0))
                        .px(theme.space(surco_tokens::Space::Sm))
                        .flex()
                        .items_center()
                        .text_size(theme.scaled(12.5))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.ink_primary())
                        .child(SharedString::from(format!("▾ {}", proj.name))),
                );
                for run in proj_runs {
                    sessions_list =
                        render_run_row(run, sessions_list, &active_session_id, &ctx_menu_run, cx);
                }
            }
            if !unmatched.is_empty() {
                if !projects.is_empty() {
                    sessions_list = sessions_list.child(
                        div()
                            .h(theme.scaled(24.0))
                            .px(theme.space(surco_tokens::Space::Sm))
                            .flex()
                            .items_center()
                            .text_size(theme.scaled(12.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.ink_muted())
                            .child("▾ Other runs"),
                    );
                }
                for run in unmatched {
                    sessions_list =
                        render_run_row(run, sessions_list, &active_session_id, &ctx_menu_run, cx);
                }
            }
        }

        let files_count = files.len();
        let files_list: gpui::AnyElement = if files_count == 0 {
            div()
                .px(theme.space(surco_tokens::Space::Md))
                .py(theme.space(surco_tokens::Space::Sm))
                .text_size(theme.scaled(12.0))
                .text_color(theme.ink_muted())
                .child("No worktree files indexed yet.")
                .into_any_element()
        } else {
            let store_files = self.store.clone();
            let conn_files = self.connection.clone();
            let active_file_for_list = active_file.clone();
            let files_arc = std::sync::Arc::new(files);
            uniform_list(
                "left-files-uniform-list",
                files_count,
                move |range, _, _| {
                    range
                        .map(|idx| {
                            let Some(f) = files_arc.get(idx) else {
                                return div().into_any_element();
                            };
                            let is_sel = active_file_for_list.as_deref() == Some(f.path.as_str());
                            let status_col = match f.status {
                                WorktreeFileStatus::Modified => theme.tone_warning_fg(),
                                WorktreeFileStatus::Added => theme.tone_success_fg(),
                                WorktreeFileStatus::Deleted => theme.tone_danger_fg(),
                                WorktreeFileStatus::Unmodified => theme.ink_muted(),
                            };
                            let path_click = f.path.clone();
                            let st_c = store_files.clone();
                            let conn_c = conn_files.clone();
                            div()
                                .id(("left-file-row", idx))
                                .cursor_pointer()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .h(theme.scaled(24.0))
                                .px(theme.space(surco_tokens::Space::Md))
                                .bg(if is_sel {
                                    theme.control_selected()
                                } else {
                                    gpui::transparent_black()
                                })
                                .hover(|st| st.bg(theme.control_highlight()))
                                .on_click(move |_, _, cx| {
                                    let emit_target = st_c.update(cx, |st, cx| {
                                        st.open_file_tab(path_click.clone(), Some(1));
                                        let active_dec = st.active_run().and_then(|r| {
                                            let did = st
                                                .open_decisions
                                                .get(&r.id)
                                                .and_then(|ds| ds.first())
                                                .map(|d| d.id.clone())?;
                                            Some((r.id.clone(), did))
                                        });
                                        let opened = active_dec.and_then(|(rid, did)| {
                                            st.mark_place_opened_for_decision(
                                                &rid,
                                                &did,
                                                path_click.clone(),
                                            )
                                            .then_some((rid, did))
                                        });
                                        st.focused_pane = FocusedPane::Files;
                                        cx.notify();
                                        opened
                                    });
                                    if let Some((rid, did)) = emit_target {
                                        conn_c.update(cx, |c, cx| {
                                            c.mark_decision_place_opened(
                                                rid,
                                                did,
                                                path_click.clone(),
                                                cx,
                                            );
                                        });
                                    }
                                })
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(theme.space(surco_tokens::Space::Sm))
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .font_family(mono_font_family())
                                                .text_size(
                                                    theme.type_px(surco_tokens::TypeRole::Caption),
                                                )
                                                .text_color(status_col)
                                                .child(f.status.letter()),
                                        )
                                        .child(
                                            div()
                                                .text_size(theme.scaled(12.0))
                                                .text_color(if is_sel {
                                                    theme.ink_primary()
                                                } else {
                                                    theme.ink_body()
                                                })
                                                .child(SharedString::from(f.path.clone())),
                                        ),
                                )
                                .when(f.additions > 0 || f.deletions > 0, |row| {
                                    row.child(
                                        div()
                                            .font_family(mono_font_family())
                                            .text_size(
                                                theme.type_px(surco_tokens::TypeRole::Caption),
                                            )
                                            .text_color(theme.ink_muted())
                                            .child(SharedString::from(format!(
                                                "+{} -{}",
                                                f.additions, f.deletions
                                            ))),
                                    )
                                })
                                .into_any_element()
                        })
                        .collect()
                },
            )
            .track_scroll(&self.files_scroll)
            .flex_1()
            .w_full()
            .into_any_element()
        };

        div()
            .id("left-dock-root")
            .w(px(width))
            .h_full()
            .flex()
            .flex_col()
            .bg(theme.surface_subtle())
            .border_r_1()
            .border_color(theme.border_subtle())
            .on_drop::<ExternalPaths>(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                if this.store.read(cx).is_read_only() {
                    return;
                }
                for path in paths.paths() {
                    if path.is_dir() {
                        this.connection
                            .update(cx, |c, cx| c.add_project_folder(path.clone(), cx));
                    }
                }
            }))
            .when(show_picker, |dock| {
                dock.child(
                    div()
                        .id("workspace-switcher")
                        .flex()
                        .flex_row()
                        .justify_between()
                        .items_center()
                        .px(theme.space(Space::Md))
                        .h(theme.scaled(30.0))
                        .text_size(theme.type_px(TypeRole::Caption))
                        .text_color(theme.ink_primary())
                        .cursor_pointer()
                        .hover(|st| st.bg(theme.control_highlight()))
                        .child(SharedString::from(picker_label))
                        .child("⌄")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.open_factory_tab(FactorySection::Workspaces);
                                cx.notify();
                            });
                            this.connection.update(cx, |c, cx| {
                                c.hydrate_factory_section(FactorySection::Workspaces, cx)
                            });
                        })),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .h(theme.scaled(28.0))
                    .px(theme.space(surco_tokens::Space::Md))
                    .border_b_1()
                    .border_color(theme.border_subtle())
                    .child(
                        div()
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.ink_muted())
                            .child("SESSIONS"),
                    )
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_disabled())
                            .child(SharedString::from(format!("{PRIMARY_MOD_LABEL}+1"))),
                    ),
            )
            .child(
                div()
                    .id("left-sessions-scroll")
                    .track_focus(&self.sessions_focus)
                    .flex_1()
                    .overflow_y_scroll()
                    .child(sessions_list),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .h(theme.scaled(28.0))
                    .px(theme.space(surco_tokens::Space::Md))
                    .border_t_1()
                    .border_b_1()
                    .border_color(theme.border_subtle())
                    .child(
                        div()
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.ink_muted())
                            .child("FILES"),
                    )
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_disabled())
                            .child(SharedString::from(format!("{PRIMARY_MOD_LABEL}+2"))),
                    ),
            )
            .child(
                div()
                    .id("left-files-scroll")
                    .track_focus(&self.files_focus)
                    .flex_1()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(files_list),
            )
            .child(
                div()
                    .border_t_1()
                    .border_color(theme.border_subtle())
                    .px(theme.space(surco_tokens::Space::Sm))
                    .py(theme.space(surco_tokens::Space::Sm))
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(theme.space(surco_tokens::Space::Xs))
                    .children(FactorySection::ALL.into_iter().map(|sec| {
                        let slug = sec.label().to_ascii_lowercase().replace(' ', "-");
                        div()
                            .id(SharedString::from(format!("left-dock-sec-{slug}")))
                            .cursor_pointer()
                            .px(theme.space(surco_tokens::Space::Sm))
                            .py(theme.space(surco_tokens::Space::Xxs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .bg(theme.surface_base())
                            .border_1()
                            .border_color(theme.border_subtle())
                            .hover(|st| st.bg(theme.control_highlight()))
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(sec.label()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.store.update(cx, |st, cx| {
                                    st.open_factory_tab(sec);
                                    cx.notify();
                                });
                                this.connection
                                    .update(cx, |c, cx| c.hydrate_factory_section(sec, cx));
                            }))
                    })),
            )
            .into_any_element()
    }

    fn render_center_workspace(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (
            theme,
            tabs,
            active_tab_idx,
            split_tab,
            is_remote,
            bottom_open,
            bottom_px,
            bottom_max,
            is_focused_pane,
        ) = {
            let s = self.store.read(cx);
            let (tabs, idx, split) = s
                .active_session()
                .map(|sess| {
                    (
                        sess.open_tabs.clone(),
                        sess.active_tab_index,
                        sess.split_right_tab.clone(),
                    )
                })
                .unwrap_or_else(|| (Vec::new(), 0, None));
            (
                s.theme,
                tabs,
                idx,
                split,
                s.active_daemon.is_remote,
                s.bottom_dock_open,
                s.bottom_dock_px,
                s.bottom_dock_maximized,
                s.focused_pane == FocusedPane::Center,
            )
        };

        let mut tab_strip = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(theme.scaled(PANE_TAB_STRIP_PX))
            .bg(theme.surface_subtle())
            .border_b_1()
            .border_color(theme.border_subtle());

        let mut left_tabs = div()
            .flex()
            .flex_row()
            .items_center()
            .h_full()
            .overflow_hidden();
        for (idx, tab) in tabs.iter().enumerate() {
            let is_active = idx == active_tab_idx;
            let tab_id_select = tab.id.clone();
            left_tabs = left_tabs.child(
                div()
                    .id(SharedString::from(format!("center-tab-{}", tab.id)))
                    .relative()
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(surco_tokens::Space::Sm))
                    .h_full()
                    .px(theme.space(surco_tokens::Space::Md))
                    .bg(if is_active {
                        theme.surface_base()
                    } else {
                        theme.surface_subtle()
                    })
                    .border_r_1()
                    .border_color(theme.border_subtle())
                    .when(is_active, |el| {
                        el.child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .right_0()
                                .h(px(2.0))
                                .bg(theme.control_selected_border()),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.store.update(cx, |st, cx| {
                            st.active_session_mut().select_tab_by_id(&tab_id_select);
                            st.focused_pane = FocusedPane::Center;
                            cx.notify();
                        });
                        this.connection
                            .update(cx, |c, cx| c.hydrate_active_tab_if_missing(cx));
                    }))
                    .child(
                        div()
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_muted())
                            .child(tab.glyph()),
                    )
                    .child(
                        div()
                            .text_size(theme.scaled(12.5))
                            .text_color(if is_active && is_focused_pane {
                                theme.ink_primary()
                            } else {
                                theme.ink_muted()
                            })
                            .child(SharedString::from(tab.title.clone())),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("center-tab-close-{}", tab.id)))
                            .cursor_pointer()
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_disabled())
                            .hover(|st| st.text_color(theme.ink_primary()))
                            .child("×")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.store.update(cx, |st, cx| {
                                    st.active_session_mut().close_tab(idx);
                                    cx.notify();
                                });
                                this.connection
                                    .update(cx, |c, cx| c.hydrate_active_tab_if_missing(cx));
                            })),
                    ),
            );
        }

        let torn_off_count = self.store.read(cx).torn_off_tabs.len();
        let pane_controls = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(theme.space(Space::Xs))
            .pr(theme.space(Space::Sm))
            .when(tabs.len() > 1 || torn_off_count > 0, |row| {
                let total_tabs = tabs.len() + torn_off_count;
                row.child(
                    div()
                        .id("center-tab-overflow-btn")
                        .cursor_pointer()
                        .px(theme.space(Space::Xs))
                        .py(theme.space(Space::Xxs))
                        .rounded(theme.radius(RadiusStep::Xs))
                        .bg(if self.tab_overflow_open {
                            theme.control_selected()
                        } else {
                            gpui::transparent_black()
                        })
                        .hover(|st| st.bg(theme.control_highlight()))
                        .font_family(mono_font_family())
                        .text_size(theme.type_px(TypeRole::Caption))
                        .text_color(theme.ink_muted())
                        .child(SharedString::from(format!("▾ {total_tabs}")))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.tab_overflow_open = !this.tab_overflow_open;
                            this.store.update(cx, |st, cx| {
                                st.daemon_popover_open = false;
                                cx.notify();
                            });
                            cx.notify();
                        })),
                )
            })
            .child(
                div()
                    .id("center-split-btn")
                    .cursor_pointer()
                    .px(theme.space(Space::Xs))
                    .py(theme.space(Space::Xxs))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .hover(|st| st.bg(theme.control_highlight()))
                    .font_family(mono_font_family())
                    .text_size(theme.type_px(TypeRole::Caption))
                    .text_color(theme.ink_muted())
                    .child(if split_tab.is_some() {
                        "Unsplit"
                    } else {
                        "Split"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.store.update(cx, |st, cx| {
                            st.toggle_split_right();
                            cx.notify();
                        });
                    })),
            )
            .child(
                div()
                    .id("center-terminal-toggle-btn")
                    .cursor_pointer()
                    .px(theme.space(Space::Xs))
                    .py(theme.space(Space::Xxs))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .hover(|st| st.bg(theme.control_highlight()))
                    .font_family(mono_font_family())
                    .text_size(theme.type_px(TypeRole::Caption))
                    .text_color(if bottom_open {
                        theme.ink_primary()
                    } else {
                        theme.ink_muted()
                    })
                    .child("❯")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_terminal(window, cx);
                    })),
            );

        tab_strip = tab_strip.child(left_tabs).child(pane_controls);

        let active_tab = tabs.get(active_tab_idx).cloned();
        let breadcrumb_text = active_tab
            .as_ref()
            .map(|t| match &t.kind {
                TabKind::File { path, .. } => path.clone(),
                TabKind::PlanReview { run_id, .. } => {
                    format!("r/{} > {}", run_id.short_id(), t.title)
                }
                TabKind::Session { run_id } => format!("r/{} > Session", run_id.short_id()),
                TabKind::Workflow { name } => format!("workflows > {name}.yaml"),
                TabKind::FactoryView { section } => {
                    format!("workstation > {}", section.label())
                }
            })
            .unwrap_or_else(|| "workspace".to_string());

        let breadcrumb = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(theme.scaled(BREADCRUMB_HEIGHT_PX))
            .px(theme.space(surco_tokens::Space::Md))
            .bg(theme.surface_base())
            .border_b_1()
            .border_color(theme.border_subtle())
            .child(
                div()
                    .font_family(mono_font_family())
                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                    .text_color(theme.ink_muted())
                    .child(SharedString::from(breadcrumb_text)),
            )
            .child(if is_remote {
                div()
                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                    .text_color(theme.ink_muted())
                    .child("Read-only (remote)")
                    .into_any_element()
            } else {
                div()
                    .id("breadcrumb-open-editor")
                    .cursor_pointer()
                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                    .text_color(theme.ink_muted())
                    .hover(|st| st.text_color(theme.tone_accent_fg()))
                    .child("↗ Open in $EDITOR")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_active_file_in_editor(cx);
                    }))
                    .into_any_element()
            });

        let active_session_id = self.store.read(cx).active_session_id.clone();
        let s = self.store.read(cx);
        self.reviews.retain(|id, _| {
            s.sessions
                .values()
                .any(|session| session.open_tabs.iter().any(|tab| &tab.id == id))
        });
        if let Some(tab) = active_tab
            .as_ref()
            .filter(|tab| matches!(tab.kind, TabKind::PlanReview { .. }))
        {
            self.plan_review = self
                .reviews
                .entry(tab.id.clone())
                .or_insert_with(|| {
                    cx.new(|cx| {
                        PlanReviewView::new(
                            self.store.clone(),
                            self.connection.clone(),
                            Some(self.confirmation.clone()),
                            WindowOrigin::Main,
                            cx,
                        )
                    })
                })
                .clone();
        }
        let primary_hosts = TabViewHosts {
            session_id: &active_session_id,
            plan_review: &self.plan_review,
            file_inspector: &self.file_inspector,
            workflow_canvas: &self.workflow_canvas,
            factory_view: &self.factory_view,
        };
        let (is_unconfigured, is_remote_daemon, is_preview_daemon, needs_picker, maintenance_msg) = {
            let s = self.store.read(cx);
            (
                s.active_daemon.is_unconfigured(),
                s.active_daemon.is_remote,
                s.active_daemon.is_preview,
                s.needs_project_picker,
                s.maintenance_reason.clone(),
            )
        };
        let show_project_picker =
            needs_picker && !is_remote_daemon && !is_preview_daemon && maintenance_msg.is_none();
        let primary_pane = if is_unconfigured {
            div()
                .id("unconfigured-connect-prompt")
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .p(theme.space(Space::Xl))
                .child(
                    div()
                        .w(theme.scaled(460.0))
                        .p(theme.space(Space::Lg))
                        .rounded(theme.radius(RadiusStep::Md))
                        .bg(theme.surface_raised())
                        .border_1()
                        .border_color(theme.border_default())
                        .flex()
                        .flex_col()
                        .gap(theme.space(Space::Md))
                        .child(
                            div()
                                .text_size(theme.scaled(14.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.ink_primary())
                                .child("Connect to a Yunta server"),
                        )
                        .child(
                            div()
                                .text_size(theme.scaled(12.5))
                                .text_color(theme.ink_muted())
                                .child("Local daemons run on macOS and Linux. Enter a remote server URL and token, launch with --server <url>, or open Preview Mode explicitly."),
                        )
                        .child(self.connect_url_input.clone())
                        .child(self.connect_token_input.clone())
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(theme.space(Space::Sm))
                                .child(
                                    div()
                                        .id("connect-prompt-submit-btn")
                                        .cursor_pointer()
                                        .px(theme.space(Space::Md))
                                        .py(theme.space(Space::Xs))
                                        .rounded(theme.radius(RadiusStep::Sm))
                                        .bg(theme.control_primary_bg())
                                        .hover(|st| st.bg(theme.control_primary_highlight()))
                                        .text_size(theme.scaled(12.5))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.control_primary_ink())
                                        .child("Connect")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let url =
                                                this.connect_url_input.read(cx).text().to_string();
                                            let token = this
                                                .connect_token_input
                                                .read(cx)
                                                .text()
                                                .to_string();
                                            this.connection.update(cx, |c, cx| {
                                                c.connect_remote(url, token, cx);
                                            });
                                        })),
                                )
                                .child(
                                    div()
                                        .id("connect-prompt-preview-btn")
                                        .cursor_pointer()
                                        .px(theme.space(Space::Md))
                                        .py(theme.space(Space::Xs))
                                        .rounded(theme.radius(RadiusStep::Sm))
                                        .border_1()
                                        .border_color(theme.border_default())
                                        .bg(theme.surface_base())
                                        .hover(|st| st.bg(theme.control_highlight()))
                                        .text_size(theme.scaled(12.5))
                                        .text_color(theme.ink_primary())
                                        .child("Open Preview Mode")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.connection.update(cx, |c, cx| {
                                                c.switch_to_preview(cx);
                                            });
                                        })),
                                ),
                        ),
                )
                .into_any_element()
        } else if show_project_picker {
            div()
                .id("empty-workspace-project-picker")
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .p(theme.space(Space::Xl))
                .child(
                    div()
                        .w(theme.scaled(460.0))
                        .p(theme.space(Space::Lg))
                        .rounded(theme.radius(RadiusStep::Md))
                        .bg(theme.surface_raised())
                        .border_1()
                        .border_color(theme.border_default())
                        .flex()
                        .flex_col()
                        .gap(theme.space(Space::Md))
                        .child(
                            div()
                                .text_size(theme.scaled(14.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.ink_primary())
                                .child("Open a project workspace"),
                        )
                        .child(
                            div()
                                .text_size(theme.scaled(12.5))
                                .text_color(theme.ink_muted())
                                .child("Enter a local git repository path or drop a project folder onto the left dock."),
                        )
                        .child(self.project_path_input.clone())
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(theme.space(Space::Sm))
                                .child(
                                    div()
                                        .id("project-picker-open-btn")
                                        .cursor_pointer()
                                        .px(theme.space(Space::Md))
                                        .py(theme.space(Space::Xs))
                                        .rounded(theme.radius(RadiusStep::Sm))
                                        .bg(theme.control_primary_bg())
                                        .hover(|st| st.bg(theme.control_primary_highlight()))
                                        .text_size(theme.scaled(12.5))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.control_primary_ink())
                                        .child("Open Project")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let raw = this
                                                .project_path_input
                                                .read(cx)
                                                .text()
                                                .trim()
                                                .to_string();
                                            if !raw.is_empty() {
                                                this.connection.update(cx, |c, cx| {
                                                    c.add_project_folder(PathBuf::from(raw), cx);
                                                });
                                            }
                                        })),
                                ),
                        ),
                )
                .into_any_element()
        } else {
            active_tab
                .as_ref()
                .map(|tab| render_tab_body(tab, &self.store, &self.connection, primary_hosts, cx))
                .unwrap_or_else(|| {
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(theme.space(Space::Md))
                        .p(theme.space(Space::Xl))
                        .child(
                            div()
                                .text_size(theme.scaled(13.0))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.ink_primary())
                                .child(if let Some(ref reason) = maintenance_msg {
                                    SharedString::from(format!("Maintenance mode: {reason}"))
                                } else {
                                    SharedString::from(format!(
                                        "Press {PRIMARY_MOD_LABEL}+K to switch sessions or launch a run."
                                    ))
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(theme.space(Space::Sm))
                                .child(
                                    div()
                                    .id("empty-center-start-run-btn")
                                    .cursor_pointer()
                                    .px(theme.space(Space::Md))
                                    .py(theme.space(Space::Xs))
                                    .rounded(theme.radius(RadiusStep::Sm))
                                    .bg(theme.control_primary_bg())
                                    .hover(|st| st.bg(theme.control_primary_highlight()))
                                    .text_size(theme.scaled(12.5))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.control_primary_ink())
                                    .child(if maintenance_msg.is_some() {
                                        "Open Migrations"
                                    } else {
                                        "Start Run"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let target = if maintenance_msg.is_some() {
                                            FactorySection::Migrations
                                        } else {
                                            FactorySection::StartRun
                                        };
                                        this.store.update(cx, |st, cx| {
                                            st.open_factory_tab(target);
                                            cx.notify();
                                        });
                                        this.connection
                                            .update(cx, |c, cx| c.hydrate_factory_section(target, cx));
                                    })),
                            )
                            .child(
                                div()
                                    .id("empty-center-settings-btn")
                                    .cursor_pointer()
                                    .px(theme.space(Space::Md))
                                    .py(theme.space(Space::Xs))
                                    .rounded(theme.radius(RadiusStep::Sm))
                                    .border_1()
                                    .border_color(theme.border_default())
                                    .bg(theme.surface_raised())
                                    .hover(|st| st.bg(theme.control_highlight()))
                                    .text_size(theme.scaled(12.5))
                                    .text_color(theme.ink_primary())
                                    .child("Settings")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.store.update(cx, |st, cx| {
                                            st.open_factory_tab(FactorySection::Settings);
                                            cx.notify();
                                        });
                                        this.connection.update(cx, |c, cx| {
                                            c.hydrate_factory_section(FactorySection::Settings, cx);
                                        });
                                    })),
                            )
                            .child(
                                div()
                                    .id("empty-center-migrations-btn")
                                    .cursor_pointer()
                                    .px(theme.space(Space::Md))
                                    .py(theme.space(Space::Xs))
                                    .rounded(theme.radius(RadiusStep::Sm))
                                    .border_1()
                                    .border_color(theme.border_default())
                                    .bg(theme.surface_raised())
                                    .hover(|st| st.bg(theme.control_highlight()))
                                    .text_size(theme.scaled(12.5))
                                    .text_color(theme.ink_primary())
                                    .child("Migrations")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.store.update(cx, |st, cx| {
                                            st.open_factory_tab(FactorySection::Migrations);
                                            cx.notify();
                                        });
                                        this.connection.update(cx, |c, cx| {
                                            c.hydrate_factory_section(
                                                FactorySection::Migrations,
                                                cx,
                                            );
                                        });
                                    })),
                            ),
                    )
                    .into_any_element()
                })
        };

        let editor_area = if let Some(ref right_tab) = split_tab {
            let split_hosts = TabViewHosts {
                session_id: &active_session_id,
                plan_review: &self.split_plan_review,
                file_inspector: &self.split_file_inspector,
                workflow_canvas: &self.split_workflow_canvas,
                factory_view: &self.split_factory_view,
            };
            div()
                .flex_1()
                .flex()
                .flex_row()
                .overflow_hidden()
                .child(
                    div()
                        .id("center-split-left")
                        .flex_1()
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .child(primary_pane),
                )
                .child(
                    div()
                        .id("center-split-right")
                        .flex_1()
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .border_l_1()
                        .border_color(theme.border_subtle())
                        .child(render_tab_body(
                            right_tab,
                            &self.store,
                            &self.connection,
                            split_hosts,
                            cx,
                        )),
                )
                .into_any_element()
        } else {
            primary_pane
        };

        let mut center_col = div()
            .flex_1()
            .h_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.surface_base());

        if !bottom_open || !bottom_max {
            center_col = center_col
                .child(tab_strip)
                .child(breadcrumb)
                .child(editor_area);
        }

        if bottom_open {
            if !bottom_max {
                let start_bottom = bottom_px;
                let splitter = div()
                    .id("bottom-dock-splitter")
                    .h(px(DOCK_SPLITTER_PX))
                    .w_full()
                    .cursor_row_resize()
                    .bg(gpui::transparent_black())
                    .hover(|st| st.bg(theme.border_focus()))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                            this.active_drag = Some(DockResizeDrag::Bottom {
                                start_y: f32::from(ev.position.y),
                                start_px: start_bottom,
                            });
                            cx.stop_propagation();
                        }),
                    );
                center_col = center_col.child(splitter);
            }
            let term_container = if bottom_max {
                div().flex_1().w_full().child(self.terminal_pane.clone())
            } else {
                div()
                    .h(px(bottom_px))
                    .w_full()
                    .child(self.terminal_pane.clone())
            };
            center_col = center_col.child(term_container);
        }

        center_col.into_any_element()
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let s = self.store.read(cx);
        let theme = s.theme;
        let conn_col = match s.connection_state {
            crate::workspace::ConnectionState::Connected => theme.tone_success_fg(),
            crate::workspace::ConnectionState::Preview => theme.tone_accent_fg(),
            crate::workspace::ConnectionState::Connecting => theme.tone_info_fg(),
            crate::workspace::ConnectionState::Disconnected(_) => theme.tone_danger_fg(),
        };
        let conn_label = match &s.connection_state {
            crate::workspace::ConnectionState::Connected => {
                if let Some(ms) = s.latency_ms {
                    format!("● {} {ms}ms", s.active_daemon.label)
                } else {
                    format!("● {}", s.active_daemon.label)
                }
            }
            crate::workspace::ConnectionState::Preview => "● preview".to_string(),
            crate::workspace::ConnectionState::Connecting => {
                format!("● {} connecting...", s.active_daemon.label)
            }
            crate::workspace::ConnectionState::Disconnected(_) => {
                format!("● {} disconnected", s.active_daemon.label)
            }
        };
        let branch = s
            .active_run()
            .and_then(|r| r.branch.clone())
            .unwrap_or_else(|| "main".to_string());
        let pending = s.pending_decision_count();
        let (ln, col) = s
            .active_session()
            .map(|sess| (sess.cursor_line, sess.cursor_col))
            .unwrap_or((1, 1));
        let zoom_label = theme.zoom_percent_label();
        let theme_label = theme.mode.label();
        let op_badge = s.operational_state.badge_label();
        let in_maintenance = s.maintenance_reason.is_some();
        let notice = s.status_notice.clone();

        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(theme.scaled(STATUS_BAR_HEIGHT_PX))
            .px(theme.space(surco_tokens::Space::Md))
            .bg(theme.surface_subtle())
            .border_t_1()
            .border_color(theme.border_subtle())
            .font_family(mono_font_family())
            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(surco_tokens::Space::Md))
                    .child(
                        div()
                            .text_color(conn_col)
                            .child(SharedString::from(conn_label)),
                    )
                    .child(
                        div()
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(format!("⎇ {branch}"))),
                    )
                    .when(pending > 0, |row| {
                        row.child(div().text_color(theme.tone_warning_fg()).child(
                            SharedString::from(format!(
                                "◆ {pending} pending{}",
                                if s.online() { "" } else { " · stale" }
                            )),
                        ))
                    })
                    .when(in_maintenance, |row| {
                        row.child(
                            div()
                                .text_color(theme.tone_warning_fg())
                                .child("[Maintenance]"),
                        )
                    })
                    .when_some(op_badge, |row, badge| {
                        row.child(
                            div()
                                .text_color(theme.tone_info_fg())
                                .child(SharedString::from(format!("[{badge}]"))),
                        )
                    })
                    .when_some(notice, |row, n| {
                        row.child(
                            div()
                                .text_color(if n.is_error {
                                    theme.tone_danger_fg()
                                } else {
                                    theme.ink_body()
                                })
                                .child(SharedString::from(n.message)),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(surco_tokens::Space::Md))
                    .child(
                        div()
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(format!("Ln {ln}, Col {col}"))),
                    )
                    .child(
                        div()
                            .id("status-theme-cycle")
                            .cursor_pointer()
                            .text_color(theme.ink_muted())
                            .hover(|st| st.text_color(theme.ink_primary()))
                            .child(SharedString::from(theme_label))
                            .on_click(cx.listener(|this, _, window, cx| {
                                let app = window.appearance();
                                this.store.update(cx, |st, cx| {
                                    st.cycle_theme(app);
                                    cx.notify();
                                });
                            })),
                    )
                    .child(
                        div()
                            .id("status-zoom-reset")
                            .cursor_pointer()
                            .text_color(theme.ink_muted())
                            .hover(|st| st.text_color(theme.ink_primary()))
                            .child(SharedString::from(zoom_label))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.store.update(cx, |st, cx| {
                                    st.theme.reset_zoom();
                                    st.persist_geometry();
                                    cx.notify();
                                });
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_popovers(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let s = self.store.read(cx);
        let theme = s.theme;

        if self.tab_overflow_open {
            let tabs = s
                .active_session()
                .map(|sess| (sess.open_tabs.clone(), sess.active_tab_index))
                .unwrap_or_default();
            let torn_tabs: Vec<(u64, String, String)> = s
                .torn_off_tabs
                .values()
                .map(|t| (t.tear_off_id, t.tab.title.clone(), t.session_id.clone()))
                .collect();
            let mut pop = div()
                .id("center-tab-overflow-popover")
                .absolute()
                .top(theme.scaled(TITLEBAR_HEIGHT_PX + PANE_TAB_STRIP_PX + 2.0))
                .right(theme.scaled(120.0))
                .w(theme.scaled(280.0))
                .p(theme.space(Space::Xs))
                .rounded(theme.radius(RadiusStep::Md))
                .bg(theme.surface_overlay())
                .border_1()
                .border_color(theme.border_default())
                .shadow(theme.shadow(theme.tokens.shadows.md))
                .flex()
                .flex_col()
                .gap(theme.space(Space::Xxs))
                .child(
                    div()
                        .px(theme.space(Space::Sm))
                        .py(theme.space(Space::Xs))
                        .text_size(theme.type_px(TypeRole::Caption))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink_muted())
                        .child("OPEN TABS"),
                );

            for (idx, tab) in tabs.0.into_iter().enumerate() {
                let is_cur = idx == tabs.1;
                let overflow_tab_id = tab.id.clone();
                pop = pop.child(
                    div()
                        .id(SharedString::from(format!("overflow-tab-{}", tab.id)))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .px(theme.space(Space::Sm))
                        .py(theme.space(Space::Xs))
                        .rounded(theme.radius(RadiusStep::Xs))
                        .bg(if is_cur {
                            theme.control_selected()
                        } else {
                            gpui::transparent_black()
                        })
                        .hover(|st| st.bg(theme.control_highlight()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.tab_overflow_open = false;
                            this.store.update(cx, |st, cx| {
                                st.active_session_mut().select_tab_by_id(&overflow_tab_id);
                                st.focused_pane = FocusedPane::Center;
                                cx.notify();
                            });
                            this.connection
                                .update(cx, |c, cx| c.hydrate_active_tab_if_missing(cx));
                            cx.notify();
                        }))
                        .child(
                            div()
                                .text_size(theme.type_px(TypeRole::Body))
                                .text_color(theme.ink_primary())
                                .child(SharedString::from(format!(
                                    "{} {}",
                                    tab.glyph(),
                                    tab.title
                                ))),
                        ),
                );
            }
            for (tid, title, _) in torn_tabs {
                pop = pop.child(
                    div()
                        .id(SharedString::from(format!("overflow-torn-{tid}")))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .px(theme.space(Space::Sm))
                        .py(theme.space(Space::Xs))
                        .rounded(theme.radius(RadiusStep::Xs))
                        .hover(|st| st.bg(theme.control_highlight()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.tab_overflow_open = false;
                            execute_canonical_tear_off(
                                None,
                                WindowOrigin::TearOff(tid),
                                &this.store,
                                &this.connection,
                                cx,
                            );
                            cx.notify();
                        }))
                        .child(
                            div()
                                .text_size(theme.type_px(TypeRole::Body))
                                .text_color(theme.ink_primary())
                                .child(SharedString::from(title)),
                        )
                        .child(
                            div()
                                .font_family(mono_font_family())
                                .text_size(theme.type_px(TypeRole::Caption))
                                .text_color(theme.tone_accent_fg())
                                .child("re-dock"),
                        ),
                );
            }
            return Some(
                div()
                    .id("tab-overflow-backdrop")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.tab_overflow_open = false;
                            cx.notify();
                        }),
                    )
                    .child(pop.on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    }))
                    .into_any_element(),
            );
        }

        if s.daemon_popover_open {
            let daemons = s.available_daemons.clone();
            let active_id = s.active_daemon.id.clone();
            let mut pop = div()
                .id("daemon-switcher-popover")
                .absolute()
                .top(theme.scaled(TITLEBAR_HEIGHT_PX + 2.0))
                .right(theme.scaled(36.0))
                .w(theme.scaled(280.0))
                .p(theme.space(Space::Xs))
                .rounded(theme.radius(RadiusStep::Md))
                .bg(theme.surface_overlay())
                .border_1()
                .border_color(theme.border_default())
                .shadow(theme.shadow(theme.tokens.shadows.md))
                .flex()
                .flex_col()
                .gap(theme.space(surco_tokens::Space::Xxs))
                .child(
                    div()
                        .px(theme.space(surco_tokens::Space::Sm))
                        .py(theme.space(surco_tokens::Space::Xs))
                        .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink_muted())
                        .child("DAEMON TARGETS"),
                );

            for d in daemons {
                let is_cur = d.id == active_id;
                let is_unconf = d.is_unconfigured();
                let is_rem = d.is_remote;
                let is_prev = d.is_preview;
                let target_id = d.id.clone();
                pop = pop.child(
                    div()
                        .id(SharedString::from(format!("daemon-opt-{}", d.id)))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .px(theme.space(surco_tokens::Space::Sm))
                        .py(theme.space(surco_tokens::Space::Sm))
                        .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                        .bg(if is_cur {
                            theme.control_selected()
                        } else {
                            gpui::transparent_black()
                        })
                        .hover(|st| st.bg(theme.control_highlight()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.connection
                                .update(cx, |c, cx| c.switch_daemon(target_id.clone(), cx));
                        }))
                        .child(
                            div()
                                .text_size(theme.scaled(12.5))
                                .text_color(theme.ink_primary())
                                .child(SharedString::from(d.label)),
                        )
                        .child(
                            div()
                                .font_family(mono_font_family())
                                .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                .text_color(theme.ink_muted())
                                .child(if is_unconf {
                                    "not connected"
                                } else if is_rem {
                                    "remote"
                                } else if is_prev {
                                    "preview"
                                } else {
                                    "local"
                                }),
                        ),
                );
            }
            pop = pop.child(
                div()
                    .id("daemon-opt-connect-remote")
                    .cursor_pointer()
                    .mt(theme.space(surco_tokens::Space::Xxs))
                    .pt(theme.space(surco_tokens::Space::Xs))
                    .border_t_1()
                    .border_color(theme.border_subtle())
                    .px(theme.space(surco_tokens::Space::Sm))
                    .py(theme.space(surco_tokens::Space::Sm))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                    .hover(|st| st.bg(theme.control_highlight()))
                    .text_size(theme.scaled(12.0))
                    .text_color(theme.tone_accent_fg())
                    .child("Connect Remote Server...")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.connection
                            .update(cx, |c, cx| c.switch_to_unconfigured(cx));
                    })),
            );
            let store_dismiss = self.store.clone();
            return Some(
                div()
                    .id("daemon-popover-backdrop")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        store_dismiss.update(cx, |st, cx| {
                            st.daemon_popover_open = false;
                            cx.notify();
                        });
                    })
                    .child(pop.on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    }))
                    .into_any_element(),
            );
        }

        None
    }
}

impl Render for MainWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let frame_start = Instant::now();

        let (theme, left_open, left_px, right_open, right_px, maintenance_banner_info) = {
            let s = self.store.read(cx);
            let maint_info = s.maintenance_reason.clone().map(|reason| {
                let blocking = s.migration_plan.as_ref().map_or(0, |plan| {
                    plan.items
                        .iter()
                        .filter(|i| {
                            i.severity == yunta_protocol::views::MigrationSeverity::Blocking
                        })
                        .count()
                });
                (reason, blocking)
            });
            (
                s.theme,
                s.left_dock_open,
                s.left_dock_px,
                s.right_dock_open,
                s.right_dock_px,
                maint_info,
            )
        };
        let compact_focus_frame = f32::from(window.bounds().size.width) < FOCUS_FRAME_BREAKPOINT_PX;
        let show_left_inline = left_open && !compact_focus_frame;
        let show_right_inline =
            right_open && !compact_focus_frame && self.store.read(cx).active_run().is_some();
        let show_left_drawer = left_open && compact_focus_frame;
        let show_right_drawer = right_open && compact_focus_frame;

        let notice = self.store.read(cx).inbox.notice.clone().map(|target| {
            let kind = match target {
                crate::inbox::InboxTarget::Decision(..) => "Decision waiting",
                crate::inbox::InboxTarget::Run(_) => "Run stopped",
            };
            div()
                .id("inbox-new-case")
                .flex()
                .items_center()
                .justify_between()
                .px(theme.space(Space::Md))
                .py(theme.space(Space::Xs))
                .bg(theme.tone_warning_bg())
                .text_color(theme.tone_warning_fg())
                .text_size(theme.scaled(12.5))
                .child(
                    div()
                        .id("review-inbox-notice")
                        .cursor_pointer()
                        .child(format!(
                            "{kind} · r/{}    Review options  ›",
                            target.run().short_id()
                        ))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.show_inbox(Some(target.clone()), window, cx)
                        })),
                )
                .child(
                    div()
                        .id("dismiss-inbox-notice")
                        .cursor_pointer()
                        .child("Dismiss")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.inbox.notice = None;
                                cx.notify();
                            })
                        })),
                )
        });
        let titlebar = self.render_titlebar(cx);
        let maintenance_banner = maintenance_banner_info.map(|(reason, blocking_count)| {
            let suffix = if blocking_count == 1 {
                " (1 blocking migration)".to_string()
            } else if blocking_count > 1 {
                format!(" ({blocking_count} blocking migrations)")
            } else {
                String::new()
            };
            div()
                .id("main-maintenance-banner")
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(theme.space(Space::Md))
                .px(theme.space(Space::Md))
                .py(theme.space(Space::Xs))
                .bg(theme.tone_warning_bg())
                .border_b_1()
                .border_color(theme.tone_warning_fg())
                .child(
                    div()
                        .text_size(theme.scaled(12.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.tone_warning_fg())
                        .child(SharedString::from(format!(
                            "Maintenance mode active{suffix}: {reason}"
                        ))),
                )
                .child(
                    div()
                        .id("main-maintenance-open-migrations-btn")
                        .cursor_pointer()
                        .px(theme.space(Space::Sm))
                        .py(theme.space(Space::Xxs))
                        .rounded(theme.radius(RadiusStep::Xs))
                        .bg(theme.surface_base())
                        .border_1()
                        .border_color(theme.tone_warning_fg())
                        .hover(|st| st.bg(theme.control_highlight()))
                        .text_size(theme.type_px(TypeRole::Caption))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.ink_primary())
                        .child("Open Migrations")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |st, cx| {
                                st.open_factory_tab(FactorySection::Migrations);
                                cx.notify();
                            });
                            this.connection.update(cx, |c, cx| {
                                c.hydrate_factory_section(FactorySection::Migrations, cx);
                            });
                        })),
                )
        });
        let left_dock = show_left_inline.then(|| self.render_left_dock(cx));
        let left_splitter = show_left_inline.then(|| {
            div()
                .id("left-dock-splitter")
                .w(px(DOCK_SPLITTER_PX))
                .h_full()
                .cursor_col_resize()
                .bg(gpui::transparent_black())
                .hover(|st| st.bg(theme.border_focus()))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                        this.active_drag = Some(DockResizeDrag::Left {
                            start_x: f32::from(ev.position.x),
                            start_px: left_px,
                        });
                        cx.stop_propagation();
                    }),
                )
        });
        let center = self.render_center_workspace(cx);
        let right_splitter = show_right_inline.then(|| {
            div()
                .id("right-dock-splitter")
                .w(px(DOCK_SPLITTER_PX))
                .h_full()
                .cursor_col_resize()
                .bg(gpui::transparent_black())
                .hover(|st| st.bg(theme.border_focus()))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                        this.active_drag = Some(DockResizeDrag::Right {
                            start_x: f32::from(ev.position.x),
                            start_px: right_px,
                        });
                        cx.stop_propagation();
                    }),
                )
        });
        let right_dock = show_right_inline.then(|| {
            div()
                .w(px(right_px))
                .h_full()
                .child(self.agent_dock.clone())
        });
        let left_drawer = show_left_drawer.then(|| {
            div()
                .id("compact-left-drawer")
                .absolute()
                .top(theme.scaled(TITLEBAR_HEIGHT_PX))
                .bottom(theme.scaled(STATUS_BAR_HEIGHT_PX))
                .left_0()
                .shadow(theme.shadow(theme.tokens.shadows.md))
                .child(self.render_left_dock(cx))
        });
        let right_drawer = show_right_drawer.then(|| {
            div()
                .id("compact-right-drawer")
                .absolute()
                .top(theme.scaled(TITLEBAR_HEIGHT_PX))
                .bottom(theme.scaled(STATUS_BAR_HEIGHT_PX))
                .right_0()
                .w(px(right_px.min(340.0)))
                .shadow(theme.shadow(theme.tokens.shadows.md))
                .child(self.agent_dock.clone())
        });
        let status_bar = self.render_status_bar(cx);
        let popover = self.render_popovers(cx);

        let root = div()
            .id("yunta-main-window-root")
            .key_context("Workspace")
            .track_focus(&self.focus)
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .font_family(ui_font_family())
            .bg(theme.surface_base())
            .text_color(theme.ink_body())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.disarm_delete_run();
                    if this.store.read(cx).context_menu_run.is_some() {
                        this.store.update(cx, |s, cx| {
                            s.context_menu_run = None;
                            cx.notify();
                        });
                    }
                }),
            )
            .on_mouse_move(cx.listener(Self::handle_dock_drag_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::handle_dock_drag_end))
            .on_key_down(cx.listener(Self::handle_workspace_key_down))
            .on_action(
                cx.listener(|this, _: &OpenInbox, window, cx| this.show_inbox(None, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ReturnToWork, window, cx| this.return_to_work(window, cx)),
            )
            .on_action(cx.listener(|this, _: &VerifyReceipt, _, cx| {
                let s = this.store.read(cx);
                let target = s.active_run().map(|run| run.id.clone()).or_else(|| {
                    let targets = s.inbox_targets();
                    s.inbox
                        .selection
                        .as_ref()
                        .filter(|target| targets.contains(target))
                        .or(targets.first())
                        .map(|target| target.run().clone())
                });
                if let Some(id) = target {
                    this.connection.update(cx, |c, cx| c.verify_receipt(id, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &OpenPalette, window, cx| {
                this.toggle_palette(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleLeftDock, _, cx| {
                this.store.update(cx, |s, cx| {
                    s.left_dock_open = !s.left_dock_open;
                    s.persist_geometry();
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|this, _: &ToggleRightDock, _, cx| {
                this.store.update(cx, |s, cx| {
                    s.right_dock_open = !s.right_dock_open;
                    s.persist_geometry();
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|this, _: &ToggleTerminal, window, cx| {
                this.toggle_terminal(window, cx);
            }))
            .on_action(cx.listener(|this, _: &MaximizeTerminal, _, cx| {
                this.store.update(cx, |s, cx| {
                    if s.bottom_dock_open {
                        s.bottom_dock_maximized = !s.bottom_dock_maximized;
                        cx.notify();
                    }
                });
            }))
            .on_action(cx.listener(|this, _: &ToggleTearOff, window, cx| {
                if this.store.read(cx).is_palette_open_in(WindowOrigin::Main) {
                    this.palette
                        .update(cx, |p, cx| p.tear_off_selected(Some(window), cx));
                } else {
                    execute_canonical_tear_off(
                        None,
                        WindowOrigin::Main,
                        &this.store,
                        &this.connection,
                        cx,
                    );
                }
            }))
            .on_action(cx.listener(|this, _: &SplitRight, _, cx| {
                this.store.update(cx, |s, cx| {
                    s.toggle_split_right();
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|this, _: &CloseTab, _, cx| {
                this.store.update(cx, |s, cx| {
                    let sess = s.active_session_mut();
                    let idx = sess.active_tab_index;
                    sess.close_tab(idx);
                    cx.notify();
                });
                this.connection
                    .update(cx, |c, cx| c.hydrate_active_tab_if_missing(cx));
            }))
            .on_action(cx.listener(|this, _: &NextTab, _, cx| {
                this.store.update(cx, |s, cx| {
                    let sess = s.active_session_mut();
                    if !sess.open_tabs.is_empty() {
                        sess.active_tab_index = (sess.active_tab_index + 1) % sess.open_tabs.len();
                    }
                    cx.notify();
                });
                this.connection
                    .update(cx, |c, cx| c.hydrate_active_tab_if_missing(cx));
            }))
            .on_action(cx.listener(|this, _: &PrevTab, _, cx| {
                this.store.update(cx, |s, cx| {
                    let sess = s.active_session_mut();
                    if !sess.open_tabs.is_empty() {
                        sess.active_tab_index = if sess.active_tab_index == 0 {
                            sess.open_tabs.len() - 1
                        } else {
                            sess.active_tab_index - 1
                        };
                    }
                    cx.notify();
                });
                this.connection
                    .update(cx, |c, cx| c.hydrate_active_tab_if_missing(cx));
            }))
            .on_action(cx.listener(|this, _: &FocusSessions, window, cx| {
                this.store.update(cx, |s, cx| {
                    s.left_dock_open = true;
                    s.focused_pane = FocusedPane::Sessions;
                    cx.notify();
                });
                window.focus(&this.sessions_focus, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusFiles, window, cx| {
                this.store.update(cx, |s, cx| {
                    s.left_dock_open = true;
                    s.focused_pane = FocusedPane::Files;
                    cx.notify();
                });
                window.focus(&this.files_focus, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusAgent, window, cx| {
                this.store.update(cx, |s, cx| {
                    s.right_dock_open = true;
                    s.focused_pane = FocusedPane::Agent;
                    cx.notify();
                });
                let fh = this.agent_dock.read(cx).focus_handle(cx);
                window.focus(&fh, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusComposer, window, cx| {
                this.store.update(cx, |s, cx| {
                    s.right_dock_open = true;
                    cx.notify();
                });
                this.agent_dock
                    .update(cx, |dock, cx| dock.focus_composer(window, cx));
            }))
            .on_action(cx.listener(|this, _: &InterruptSession, _, cx| {
                if this.store.read(cx).is_read_only() {
                    return;
                }
                if let Some(rid) = this.store.read(cx).active_run().map(|r| r.id.clone()) {
                    this.connection
                        .update(cx, |c, cx| c.interrupt_session(rid, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &OpenInEditor, _, cx| {
                this.open_active_file_in_editor(cx);
            }))
            .on_action(cx.listener(|this, _: &RefreshDaemon, _, cx| {
                this.connection.update(cx, |c, cx| c.refresh_all(cx));
            }))
            .on_action(cx.listener(|this, _: &CycleTheme, window, cx| {
                let app = window.appearance();
                this.store.update(cx, |s, cx| {
                    s.cycle_theme(app);
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| {
                this.store.update(cx, |s, cx| {
                    s.theme.adjust_zoom(ZOOM_STEP);
                    s.persist_geometry();
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| {
                this.store.update(cx, |s, cx| {
                    s.theme.adjust_zoom(-ZOOM_STEP);
                    s.persist_geometry();
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|this, _: &ZoomReset, _, cx| {
                this.store.update(cx, |s, cx| {
                    s.theme.reset_zoom();
                    s.persist_geometry();
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|this, _: &NewSession, _, cx| {
                let target_section = if this.store.read(cx).maintenance_reason.is_some() {
                    FactorySection::Migrations
                } else {
                    FactorySection::StartRun
                };
                this.store.update(cx, |s, cx| {
                    s.open_factory_tab(target_section);
                    cx.notify();
                });
                this.connection.update(cx, |c, cx| {
                    c.hydrate_factory_section(target_section, cx);
                });
            }))
            .on_action(cx.listener(|this, _: &ArmApprove, window, cx| {
                this.arm_active_decision(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ArmAdjust, window, cx| {
                this.arm_active_decision(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, _, cx| {
                this.store.update(cx, |s, cx| {
                    s.open_factory_tab(FactorySection::Settings);
                    cx.notify();
                });
                this.connection.update(cx, |c, cx| {
                    c.hydrate_factory_section(FactorySection::Settings, cx)
                });
            }))
            .on_action(cx.listener(|this, _: &ToggleDiffMode, _, cx| {
                this.store.update(cx, |s, cx| {
                    s.plan_review_ui.diff_mode = s.plan_review_ui.diff_mode.toggle();
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|this, _: &ToggleProofFold, _, cx| {
                this.store.update(cx, |s, cx| {
                    s.plan_review_ui.show_proof = !s.plan_review_ui.show_proof;
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|this, _: &DismissOverlay, _, cx| {
                let mut handled = false;
                if this.tab_overflow_open {
                    this.tab_overflow_open = false;
                    handled = true;
                }
                if this.armed_delete_run.is_some() {
                    this.disarm_delete_run();
                }
                this.store.update(cx, |s, cx| {
                    if handled {
                        cx.notify();
                        return;
                    }
                    if s.is_palette_open_in(WindowOrigin::Main) {
                        if s.palette_actions_open {
                            s.palette_actions_open = false;
                        } else {
                            s.close_palette();
                        }
                        handled = true;
                    } else if s.daemon_popover_open || s.context_menu_run.is_some() {
                        s.daemon_popover_open = false;
                        s.context_menu_run = None;
                        handled = true;
                    } else if s
                        .armed_confirmation
                        .as_ref()
                        .is_some_and(|a| a.source_window == WindowOrigin::Main)
                    {
                        s.disarm_confirmation();
                        handled = true;
                    } else if s
                        .armed_migration_confirmation
                        .as_ref()
                        .is_some_and(|a| a.source_window == WindowOrigin::Main)
                    {
                        s.disarm_migration_confirmation();
                        handled = true;
                    }
                    if handled {
                        cx.notify();
                    }
                });
                if !handled {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &QuitApp, _, cx| {
                this.store.read(cx).persist_geometry();
                cx.quit();
            }))
            .child(titlebar)
            .children(maintenance_banner)
            .children(notice)
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .children(left_dock)
                    .children(left_splitter)
                    .child(center)
                    .children(right_splitter)
                    .children(right_dock),
            )
            .child(status_bar)
            .children(left_drawer)
            .children(right_drawer)
            .children(popover)
            .child(self.palette.clone())
            .child(self.confirmation.clone());

        let elapsed = frame_start.elapsed();
        if self.frame_times.len() >= FRAME_RING_CAP {
            self.frame_times.remove(0);
        }
        self.frame_times.push(elapsed);

        root
    }
}
