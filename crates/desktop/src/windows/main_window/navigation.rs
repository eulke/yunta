//! Navigation opens the same session tabs as commands and the palette.
//! Focus mode only hides the docks. It leaves the saved layout intact.

use gpui::{
    div, prelude::*, px, svg, Context, Div, FontWeight, SharedString, Stateful, Window,
    WindowControlArea,
};

use super::{MainWindow, STATUS_BAR_HEIGHT_PX, TITLEBAR_HEIGHT_PX};
use crate::theme::{DesktopTheme, ThemeMode};
use crate::views::components::{badge, icon_button, Icon};
use crate::windows::tearoff::execute_canonical_tear_off;
use crate::workspace::{
    ConnectionState, DesktopStore, FactorySection, TabKind, WindowOrigin, WorkSubtab,
};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Destination {
    Section(FactorySection),
    AllRuns,
    Delivery,
    Studio,
}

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

fn selected_destination(store: &DesktopStore) -> Option<Destination> {
    match &store.active_session()?.active_tab()?.kind {
        TabKind::Workflow { .. } => Some(Destination::Studio),
        TabKind::FactoryView { section } => Some(match section {
            FactorySection::Work if store.work_subtab == WorkSubtab::Runs => Destination::AllRuns,
            FactorySection::Work => Destination::Delivery,
            FactorySection::Packs | FactorySection::Migrations => {
                Destination::Section(FactorySection::Providers)
            }
            sec => Destination::Section(*sec),
        }),
        _ => None,
    }
}

impl MainWindow {
    pub(super) fn navigate(
        &mut self,
        dest: Destination,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let compact = self.was_compact;
        self.store.update(cx, |s, cx| {
            if compact {
                s.left_dock_open = false;
                s.right_dock_open = false;
            }
            s.needs_project_picker = false;
            s.bottom_dock_maximized = false;
            s.context_menu_run = None;
            s.daemon_popover_open = false;
            cx.notify();
        });
        if dest == Destination::Section(FactorySection::Inbox) {
            self.show_inbox(None, window, cx);
            return;
        }
        window.focus(&self.focus, cx);
        self.store.update(cx, |s, cx| {
            match dest {
                Destination::Section(sec) => s.open_factory_tab(sec),
                Destination::AllRuns => {
                    s.work_subtab = WorkSubtab::Runs;
                    s.work_status_filter = None;
                    s.open_factory_tab(FactorySection::Work);
                }
                Destination::Delivery => {
                    if s.work_subtab == WorkSubtab::Runs {
                        s.work_subtab = WorkSubtab::MergeQueue;
                    }
                    s.open_factory_tab(FactorySection::Work);
                }
                Destination::Studio => {
                    let current = s
                        .active_run()
                        .and_then(|r| s.workflows.iter().find(|wf| wf.name == r.workflow));
                    let target = current.or_else(|| {
                        if s.workflows.len() == 1 {
                            s.workflows.first()
                        } else {
                            None
                        }
                    });
                    if let Some(wf) = target {
                        s.open_workflow_tab(wf.name.clone());
                    } else {
                        s.open_factory_tab(FactorySection::Workflows);
                    }
                }
            }
            cx.notify();
        });
        self.connection
            .update(cx, |c, cx| c.sync_active_session_data(cx));
    }

    pub(super) fn nav_button(
        &self,
        dest: Destination,
        icon: Icon,
        label: &'static str,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let s = self.store.read(cx);
        let t = &s.theme;
        let active = selected_destination(s) == Some(dest);
        let new_run = dest == Destination::Section(FactorySection::StartRun);
        let pending = if dest == Destination::Section(FactorySection::Inbox) {
            s.pending_decision_count()
        } else {
            0
        };
        let id = format!("nav-{}", label.to_lowercase().replace(' ', "-"));
        let label = if new_run && s.start_correction.is_some() {
            "Continue correction"
        } else {
            label
        };
        div()
            .id(SharedString::from(id.clone()))
            .role(gpui::Role::Button)
            .aria_label(label)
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
            .when(new_run && s.start_correction.is_none(), |btn| {
                btn.child(key("N", t))
            })
            .when(pending > 0, |btn| {
                btn.child(badge(
                    pending.to_string(),
                    t.tone_warning_fg(),
                    t.tone_warning_bg(),
                    t,
                ))
            })
            .on_click(cx.listener(move |this, _, window, cx| this.navigate(dest, window, cx)))
    }

    pub(super) fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        let was_hidden = std::mem::take(&mut self.focus_mode);
        self.store.update(cx, |s, cx| {
            s.left_dock_open = was_hidden || !s.left_dock_open;
            if self.was_compact && s.left_dock_open {
                s.right_dock_open = false;
            }
            s.persist_geometry();
            cx.notify();
        });
    }

    pub(super) fn toggle_agent(&mut self, cx: &mut Context<Self>) {
        let was_hidden = std::mem::take(&mut self.focus_mode);
        self.store.update(cx, |s, cx| {
            s.right_dock_open = was_hidden || !s.right_dock_open;
            if self.was_compact && s.right_dock_open {
                s.left_dock_open = false;
            }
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
            .when(!shown && s.can_open_start_form(), |r| {
                r.child(
                    icon_button("titlebar-new", "New run", Icon::Plus, false, t).on_click(
                        cx.listener(|this, _, w, cx| {
                            this.navigate(Destination::Section(FactorySection::StartRun), w, cx)
                        }),
                    ),
                )
            })
            .when(!shown, |r| {
                r.child(
                    icon_button(
                        "titlebar-inbox",
                        "Inbox",
                        Icon::Inbox,
                        s.pending_decision_count() > 0,
                        t,
                    )
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.navigate(Destination::Section(FactorySection::Inbox), w, cx)
                    })),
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
            .when(!narrow, |r| {
                r.child(
                    icon_button("titlebar-settings", "Settings", Icon::Settings, false, t)
                        .on_click(cx.listener(|this, _, w, cx| {
                            this.navigate(Destination::Section(FactorySection::Settings), w, cx)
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
        let (color, label) = match s.connection_state {
            ConnectionState::Connected => (
                t.tone_success_fg(),
                s.latency_ms
                    .map_or_else(|| daemon.clone(), |ms| format!("{daemon} · {ms} ms")),
            ),
            ConnectionState::Preview => (t.tone_success_fg(), "Local preview".into()),
            ConnectionState::Connecting => (t.tone_info_fg(), format!("{daemon} · Connecting…")),
            ConnectionState::Disconnected(_) => {
                (t.tone_danger_fg(), format!("{daemon} · Disconnected"))
            }
        };
        let zoom = t.zoom_percent_label();
        let active = s.active_run();
        let current = s.active_session().and_then(|session| session.active_tab());
        let inbox = selected_destination(s) == Some(Destination::Section(FactorySection::Inbox));
        let file = current.is_some_and(|tab| matches!(tab.kind, TabKind::File { .. }));
        let bar = div()
            .flex()
            .items_center()
            .flex_shrink_0()
            .gap(t.scaled(14.))
            .px(t.scaled(15.))
            .h(t.scaled(STATUS_BAR_HEIGHT_PX))
            .bg(t.surface_subtle())
            .border_t_1()
            .border_color(t.border_subtle())
            .text_size(t.scaled(12.))
            .text_color(t.ink_muted())
            .overflow_hidden()
            .whitespace_nowrap()
            .child(
                div()
                    .id("titlebar-daemon-chip")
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
                        .min_w_0()
                        .truncate()
                        .text_color(if n.is_error {
                            t.tone_danger_fg()
                        } else {
                            t.ink_body()
                        })
                        .child(n.message.clone()),
                )
            })
            .when_some(
                active.filter(|_| s.status_notice.is_none() && !self.was_compact),
                |row, run| {
                    row.when_some(run.branch.clone(), |r, b| {
                        r.child(div().min_w_0().truncate().child(b))
                    })
                    .child(format!(
                        "Revision {} · {} weighted tokens",
                        run.revision, run.usage.weighted_tokens
                    ))
                },
            )
            .child(div().flex_1())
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
            .when(active.is_some(), |row| {
                row.child(
                    div()
                        .id("status-agent")
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(t.scaled(5.))
                        .child(Icon::Activity.draw(t, 14., t.ink_body()))
                        .child("Agent")
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_agent(cx))),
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
