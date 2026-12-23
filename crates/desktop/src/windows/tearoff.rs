//! True multi-window tear-off manager (`Cmd+Shift+O` and status bar button).
//!
//! Opens any active Plan Review, Live Session, File Inspector, Workflow Canvas,
//! or Control-Plane tab into its own native OS window (`980x720`, zero docks)
//! subscribed reactively to the exact same `Entity<DaemonConnection>` and
//! `Entity<DesktopStore>`.
//!
//! Closing the tear-off window by `Cmd+Shift+O`, the Re-dock button, or the OS
//! close button always routes through `DesktopStore::close_tear_off`, returning
//! the tab to its originating pane and disarming any confirmation armed from
//! this tear-off window.

use std::time::{Duration, Instant};

use gpui::{
    div, point, prelude::*, px, size, App, Bounds, Context, Entity, FocusHandle, Focusable, Render,
    SharedString, TitlebarOptions, Window, WindowBounds, WindowHandle, WindowOptions,
};

use surco_tokens::{RadiusStep, Space, TypeRole};

use crate::actions::{
    ArmAdjust, ArmApprove, CloseTab, CycleTheme, DismissOverlay, NewSession, OpenPalette,
    OpenSettings, QuitApp, RefreshDaemon, ToggleDiffMode, ToggleProofFold, ToggleTearOff, ZoomIn,
    ZoomOut, ZoomReset, PRIMARY_MOD_LABEL,
};
use crate::connection::DaemonConnection;
use crate::theme::{mono_font_family, ui_font_family, DesktopTheme, ZOOM_STEP};
use crate::views::canvas::WorkflowCanvasView;
use crate::views::confirmation::ConfirmationSheet;
use crate::views::diff_and_plan::{FileInspectorView, PlanReviewView};
use crate::views::factory_views::FactoryWorkspaceView;
use crate::views::palette::PaletteOverlay;
use crate::workspace::{
    DesktopStore, EditorTab, FactorySection, OperationalState, TabKind, TearOffToggleOutcome,
    WindowOrigin,
};

/// Tear-off window header strip height in logical pixels (`32px`).
const TEAROFF_HEADER_PX: f32 = 32.0;

/// Trailing debounce interval in milliseconds before writing resized tear-off bounds to disk (`250ms`).
const BOUNDS_PERSIST_DEBOUNCE_MS: u64 = 250;

/// Per-pane entity hosts mounted inside [`render_tab_body`] for both the main
/// workstation window (primary and split-right panes) and every tear-off window.
pub struct TabViewHosts<'a> {
    pub session_id: &'a str,
    pub plan_review: &'a Entity<PlanReviewView>,
    pub file_inspector: &'a Entity<FileInspectorView>,
    pub workflow_canvas: &'a Entity<WorkflowCanvasView>,
    pub factory_view: &'a Entity<FactoryWorkspaceView>,
}

/// Native GPUI window hosting one torn-off workstation tab without docks.
pub struct TearOffWindow {
    tear_off_id: u64,
    session_id: String,
    tab: EditorTab,
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    palette: Entity<PaletteOverlay>,
    confirmation: Entity<ConfirmationSheet>,
    plan_review: Entity<PlanReviewView>,
    file_inspector: Entity<FileInspectorView>,
    workflow_canvas: Entity<WorkflowCanvasView>,
    factory_view: Entity<FactoryWorkspaceView>,
    focus: FocusHandle,
    _bounds_persist_task: Option<gpui::Task<()>>,
}

impl Focusable for TearOffWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TearOffWindow {
    /// Creates a [`TearOffWindow`] bound to `tear_off_id` and registers canonical close cleanup.
    pub fn new(
        tear_off_id: u64,
        session_id: String,
        tab: EditorTab,
        store: Entity<DesktopStore>,
        connection: Entity<DaemonConnection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let origin = WindowOrigin::TearOff(tear_off_id);
        let store_for_tear = store.clone();
        let conn_for_tear = connection.clone();
        let palette = cx.new(|cx| {
            PaletteOverlay::new(
                store.clone(),
                connection.clone(),
                origin,
                move |cx| {
                    execute_canonical_tear_off(None, origin, &store_for_tear, &conn_for_tear, cx);
                },
                cx,
            )
        });
        let confirmation =
            cx.new(|cx| ConfirmationSheet::new(store.clone(), connection.clone(), origin, cx));
        let plan_review = cx.new(|cx| {
            PlanReviewView::new(
                store.clone(),
                connection.clone(),
                Some(confirmation.clone()),
                origin,
                cx,
            )
        });
        let file_inspector = cx.new(|cx| FileInspectorView::new(store.clone(), cx));
        let workflow_canvas =
            cx.new(|cx| WorkflowCanvasView::new(store.clone(), connection.clone(), cx));
        let factory_view = cx.new(|cx| {
            FactoryWorkspaceView::new(store.clone(), connection.clone(), cx)
                .with_confirmation(confirmation.clone(), origin)
        });

        cx.observe(&store, |_, _, cx| cx.notify()).detach();

        cx.observe_window_activation(window, move |this, window, cx| {
            if window.is_window_active() {
                this.connection.update(cx, |conn, cx| {
                    conn.read_shown_decisions_again(origin, cx);
                });
            }
        })
        .detach();

        // Ensure OS window close button executes the exact same canonical close + disarm path.
        let store_for_close = store.clone();
        window.on_window_should_close(cx, move |_window, cx| {
            store_for_close.update(cx, |s, cx| {
                // best-effort: idempotent if already closed via toggle_tear_off.
                let _ = s.close_tear_off(tear_off_id);
                s.persist_geometry();
                cx.notify();
            });
            true
        });

        let store_for_bounds = store.clone();
        cx.observe_window_bounds(window, move |this, window, cx| {
            let b = window.bounds();
            store_for_bounds.update(cx, |s, _| {
                s.tearoff_window_geometry = crate::geometry::WindowGeometry {
                    x: Some(f32::from(b.origin.x)),
                    y: Some(f32::from(b.origin.y)),
                    width: f32::from(b.size.width),
                    height: f32::from(b.size.height),
                };
            });
            let store_save = store_for_bounds.clone();
            this._bounds_persist_task = Some(cx.spawn(async move |_entity, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(BOUNDS_PERSIST_DEBOUNCE_MS))
                    .await;
                cx.update(|cx: &mut App| {
                    store_save.read(cx).persist_geometry();
                });
            }));
        })
        .detach();

        Self {
            tear_off_id,
            session_id,
            tab,
            store,
            connection,
            palette,
            confirmation,
            plan_review,
            file_inspector,
            workflow_canvas,
            factory_view,
            focus: cx.focus_handle(),
            _bounds_persist_task: None,
        }
    }

    fn toggle_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let origin = WindowOrigin::TearOff(self.tear_off_id);
        let is_open_here = self.store.read(cx).is_palette_open_in(origin);
        if is_open_here {
            self.store.update(cx, |s, cx| {
                s.palette_actions_open = !s.palette_actions_open;
                cx.notify();
            });
        } else {
            self.palette
                .update(cx, |p, cx| p.open_and_focus(window, cx));
        }
    }

    /// Re-docks this tear-off tab via the canonical toggle path and closes this OS window.
    pub fn redock_and_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.tear_off_id;
        self.store.update(cx, |s, cx| {
            let _outcome = s.toggle_tear_off(None, WindowOrigin::TearOff(id));
            cx.notify();
        });
        window.remove_window();
    }

    fn arm_option(&mut self, want_adjust: bool, window: &mut Window, cx: &mut Context<Self>) {
        let TabKind::PlanReview {
            ref run_id,
            ref decision_id,
        } = self.tab.kind
        else {
            return;
        };
        let origin = WindowOrigin::TearOff(self.tear_off_id);
        let opt = self
            .store
            .read(cx)
            .preferred_arm_option(decision_id, want_adjust);
        let Some(opt) = opt else {
            return;
        };
        let armed = self.store.update(cx, |s, cx| {
            s.arm_confirmation(
                run_id.clone(),
                decision_id.clone(),
                opt,
                origin,
                Instant::now(),
            );
            cx.notify();
            s.armed_confirmation
                .as_ref()
                .is_some_and(|a| a.source_window == origin && &a.decision_id == decision_id)
        });
        if armed {
            self.confirmation.update(cx, |sheet, cx| {
                sheet.focus_dialog(window, cx);
            });
        }
    }
}

impl Render for TearOffWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (theme, maintenance_reason) = {
            let s = self.store.read(cx);
            (s.theme, s.maintenance_reason.clone())
        };

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(theme.scaled(TEAROFF_HEADER_PX))
            .px(theme.space(Space::Md))
            .bg(theme.surface_subtle())
            .border_b_1()
            .border_color(theme.border_subtle())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(Space::Sm))
                    .child(
                        div()
                            .text_size(theme.type_px(TypeRole::Label))
                            .text_color(theme.tone_warning_fg())
                            .child(self.tab.glyph()),
                    )
                    .child(
                        div()
                            .text_size(theme.type_px(TypeRole::Body))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.ink_primary())
                            .child(SharedString::from(self.tab.title.clone())),
                    )
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.type_px(TypeRole::Caption))
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(format!("session {}", self.session_id))),
                    ),
            )
            .child(
                div()
                    .id("tearoff-redock-btn")
                    .cursor_pointer()
                    .px(theme.space(Space::Sm))
                    .py(theme.space(Space::Xxs))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .border_1()
                    .border_color(theme.border_default())
                    .bg(theme.surface_base())
                    .hover(|s| s.bg(theme.control_highlight()))
                    .text_size(theme.type_px(TypeRole::Caption))
                    .text_color(theme.ink_primary())
                    .child(SharedString::from(format!(
                        "Re-dock ({PRIMARY_MOD_LABEL}+Shift+O)"
                    )))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.redock_and_close(window, cx);
                    })),
            );

        let hosts = TabViewHosts {
            session_id: &self.session_id,
            plan_review: &self.plan_review,
            file_inspector: &self.file_inspector,
            workflow_canvas: &self.workflow_canvas,
            factory_view: &self.factory_view,
        };
        let body = render_tab_body(&self.tab, &self.store, &self.connection, hosts, cx);
        let maintenance_banner = maintenance_reason.map(|reason| {
            div()
                .id("tearoff-maintenance-banner")
                .px(theme.space(Space::Md))
                .py(theme.space(Space::Xs))
                .bg(theme.tone_warning_bg())
                .border_b_1()
                .border_color(theme.tone_warning_fg())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(theme.space(Space::Sm))
                .child(
                    div()
                        .text_size(theme.type_px(TypeRole::Caption))
                        .text_color(theme.tone_warning_fg())
                        .child(SharedString::from(format!("Maintenance mode: {reason}"))),
                )
                .child(
                    div()
                        .id("tearoff-open-migrations-btn")
                        .cursor_pointer()
                        .px(theme.space(Space::Sm))
                        .py(theme.space(Space::Xxs))
                        .rounded(theme.radius(RadiusStep::Xs))
                        .bg(theme.surface_base())
                        .border_1()
                        .border_color(theme.tone_warning_fg())
                        .text_size(theme.type_px(TypeRole::Caption))
                        .text_color(theme.tone_warning_fg())
                        .child("Open Migrations")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.open_factory_tab(FactorySection::Migrations);
                                cx.notify();
                            });
                            this.connection.update(cx, |c, cx| {
                                c.hydrate_factory_section(FactorySection::Migrations, cx);
                            });
                        })),
                )
        });

        div()
            .id("tearoff-window-root")
            .key_context("Workspace")
            .track_focus(&self.focus)
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .font_family(ui_font_family())
            .bg(theme.surface_base())
            .text_color(theme.ink_body())
            .on_action(cx.listener(|this, _: &OpenPalette, window, cx| {
                this.toggle_palette(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleTearOff, window, cx| {
                this.redock_and_close(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                this.redock_and_close(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ArmApprove, window, cx| {
                this.arm_option(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ArmAdjust, window, cx| {
                this.arm_option(true, window, cx);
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
            .on_action(cx.listener(|this, _: &OpenSettings, _, cx| {
                this.store.update(cx, |s, cx| {
                    s.open_factory_tab(FactorySection::Settings);
                    cx.notify();
                });
                this.connection.update(cx, |c, cx| {
                    c.hydrate_factory_section(FactorySection::Settings, cx)
                });
            }))
            .on_action(cx.listener(|this, _: &DismissOverlay, _, cx| {
                let origin = WindowOrigin::TearOff(this.tear_off_id);
                let mut handled = false;
                this.store.update(cx, |s, cx| {
                    if s.is_palette_open_in(origin) {
                        if s.palette_actions_open {
                            s.palette_actions_open = false;
                        } else {
                            s.close_palette();
                        }
                        handled = true;
                        cx.notify();
                    } else if s
                        .armed_confirmation
                        .as_ref()
                        .is_some_and(|a| a.source_window == origin)
                    {
                        s.disarm_confirmation();
                        handled = true;
                        cx.notify();
                    } else if s
                        .armed_migration_confirmation
                        .as_ref()
                        .is_some_and(|a| a.source_window == origin)
                    {
                        s.disarm_migration_confirmation();
                        handled = true;
                        cx.notify();
                    }
                });
                if !handled {
                    cx.propagate();
                }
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
            .on_action(cx.listener(|this, _: &CycleTheme, window, cx| {
                let app = window.appearance();
                this.store.update(cx, |s, cx| {
                    s.last_appearance = app;
                    s.cycle_theme(app);
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|this, _: &RefreshDaemon, _, cx| {
                this.connection.update(cx, |c, cx| c.refresh_all(cx));
            }))
            .on_action(cx.listener(|this, _: &QuitApp, _, cx| {
                this.store.read(cx).persist_geometry();
                cx.quit();
            }))
            .child(header)
            .children(maintenance_banner)
            .child(body)
            .child(self.palette.clone())
            .child(self.confirmation.clone())
    }
}

/// Opens a native GPUI tear-off OS window for `(tear_off_id, session_id, tab)` bound to the
/// shared `store` and `connection`, returning GPUI's asynchronous window creation task.
pub fn open_tear_off_window(
    tear_off_id: u64,
    session_id: String,
    tab: EditorTab,
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    cx: &mut App,
) -> gpui::Task<gpui::Result<WindowHandle<TearOffWindow>>> {
    let display_bounds: Vec<(f32, f32, f32, f32)> = cx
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
    let geom = store
        .read(cx)
        .tearoff_window_geometry
        .validated_for_displays(
            crate::geometry::MIN_WINDOW_WIDTH,
            crate::geometry::MIN_WINDOW_HEIGHT,
            crate::geometry::WindowGeometry::default_tearoff(),
            &display_bounds,
        );
    let bounds = match (geom.x, geom.y) {
        (Some(x), Some(y)) => {
            Bounds::new(point(px(x), px(y)), size(px(geom.width), px(geom.height)))
        }
        _ => Bounds::centered(None, size(px(geom.width), px(geom.height)), cx),
    };
    let title = format!("{} - Yunta", tab.title);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some(SharedString::from(title)),
            appears_transparent: false,
            traffic_light_position: None,
        }),
        focus: true,
        show: true,
        ..Default::default()
    };

    cx.open_window(options, move |window, cx| {
        let view = cx.new(|cx| {
            TearOffWindow::new(tear_off_id, session_id, tab, store, connection, window, cx)
        });
        let focus = view.read(cx).focus.clone();
        window.focus(&focus, cx);
        view
    })
}

/// Executes the canonical tear-off toggle from `source`, opening or closing the native OS
/// window and disarming tear-off confirmations automatically.
pub fn execute_canonical_tear_off(
    explicit_tab: Option<EditorTab>,
    source: WindowOrigin,
    store: &Entity<DesktopStore>,
    connection: &Entity<DaemonConnection>,
    cx: &mut App,
) {
    let outcome = store.update(cx, |s, cx| {
        let out = s.toggle_tear_off(explicit_tab, source);
        cx.notify();
        out
    });
    match outcome {
        TearOffToggleOutcome::Open {
            tear_off_id,
            session_id,
            tab,
        } => {
            let open_task = open_tear_off_window(
                tear_off_id,
                session_id,
                tab,
                store.clone(),
                connection.clone(),
                cx,
            );
            let store_for_task = store.clone();
            cx.spawn(async move |cx: &mut gpui::AsyncApp| match open_task.await {
                Ok(handle) => {
                    cx.update(|cx| {
                        let any_handle: gpui::AnyWindowHandle = handle.into();
                        let kept = store_for_task.update(cx, |s, cx| {
                            let ok = s.register_tear_off_handle(tear_off_id, any_handle);
                            cx.notify();
                            ok
                        });
                        if !kept {
                            // best-effort: close orphan window when tear-off was already removed.
                            let _ = any_handle.update(cx, |_, window, _| window.remove_window());
                        }
                    });
                }
                Err(_) => {
                    cx.update(|cx| {
                        store_for_task.update(cx, |s, cx| {
                            // best-effort: idempotent restore.
                            let _ = s.close_tear_off(tear_off_id);
                            cx.notify();
                        });
                    });
                }
            })
            .detach();
        }
        TearOffToggleOutcome::Closed { window_handle, .. } => {
            if let Some(handle) = window_handle {
                // Defer `handle.update` so callers invoked inside the tear-off window's own
                // event/palette handler never fail with a re-entrant window borrow error.
                cx.defer(move |cx| {
                    // best-effort: OS window may already be closing.
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                });
            }
        }
        TearOffToggleOutcome::NothingToTearOff => {}
    }
}

/// Renders the shared pane body for any [`EditorTab`] inside either the main workstation
/// pane group or a torn-off native OS window.
pub fn render_tab_body(
    tab: &EditorTab,
    store: &Entity<DesktopStore>,
    connection: &Entity<DaemonConnection>,
    hosts: TabViewHosts<'_>,
    cx: &mut App,
) -> gpui::AnyElement {
    let (theme, op_state) = {
        let s = store.read(cx);
        (s.theme, s.operational_state.clone())
    };

    let is_control_plane = matches!(tab.kind, TabKind::FactoryView { .. });
    match op_state {
        OperationalState::Loading if !is_control_plane => {
            return render_state_panel(
                &theme,
                "Loading daemon state...",
                "Connecting to Yunta daemon and hydrating active sessions.",
                None,
                None,
            );
        }
        OperationalState::Empty
            if !matches!(
                tab.kind,
                TabKind::FactoryView { .. } | TabKind::Workflow { .. }
            ) =>
        {
            let st_open = store.clone();
            let conn = connection.clone();
            return render_state_panel(
                &theme,
                "No active runs",
                "Start a workflow run or drag a local git repository folder onto the left dock.",
                Some("Start Run"),
                Some(std::rc::Rc::new(move |cx: &mut App| {
                    st_open.update(cx, |s, cx| {
                        s.open_factory_tab(FactorySection::StartRun);
                        cx.notify();
                    });
                    conn.update(cx, |c, cx| {
                        c.hydrate_factory_section(FactorySection::StartRun, cx)
                    });
                })),
            );
        }
        _ => {}
    }

    let state_banner = match op_state {
        OperationalState::Error(ref msg) => Some((
            theme.tone_danger_bg(),
            theme.tone_danger_fg(),
            format!("Daemon offline (local buffer kept usable): {msg}"),
        )),
        OperationalState::PolicyOff(ref msg)
            if !matches!(
                tab.kind,
                TabKind::FactoryView {
                    section: FactorySection::Health
                }
            ) =>
        {
            Some((
                theme.surface_subtle(),
                theme.ink_muted(),
                format!("Organization policy notice: {msg}"),
            ))
        }
        OperationalState::ReadOnly(ref msg) => Some((
            theme.tone_warning_bg(),
            theme.tone_warning_fg(),
            msg.clone(),
        )),
        OperationalState::Round3(ref msg) => {
            Some((theme.tone_info_bg(), theme.tone_info_fg(), msg.clone()))
        }
        _ => None,
    };

    let content: gpui::AnyElement = match &tab.kind {
        TabKind::PlanReview {
            run_id,
            decision_id,
        } => {
            hosts.plan_review.update(cx, |view, _| {
                view.set_target(run_id.clone(), decision_id.clone());
            });
            hosts.plan_review.clone().into_any_element()
        }
        TabKind::Session { run_id } => render_session_pane(run_id, store, connection, &theme, cx),
        TabKind::File { path, line } => {
            hosts.file_inspector.update(cx, |view, _| {
                view.bind(hosts.session_id.to_string(), path.clone(), *line);
            });
            hosts.file_inspector.clone().into_any_element()
        }
        TabKind::Workflow { name } => {
            hosts.workflow_canvas.update(cx, |view, cx| {
                view.bind_workflow(name, cx);
            });
            hosts.workflow_canvas.clone().into_any_element()
        }
        TabKind::FactoryView { section } => {
            hosts.factory_view.update(cx, |view, cx| {
                view.bind_section(*section, cx);
            });
            hosts.factory_view.clone().into_any_element()
        }
    };

    let mut root = div().flex_1().flex().flex_col().overflow_hidden();
    if let Some((bg, fg, msg)) = state_banner {
        root = root.child(
            div()
                .px(theme.space(surco_tokens::Space::Md))
                .py(theme.space(surco_tokens::Space::Sm))
                .bg(bg)
                .border_b_1()
                .border_color(theme.border_subtle())
                .text_size(theme.scaled(12.0))
                .text_color(fg)
                .child(SharedString::from(msg)),
        );
    }
    root.child(content).into_any_element()
}

type StateActionCallback = std::rc::Rc<dyn Fn(&mut App)>;

fn render_state_panel(
    theme: &DesktopTheme,
    heading: &str,
    body: &str,
    action_label: Option<&str>,
    on_action: Option<StateActionCallback>,
) -> gpui::AnyElement {
    let mut panel = div()
        .flex_1()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(theme.space(surco_tokens::Space::Sm))
        .p(theme.space(surco_tokens::Space::Xl))
        .bg(theme.surface_base())
        .child(
            div()
                .text_size(theme.scaled(14.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.ink_primary())
                .child(SharedString::from(heading.to_string())),
        )
        .child(
            div()
                .text_size(theme.scaled(12.5))
                .text_color(theme.ink_muted())
                .child(SharedString::from(body.to_string())),
        );
    if let (Some(label), Some(cb)) = (action_label, on_action) {
        panel = panel.child(
            div()
                .id("state-primary-action")
                .cursor_pointer()
                .mt(theme.space(surco_tokens::Space::Xs))
                .px(theme.space(surco_tokens::Space::Md))
                .py(theme.space(surco_tokens::Space::Xs))
                .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                .bg(theme.control_primary_bg())
                .hover(|s| s.bg(theme.control_primary_highlight()))
                .text_size(theme.scaled(12.5))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.control_primary_ink())
                .child(SharedString::from(label.to_string()))
                .on_click(move |_, _, cx| cb(cx)),
        );
    }
    panel.into_any_element()
}

fn render_session_pane(
    run_id: &yunta_domain::id::RunId,
    store: &Entity<DesktopStore>,
    connection: &Entity<DaemonConnection>,
    theme: &DesktopTheme,
    cx: &App,
) -> gpui::AnyElement {
    use crate::views::components::{badge, heading, plural, run_identity, Icon};
    use crate::workspace::{format_run_progress, format_run_status, short_decision_id};
    use yunta_domain::event::RunStatus;

    let s = store.read(cx);
    let Some(run) = s.runs.iter().find(|r| &r.id == run_id) else {
        return render_state_panel(
            theme,
            "Session not found",
            "Choose another run from Runs.",
            None,
            None,
        );
    };
    let (key, title) = run_identity(run);
    let (_, fg, bg) = crate::views::components::run_status(run.status, theme);
    let block = || {
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .rounded(theme.scaled(9.))
            .border_1()
            .border_color(theme.border_subtle())
            .gap(theme.scaled(9.))
            .p(theme.scaled(16.))
    };
    let mut col = div()
        .w_full()
        .max_w(theme.scaled(1030.))
        .flex_shrink_0()
        .flex()
        .flex_col()
        .p(theme.scaled(24.))
        .gap(theme.scaled(15.))
        .text_size(theme.scaled(13.))
        .line_height(theme.scaled(19.))
        .text_color(theme.ink_primary())
        .child(
            div()
                .flex()
                .items_center()
                .gap(theme.scaled(8.))
                .text_color(theme.ink_muted())
                .child(Icon::Folder.draw(theme, 16., theme.ink_muted()))
                .when_some(
                    crate::views::factory_views::run_destination(run),
                    |row, name| {
                        row.child(div().min_w_0().truncate().child(name))
                            .child(Icon::Next.draw(theme, 14., theme.ink_muted()))
                    },
                )
                .child(key)
                .child(Icon::Next.draw(theme, 14., theme.ink_muted()))
                .child(div().min_w_0().truncate().child(run.workflow.clone()))
                .child(div().flex_1())
                .child(badge(format_run_status(run.status), fg, bg, theme)),
        )
        .child(heading(title, 24., theme));
    if let Some(list) = s.open_decisions.get(&run.id) {
        for decision in list.iter().filter(|d| d.open) {
            let target = crate::inbox::InboxTarget::Decision(run.id.clone(), decision.id.clone());
            let store = store.clone();
            let conn = connection.clone();
            let question = s
                .loaded_decisions
                .get(&decision.id)
                .filter(|d| d.open && !s.stale_decisions.contains(&d.id))
                .map_or_else(
                    || format!("Decision at {}", decision.node),
                    |d| d.question.clone(),
                );
            let action = if s.can_answer_decision(&decision.id) && s.online() {
                "Review"
            } else {
                "View"
            };
            col = col.child(
                div()
                    .id(SharedString::from(format!("run-review-{}", decision.id)))
                    .role(gpui::Role::Button)
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap(theme.scaled(10.))
                    .p(theme.scaled(14.))
                    .rounded(theme.scaled(8.))
                    .bg(theme.tone_warning_bg())
                    .hover(|st| st.bg(theme.control_highlight()))
                    .child(Icon::Waiting.draw(theme, 17., theme.tone_warning_fg()))
                    .child(div().flex_1().min_w_0().child(question))
                    .child(heading(
                        format!("{action} d/{}", short_decision_id(&decision.id)),
                        13.,
                        theme,
                    ))
                    .child(Icon::Arrow.draw(theme, 15., theme.ink_body()))
                    .on_click(move |_, _, cx| {
                        store.update(cx, |s, cx| {
                            s.open_case(&target);
                            cx.notify();
                        });
                        conn.update(cx, |c, cx| c.sync_active_session_data(cx));
                    }),
            );
        }
    }
    if run.receipt.is_some() {
        col = col.child(block().child(crate::views::inbox::receipt(run, s, store, connection)));
    }
    if run.status == RunStatus::Stopped {
        col = col.child(
            div()
                .text_color(theme.tone_warning_fg())
                .child(crate::inbox::stop_summary(run.stop_reason.as_ref())),
        );
        if s.can_control_run(&run.id) && s.online() {
            col = col.child(crate::views::factory_views::resume_controls(
                run, store, connection, cx,
            ));
        }
        if s.online() && s.can_prepare_correction(run) {
            let conn = connection.clone();
            let id = run.id.clone();
            col = col
                .child(div().text_color(theme.ink_muted()).child(
                    "Resume keeps this run’s base. Commit the fix before checking a new base.",
                ))
                .child(crate::views::factory_views::small_btn(
                    "session-prepare-correction",
                    "Prepare correction",
                    !s.start_in_flight() && !s.init_submitting,
                    theme,
                    move |_, _, cx| {
                        conn.update(cx, |c, cx| c.prepare_correction(Some(id.clone()), cx));
                    },
                ));
        }
    }
    if !run.failures.is_empty() {
        col = col.child(
            block()
                .child(heading("Failed attempts", 15., theme))
                .children(run.failures.iter().rev().map(|failure| {
                    div()
                        .flex()
                        .items_center()
                        .gap(theme.scaled(8.))
                        .child(Icon::Alert.draw(theme, 15., theme.tone_danger_fg()))
                        .child(crate::inbox::attempt_summary(failure))
                })),
        );
    }
    for other in &s.runs {
        let relation = if run.corrects.as_ref() == Some(&other.id) {
            "Original run"
        } else if other.corrects.as_ref() == Some(run_id) {
            "Corrective run"
        } else {
            continue;
        };
        let target = crate::inbox::InboxTarget::Run(other.id.clone());
        let store = store.clone();
        let conn = connection.clone();
        col = col.child(
            div()
                .id(SharedString::from(format!("linked-{}", other.id)))
                .cursor_pointer()
                .text_color(theme.tone_info_fg())
                .child(format!("{relation} · r/{}  ›", other.id.short_id()))
                .on_click(move |_, _, cx| {
                    store.update(cx, |s, cx| {
                        s.open_case(&target);
                        cx.notify();
                    });
                    conn.update(cx, |c, cx| c.sync_active_session_data(cx));
                }),
        );
    }
    let mut route = block().child(heading("Run map", 16., theme));
    let mut linked_tasks = std::collections::BTreeSet::new();
    let mut nodes: Vec<_> = run.route.nodes.iter().collect();
    nodes.sort_by_key(|n| {
        !(n.parked_by.is_some() || matches!(n.status.as_str(), "failed" | "running" | "waiting"))
    });
    for node in nodes {
        let parked =
            node.parked_by.is_some() || run.decisions.iter().any(|d| d.open && d.node == node.path);
        let state = if parked && node.status != "failed" {
            "Awaiting review".into()
        } else {
            node.status.clone()
        };
        let mut details = Vec::new();
        for session in run.sessions.iter().filter(|a| a.node == node.path).rev() {
            if let Some(task) = session
                .accounting
                .as_ref()
                .and_then(|a| a.task.as_ref())
                .and_then(|id| run.tasks.iter().find(|t| &t.id == id))
            {
                if linked_tasks.insert(task.id.clone()) {
                    details.push(format!("{} · {}", task.title, task.status));
                }
            }
        }
        if let Some(failure) = run.failures.iter().rev().find(|f| f.node == node.path) {
            details.push(crate::inbox::attempt_summary(failure));
        }
        let agents = run
            .sessions
            .iter()
            .filter(|a| a.node == node.path && a.active && !a.parked)
            .map(|a| {
                let st = store.clone();
                let id = run.id.clone();
                let target = (a.id.clone(), a.visit);
                crate::views::factory_views::small_btn(
                    &format!("open-agent-{}", a.id),
                    &format!("Live · visit {}", a.visit),
                    true,
                    theme,
                    move |_, _, cx| {
                        st.update(cx, |s, cx| {
                            s.switch_session(id.as_str());
                            s.select_agent(&id, target.clone());
                            cx.notify();
                        });
                    },
                )
            });
        let (icon, color) = match node.status.as_str() {
            "done" | "finished" => (Icon::Done, theme.tone_success_fg()),
            "running" if !parked => (Icon::Active, theme.tone_accent_fg()),
            "running" | "waiting" => (Icon::Waiting, theme.tone_warning_fg()),
            "failed" => (Icon::Alert, theme.tone_danger_fg()),
            _ => (Icon::Pending, theme.ink_muted()),
        };
        route = route.child(
            div()
                .flex()
                .items_center()
                .gap(theme.scaled(10.))
                .py(theme.scaled(5.))
                .border_t_1()
                .border_color(theme.border_subtle())
                .child(icon.draw(theme, 16., color))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(heading(node.path.to_string(), 13., theme))
                        .children(details.into_iter().map(|text| {
                            div()
                                .text_size(theme.scaled(12.))
                                .text_color(theme.ink_body())
                                .child(text)
                        }))
                        .child(
                            div()
                                .text_color(theme.ink_muted())
                                .text_size(theme.scaled(12.))
                                .child(node.excluded_reason.as_ref().map_or_else(
                                    || node.kind.clone(),
                                    |why| format!("{} · {why}", node.kind),
                                )),
                        ),
                )
                .child(
                    div()
                        .text_color(theme.ink_muted())
                        .child(plural(node.visits as usize, "visit")),
                )
                .children(agents)
                .child(div().text_color(color).child(state)),
        );
    }
    if !run.route.nodes.is_empty() {
        col = col.child(route);
    }
    if run
        .tasks
        .iter()
        .any(|task| !linked_tasks.contains(&task.id))
    {
        col = col.child(
            block().child(heading("Tasks", 16., theme)).children(
                run.tasks
                    .iter()
                    .filter(|task| !linked_tasks.contains(&task.id))
                    .map(|task| {
                        div()
                            .flex()
                            .gap(theme.scaled(10.))
                            .child(div().flex_1().min_w_0().child(task.title.clone()))
                            .child(
                                div()
                                    .text_color(theme.ink_muted())
                                    .child(task.status.clone()),
                            )
                    }),
            ),
        );
    }
    let mut progress = block()
        .child(heading("Usage", 15., theme))
        .child(format_run_progress(run));
    if let Some(available) = run.available_tokens() {
        let fraction = 1. - available as f32 / run.usage.cap as f32;
        progress = progress.child(
            div()
                .rounded_full()
                .h(theme.scaled(5.))
                .bg(theme.surface_subtle())
                .child(
                    div()
                        .rounded_full()
                        .h_full()
                        .w(gpui::relative(fraction))
                        .bg(theme.tone_accent_fg()),
                ),
        );
    }
    col = col.child(progress).child(
        div()
            .flex()
            .flex_col()
            .gap(theme.scaled(4.))
            .text_size(theme.scaled(12.))
            .text_color(theme.ink_muted())
            .child(format!(
                "r/{} · Revision {} · {}",
                run.id.short_id(),
                run.revision,
                run.workflow
            ))
            .when_some(run.branch.clone(), |col, branch| {
                col.child(format!("Branch · {branch}"))
            })
            .child(format!("Base · {}", run.base_sha))
            .when(
                !run.head_commit.is_empty() && run.head_commit != run.base_sha,
                |col| col.child(format!("Head · {}", run.head_commit)),
            ),
    );
    div()
        .id("session-overview-scroll")
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .items_center()
        .overflow_y_scroll()
        .child(col)
        .into_any_element()
}
