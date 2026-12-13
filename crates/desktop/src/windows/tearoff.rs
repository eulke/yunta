//! True multi-window tear-off manager (`Cmd+Shift+O` and titlebar button).
//!
//! Opens any active Plan Review, Live Session, File Inspector, or Workflow tab
//! into its own native OS window (`980x720`, zero docks) subscribed reactively
//! to the exact same `Entity<DaemonConnection>` and `Entity<DesktopStore>`.
//!
//! Closing the tear-off window by `Cmd+Shift+O`, the Re-dock button, or the OS
//! close button always routes through `DesktopStore::close_tear_off`, returning
//! the tab to its originating pane and disarming any confirmation armed from
//! this tear-off window.

use std::time::{Duration, Instant};

use gpui::{
    div, point, prelude::*, px, size, App, Bounds, Context, Entity, FocusHandle, Focusable,
    MouseButton, Render, SharedString, TitlebarOptions, Window, WindowBounds, WindowHandle,
    WindowOptions,
};
use yunta_domain::document::TaskCriterion;
use yunta_domain::id::OptionId;

use crate::actions::{
    ArmAdjust, ArmApprove, CycleTheme, DismissOverlay, QuitApp, RefreshDaemon, ToggleTearOff,
    ZoomIn, ZoomOut, ZoomReset, PRIMARY_MOD_LABEL,
};
use crate::connection::DaemonConnection;
use crate::theme::{mono_font_family, ui_font_family, DesktopTheme, ZOOM_STEP};
use crate::views::confirmation::ConfirmationSheet;
use crate::workspace::{
    short_decision_id, DesktopStore, EditorTab, OperationalState, TabKind, TearOffToggleOutcome,
    WindowOrigin,
};

/// Tear-off window header strip height in logical pixels (`32px`).
const TEAROFF_HEADER_PX: f32 = 32.0;

/// Plan review foot strip height in logical pixels (`28px`).
const REVIEW_STRIP_PX: f32 = 28.0;

/// Trailing debounce interval in milliseconds before writing resized tear-off bounds to disk (`250ms`).
const BOUNDS_PERSIST_DEBOUNCE_MS: u64 = 250;

/// Native GPUI window hosting one torn-off workstation tab without docks.
pub struct TearOffWindow {
    tear_off_id: u64,
    session_id: String,
    tab: EditorTab,
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    confirmation: Entity<ConfirmationSheet>,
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
        let confirmation =
            cx.new(|cx| ConfirmationSheet::new(store.clone(), connection.clone(), origin, cx));

        cx.observe(&store, |_, _, cx| cx.notify()).detach();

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
            confirmation,
            focus: cx.focus_handle(),
            _bounds_persist_task: None,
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

    fn arm_option(&mut self, option_name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let TabKind::PlanReview {
            ref run_id,
            ref decision_id,
        } = self.tab.kind
        else {
            return;
        };
        let Ok(opt) = OptionId::parse(option_name) else {
            return;
        };
        self.store.update(cx, |s, cx| {
            s.arm_confirmation(
                run_id.clone(),
                decision_id.clone(),
                opt,
                WindowOrigin::TearOff(self.tear_off_id),
                Instant::now(),
            );
            cx.notify();
        });
        self.confirmation.update(cx, |sheet, cx| {
            sheet.focus_dialog(window, cx);
        });
    }
}

impl Render for TearOffWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.store.read(cx).theme;
        let origin = WindowOrigin::TearOff(self.tear_off_id);

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(theme.scaled(TEAROFF_HEADER_PX))
            .px(px(12.0))
            .bg(theme.surface_subtle())
            .border_b_1()
            .border_color(theme.border_subtle())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(theme.scaled(12.0))
                            .text_color(theme.tone_warning_fg())
                            .child(self.tab.glyph()),
                    )
                    .child(
                        div()
                            .text_size(theme.scaled(13.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.ink_primary())
                            .child(SharedString::from(self.tab.title.clone())),
                    )
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.scaled(11.0))
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(format!("session {}", self.session_id))),
                    ),
            )
            .child(
                div()
                    .id("tearoff-redock-btn")
                    .cursor_pointer()
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                    .border_1()
                    .border_color(theme.border_default())
                    .bg(theme.surface_base())
                    .hover(|s| s.bg(theme.control_highlight()))
                    .text_size(theme.scaled(11.5))
                    .text_color(theme.ink_primary())
                    .child(SharedString::from(format!(
                        "Re-dock ({PRIMARY_MOD_LABEL}+Shift+O)"
                    )))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.redock_and_close(window, cx);
                    })),
            );

        let body = render_tab_body(
            &self.tab,
            origin,
            &self.store,
            &self.connection,
            Some(&self.confirmation),
            cx,
        );

        div()
            .id("tearoff-window-root")
            .track_focus(&self.focus)
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .font_family(ui_font_family())
            .bg(theme.surface_base())
            .text_color(theme.ink_body())
            .on_action(cx.listener(|this, _: &ToggleTearOff, window, cx| {
                this.redock_and_close(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ArmApprove, window, cx| {
                this.arm_option("approve", window, cx);
            }))
            .on_action(cx.listener(|this, _: &ArmAdjust, window, cx| {
                this.arm_option("adjust", window, cx);
            }))
            .on_action(cx.listener(|this, _: &DismissOverlay, _, cx| {
                let origin = WindowOrigin::TearOff(this.tear_off_id);
                let mut handled = false;
                this.store.update(cx, |s, cx| {
                    if s.armed_confirmation
                        .as_ref()
                        .is_some_and(|a| a.source_window == origin)
                    {
                        s.disarm_confirmation();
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
            .on_action(|_: &QuitApp, _, cx| {
                cx.quit();
            })
            .child(header)
            .child(body)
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
    let geom = store.read(cx).tearoff_window_geometry;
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
                        store_for_task.update(cx, |s, cx| {
                            s.register_tear_off_handle(tear_off_id, handle.into());
                            cx.notify();
                        });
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
                // best-effort: OS window may already be closing.
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        }
        TearOffToggleOutcome::NothingToTearOff => {}
    }
}

/// Renders the shared pane body for any [`EditorTab`] inside either the main workstation
/// pane group or a torn-off native OS window.
pub fn render_tab_body(
    tab: &EditorTab,
    origin: WindowOrigin,
    store: &Entity<DesktopStore>,
    connection: &Entity<DaemonConnection>,
    confirmation: Option<&Entity<ConfirmationSheet>>,
    cx: &App,
) -> gpui::AnyElement {
    let s = store.read(cx);
    let theme = s.theme;
    let op_state = s.operational_state.clone();

    match op_state {
        OperationalState::Loading => {
            return render_state_panel(
                &theme,
                "Loading daemon state...",
                "Connecting to Yunta daemon and hydrating active sessions.",
                None,
                None,
            );
        }
        OperationalState::Empty => {
            let conn = connection.clone();
            return render_state_panel(
                &theme,
                "No active runs",
                "Start a workflow run or drag a local git repository folder onto the left dock.",
                Some("Refresh"),
                Some(std::rc::Rc::new(move |cx: &mut App| {
                    conn.update(cx, |c, cx| c.refresh_all(cx));
                })),
            );
        }
        OperationalState::Error(ref msg) => {
            let conn = connection.clone();
            return render_state_panel(
                &theme,
                "Daemon connection interrupted",
                msg,
                Some("Retry now"),
                Some(std::rc::Rc::new(move |cx: &mut App| {
                    conn.update(cx, |c, cx| c.refresh_all(cx));
                })),
            );
        }
        OperationalState::PolicyOff(ref msg) => {
            return render_state_panel(&theme, "Disabled by organization policy", msg, None, None);
        }
        OperationalState::Normal | OperationalState::ReadOnly(_) | OperationalState::Round3(_) => {}
    }

    let state_banner = match op_state {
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
        } => render_plan_review_pane(run_id, decision_id, origin, store, confirmation, &theme, cx),
        TabKind::Session { run_id } => render_session_pane(run_id, store, &theme, cx),
        TabKind::File { path, line } => render_file_pane(path, *line, store, &theme, cx),
        TabKind::Workflow { name } => render_workflow_pane(name, &theme),
    };

    let mut root = div().flex_1().flex().flex_col().overflow_hidden();
    if let Some((bg, fg, msg)) = state_banner {
        root = root.child(
            div()
                .px(px(12.0))
                .py(px(6.0))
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
        .gap(px(8.0))
        .p(px(24.0))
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
                .mt(px(4.0))
                .px(px(12.0))
                .py(px(5.0))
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

fn render_plan_review_pane(
    run_id: &yunta_domain::id::RunId,
    decision_id: &yunta_domain::id::DecisionId,
    origin: WindowOrigin,
    store: &Entity<DesktopStore>,
    confirmation: Option<&Entity<ConfirmationSheet>>,
    theme: &DesktopTheme,
    cx: &App,
) -> gpui::AnyElement {
    let s = store.read(cx);
    let dec = s.loaded_decisions.get(decision_id).cloned();
    let is_readonly = matches!(s.operational_state, OperationalState::ReadOnly(_));
    let opened_count = s
        .sessions
        .get(run_id.as_str())
        .map(|sess| sess.opened_places.len())
        .unwrap_or(0);

    let Some(dec) = dec else {
        return render_state_panel(
            theme,
            "Loading plan decision...",
            &format!(
                "Fetching decision {} from daemon.",
                short_decision_id(decision_id)
            ),
            None,
            None,
        );
    };

    let mut body = div()
        .id("plan-review-scroll-body")
        .flex_1()
        .flex()
        .flex_col()
        .overflow_y_scroll()
        .px(px(16.0))
        .py(px(12.0))
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .font_family(mono_font_family())
                        .text_size(theme.scaled(11.5))
                        .text_color(theme.ink_muted())
                        .child(SharedString::from(format!(
                            "r/{} | {} | {}",
                            run_id.short_id(),
                            dec.node,
                            if dec.open { "waiting" } else { "resolved" }
                        ))),
                )
                .child(
                    div()
                        .text_size(theme.scaled(14.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink_primary())
                        .child(SharedString::from(dec.question.clone())),
                ),
        );

    if let Some(ref prev) = dec.previous_round {
        body = body.child(
            div()
                .border_l_2()
                .border_color(theme.tone_success_fg())
                .pl(px(10.0))
                .py(px(4.0))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .text_size(theme.scaled(12.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.tone_success_fg())
                        .child("Changed since previous round"),
                )
                .child(
                    div()
                        .text_size(theme.scaled(12.5))
                        .text_color(theme.ink_body())
                        .child(SharedString::from(prev.answer_text.clone().unwrap_or_else(
                            || format!("Previous option: {}", prev.option_taken),
                        ))),
                ),
        );
    }

    if let Some(ref plan) = dec.plan {
        body = body.child(
            div()
                .border_t_1()
                .border_color(theme.border_subtle())
                .pt(px(10.0))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(theme.scaled(11.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink_muted())
                        .child("SUMMARY"),
                )
                .child(
                    div()
                        .text_size(theme.scaled(13.0))
                        .text_color(theme.ink_body())
                        .child(SharedString::from(plan.summary.clone())),
                ),
        );

        let mut tasks_col = div()
            .border_t_1()
            .border_color(theme.border_subtle())
            .pt(px(10.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(theme.scaled(11.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.ink_muted())
                    .child(SharedString::from(format!("TASKS ({})", plan.tasks.len()))),
            );
        for task in &plan.tasks {
            let store_open = store.clone();
            let first_file = task.changes.first().map(|c| c.at.clone());
            tasks_col = tasks_col.child(
                div()
                    .border_b_1()
                    .border_color(theme.border_subtle())
                    .pb(px(8.0))
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(theme.scaled(13.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.ink_primary())
                                    .child(SharedString::from(format!(
                                        "{}: {}",
                                        task.id, task.title
                                    ))),
                            )
                            .when_some(first_file, |row, file_path| {
                                row.child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "task-open-{}-{file_path}",
                                            task.id
                                        )))
                                        .cursor_pointer()
                                        .font_family(mono_font_family())
                                        .text_size(theme.scaled(11.5))
                                        .text_color(theme.tone_accent_fg())
                                        .child(SharedString::from(format!("{file_path} ->")))
                                        .on_click(move |_, _, cx| {
                                            store_open.update(cx, |st, cx| {
                                                st.mark_place_opened(file_path.clone());
                                                st.open_file_tab(file_path.clone(), Some(1));
                                                cx.notify();
                                            });
                                        }),
                                )
                            }),
                    )
                    .children(task.criteria.iter().map(|c| {
                        let line = match c {
                            TaskCriterion::Cmd { cmd, proves, .. } => format!("✓ {proves} ({cmd})"),
                            TaskCriterion::Run { run, proves, .. } => format!("✓ {proves} ({run})"),
                            TaskCriterion::Gone { gone, proves, .. } => {
                                format!("✓ {proves} (gone: {gone})")
                            }
                        };
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.scaled(11.5))
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(line))
                    })),
            );
        }
        body = body.child(tasks_col);
    }

    if !dec.notes.is_empty() {
        let mut notes_col = div()
            .border_t_1()
            .border_color(theme.border_subtle())
            .pt(px(10.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .text_size(theme.scaled(11.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.ink_muted())
                    .child(SharedString::from(format!("NOTES ({})", dec.notes.len()))),
            );
        for note in &dec.notes {
            notes_col = notes_col.child(
                div()
                    .border_l_2()
                    .border_color(theme.tone_warning_fg())
                    .bg(theme.surface_raised())
                    .px(px(10.0))
                    .py(px(6.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.scaled(11.0))
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(format!(
                                "◆ {} | #{}",
                                note.author, note.index
                            ))),
                    )
                    .child(
                        div()
                            .text_size(theme.scaled(12.5))
                            .text_color(theme.ink_primary())
                            .child(SharedString::from(note.text.clone())),
                    ),
            );
        }
        body = body.child(notes_col);
    }

    let store_adjust = store.clone();
    let store_approve = store.clone();
    let rid_adj = run_id.clone();
    let did_adj = decision_id.clone();
    let rid_app = run_id.clone();
    let did_app = decision_id.clone();
    let conf_adj = confirmation.cloned();
    let conf_app = confirmation.cloned();

    let strip = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(theme.scaled(REVIEW_STRIP_PX))
        .px(px(12.0))
        .bg(theme.surface_subtle())
        .border_t_1()
        .border_color(theme.border_subtle())
        .child(
            div()
                .font_family(mono_font_family())
                .text_size(theme.scaled(11.5))
                .text_color(theme.ink_muted())
                .child(SharedString::from(format!(
                    "{opened_count} viewed | {} notes",
                    dec.notes.len()
                ))),
        )
        .child(if !dec.open {
            div()
                .text_size(theme.scaled(12.0))
                .text_color(theme.tone_success_fg())
                .child(SharedString::from(format!(
                    "✓ Resolved: {}",
                    dec.resolved_option
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| "signed".to_string())
                )))
                .into_any_element()
        } else if is_readonly {
            div()
                .text_size(theme.scaled(12.0))
                .text_color(theme.ink_muted())
                .child("Read-only access")
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .id("review-strip-adjust")
                        .cursor_pointer()
                        .px(px(8.0))
                        .py(px(2.0))
                        .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                        .border_1()
                        .border_color(theme.border_default())
                        .bg(theme.surface_base())
                        .hover(|s| s.bg(theme.control_highlight()))
                        .text_size(theme.scaled(11.5))
                        .text_color(theme.ink_primary())
                        .child("Request Adjustment...")
                        .on_click(move |_, window, cx| {
                            if let Ok(opt) = OptionId::parse("adjust") {
                                store_adjust.update(cx, |st, cx| {
                                    st.arm_confirmation(
                                        rid_adj.clone(),
                                        did_adj.clone(),
                                        opt,
                                        origin,
                                        Instant::now(),
                                    );
                                    cx.notify();
                                });
                                if let Some(ref c) = conf_adj {
                                    c.update(cx, |sheet, cx| sheet.focus_dialog(window, cx));
                                }
                            }
                        }),
                )
                .child(
                    div()
                        .id("review-strip-approve")
                        .cursor_pointer()
                        .px(px(10.0))
                        .py(px(2.0))
                        .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                        .bg(theme.control_primary_bg())
                        .hover(|s| s.bg(theme.control_primary_highlight()))
                        .text_size(theme.scaled(11.5))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.control_primary_ink())
                        .child("Approve...")
                        .on_click(move |_, window, cx| {
                            if let Ok(opt) = OptionId::parse("approve") {
                                store_approve.update(cx, |st, cx| {
                                    st.arm_confirmation(
                                        rid_app.clone(),
                                        did_app.clone(),
                                        opt,
                                        origin,
                                        Instant::now(),
                                    );
                                    cx.notify();
                                });
                                if let Some(ref c) = conf_app {
                                    c.update(cx, |sheet, cx| sheet.focus_dialog(window, cx));
                                }
                            }
                        }),
                )
                .into_any_element()
        });

    div()
        .flex_1()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(body)
        .child(strip)
        .into_any_element()
}

fn render_session_pane(
    run_id: &yunta_domain::id::RunId,
    store: &Entity<DesktopStore>,
    theme: &DesktopTheme,
    cx: &App,
) -> gpui::AnyElement {
    let s = store.read(cx);
    let Some(run) = s.runs.iter().find(|r| &r.id == run_id).cloned() else {
        return render_state_panel(
            theme,
            "Session not found",
            "Select a run in the left dock.",
            None,
            None,
        );
    };

    let mut col = div()
        .id("session-overview-scroll")
        .flex_1()
        .flex()
        .flex_col()
        .overflow_y_scroll()
        .p(px(16.0))
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .font_family(mono_font_family())
                        .text_size(theme.scaled(11.5))
                        .text_color(theme.ink_muted())
                        .child(SharedString::from(format!(
                            "r/{} | workflow {} | rev {} | base {}",
                            run.id.short_id(),
                            run.workflow,
                            run.revision,
                            run.base_sha
                        ))),
                )
                .child(
                    div()
                        .text_size(theme.scaled(14.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink_primary())
                        .child(SharedString::from(
                            run.request
                                .clone()
                                .unwrap_or_else(|| format!("Run {}", run.id.short_id())),
                        )),
                ),
        );

    let mut route_col = div()
        .border_t_1()
        .border_color(theme.border_subtle())
        .pt(px(10.0))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .text_size(theme.scaled(11.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.ink_muted())
                .child("ROUTE"),
        );
    for node in &run.route.nodes {
        let color = match node.status.as_str() {
            "done" => theme.tone_success_fg(),
            "running" => theme.tone_info_fg(),
            "waiting" => theme.tone_warning_fg(),
            "failed" => theme.tone_danger_fg(),
            _ => theme.ink_muted(),
        };
        route_col = route_col.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(theme.scaled(24.0))
                .child(
                    div()
                        .font_family(mono_font_family())
                        .text_size(theme.scaled(12.5))
                        .text_color(theme.ink_primary())
                        .child(SharedString::from(format!("{} ({})", node.path, node.kind))),
                )
                .child(
                    div()
                        .font_family(mono_font_family())
                        .text_size(theme.scaled(11.5))
                        .text_color(color)
                        .child(SharedString::from(format!(
                            "{} x{}",
                            node.status, node.visits
                        ))),
                ),
        );
    }
    col = col.child(route_col);

    col = col.child(
        div()
            .border_t_1()
            .border_color(theme.border_subtle())
            .pt(px(10.0))
            .font_family(mono_font_family())
            .text_size(theme.scaled(11.5))
            .text_color(theme.ink_muted())
            .child(SharedString::from(format!(
                "Tokens: {} weighted / {} cap | Cache hit: {:.0}%",
                run.usage.weighted_tokens,
                run.usage.cap,
                run.usage.cache_hit_rate * 100.0
            ))),
    );

    col.into_any_element()
}

fn render_file_pane(
    path: &str,
    focus_line: Option<u32>,
    store: &Entity<DesktopStore>,
    theme: &DesktopTheme,
    cx: &App,
) -> gpui::AnyElement {
    let s = store.read(cx);
    let content = s
        .cached_file_contents
        .get(path)
        .cloned()
        .unwrap_or_else(|| format!("// File preview unavailable for {path}\n"));
    let persisted_cursor = s
        .active_session()
        .filter(|sess| sess.open_file.as_deref() == Some(path))
        .map(|sess| sess.cursor_line);
    let active_line = persisted_cursor
        .or_else(|| focus_line.map(|n| n as usize))
        .unwrap_or(1);
    let lines: Vec<String> = content.lines().map(str::to_string).collect();

    let mut container = div()
        .id("file-buffer-scroll")
        .flex_1()
        .flex()
        .flex_col()
        .overflow_y_scroll()
        .bg(theme.surface_base())
        .font_family(mono_font_family())
        .text_size(theme.code_px());

    for (idx, line) in lines.iter().enumerate() {
        let ln = idx + 1;
        let is_cur = ln == active_line;
        let store_click = store.clone();
        container = container.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .h(theme.code_line_px())
                .cursor_pointer()
                .bg(if is_cur {
                    theme.control_highlight()
                } else {
                    gpui::transparent_black()
                })
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    store_click.update(cx, |st, cx| {
                        let scroll = st.active_session().map_or(0usize, |s| s.scroll_offset);
                        st.set_scroll_and_cursor(scroll, ln, 1);
                        cx.notify();
                    });
                })
                .child(
                    div()
                        .w(px(44.0))
                        .pr(px(10.0))
                        .flex()
                        .justify_end()
                        .text_color(if is_cur {
                            theme.ink_muted()
                        } else {
                            theme.ink_disabled()
                        })
                        .child(SharedString::from(ln.to_string())),
                )
                .child(
                    div()
                        .pl(px(8.0))
                        .text_color(theme.ink_body())
                        .child(SharedString::from(line.clone())),
                ),
        );
    }
    container.into_any_element()
}

fn render_workflow_pane(name: &str, theme: &DesktopTheme) -> gpui::AnyElement {
    div()
        .flex_1()
        .flex()
        .flex_col()
        .p(px(16.0))
        .gap(px(8.0))
        .child(
            div()
                .font_family(mono_font_family())
                .text_size(theme.scaled(13.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.ink_primary())
                .child(SharedString::from(format!("{name}.yaml"))),
        )
        .child(
            div()
                .text_size(theme.scaled(12.5))
                .text_color(theme.ink_muted())
                .child("Workflow canvas and YAML editor tab ready."),
        )
        .into_any_element()
}
