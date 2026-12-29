//! Navigation opens the same session tabs as commands and the palette.
//! Focus mode only hides the docks. It leaves the saved layout intact.

use gpui::{
    div, prelude::*, px, svg, Context, Div, FontWeight, SharedString, Stateful, Window,
    WindowControlArea,
};

use super::{MainWindow, STATUS_BAR_HEIGHT_PX, TITLEBAR_HEIGHT_PX};
use crate::inbox::cases_in_words;
use crate::theme::{DesktopTheme, ThemeMode};
use crate::views::components::{badge, icon_button, Icon};
use crate::views::signs::{Card, WithCard};
use crate::views::usage_meter::{usage_meter, MeterSize};
use crate::windows::tearoff::execute_canonical_tear_off;
use crate::workspace::{
    ConnectionState, DaemonProblem, DesktopStore, FactorySection, TabKind, WindowOrigin,
};

fn key(key: &str, t: &DesktopTheme) -> Div {
    let modifier = if cfg!(target_os = "macos") {
        "⌘"
    } else {
        "Ctrl"
    };
    div()
        .border_1()
        .border_color(t.border_default())
        .rounded(t.scaled(4.))
        .px(t.scaled(4.))
        .text_size(t.scaled(11.))
        .line_height(t.scaled(16.))
        .font_weight(FontWeight::NORMAL)
        .text_color(t.ink_muted())
        .child(format!("{modifier} {key}"))
}

fn selected_destination(store: &DesktopStore) -> Option<FactorySection> {
    match &store.active_session()?.active_tab()?.kind {
        TabKind::Workflow { .. } => Some(FactorySection::Workflows),
        TabKind::FactoryView { section } => Some(match section {
            FactorySection::Packs | FactorySection::Migrations => FactorySection::Providers,
            sec => *sec,
        }),
        _ => None,
    }
}

/// Room for the warnings of a start, with most of the page still under it. What does not fit ends
/// in an ellipsis, and a screen reader reads it whole.
const NOTICE_LINES: usize = 3;

impl MainWindow {
    pub(super) fn navigate(
        &mut self,
        dest: FactorySection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let compact = self.was_compact;
        self.store.update(cx, |s, cx| {
            if compact {
                s.left_dock_open = false;
            }
            s.needs_project_picker = false;
            s.bottom_dock_maximized = false;
            s.context_menu_run = None;
            s.daemon_popover_open = false;
            cx.notify();
        });
        if dest == FactorySection::Inbox {
            self.show_inbox(None, window, cx);
            return;
        }
        window.focus(&self.focus, cx);
        if dest == FactorySection::NewRun {
            let shows_it = self.store.read(cx).main_window_shows_new_run();
            self.connection
                .update(cx, |c, cx| c.open_new_run(shows_it, cx));
            return;
        }
        self.store.update(cx, |s, cx| {
            if dest == FactorySection::Runs {
                s.work_status_filter = None;
            }
            s.open_factory_tab(dest);
            cx.notify();
        });
        self.connection
            .update(cx, |c, cx| c.sync_active_session_data(cx));
    }

    pub(super) fn nav_button(
        &self,
        dest: FactorySection,
        icon: Icon,
        label: &'static str,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let s = self.store.read(cx);
        let t = &s.theme;
        let active = selected_destination(s) == Some(dest);
        let new_run = dest == FactorySection::NewRun;
        let needs_you = (dest == FactorySection::Inbox).then(|| s.needs_you());
        let needs_you = needs_you.filter(|cases| cases.total() > 0);
        let id = format!("nav-{}", label.to_lowercase().replace(' ', "-"));
        let label = if new_run && s.corrected_run().is_some() {
            "Continue correction"
        } else {
            label
        };
        let name = match &needs_you {
            Some(cases) => format!("{label}, {}", cases_in_words(cases)),
            None => label.to_owned(),
        };
        let count = needs_you.map(|cases| {
            let count = badge(
                cases.total().to_string(),
                t.tone_warning_fg(),
                t.tone_warning_bg(),
                t,
            );
            let id = SharedString::from(format!("{id}/count"));
            let card = Card::of_cases(&cases);
            WithCard::in_control(id.clone(), count.id(id), card, None, t)
        });
        div()
            .id(SharedString::from(id.clone()))
            .role(gpui::Role::Button)
            .aria_label(name)
            .debug_selector(|| id)
            .cursor_pointer()
            .flex()
            .items_center()
            .flex_shrink_0()
            .min_h(t.scaled(34.))
            .px(t.scaled(10.))
            .gap(t.scaled(10.))
            .rounded(t.scaled(6.))
            .text_size(t.scaled(13.))
            .text_color(t.ink_primary())
            .hover(|st| st.bg(t.control_highlight()))
            .when(new_run, |btn| {
                btn.mb(t.scaled(11.))
                    .border_1()
                    .border_color(t.border_default())
                    .bg(t.surface_base())
                    .shadow(t.shadow(t.tokens.shadows.sm))
                    .font_weight(FontWeight::SEMIBOLD)
            })
            .when(active, |btn| {
                btn.bg(t.control_selected())
                    .text_color(t.tone_accent_fg())
                    .font_weight(FontWeight::SEMIBOLD)
            })
            .child(icon.draw(
                t,
                16.,
                if active {
                    t.tone_accent_fg()
                } else {
                    t.ink_body()
                },
            ))
            .child(div().flex_1().min_w_0().child(label))
            .when(new_run && s.corrected_run().is_none(), |btn| {
                btn.child(key("N", t))
            })
            .children(count)
            .on_click(cx.listener(move |this, _, window, cx| this.navigate(dest, window, cx)))
    }

    pub(super) fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        let was_hidden = std::mem::take(&mut self.focus_mode);
        self.store.update(cx, |s, cx| {
            s.left_dock_open = was_hidden || !s.left_dock_open;
            s.persist_geometry();
            cx.notify();
        });
    }

    pub(super) fn render_titlebar(&self, width: f32, cx: &mut Context<Self>) -> gpui::AnyElement {
        let s = self.store.read(cx);
        let t = &s.theme;
        let compact = width / t.zoom < 850.;
        let narrow = width / t.zoom < 600.;
        let shown = s.left_dock_open && !self.focus_mode;
        let show_shortcuts = !shown || self.explorer;
        let inset = if cfg!(target_os = "macos") {
            px(69.)
        } else {
            t.scaled(3.)
        };
        let dark = t.tokens.is_dark();
        let tools = div()
            .flex()
            .flex_1()
            .items_center()
            .justify_end()
            .gap(t.scaled(8.))
            .when(show_shortcuts && s.can_open_new_run(), |r| {
                r.child(
                    icon_button(
                        "titlebar-new",
                        if s.corrected_run().is_some() {
                            "Continue correction"
                        } else {
                            "New run"
                        },
                        Icon::Plus,
                        false,
                        t,
                    )
                    .on_click(
                        cx.listener(|this, _, w, cx| this.navigate(FactorySection::NewRun, w, cx)),
                    ),
                )
            })
            .when(show_shortcuts, |r| {
                r.child(
                    icon_button(
                        "titlebar-inbox",
                        "Inbox",
                        Icon::Inbox,
                        s.pending_decision_count() > 0,
                        t,
                    )
                    .on_click(
                        cx.listener(|this, _, w, cx| this.navigate(FactorySection::Inbox, w, cx)),
                    ),
                )
            })
            .when(!narrow, |r| {
                r.child(
                    icon_button(
                        "titlebar-theme",
                        "Switch appearance",
                        if dark { Icon::Sun } else { Icon::Moon },
                        false,
                        t,
                    )
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.store.update(cx, |s, cx| {
                            let next = match (dark, s.theme.tokens.high_contrast) {
                                (true, false) => ThemeMode::Light,
                                (false, false) => ThemeMode::Dark,
                                (true, true) => ThemeMode::HighContrastLight,
                                (false, true) => ThemeMode::HighContrastDark,
                            };
                            s.theme.set_mode(next, w.appearance());
                            s.persist_geometry();
                            cx.notify();
                        });
                    })),
                )
            })
            .when(!compact || self.focus_mode, |r| {
                r.child(
                    icon_button(
                        "titlebar-focus",
                        "Toggle focus mode",
                        if self.focus_mode {
                            Icon::Collapse
                        } else {
                            Icon::Expand
                        },
                        self.focus_mode,
                        t,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.focus_mode = !this.focus_mode;
                        cx.notify();
                    })),
                )
            })
            .when(show_shortcuts && !narrow, |r| {
                r.child(
                    icon_button("titlebar-settings", "Settings", Icon::Settings, false, t)
                        .on_click(cx.listener(|this, _, w, cx| {
                            this.navigate(FactorySection::Settings, w, cx)
                        })),
                )
            });
        let search = div()
            .id("titlebar-open-palette-btn")
            .role(gpui::Role::Button)
            .aria_label("Search or jump to")
            .debug_selector(|| "titlebar-search".into())
            .cursor_pointer()
            .flex()
            .items_center()
            .gap(t.scaled(7.))
            .h(t.scaled(28.))
            .w(if narrow {
                t.scaled(32.)
            } else {
                px((width * 0.31).min(440.))
            })
            .rounded(t.scaled(6.))
            .border_1()
            .border_color(t.border_subtle())
            .bg(t.surface_base())
            .hover(|st| st.bg(t.control_highlight()))
            .px(t.scaled(8.))
            .text_size(t.scaled(12.5))
            .text_color(t.ink_muted())
            .child(Icon::Search.draw(t, 14., t.ink_muted()))
            .when(!narrow, |bar| {
                bar.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child("Search or jump to…"),
                )
                .child(key("K", t))
            })
            .on_click(cx.listener(|this, _, w, cx| this.toggle_palette(w, cx)));
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .h(t.scaled(TITLEBAR_HEIGHT_PX))
            .bg(t.surface_subtle())
            .border_b_1()
            .border_color(t.border_subtle())
            .window_control_area(WindowControlArea::Drag)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .items_center()
                    .gap(t.scaled(9.))
                    .child(div().w(inset).flex_shrink_0())
                    .child(
                        icon_button(
                            "titlebar-sidebar",
                            "Toggle navigation",
                            Icon::Sidebar,
                            shown,
                            t,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
                    )
                    .when(!narrow, |row| {
                        row.child(
                            svg()
                                .data(include_bytes!("../../../../../web/src/brand/buey.svg"))
                                .size(t.scaled(21.))
                                .text_color(t.tone_accent_fg()),
                        )
                        .child(
                            div()
                                .text_color(t.ink_primary())
                                .font_weight(FontWeight::BOLD)
                                .text_size(t.scaled(16.))
                                .child("Yunta"),
                        )
                    }),
            )
            .child(search)
            .child(tools.child(div().w(t.scaled(5.)).flex_shrink_0()))
            .into_any_element()
    }

    pub(super) fn render_status_bar(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let s = self.store.read(cx);
        let t = &s.theme;
        let daemon = &s.active_daemon.label;
        let (color, label) = match &s.connection_state {
            ConnectionState::Connected => (
                t.tone_success_fg(),
                s.latency_ms
                    .map_or_else(|| daemon.clone(), |ms| format!("{daemon} · {ms} ms")),
            ),
            ConnectionState::Preview => (t.tone_success_fg(), "Local preview".into()),
            ConnectionState::Connecting => (t.tone_info_fg(), format!("{daemon} · Connecting…")),
            ConnectionState::Disconnected(problem) => {
                let color = match problem {
                    DaemonProblem::Unauthenticated(_) | DaemonProblem::Maintenance(_) => {
                        t.tone_warning_fg()
                    }
                    _ => t.tone_danger_fg(),
                };
                (color, problem.connection_status_label(daemon))
            }
        };
        let zoom = t.zoom_percent_label();
        let active = s.active_run();
        let current = s.active_session().and_then(|session| session.active_tab());
        let inbox = selected_destination(s) == Some(FactorySection::Inbox);
        let file = current.is_some_and(|tab| matches!(tab.kind, TabKind::File { .. }));
        let bar = div()
            .debug_selector(|| "status-row".to_string())
            .flex()
            .items_center()
            .flex_shrink_0()
            .gap(t.scaled(14.))
            .px(t.scaled(15.))
            .py(t.scaled(3.))
            .min_h(t.scaled(STATUS_BAR_HEIGHT_PX))
            .bg(t.surface_subtle())
            .border_t_1()
            .border_color(t.border_subtle())
            .text_size(t.scaled(12.))
            .line_height(t.scaled(18.))
            .text_color(t.ink_muted())
            .overflow_hidden()
            .whitespace_nowrap()
            .child(
                div()
                    .id("titlebar-daemon-chip")
                    .debug_selector(|| "titlebar-daemon-chip".to_string())
                    .role(gpui::Role::Button)
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap(t.scaled(7.))
                    .hover(|st| st.text_color(t.tone_accent_fg()))
                    .child(div().size(t.scaled(7.)).rounded_full().bg(color))
                    .child(label)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.store.update(cx, |s, cx| {
                            s.daemon_popover_open = !s.daemon_popover_open;
                            cx.notify();
                        })
                    })),
            )
            .when_some(s.inbox.return_to.as_ref(), |row, (session, _)| {
                let back = s
                    .runs
                    .iter()
                    .find(|r| r.id.as_str() == session)
                    .map_or_else(
                        || "Back to work".into(),
                        |r| format!("Back to r/{}", r.id.short_id()),
                    );
                row.child(
                    div()
                        .id("inbox-return")
                        .cursor_pointer()
                        .text_color(t.tone_accent_fg())
                        .child(back)
                        .on_click(cx.listener(|this, _, w, cx| this.return_to_work(w, cx))),
                )
            })
            .when_some(s.operational_state.badge_label(), |row, status| {
                row.child(div().text_color(t.tone_warning_fg()).child(status))
            })
            .when_some(s.status_notice.as_ref(), |row, n| {
                row.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(t.scaled(6.))
                        .min_w_0()
                        .child(
                            div()
                                .id("status-notice")
                                .debug_selector(|| "status-notice".to_string())
                                .role(gpui::Role::Status)
                                .aria_label(n.message.clone())
                                .min_w_0()
                                .whitespace_normal()
                                .line_clamp(NOTICE_LINES)
                                .text_ellipsis()
                                .text_color(if n.is_error {
                                    t.tone_danger_fg()
                                } else {
                                    t.ink_body()
                                })
                                .child(n.message.clone()),
                        )
                        .child(
                            div()
                                .id("status-notice-dismiss")
                                .debug_selector(|| "status-notice-dismiss".to_string())
                                .role(gpui::Role::Button)
                                .aria_label("Dismiss status notice")
                                .cursor_pointer()
                                .flex_shrink_0()
                                .px(t.scaled(4.))
                                .rounded(t.scaled(4.))
                                .hover(|st| st.bg(t.control_highlight()))
                                .child(Icon::Close.draw(t, 12., t.ink_muted()))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        s.status_notice = None;
                                        cx.notify();
                                    });
                                })),
                        ),
                )
            })
            .when_some(
                active.filter(|_| s.status_notice.is_none() && !self.was_compact),
                |row, run| {
                    row.when_some(run.branch.clone(), |r, b| {
                        r.child(div().min_w_0().truncate().child(b))
                    })
                    .child(format!("Revision {}", run.revision))
                },
            )
            .child(div().flex_1())
            .children(
                active
                    .filter(|run| {
                        s.status_notice.is_none()
                            && self
                                .run_on_show(cx)
                                .is_none_or(|view| view.read(cx).run() != &run.id)
                    })
                    .and_then(|run| run.usage.meter.as_ref())
                    .map(|meter| {
                        usage_meter(
                            "status-usage",
                            "Used",
                            meter,
                            MeterSize::Line,
                            t.surface_subtle(),
                            t,
                        )
                    }),
            )
            .when(file, |row| {
                row.when_some(s.active_session(), |r, session| {
                    r.child(format!(
                        "Ln {}, Col {}",
                        session.cursor_line, session.cursor_col
                    ))
                })
            })
            .when(!inbox || t.zoom != 1., |row| {
                row.child(
                    div()
                        .id("status-zoom-reset")
                        .cursor_pointer()
                        .child(zoom)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.theme.reset_zoom();
                                s.persist_geometry();
                                cx.notify();
                            })
                        })),
                )
            })
            .when(!inbox, |row| {
                row.child(
                    div()
                        .id("status-theme-cycle")
                        .cursor_pointer()
                        .child(t.mode.label())
                        .on_click(cx.listener(|this, _, w, cx| {
                            this.store.update(cx, |s, cx| {
                                s.cycle_theme(w.appearance());
                                cx.notify();
                            })
                        })),
                )
            })
            .when(current.is_some() && !inbox, |row| {
                row.child(
                    div()
                        .id("titlebar-tearoff-btn")
                        .role(gpui::Role::Button)
                        .aria_label("Move tab to its own window")
                        .cursor_pointer()
                        .child(Icon::Window.draw(t, 14., t.ink_body()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            execute_canonical_tear_off(
                                None,
                                WindowOrigin::Main,
                                &this.store,
                                &this.connection,
                                cx,
                            );
                        })),
                )
            })
            .when(s.active_daemon.is_preview, |bar| {
                bar.child(
                    div()
                        .id("preview-connect")
                        .cursor_pointer()
                        .hover(|st| st.text_color(t.tone_accent_fg()))
                        .child("Connection")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.daemon_popover_open = true;
                                cx.notify();
                            });
                        })),
                )
            })
            .when(!s.active_daemon.is_preview, |bar| {
                bar.child(
                    div()
                        .id("inbox-refresh")
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(t.scaled(5.))
                        .hover(|st| st.text_color(t.tone_accent_fg()))
                        .child(Icon::Refresh.draw(t, 13., t.ink_muted()))
                        .child("Refresh")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.connection.update(cx, |c, cx| c.refresh_all(cx))
                        })),
                )
            });
        bar.into_any_element()
    }
}
