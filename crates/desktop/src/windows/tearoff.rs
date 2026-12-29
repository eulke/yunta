//! True multi-window tear-off manager (`Cmd+Shift+O` and status bar button).
//!
//! Opens any active run, File Inspector, Workflow Canvas, or Control-Plane tab
//! into its own native OS window (`980x720`, zero docks) subscribed reactively
//! to the exact same `Entity<DaemonConnection>` and `Entity<DesktopStore>`.
//!
//! Closing the tear-off window by `Cmd+Shift+O`, the Re-dock button, or the OS
//! close button always routes through `DesktopStore::close_tear_off`, returning
//! the tab to its originating pane and disarming any migration armed from this
//! tear-off window.

use std::time::Duration;

use gpui::{
    div, point, prelude::*, px, size, App, Bounds, ClipboardItem, Context, Entity, FocusHandle,
    Focusable, KeyDownEvent, Render, SharedString, TitlebarOptions, Window, WindowBounds,
    WindowHandle, WindowOptions,
};

use surco_tokens::{RadiusStep, Space, TypeRole};

use crate::actions::{
    CloseTab, CycleTheme, DismissOverlay, FocusComposer, InterruptSession, NewSession,
    OpenInEditor, OpenPalette, OpenSettings, QuitApp, RefreshDaemon, ToggleDiffMode, ToggleTearOff,
    VerifyReceipt, ZoomIn, ZoomOut, ZoomReset, PRIMARY_MOD_LABEL,
};
use crate::connection::DaemonConnection;
use crate::new_run::is_new_run;
use crate::run_window::run_of;
use crate::theme::{mono_font_family, ui_font_family, DesktopTheme, ZOOM_STEP};
use crate::views::canvas::WorkflowCanvasView;
use crate::views::factory_views::FactoryWorkspaceView;
use crate::views::file_inspector::FileInspectorView;
use crate::views::migration_confirmation::MigrationConfirmationSheet;
use crate::views::new_run::NewRunView;
use crate::views::palette::PaletteOverlay;
use crate::views::run_window::{hands_to_the_run, Key, RunPane, RunWindowView};
use crate::workspace::{
    DaemonProblem, DesktopStore, EditorTab, FactorySection, OperationalState, StatusNotice,
    TabKind, TearOffToggleOutcome, WindowOrigin,
};

/// Tear-off window header strip height in logical pixels (`32px`).
const TEAROFF_HEADER_PX: f32 = 32.0;

/// Trailing debounce interval in milliseconds before writing resized tear-off bounds to disk (`250ms`).
const BOUNDS_PERSIST_DEBOUNCE_MS: u64 = 250;

/// Per-pane entity hosts mounted inside [`render_tab_body`] for both the main
/// workstation window (primary and split-right panes) and every tear-off window.
pub struct TabViewHosts<'a> {
    pub session_id: &'a str,
    pub run: &'a mut RunPane,
    pub file_inspector: &'a Entity<FileInspectorView>,
    pub workflow_canvas: &'a Entity<WorkflowCanvasView>,
    pub factory_view: &'a Entity<FactoryWorkspaceView>,
    pub new_run: &'a Entity<NewRunView>,
}

/// Native GPUI window hosting one torn-off workstation tab without docks.
pub struct TearOffWindow {
    tear_off_id: u64,
    session_id: String,
    tab: EditorTab,
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    palette: Entity<PaletteOverlay>,
    confirmation: Entity<MigrationConfirmationSheet>,
    run: RunPane,
    file_inspector: Entity<FileInspectorView>,
    workflow_canvas: Entity<WorkflowCanvasView>,
    factory_view: Entity<FactoryWorkspaceView>,
    new_run: Entity<NewRunView>,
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
        let confirmation = cx.new(|cx| {
            MigrationConfirmationSheet::new(store.clone(), connection.clone(), origin, cx)
        });
        let file_inspector = cx.new(|cx| FileInspectorView::new(store.clone(), cx));
        let workflow_canvas =
            cx.new(|cx| WorkflowCanvasView::new(store.clone(), connection.clone(), cx));
        let factory_view = cx.new(|cx| {
            FactoryWorkspaceView::new(store.clone(), connection.clone(), window, cx)
                .with_confirmation(confirmation.clone(), origin)
        });
        let new_run = cx.new(|cx| NewRunView::new(store.clone(), connection.clone(), window, cx));
        let focus = cx.focus_handle();
        let run = RunPane::new(origin, new_run.clone(), focus.clone());

        cx.on_focus_lost(window, |this, window, cx| {
            follow_lost_focus(&this.focus, window, cx);
        })
        .detach();

        cx.observe_in(&store, window, |this, _, window, cx| {
            this.follow_tab(window, cx);
            cx.notify();
        })
        .detach();

        cx.observe_window_activation(window, move |this, window, cx| {
            if window.is_window_active() {
                this.connection.update(cx, |conn, cx| {
                    conn.read_shown_runs_again(origin, cx);
                });
            }
        })
        .detach();

        // The window's own close button takes the same way back as the toggle.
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
            run,
            file_inspector,
            workflow_canvas,
            factory_view,
            new_run,
            focus,
            _bounds_persist_task: None,
        }
    }

    /// Shows the tab the store holds for this window: a run takes the place of the New run screen
    /// it started from.
    fn follow_tab(&mut self, window: &mut Window, cx: &App) {
        let Some(torn) = self.store.read(cx).torn_off_tabs.get(&self.tear_off_id) else {
            return;
        };
        if torn.tab != self.tab {
            self.tab = torn.tab.clone();
            self.session_id.clone_from(&torn.session_id);
            window.set_window_title(&window_title(&self.tab));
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

    fn run_on_show(&self, cx: &App) -> Option<Entity<RunWindowView>> {
        let run = run_of(&self.tab)?;
        self.run.showing(run, cx)
    }

    fn hand(&self, key: Key, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(run) = self.run_on_show(cx) {
            run.update(cx, |run, cx| run.key(key, window, cx));
        }
    }
}

impl Render for TearOffWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
            run: &mut self.run,
            file_inspector: &self.file_inspector,
            workflow_canvas: &self.workflow_canvas,
            factory_view: &self.factory_view,
            new_run: &self.new_run,
        };
        let body = render_tab_body(&self.tab, &self.store, &self.connection, hosts, window, cx);
        // The window of a run says it itself.
        let banner = maintenance_reason.filter(|_| run_of(&self.tab).is_none());
        let maintenance_banner = banner.map(|reason| {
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

        let root = div().id("tearoff-window-root").key_context("Workspace");
        hands_to_the_run(root, Self::run_on_show, cx)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                walk_controls(&this.store, event, window, cx);
            }))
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
            .on_action(cx.listener(|this, _: &FocusComposer, window, cx| {
                this.hand(Key::TheBox, window, cx);
            }))
            .on_action(cx.listener(|this, _: &InterruptSession, window, cx| {
                this.hand(Key::Interrupt, window, cx);
            }))
            .on_action(cx.listener(|this, _: &VerifyReceipt, window, cx| {
                this.hand(Key::VerifyReceipt, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenInEditor, window, cx| {
                this.hand(Key::OpenInEditor, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleDiffMode, _, cx| {
                this.store.update(cx, |s, cx| {
                    s.toggle_diff_mode();
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|this, _: &NewSession, _, cx| {
                let shows_it = is_new_run(&this.tab);
                this.connection
                    .update(cx, |c, cx| c.open_new_run(shows_it, cx));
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
    let title = window_title(&tab);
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

fn window_title(tab: &EditorTab) -> String {
    format!("{} - Yunta", tab.title)
}

/// Executes the canonical tear-off toggle from `source`, opening or closing the native OS
/// window and disarming a migration armed from it.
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
    connection.update(cx, |connection, cx| connection.watch_shown_runs(cx));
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

/// Tab moves over the controls of the window in the order they are read, wherever nothing inside
/// takes the key. What covers the window keeps the focus to itself.
pub(crate) fn walk_controls(
    store: &Entity<DesktopStore>,
    event: &KeyDownEvent,
    window: &mut Window,
    cx: &mut App,
) {
    let stroke = &event.keystroke;
    let s = store.read(cx);
    let covered = s.palette_open || s.armed_migration_confirmation.is_some();
    if covered || stroke.key != "tab" || stroke.modifiers.control || stroke.modifiers.alt {
        return;
    }
    if stroke.modifiers.shift {
        window.focus_prev(cx);
    } else {
        window.focus_next(cx);
    }
    cx.stop_propagation();
}

/// Sends the keys somewhere when what had the focus leaves the window, which hears none
/// otherwise: to what is around what left, else to `root`.
pub(crate) fn follow_lost_focus(root: &FocusHandle, window: &mut Window, cx: &mut App) {
    let lost = window.focused(cx);
    let next = window
        .focus_lost_restore_target(cx)
        .unwrap_or_else(|| root.clone());
    window.defer(cx, move |window, cx| {
        // What left may have sent the focus somewhere itself.
        if window.focused(cx) == lost {
            window.focus(&next, cx);
        }
    });
}

/// Renders the shared pane body for any [`EditorTab`] inside either the main workstation
/// pane group or a torn-off native OS window.
pub fn render_tab_body(
    tab: &EditorTab,
    store: &Entity<DesktopStore>,
    connection: &Entity<DaemonConnection>,
    hosts: TabViewHosts<'_>,
    window: &Window,
    cx: &mut App,
) -> gpui::AnyElement {
    let (theme, op_state, is_remote, has_multi_daemons) = {
        let s = store.read(cx);
        (
            s.theme,
            s.operational_state.clone(),
            s.active_daemon.is_remote,
            s.available_daemons.len() > 1,
        )
    };

    // The screen says itself why a run cannot start, beside what the person wrote.
    if is_new_run(tab) {
        return hosts.new_run.clone().into_any_element();
    }

    let content: gpui::AnyElement = match &tab.kind {
        // It says itself how the daemon is, in its box: a line above it would move what is read.
        TabKind::Run { run_id } => {
            let view = hosts.run.window_of(run_id, store, connection, window, cx);
            return div()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .child(view)
                .into_any_element();
        }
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
        OperationalState::Empty if matches!(tab.kind, TabKind::File { .. }) => {
            let conn = connection.clone();
            return render_state_panel(
                &theme,
                "No active runs",
                "Start a workflow run or drag a local git repository folder onto the left dock.",
                Some("New run"),
                Some(std::rc::Rc::new(move |cx: &mut App| {
                    conn.update(cx, |c, cx| c.open_new_run(false, cx));
                })),
            );
        }
        _ => {}
    }

    let mut root = div().flex_1().flex().flex_col().overflow_hidden();
    match op_state {
        OperationalState::Error(ref problem) => {
            root = root.child(render_operational_error_banner(
                &theme,
                problem,
                is_remote,
                has_multi_daemons,
                store,
                connection,
            ));
        }
        OperationalState::PolicyOff(ref msg)
            if !matches!(
                tab.kind,
                TabKind::FactoryView {
                    section: FactorySection::Health
                }
            ) =>
        {
            root = root.child(render_notice_strip(
                &theme,
                theme.surface_subtle(),
                theme.ink_muted(),
                format!("Organization policy notice: {msg}"),
            ));
        }
        OperationalState::ReadOnly(ref msg) => {
            root = root.child(render_notice_strip(
                &theme,
                theme.tone_warning_bg(),
                theme.tone_warning_fg(),
                msg.clone(),
            ));
        }
        _ => {}
    }
    root.child(content).into_any_element()
}

fn render_notice_strip(
    theme: &DesktopTheme,
    bg: gpui::Hsla,
    fg: gpui::Hsla,
    msg: String,
) -> gpui::Div {
    div()
        .px(theme.space(surco_tokens::Space::Md))
        .py(theme.space(surco_tokens::Space::Sm))
        .bg(bg)
        .border_b_1()
        .border_color(theme.border_subtle())
        .text_size(theme.scaled(12.0))
        .text_color(fg)
        .child(SharedString::from(msg))
}

fn banner_action_button(
    id: &'static str,
    label: &'static str,
    fg: gpui::Hsla,
    theme: &DesktopTheme,
    on_click: impl Fn(&mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .debug_selector(move || id.to_string())
        .role(gpui::Role::Button)
        .cursor_pointer()
        .px(theme.space(surco_tokens::Space::Sm))
        .py(theme.space(surco_tokens::Space::Xxs))
        .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
        .bg(theme.surface_base())
        .border_1()
        .border_color(theme.border_default())
        .hover(|s| s.bg(theme.control_highlight()))
        .text_size(theme.scaled(11.5))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(fg)
        .child(label)
        .on_click(move |_, _, cx| on_click(cx))
}

fn render_operational_error_banner(
    theme: &DesktopTheme,
    problem: &DaemonProblem,
    is_remote: bool,
    has_multi_daemons: bool,
    store: &Entity<DesktopStore>,
    connection: &Entity<DaemonConnection>,
) -> gpui::Stateful<gpui::Div> {
    let (bg, fg, lead) = match problem {
        DaemonProblem::Offline(_) => (
            theme.tone_danger_bg(),
            theme.tone_danger_fg(),
            Some("Daemon offline (local buffer kept usable)."),
        ),
        DaemonProblem::Unauthenticated(_) => {
            (theme.tone_warning_bg(), theme.tone_warning_fg(), None)
        }
        DaemonProblem::Forbidden(_) => (theme.tone_danger_bg(), theme.tone_danger_fg(), None),
        DaemonProblem::Incompatible(_) => (theme.tone_danger_bg(), theme.tone_danger_fg(), None),
        DaemonProblem::Maintenance(_) => (theme.tone_warning_bg(), theme.tone_warning_fg(), None),
        DaemonProblem::RequestFailed(_) => (theme.tone_danger_bg(), theme.tone_danger_fg(), None),
    };
    let headline = match lead {
        Some(prefix) => format!("{prefix} {}", problem.headline()),
        None => problem.headline().to_string(),
    };
    let fix = problem.fix().map(str::to_string);
    let mut actions = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(theme.space(surco_tokens::Space::Xs));

    match problem {
        DaemonProblem::Offline(_) => {
            let conn_retry = connection.clone();
            actions = actions.child(banner_action_button(
                "op-error-retry",
                "Retry",
                fg,
                theme,
                move |cx| {
                    conn_retry.update(cx, |c, cx| c.refresh_all(cx));
                },
            ));
            if is_remote {
                let conn_switch = connection.clone();
                actions = actions.child(banner_action_button(
                    "op-error-switch",
                    "Switch server",
                    fg,
                    theme,
                    move |cx| {
                        conn_switch.update(cx, |c, cx| c.switch_to_unconfigured(cx));
                    },
                ));
            }
        }
        DaemonProblem::Unauthenticated(_) => {
            let conn_auth = connection.clone();
            let label = if is_remote { "Sign in" } else { "Reconnect" };
            actions = actions.child(banner_action_button(
                "op-error-signin",
                label,
                fg,
                theme,
                move |cx| {
                    conn_auth.update(cx, |c, cx| {
                        if is_remote {
                            c.switch_to_unconfigured(cx);
                        } else {
                            c.refresh_all(cx);
                        }
                    });
                },
            ));
            let conn_retry = connection.clone();
            actions = actions.child(banner_action_button(
                "op-error-retry",
                "Retry",
                fg,
                theme,
                move |cx| {
                    conn_retry.update(cx, |c, cx| c.refresh_all(cx));
                },
            ));
        }
        DaemonProblem::Forbidden(_) => {
            let conn_retry = connection.clone();
            actions = actions.child(banner_action_button(
                "op-error-retry",
                "Retry",
                fg,
                theme,
                move |cx| {
                    conn_retry.update(cx, |c, cx| c.refresh_all(cx));
                },
            ));
            if is_remote || has_multi_daemons {
                let store_switch = store.clone();
                actions = actions.child(banner_action_button(
                    "op-error-switch",
                    "Switch server",
                    fg,
                    theme,
                    move |cx| {
                        store_switch.update(cx, |s, cx| {
                            s.daemon_popover_open = true;
                            cx.notify();
                        });
                    },
                ));
            }
        }
        DaemonProblem::Incompatible(_) => {
            let conn_retry = connection.clone();
            actions = actions.child(banner_action_button(
                "op-error-retry",
                "Retry",
                fg,
                theme,
                move |cx| {
                    conn_retry.update(cx, |c, cx| c.refresh_all(cx));
                },
            ));
            let store_switch = store.clone();
            actions = actions.child(banner_action_button(
                "op-error-switch",
                "Switch daemon",
                fg,
                theme,
                move |cx| {
                    store_switch.update(cx, |s, cx| {
                        s.daemon_popover_open = true;
                        cx.notify();
                    });
                },
            ));
        }
        DaemonProblem::Maintenance(_) => {
            let conn_mig = connection.clone();
            actions = actions.child(banner_action_button(
                "op-error-migrations",
                "Open Migrations",
                fg,
                theme,
                move |cx| {
                    conn_mig.update(cx, |c, cx| c.open_section(FactorySection::Migrations, cx));
                },
            ));
            let conn_retry = connection.clone();
            actions = actions.child(banner_action_button(
                "op-error-retry",
                "Retry",
                fg,
                theme,
                move |cx| {
                    conn_retry.update(cx, |c, cx| c.refresh_all(cx));
                },
            ));
        }
        DaemonProblem::RequestFailed(_) => {
            let conn_retry = connection.clone();
            actions = actions.child(banner_action_button(
                "op-error-retry",
                "Retry",
                fg,
                theme,
                move |cx| {
                    conn_retry.update(cx, |c, cx| c.refresh_all(cx));
                },
            ));
        }
    }

    if let Some(copy_text) = problem.info().technical_copy_text() {
        let store_copy = store.clone();
        actions = actions.child(banner_action_button(
            "op-error-copy-details",
            "Copy details",
            theme.ink_primary(),
            theme,
            move |cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                store_copy.update(cx, |s, cx| {
                    s.status_notice = Some(StatusNotice {
                        message: "Copied technical details.".to_string(),
                        is_error: false,
                    });
                    cx.notify();
                });
            },
        ));
    }

    div()
        .id("op-error-banner")
        .debug_selector(|| "op-error-banner".to_string())
        .role(gpui::Role::Alert)
        .px(theme.space(surco_tokens::Space::Md))
        .py(theme.space(surco_tokens::Space::Sm))
        .bg(bg)
        .border_b_1()
        .border_color(theme.border_subtle())
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(theme.space(surco_tokens::Space::Sm))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(theme.scaled(2.))
                .child(
                    div()
                        .id("op-error-headline")
                        .debug_selector(|| "op-error-headline".to_string())
                        .text_size(theme.scaled(12.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(fg)
                        .child(SharedString::from(headline)),
                )
                .children(fix.map(|fix_text| {
                    div()
                        .id("op-error-fix")
                        .debug_selector(|| "op-error-fix".to_string())
                        .text_size(theme.scaled(11.5))
                        .text_color(theme.ink_body())
                        .child(SharedString::from(fix_text))
                })),
        )
        .child(actions)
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
