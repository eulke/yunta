//! Focus-first 5-dock native GPUI main workstation window.
//!
//! Layout silhouette:
//! - Unified `38px` custom transparent titlebar holding session tabs, quiet
//!   pending-decision pill, multi-daemon switcher popover, and tear-off toggle.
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

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{
    div, prelude::*, px, Context, Entity, ExternalPaths, FocusHandle, Focusable, MouseButton,
    Render, SharedString, Window, WindowControlArea,
};
use yunta_domain::event::RunStatus;
use yunta_protocol::methods::Method;

use crate::actions::{
    ArmAdjust, ArmApprove, CloseTab, CycleTheme, DismissOverlay, FocusAgent, FocusComposer,
    FocusFiles, FocusSessions, InterruptSession, MaximizeTerminal, NewSession, NextTab,
    OpenInEditor, OpenPalette, OpenSettings, PrevTab, QuitApp, RefreshDaemon, SplitRight,
    ToggleDiffMode, ToggleLeftDock, ToggleProofFold, ToggleRightDock, ToggleTearOff,
    ToggleTerminal, ZoomIn, ZoomOut, ZoomReset, PRIMARY_MOD_LABEL,
};
use crate::connection::DaemonConnection;
use crate::terminal::TerminalPane;
use crate::theme::{mono_font_family, ui_font_family, ZOOM_STEP};
use crate::views::canvas::WorkflowCanvasView;
use crate::views::confirmation::ConfirmationSheet;
use crate::views::diff_and_plan::PlanReviewView;
use crate::views::factory_views::FactoryWorkspaceView;
use crate::views::palette::PaletteOverlay;
use crate::views::session_view::AgentDockView;
use crate::windows::tearoff::{execute_canonical_tear_off, render_tab_body, TabViewHosts};
use crate::workspace::{
    run_status_glyph, DesktopStore, FactorySection, FocusedPane, OperationalState, TabKind,
    WindowOrigin, WorktreeFileStatus,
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

/// Logical width threshold below which the workstation enters compact Focus Frame mode (`1024px`).
const FOCUS_FRAME_BREAKPOINT_PX: f32 = 1024.0;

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

/// Root GPUI view of the primary Yunta engineering workstation window.
pub struct MainWindow {
    pub store: Entity<DesktopStore>,
    pub connection: Entity<DaemonConnection>,
    pub agent_dock: Entity<AgentDockView>,
    pub terminal_pane: Entity<TerminalPane>,
    pub palette: Entity<PaletteOverlay>,
    pub confirmation: Entity<ConfirmationSheet>,
    pub plan_review: Entity<PlanReviewView>,
    pub workflow_canvas: Entity<WorkflowCanvasView>,
    pub factory_view: Entity<FactoryWorkspaceView>,
    split_plan_review: Entity<PlanReviewView>,
    split_workflow_canvas: Entity<WorkflowCanvasView>,
    split_factory_view: Entity<FactoryWorkspaceView>,
    focus: FocusHandle,
    frame_times: Vec<Duration>,
    was_compact: bool,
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
        let workflow_canvas =
            cx.new(|cx| WorkflowCanvasView::new(store.clone(), connection.clone(), cx));
        let factory_view =
            cx.new(|cx| FactoryWorkspaceView::new(store.clone(), connection.clone(), cx));
        let split_plan_review = cx.new(|cx| {
            PlanReviewView::new(
                store.clone(),
                connection.clone(),
                Some(confirmation.clone()),
                WindowOrigin::Main,
                cx,
            )
        });
        let split_workflow_canvas =
            cx.new(|cx| WorkflowCanvasView::new(store.clone(), connection.clone(), cx));
        let split_factory_view =
            cx.new(|cx| FactoryWorkspaceView::new(store.clone(), connection.clone(), cx));

        let store_for_tear = store.clone();
        let conn_for_tear = connection.clone();
        let palette = cx.new(|cx| {
            PaletteOverlay::new(
                store.clone(),
                connection.clone(),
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

        cx.observe(&store, |_, _, cx| cx.notify()).detach();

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
            workflow_canvas,
            factory_view,
            split_plan_review,
            split_workflow_canvas,
            split_factory_view,
            focus: cx.focus_handle(),
            frame_times: Vec::with_capacity(64),
            was_compact: initial_compact,
            _bounds_persist_task: None,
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

    fn toggle_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_open = self.store.read(cx).palette_open;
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
                        .map(|w| w.join(path))
                        .unwrap_or_else(|| PathBuf::from(path));
                    Some((full, *line))
                }
                _ => worktree.map(|w| (w, None)),
            }
        };
        if let Some((path, line)) = target {
            self.connection
                .update(cx, |c, cx| c.open_local_file(path, line, cx));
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
            .gap(px(2.0))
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
                    .gap(px(6.0))
                    .h(theme.scaled(28.0))
                    .px(px(10.0))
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
                            .text_size(theme.scaled(11.0))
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
                            .pl(px(4.0))
                            .text_size(theme.scaled(11.0))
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
            .gap(px(6.0))
            .when(pending_count > 0, |row| {
                row.child(
                    div()
                        .id("titlebar-pending-pill")
                        .cursor_pointer()
                        .px(px(7.0))
                        .py(px(3.0))
                        .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                        .hover(|st| st.bg(theme.control_highlight()))
                        .font_family(mono_font_family())
                        .text_size(theme.scaled(12.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.tone_warning_fg())
                        .child(SharedString::from(format!("◆ {pending_count}")))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |st, cx| {
                                st.pending_popover_open = !st.pending_popover_open;
                                st.daemon_popover_open = false;
                                cx.notify();
                            });
                        })),
                )
            })
            .child(
                div()
                    .id("titlebar-daemon-chip")
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                    .hover(|st| st.bg(theme.control_highlight()))
                    .text_size(theme.scaled(12.0))
                    .text_color(theme.ink_body())
                    .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(
                        if active_daemon.is_remote {
                            theme.tone_info_fg()
                        } else {
                            theme.tone_success_fg()
                        },
                    ))
                    .child(SharedString::from(format!("{} ▾", active_daemon.label)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.store.update(cx, |st, cx| {
                            st.daemon_popover_open = !st.daemon_popover_open;
                            st.pending_popover_open = false;
                            cx.notify();
                        });
                    })),
            )
            .child(
                div()
                    .id("titlebar-tearoff-btn")
                    .cursor_pointer()
                    .px(px(6.0))
                    .py(px(3.0))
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
            .pr(px(10.0))
            .bg(theme.surface_subtle())
            .border_b_1()
            .border_color(theme.border_subtle())
            .window_control_area(WindowControlArea::Drag)
            .child(tabs_row)
            .child(right_controls)
            .into_any_element()
    }

    fn render_left_dock(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let s = self.store.read(cx);
        let theme = s.theme;
        let width = s.left_dock_px;
        let runs = s.runs.clone();
        let projects = s.projects.clone();
        let active_session_id = s.active_session_id.clone();
        let files = s
            .file_trees
            .get(&active_session_id)
            .cloned()
            .unwrap_or_default();
        let active_file = s.active_session().and_then(|sess| sess.open_file.clone());
        let ctx_menu_run = s.context_menu_run.clone();
        let is_readonly = matches!(s.operational_state, OperationalState::ReadOnly(_));

        let mut sessions_list = div().flex().flex_col().py(px(4.0));
        if projects.is_empty() && runs.is_empty() {
            sessions_list = sessions_list.child(
                div()
                    .px(px(10.0))
                    .py(px(8.0))
                    .text_size(theme.scaled(12.0))
                    .text_color(theme.ink_muted())
                    .child("Drop a git repository folder here to add a project."),
            );
        } else {
            for proj in &projects {
                sessions_list = sessions_list.child(
                    div()
                        .h(theme.scaled(24.0))
                        .px(px(8.0))
                        .flex()
                        .items_center()
                        .text_size(theme.scaled(12.5))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.ink_primary())
                        .child(SharedString::from(format!("▾ {}", proj.name))),
                );
            }
            for run in &runs {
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

                sessions_list = sessions_list.child(
                    div()
                        .id(SharedString::from(format!("left-run-row-{rid_str}")))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .h(theme.scaled(24.0))
                        .pl(px(18.0))
                        .pr(px(8.0))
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
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .text_size(theme.scaled(11.0))
                                        .text_color(glyph_col)
                                        .child(glyph),
                                )
                                .child(
                                    div()
                                        .font_family(mono_font_family())
                                        .text_size(theme.mono_compact_px())
                                        .text_color(theme.ink_primary())
                                        .child(SharedString::from(format!(
                                            "r/{}",
                                            run.id.short_id()
                                        ))),
                                ),
                        )
                        .child(
                            div()
                                .text_size(theme.scaled(11.0))
                                .text_color(theme.ink_muted())
                                .child(SharedString::from(run.workflow.clone())),
                        ),
                );

                if show_ctx {
                    let rid_tear = rid.clone();
                    let rid_stop = rid.clone();
                    let rid_resume = rid.clone();
                    let rid_close = rid.clone();
                    sessions_list = sessions_list.child(
                        div()
                            .mx(px(12.0))
                            .my(px(2.0))
                            .p(px(4.0))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                            .bg(theme.surface_overlay())
                            .border_1()
                            .border_color(theme.border_default())
                            .shadow(theme.shadow(theme.tokens.shadows.sm))
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .child(
                                div()
                                    .id(SharedString::from(format!("ctx-tear-{rid_str}")))
                                    .cursor_pointer()
                                    .px(px(6.0))
                                    .py(px(3.0))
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
                                    .px(px(6.0))
                                    .py(px(3.0))
                                    .text_size(theme.scaled(12.0))
                                    .text_color(if is_readonly {
                                        theme.ink_disabled()
                                    } else {
                                        theme.ink_body()
                                    })
                                    .child("Stop Run")
                                    .when(!is_readonly, |el| {
                                        el.on_click(cx.listener(move |this, _, _, cx| {
                                            this.store
                                                .update(cx, |st, _| st.context_menu_run = None);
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
                                    .px(px(6.0))
                                    .py(px(3.0))
                                    .text_size(theme.scaled(12.0))
                                    .text_color(if is_readonly {
                                        theme.ink_disabled()
                                    } else {
                                        theme.ink_body()
                                    })
                                    .child("Resume Run")
                                    .when(!is_readonly, |el| {
                                        el.on_click(cx.listener(move |this, _, _, cx| {
                                            this.store
                                                .update(cx, |st, _| st.context_menu_run = None);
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
                                    .px(px(6.0))
                                    .py(px(3.0))
                                    .text_size(theme.scaled(12.0))
                                    .text_color(if is_readonly {
                                        theme.ink_disabled()
                                    } else {
                                        theme.tone_danger_fg()
                                    })
                                    .child("Close Run")
                                    .when(!is_readonly, |el| {
                                        el.on_click(cx.listener(move |this, _, _, cx| {
                                            this.store
                                                .update(cx, |st, _| st.context_menu_run = None);
                                            this.connection.update(cx, |c, cx| {
                                                c.run_lifecycle_action(
                                                    Method::RunClose,
                                                    rid_close.clone(),
                                                    cx,
                                                );
                                            });
                                        }))
                                    }),
                            ),
                    );
                }
            }
        }

        let mut files_list = div().flex().flex_col().py(px(4.0));
        for f in files.iter().take(60) {
            let is_sel = active_file.as_deref() == Some(f.path.as_str());
            let status_col = match f.status {
                WorktreeFileStatus::Modified => theme.tone_warning_fg(),
                WorktreeFileStatus::Added => theme.tone_success_fg(),
                WorktreeFileStatus::Deleted => theme.tone_danger_fg(),
                WorktreeFileStatus::Unmodified => theme.ink_muted(),
            };
            let path_click = f.path.clone();
            files_list = files_list.child(
                div()
                    .id(SharedString::from(format!("left-file-row-{}", f.path)))
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .h(theme.scaled(24.0))
                    .px(px(10.0))
                    .bg(if is_sel {
                        theme.control_selected()
                    } else {
                        gpui::transparent_black()
                    })
                    .hover(|st| st.bg(theme.control_highlight()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.store.update(cx, |st, cx| {
                            st.open_file_tab(path_click.clone(), Some(1));
                            st.mark_place_opened(path_click.clone());
                            st.focused_pane = FocusedPane::Files;
                            cx.notify();
                        });
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .overflow_hidden()
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.scaled(11.0))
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
                                .text_size(theme.scaled(10.5))
                                .text_color(theme.ink_muted())
                                .child(SharedString::from(format!(
                                    "+{} -{}",
                                    f.additions, f.deletions
                                ))),
                        )
                    }),
            );
        }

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
                if matches!(
                    this.store.read(cx).operational_state,
                    OperationalState::ReadOnly(_)
                ) {
                    return;
                }
                for path in paths.paths() {
                    if path.is_dir() {
                        this.connection
                            .update(cx, |c, cx| c.add_project_folder(path.clone(), cx));
                    }
                }
            }))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .h(theme.scaled(28.0))
                    .px(px(10.0))
                    .border_b_1()
                    .border_color(theme.border_subtle())
                    .child(
                        div()
                            .text_size(theme.scaled(11.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.ink_muted())
                            .child("SESSIONS"),
                    )
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.scaled(10.5))
                            .text_color(theme.ink_disabled())
                            .child(SharedString::from(format!("{PRIMARY_MOD_LABEL}+1"))),
                    ),
            )
            .child(
                div()
                    .id("left-sessions-scroll")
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
                    .px(px(10.0))
                    .border_t_1()
                    .border_b_1()
                    .border_color(theme.border_subtle())
                    .child(
                        div()
                            .text_size(theme.scaled(11.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.ink_muted())
                            .child("FILES"),
                    )
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.scaled(10.5))
                            .text_color(theme.ink_disabled())
                            .child(SharedString::from(format!("{PRIMARY_MOD_LABEL}+2"))),
                    ),
            )
            .child(
                div()
                    .id("left-files-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .child(files_list),
            )
            .child(
                div()
                    .border_t_1()
                    .border_color(theme.border_subtle())
                    .px(px(8.0))
                    .py(px(6.0))
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(4.0))
                    .children(FactorySection::ALL.into_iter().map(|sec| {
                        div()
                            .id(SharedString::from(format!(
                                "left-dock-sec-{}",
                                sec.label().to_ascii_lowercase()
                            )))
                            .cursor_pointer()
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .bg(theme.surface_base())
                            .border_1()
                            .border_color(theme.border_subtle())
                            .hover(|st| st.bg(theme.control_highlight()))
                            .text_size(theme.scaled(10.5))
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

    fn render_center_workspace(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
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
            left_tabs = left_tabs.child(
                div()
                    .id(SharedString::from(format!("center-tab-{}", tab.id)))
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .h_full()
                    .px(px(12.0))
                    .bg(if is_active {
                        theme.surface_base()
                    } else {
                        theme.surface_subtle()
                    })
                    .border_r_1()
                    .border_color(theme.border_subtle())
                    .border_t_1()
                    .border_color(if is_active {
                        theme.control_selected_border()
                    } else {
                        gpui::transparent_black()
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.store.update(cx, |st, cx| {
                            st.active_session_mut().active_tab_index = idx;
                            st.focused_pane = FocusedPane::Center;
                            cx.notify();
                        });
                    }))
                    .child(
                        div()
                            .text_size(theme.scaled(11.0))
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
                            .text_size(theme.scaled(11.0))
                            .text_color(theme.ink_disabled())
                            .hover(|st| st.text_color(theme.ink_primary()))
                            .child("×")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.store.update(cx, |st, cx| {
                                    st.active_session_mut().close_tab(idx);
                                    cx.notify();
                                });
                            })),
                    ),
            );
        }

        let pane_controls = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .pr(px(8.0))
            .child(
                div()
                    .id("center-split-btn")
                    .cursor_pointer()
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                    .hover(|st| st.bg(theme.control_highlight()))
                    .font_family(mono_font_family())
                    .text_size(theme.scaled(11.0))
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
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                    .hover(|st| st.bg(theme.control_highlight()))
                    .font_family(mono_font_family())
                    .text_size(theme.scaled(11.0))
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
            .px(px(12.0))
            .bg(theme.surface_base())
            .border_b_1()
            .border_color(theme.border_subtle())
            .child(
                div()
                    .font_family(mono_font_family())
                    .text_size(theme.scaled(11.5))
                    .text_color(theme.ink_muted())
                    .child(SharedString::from(breadcrumb_text)),
            )
            .child(if is_remote {
                div()
                    .text_size(theme.scaled(11.0))
                    .text_color(theme.ink_muted())
                    .child("Read-only (remote)")
                    .into_any_element()
            } else {
                div()
                    .id("breadcrumb-open-editor")
                    .cursor_pointer()
                    .text_size(theme.scaled(11.5))
                    .text_color(theme.ink_muted())
                    .hover(|st| st.text_color(theme.tone_accent_fg()))
                    .child("↗ Open in $EDITOR")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_active_file_in_editor(cx);
                    }))
                    .into_any_element()
            });

        let primary_hosts = TabViewHosts {
            plan_review: &self.plan_review,
            workflow_canvas: &self.workflow_canvas,
            factory_view: &self.factory_view,
        };
        let primary_pane = active_tab
            .as_ref()
            .map(|tab| render_tab_body(tab, &self.store, &self.connection, primary_hosts, cx))
            .unwrap_or_else(|| {
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(theme.scaled(12.5))
                    .text_color(theme.ink_muted())
                    .child(SharedString::from(format!(
                        "Press {PRIMARY_MOD_LABEL}+K to switch sessions or open a file."
                    )))
                    .into_any_element()
            });

        let editor_area = if let Some(ref right_tab) = split_tab {
            let split_hosts = TabViewHosts {
                plan_review: &self.split_plan_review,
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
        let notice = s.status_notice.clone();

        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(theme.scaled(STATUS_BAR_HEIGHT_PX))
            .px(px(10.0))
            .bg(theme.surface_subtle())
            .border_t_1()
            .border_color(theme.border_subtle())
            .font_family(mono_font_family())
            .text_size(theme.scaled(11.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.0))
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
                        row.child(
                            div()
                                .text_color(theme.tone_warning_fg())
                                .child(SharedString::from(format!("◆ {pending} pending"))),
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
                    .gap(px(12.0))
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

        if s.daemon_popover_open {
            let daemons = s.available_daemons.clone();
            let active_id = s.active_daemon.id.clone();
            let mut pop = div()
                .id("daemon-switcher-popover")
                .absolute()
                .top(px(TITLEBAR_HEIGHT_PX + 2.0))
                .right(px(36.0))
                .w(px(280.0))
                .p(px(6.0))
                .rounded(theme.radius(surco_tokens::RadiusStep::Md))
                .bg(theme.surface_overlay())
                .border_1()
                .border_color(theme.border_default())
                .shadow(theme.shadow(theme.tokens.shadows.md))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .px(px(8.0))
                        .py(px(4.0))
                        .text_size(theme.scaled(11.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink_muted())
                        .child("DAEMON TARGETS"),
                );

            for d in daemons {
                let is_cur = d.id == active_id;
                let target_id = d.id.clone();
                pop = pop.child(
                    div()
                        .id(SharedString::from(format!("daemon-opt-{}", d.id)))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .px(px(8.0))
                        .py(px(6.0))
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
                                .text_size(theme.scaled(11.0))
                                .text_color(theme.ink_muted())
                                .child(if d.is_remote {
                                    "remote"
                                } else if d.is_preview {
                                    "preview"
                                } else {
                                    "local"
                                }),
                        ),
                );
            }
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

        if s.pending_popover_open {
            let pending = s.all_open_decisions();
            let mut pop = div()
                .id("pending-decisions-popover")
                .absolute()
                .top(px(TITLEBAR_HEIGHT_PX + 2.0))
                .right(px(110.0))
                .w(px(320.0))
                .p(px(8.0))
                .rounded(theme.radius(surco_tokens::RadiusStep::Md))
                .bg(theme.surface_overlay())
                .border_1()
                .border_color(theme.border_default())
                .shadow(theme.shadow(theme.tokens.shadows.md))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .px(px(6.0))
                        .py(px(2.0))
                        .text_size(theme.scaled(11.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink_muted())
                        .child("WAITING FOR YOUR DECISION"),
                );

            for (run_id, dec) in pending {
                let rid_c = run_id.clone();
                let did_c = dec.id.clone();
                let label = s
                    .loaded_decisions
                    .get(&dec.id)
                    .map(|d| d.question.clone())
                    .unwrap_or_else(|| format!("Decision at {}", dec.node));
                pop = pop.child(
                    div()
                        .id(SharedString::from(format!("pending-dec-{}", dec.id)))
                        .cursor_pointer()
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                        .hover(|st| st.bg(theme.control_highlight()))
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |st, cx| {
                                st.open_decision_tab(&rid_c, &did_c);
                                cx.notify();
                            });
                            this.connection.update(cx, |c, cx| {
                                c.watch_run(rid_c.clone(), cx);
                                c.load_decision(rid_c.clone(), did_c.clone(), cx);
                            });
                        }))
                        .child(
                            div()
                                .text_size(theme.scaled(12.5))
                                .text_color(theme.ink_primary())
                                .child(SharedString::from(label)),
                        )
                        .child(
                            div()
                                .font_family(mono_font_family())
                                .text_size(theme.scaled(11.0))
                                .text_color(theme.ink_muted())
                                .child(SharedString::from(format!(
                                    "r/{} | {}",
                                    run_id.short_id(),
                                    dec.node
                                ))),
                        ),
                );
            }
            let store_dismiss = self.store.clone();
            return Some(
                div()
                    .id("pending-popover-backdrop")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        store_dismiss.update(cx, |st, cx| {
                            st.pending_popover_open = false;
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

        let (theme, left_open, right_open, right_px) = {
            let s = self.store.read(cx);
            (
                s.theme,
                s.left_dock_open,
                s.right_dock_open,
                s.right_dock_px,
            )
        };
        let compact_focus_frame = f32::from(window.bounds().size.width) < FOCUS_FRAME_BREAKPOINT_PX;
        let show_left_inline = left_open && !compact_focus_frame;
        let show_right_inline = right_open && !compact_focus_frame;
        let show_left_drawer = left_open && compact_focus_frame;
        let show_right_drawer = right_open && compact_focus_frame;

        let titlebar = self.render_titlebar(cx);
        let left_dock = show_left_inline.then(|| self.render_left_dock(cx));
        let center = self.render_center_workspace(cx);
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
                    if this.store.read(cx).context_menu_run.is_some() {
                        this.store.update(cx, |s, cx| {
                            s.context_menu_run = None;
                            cx.notify();
                        });
                    }
                }),
            )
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
            .on_action(cx.listener(|this, _: &ToggleTearOff, _, cx| {
                execute_canonical_tear_off(
                    None,
                    WindowOrigin::Main,
                    &this.store,
                    &this.connection,
                    cx,
                );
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
            }))
            .on_action(cx.listener(|this, _: &NextTab, _, cx| {
                this.store.update(cx, |s, cx| {
                    let sess = s.active_session_mut();
                    if !sess.open_tabs.is_empty() {
                        sess.active_tab_index = (sess.active_tab_index + 1) % sess.open_tabs.len();
                    }
                    cx.notify();
                });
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
            }))
            .on_action(cx.listener(|this, _: &FocusSessions, _, cx| {
                this.store.update(cx, |s, cx| {
                    s.left_dock_open = true;
                    s.focused_pane = FocusedPane::Sessions;
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|this, _: &FocusFiles, _, cx| {
                this.store.update(cx, |s, cx| {
                    s.left_dock_open = true;
                    s.focused_pane = FocusedPane::Files;
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|this, _: &FocusAgent, _, cx| {
                this.store.update(cx, |s, cx| {
                    s.right_dock_open = true;
                    s.focused_pane = FocusedPane::Agent;
                    cx.notify();
                });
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
                if matches!(
                    this.store.read(cx).operational_state,
                    OperationalState::ReadOnly(_)
                ) {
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
            .on_action(cx.listener(|this, _: &NewSession, window, cx| {
                this.toggle_palette(window, cx);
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
                this.store.update(cx, |s, cx| {
                    if s.palette_actions_open {
                        s.palette_actions_open = false;
                        handled = true;
                    } else if s.palette_open {
                        s.palette_open = false;
                        handled = true;
                    } else if s.daemon_popover_open
                        || s.pending_popover_open
                        || s.context_menu_run.is_some()
                    {
                        s.daemon_popover_open = false;
                        s.pending_popover_open = false;
                        s.context_menu_run = None;
                        handled = true;
                    } else if s
                        .armed_confirmation
                        .as_ref()
                        .is_some_and(|a| a.source_window == WindowOrigin::Main)
                    {
                        s.disarm_confirmation();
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
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .children(left_dock)
                    .child(center)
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
