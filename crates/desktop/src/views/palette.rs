//! Raycast-grade `Cmd+K` continuity switcher (`680x460` floating palette).
//!
//! Features immediate search input auto-focus, live `nucleo-matcher` fuzzy
//! ranking with highlighted matched characters, a 60/40 split showing a live
//! right-hand preview pane (session lines, decision summary, or file excerpt),
//! and a nested Action Panel toggled by pressing `Cmd+K` again while open.

use gpui::{
    div, prelude::*, px, Context, Entity, FocusHandle, Focusable, KeyDownEvent, MouseButton,
    Render, SharedString, Window,
};

use crate::actions::PRIMARY_MOD_LABEL;
use crate::connection::DaemonConnection;
use crate::theme::mono_font_family;
use crate::views::text_input::{TextInput, TextInputEvent};
use crate::workspace::{
    DesktopStore, OperationalState, PaletteCommand, PaletteItem, PaletteTarget,
};

/// Palette overlay width in logical pixels (`680px`).
const PALETTE_WIDTH_PX: f32 = 680.0;

/// Palette overlay height in logical pixels (`460px`).
const PALETTE_HEIGHT_PX: f32 = 460.0;

/// Maximum visible list rows rendered inside the palette list viewport (`12`).
const MAX_VISIBLE_PALETTE_ROWS: usize = 12;

/// Callback invoked when the user triggers tear-off from the palette or Action Panel.
type TearOffCallback = std::rc::Rc<dyn Fn(&mut gpui::App)>;

/// GPUI entity driving the `Cmd+K` Raycast-style continuity switcher.
pub struct PaletteOverlay {
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    input: Entity<TextInput>,
    focus: FocusHandle,
    on_tear_off: TearOffCallback,
}

impl Focusable for PaletteOverlay {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl PaletteOverlay {
    /// Creates a new [`PaletteOverlay`] observing `store`.
    pub fn new(
        store: Entity<DesktopStore>,
        connection: Entity<DaemonConnection>,
        on_tear_off: impl Fn(&mut gpui::App) + 'static,
        cx: &mut Context<Self>,
    ) -> Self {
        let theme = store.read(cx).theme;
        let input = cx.new(|cx| {
            TextInput::new(
                "Switch session, open decision, jump to file, or run command...",
                false,
                theme,
                cx,
            )
        });

        let store_for_input = store.clone();
        cx.subscribe(&input, move |this, _, event, cx| match event {
            TextInputEvent::Changed(q) => {
                store_for_input.update(cx, |s, cx| {
                    s.palette_query = q.clone();
                    s.palette_selected_index = 0;
                    cx.notify();
                });
            }
            TextInputEvent::Submitted(_) => {
                this.activate_selected(None, cx);
            }
            TextInputEvent::Cancelled => {
                store_for_input.update(cx, |s, cx| {
                    if s.palette_actions_open {
                        s.palette_actions_open = false;
                    } else {
                        s.palette_open = false;
                    }
                    cx.notify();
                });
            }
        })
        .detach();

        cx.observe(&store, |this, store, cx| {
            let theme = store.read(cx).theme;
            this.input.update(cx, |inp, _| inp.set_theme(theme));
            cx.notify();
        })
        .detach();

        Self {
            store,
            connection,
            input,
            focus: cx.focus_handle(),
            on_tear_off: std::rc::Rc::new(on_tear_off),
        }
    }

    /// Opens the palette and immediately auto-focuses the search input.
    pub fn open_and_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.palette_open = true;
            s.palette_actions_open = false;
            s.palette_query.clear();
            s.palette_selected_index = 0;
            cx.notify();
        });
        self.input.update(cx, |inp, cx| inp.clear(cx));
        let handle = self.input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    /// Executes the currently highlighted palette item and closes the palette.
    pub fn activate_selected(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let items = {
            let s = self.store.read(cx);
            s.search_palette(&s.palette_query)
        };
        let idx = self.store.read(cx).palette_selected_index;
        let Some(selected) = items.get(idx).cloned() else {
            return;
        };
        self.execute_item(selected, window, cx);
    }

    fn execute_item(
        &mut self,
        item: PaletteItem,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let appearance = window
            .as_ref()
            .map(|w| w.appearance())
            .unwrap_or_else(|| self.store.read(cx).last_appearance);
        match item.target {
            PaletteTarget::SwitchSession(session_id) => {
                self.store.update(cx, |s, cx| {
                    s.switch_session(&session_id);
                    s.palette_open = false;
                    s.palette_actions_open = false;
                    cx.notify();
                });
                self.connection
                    .update(cx, |c, cx| c.sync_active_session_data(cx));
            }
            PaletteTarget::OpenDecision {
                run_id,
                decision_id,
            } => {
                self.store.update(cx, |s, cx| {
                    s.open_decision_tab(&run_id, &decision_id);
                    s.palette_open = false;
                    s.palette_actions_open = false;
                    cx.notify();
                });
                self.connection.update(cx, |c, cx| {
                    c.watch_run(run_id.clone(), cx);
                    c.load_decision(run_id, decision_id, cx);
                });
            }
            PaletteTarget::OpenFactoryView(section) => {
                self.store.update(cx, |s, cx| {
                    s.open_factory_tab(section);
                    s.palette_open = false;
                    s.palette_actions_open = false;
                    cx.notify();
                });
                self.connection
                    .update(cx, |c, cx| c.hydrate_factory_section(section, cx));
            }
            PaletteTarget::OpenFile(path) => {
                self.store.update(cx, |s, cx| {
                    s.open_file_tab(path, Some(1));
                    s.palette_open = false;
                    s.palette_actions_open = false;
                    cx.notify();
                });
            }
            PaletteTarget::OpenWorkflow(name) => {
                let needs_load = !self.store.read(cx).workflow_editors.contains_key(&name);
                self.store.update(cx, |s, cx| {
                    s.open_workflow_tab(name.clone());
                    s.palette_open = false;
                    s.palette_actions_open = false;
                    cx.notify();
                });
                if needs_load {
                    self.connection
                        .update(cx, |c, cx| c.load_workflow_source(name, cx));
                }
            }
            PaletteTarget::RunCommand(cmd) => {
                self.store.update(cx, |s, cx| {
                    s.palette_open = false;
                    s.palette_actions_open = false;
                    match cmd {
                        PaletteCommand::ToggleLeftDock => {
                            s.left_dock_open = !s.left_dock_open;
                            s.persist_geometry();
                        }
                        PaletteCommand::ToggleRightDock => {
                            s.right_dock_open = !s.right_dock_open;
                            s.persist_geometry();
                        }
                        PaletteCommand::ToggleTerminal => {
                            s.bottom_dock_open = !s.bottom_dock_open;
                            s.persist_geometry();
                        }
                        PaletteCommand::ToggleTearOff => {}
                        PaletteCommand::SplitRight => {
                            s.toggle_split_right();
                        }
                        PaletteCommand::CycleTheme => {
                            s.cycle_theme(appearance);
                        }
                        PaletteCommand::RefreshDaemon => {}
                        PaletteCommand::ResetZoom => {
                            s.theme.reset_zoom();
                            s.persist_geometry();
                        }
                        PaletteCommand::SetStateNormal => {
                            s.operational_state = OperationalState::Normal;
                        }
                        PaletteCommand::SetStateEmpty => {
                            s.operational_state = OperationalState::Empty;
                        }
                        PaletteCommand::SetStateLoading => {
                            s.operational_state = OperationalState::Loading;
                        }
                        PaletteCommand::SetStateError => {
                            s.operational_state = OperationalState::Error(
                                "Daemon unreachable: retrying connection".to_string(),
                            );
                        }
                        PaletteCommand::SetStateReadOnly => {
                            s.operational_state = OperationalState::ReadOnly(
                                "Read-only role: viewer permissions active".to_string(),
                            );
                        }
                        PaletteCommand::SetStateRound3 => {
                            s.operational_state = OperationalState::Round3(
                                "Round 3 arrived: review updated criteria before signing"
                                    .to_string(),
                            );
                        }
                        PaletteCommand::SetStatePolicyOff => {
                            s.operational_state = OperationalState::PolicyOff(
                                "Organization policy disables this telemetry surface".to_string(),
                            );
                        }
                    }
                    cx.notify();
                });
                if cmd == PaletteCommand::RefreshDaemon {
                    self.connection.update(cx, |c, cx| c.refresh_all(cx));
                }
                if cmd == PaletteCommand::ToggleTearOff {
                    let cb = self.on_tear_off.clone();
                    cb(cx);
                }
            }
        }
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        let count = {
            let s = self.store.read(cx);
            s.search_palette(&s.palette_query).len()
        };
        match ks.key.as_str() {
            "down" => {
                if count > 0 {
                    self.store.update(cx, |s, cx| {
                        s.palette_selected_index = (s.palette_selected_index + 1) % count;
                        cx.notify();
                    });
                }
                cx.stop_propagation();
            }
            "up" => {
                if count > 0 {
                    self.store.update(cx, |s, cx| {
                        s.palette_selected_index = if s.palette_selected_index == 0 {
                            count - 1
                        } else {
                            s.palette_selected_index - 1
                        };
                        cx.notify();
                    });
                }
                cx.stop_propagation();
            }
            "enter" => {
                self.activate_selected(Some(window), cx);
                cx.stop_propagation();
            }
            "escape" => {
                self.store.update(cx, |s, cx| {
                    if s.palette_actions_open {
                        s.palette_actions_open = false;
                    } else {
                        s.palette_open = false;
                    }
                    cx.notify();
                });
                cx.stop_propagation();
            }
            _ => {}
        }
    }
}

impl Render for PaletteOverlay {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (open, query, selected_idx, actions_open, theme) = {
            let s = self.store.read(cx);
            (
                s.palette_open,
                s.palette_query.clone(),
                s.palette_selected_index,
                s.palette_actions_open,
                s.theme,
            )
        };
        if !open {
            return div().into_any_element();
        }

        let items = self.store.read(cx).search_palette(&query);
        let clamped_idx = if items.is_empty() {
            0
        } else {
            selected_idx.min(items.len() - 1)
        };
        let preview = items.get(clamped_idx).cloned();

        let mut list_col = div()
            .flex()
            .flex_col()
            .w(px(PALETTE_WIDTH_PX * 0.60))
            .h_full()
            .overflow_hidden()
            .py(px(6.0));

        if items.is_empty() {
            list_col = list_col.child(
                div()
                    .px(px(14.0))
                    .py(px(20.0))
                    .text_size(theme.scaled(12.5))
                    .text_color(theme.ink_muted())
                    .child("No matching sessions, decisions, files, or commands."),
            );
        } else {
            let start = clamped_idx.saturating_sub(MAX_VISIBLE_PALETTE_ROWS / 2);
            let visible = items
                .iter()
                .enumerate()
                .skip(start)
                .take(MAX_VISIBLE_PALETTE_ROWS);
            let mut last_group = None;
            for (idx, item) in visible {
                if last_group != Some(item.group) {
                    last_group = Some(item.group);
                    list_col = list_col.child(
                        div()
                            .px(px(12.0))
                            .pt(px(6.0))
                            .pb(px(2.0))
                            .text_size(theme.scaled(10.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.ink_muted())
                            .child(item.group.label()),
                    );
                }
                let is_sel = idx == clamped_idx;
                let item_clone = item.clone();
                list_col = list_col.child(
                    div()
                        .id(("palette-row", idx))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .h(theme.scaled(34.0))
                        .px(px(12.0))
                        .bg(if is_sel {
                            theme.control_selected()
                        } else {
                            gpui::transparent_black()
                        })
                        .hover(|s| s.bg(theme.control_highlight()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.execute_item(item_clone.clone(), Some(window), cx);
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .overflow_hidden()
                                .child(render_highlighted_title(
                                    &item.title,
                                    &item.match_indices,
                                    &theme,
                                ))
                                .child(
                                    div()
                                        .text_size(theme.scaled(11.0))
                                        .text_color(theme.ink_muted())
                                        .child(SharedString::from(item.subtitle.clone())),
                                ),
                        )
                        .child(
                            div()
                                .font_family(mono_font_family())
                                .text_size(theme.scaled(11.0))
                                .text_color(theme.ink_muted())
                                .child(SharedString::from(item.accessory.clone())),
                        ),
                );
            }
        }

        let preview_col = div()
            .flex_1()
            .h_full()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(12.0))
            .bg(theme.surface_raised())
            .border_l_1()
            .border_color(theme.border_subtle())
            .overflow_hidden()
            .child(
                div()
                    .text_size(theme.scaled(12.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.ink_primary())
                    .child(SharedString::from(
                        preview
                            .as_ref()
                            .map(|p| p.preview_title.clone())
                            .unwrap_or_else(|| "Preview".to_string()),
                    )),
            )
            .children(preview.into_iter().flat_map(|p| {
                p.preview_lines.into_iter().map(move |line| {
                    div()
                        .font_family(mono_font_family())
                        .text_size(theme.scaled(11.5))
                        .text_color(theme.ink_body())
                        .child(SharedString::from(line))
                })
            }));

        let action_panel = actions_open.then(|| {
            let on_tear = self.on_tear_off.clone();
            let store_close = self.store.clone();
            div()
                .absolute()
                .bottom(px(40.0))
                .right(px(10.0))
                .w(px(240.0))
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
                        .id("palette-action-tearoff")
                        .cursor_pointer()
                        .px(px(8.0))
                        .py(px(5.0))
                        .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                        .hover(|s| s.bg(theme.control_highlight()))
                        .text_size(theme.scaled(12.0))
                        .text_color(theme.ink_primary())
                        .child(format!(
                            "Open in Tear-Off Window  {PRIMARY_MOD_LABEL}+Shift+O"
                        ))
                        .on_click(move |_, _, cx| {
                            store_close.update(cx, |s, cx| {
                                s.palette_open = false;
                                s.palette_actions_open = false;
                                cx.notify();
                            });
                            on_tear(cx);
                        }),
                )
        });

        let store_dismiss = self.store.clone();
        div()
            .id("palette-backdrop")
            .track_focus(&self.focus)
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .justify_center()
            .items_start()
            .pt(px(96.0))
            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                store_dismiss.update(cx, |s, cx| {
                    s.palette_open = false;
                    s.palette_actions_open = false;
                    cx.notify();
                });
            })
            .on_key_down(cx.listener(Self::handle_key_down))
            .child(
                div()
                    .id("palette-card")
                    .relative()
                    .w(px(PALETTE_WIDTH_PX))
                    .h(px(PALETTE_HEIGHT_PX))
                    .flex()
                    .flex_col()
                    .rounded(theme.radius(surco_tokens::RadiusStep::Lg))
                    .bg(theme.surface_overlay())
                    .border_1()
                    .border_color(theme.border_default())
                    .shadow(theme.shadow(theme.tokens.shadows.lg))
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .p(px(10.0))
                            .border_b_1()
                            .border_color(theme.border_subtle())
                            .child(self.input.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_row()
                            .overflow_hidden()
                            .child(list_col)
                            .child(preview_col),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .h(theme.scaled(32.0))
                            .px(px(12.0))
                            .bg(theme.surface_subtle())
                            .border_t_1()
                            .border_color(theme.border_subtle())
                            .text_size(theme.scaled(11.5))
                            .text_color(theme.ink_muted())
                            .child("Continuity switcher")
                            .child(SharedString::from(format!(
                                "Open Enter  |  Actions {PRIMARY_MOD_LABEL}+K  |  Close Esc"
                            ))),
                    )
                    .children(action_panel),
            )
            .into_any_element()
    }
}

fn render_highlighted_title(
    title: &str,
    match_indices: &[u32],
    theme: &crate::theme::DesktopTheme,
) -> gpui::Div {
    if match_indices.is_empty() {
        return div()
            .text_size(theme.scaled(12.5))
            .text_color(theme.ink_primary())
            .child(SharedString::from(title.to_string()));
    }
    let mut row = div().flex().flex_row().text_size(theme.scaled(12.5));
    let mut normal = String::new();
    let mut accented = String::new();
    for (idx, ch) in title.chars().enumerate() {
        let matched = match_indices.contains(&(idx as u32));
        if matched {
            if !normal.is_empty() {
                row = row.child(
                    div()
                        .text_color(theme.ink_primary())
                        .child(SharedString::from(std::mem::take(&mut normal))),
                );
            }
            accented.push(ch);
        } else {
            if !accented.is_empty() {
                row = row.child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.tone_accent_fg())
                        .child(SharedString::from(std::mem::take(&mut accented))),
                );
            }
            normal.push(ch);
        }
    }
    if !normal.is_empty() {
        row = row.child(
            div()
                .text_color(theme.ink_primary())
                .child(SharedString::from(normal)),
        );
    }
    if !accented.is_empty() {
        row = row.child(
            div()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.tone_accent_fg())
                .child(SharedString::from(accented)),
        );
    }
    row
}
