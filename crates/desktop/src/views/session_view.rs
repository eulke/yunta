//! Right Agent Dock: virtualized variable-height `list` voice stream, collapsible
//! tool-call rows, `worker_lost` recovery banner, and persistent Steer Composer.
//!
//! Renders agent prose at `13px/20px` and left-aligned operator steer turns with
//! a `2px` accent bar (never chat bubbles), scaling smoothly to 10,000+ entries.

use std::rc::Rc;

use gpui::{
    div, list, prelude::*, px, Context, Entity, FocusHandle, Focusable, ListAlignment, ListState,
    MouseButton, Render, SharedString, Window,
};
use yunta_domain::event::RunStatus;
use yunta_protocol::methods::Method;

use crate::connection::DaemonConnection;
use crate::theme::{mono_font_family, DesktopTheme};
use crate::views::text_input::{TextInput, TextInputEvent};
use crate::workspace::{DesktopStore, FocusedPane, VoiceEntry, VoiceEntryKind};
use yunta_render::voice::Group;

/// Agent dock header height in logical pixels (`32px`).
const AGENT_HEADER_PX: f32 = 32.0;

/// Overdraw buffer in logical pixels for virtualized variable-height voice rows (`320px`).
const VOICE_LIST_OVERDRAW_PX: f32 = 320.0;

/// Keep the original indices for actions while the virtual list hides folded calls.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DockRow {
    Entry {
        index: usize,
        sequence: u64,
        expanded: bool,
        length: usize,
    },
    Group {
        index: usize,
        stats: Group,
        open: bool,
    },
}

fn dock_rows(stream: &[VoiceEntry]) -> Vec<DockRow> {
    let mut rows = Vec::with_capacity(stream.len());
    let mut start = 0;
    while let Some(first) = stream.get(start) {
        let mut end = start + 1;
        if let Some(cursor) = &first.cursor {
            while stream
                .get(end)
                .and_then(|row| row.cursor.as_ref())
                .is_some_and(|c| cursor.groups_with(c))
            {
                end += 1;
            }
        }
        let Some(group) = stream.get(start..end) else {
            break;
        };
        if group.len() > 1 {
            let mut stats = Group::default();
            for row in group {
                if let VoiceEntryKind::ToolCall { status, .. } = &row.kind {
                    stats.add(status);
                }
            }
            let open = first.group_open.unwrap_or_else(|| {
                stats.count < 3
                    || stats.running + stats.failed + stats.incomplete > 0
                    || group.iter().any(|row| row.expanded)
            });
            rows.push(DockRow::Group {
                index: start,
                stats,
                open,
            });
            if !open {
                start = end;
                continue;
            }
        }
        for (offset, row) in group.iter().enumerate() {
            rows.push(DockRow::Entry {
                index: start + offset,
                sequence: row.cursor.as_ref().map_or(row.seq, |c| c.sequence()),
                expanded: row.expanded,
                length: row.text.len(),
            });
        }
        start = end;
    }
    rows
}

/// GPUI view driving the right-hand Agent Voice Stream and persistent Steer Composer.
pub struct AgentDockView {
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    composer: Entity<TextInput>,
    list_state: ListState,
    focus: FocusHandle,
    synced_session_id: String,
    synced_run_id: Option<String>,
    synced_rows: Rc<Vec<DockRow>>,
}

impl Focusable for AgentDockView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl AgentDockView {
    /// Creates an [`AgentDockView`] bound to shared `store` and `connection`.
    pub fn new(
        store: Entity<DesktopStore>,
        connection: Entity<DaemonConnection>,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_theme = store.read(cx).theme;
        let initial_session = store.read(cx).active_session_id.clone();
        let initial_draft = store
            .read(cx)
            .active_session()
            .map(|s| s.steer_draft.clone())
            .unwrap_or_default();

        let composer = cx.new(|cx| {
            let mut input = TextInput::new(
                "Steer active session (Enter to send, Shift+Enter for newline)...",
                true,
                initial_theme,
                cx,
            );
            input.set_text(initial_draft, cx);
            input
        });

        let store_for_input = store.clone();
        let conn_for_input = connection.clone();
        cx.subscribe(&composer, move |_, _, event, cx| match event {
            TextInputEvent::Changed(text) => {
                store_for_input.update(cx, |s, cx| {
                    s.set_steer_draft(text.clone());
                    if text.is_empty() {
                        cx.notify();
                    }
                });
            }
            TextInputEvent::Submitted(text) => {
                let (run_id, can_steer) = {
                    let s = store_for_input.read(cx);
                    let run = s.active_run();
                    let writable = run.is_some_and(|r| {
                        s.can_control_run(&r.id)
                            && s.live_agent(r).is_some()
                            && !matches!(r.status, RunStatus::Finished | RunStatus::Closed)
                    });
                    (run.map(|r| r.id.clone()), writable)
                };
                if can_steer {
                    if let Some(rid) = run_id {
                        let trimmed = text.trim().to_string();
                        if !trimmed.is_empty() {
                            conn_for_input.update(cx, |c, cx| c.steer_session(rid, trimmed, cx));
                        }
                    }
                }
            }
            TextInputEvent::Cancelled | TextInputEvent::Left(_) => {}
        })
        .detach();

        cx.observe(&store, |this, store, cx| {
            let (theme, session_id, draft, disabled, placeholder) = {
                let s = store.read(cx);
                let run = s.active_run();
                let is_readonly =
                    run.map_or_else(|| s.is_read_only(), |r| !s.can_control_run(&r.id));
                let finished = run
                    .is_some_and(|r| matches!(r.status, RunStatus::Finished | RunStatus::Closed));
                let no_target = run.and_then(|r| s.live_agent(r)).is_none();
                let placeholder = if is_readonly {
                    "Read-only access: steering is disabled".to_string()
                } else if run.is_none() {
                    "Select an active session to steer...".to_string()
                } else if finished {
                    "Session finished".to_string()
                } else if no_target {
                    "Select a live agent in the run map".to_string()
                } else {
                    "Steer active session (Enter to send, Shift+Enter for newline)...".to_string()
                };
                let draft = s
                    .active_session()
                    .map(|sess| sess.steer_draft.clone())
                    .unwrap_or_default();
                let disabled = is_readonly || ((no_target || finished) && draft.is_empty());
                (
                    s.theme,
                    s.active_session_id.clone(),
                    draft,
                    disabled,
                    placeholder,
                )
            };
            let switched = this.synced_session_id != session_id;
            if switched {
                this.synced_session_id = session_id;
            }
            this.composer.update(cx, |input, cx| {
                input.set_theme(theme);
                input.set_disabled(disabled, Some(placeholder));
                if switched {
                    input.reset_text(draft, cx);
                } else if input.text() != draft {
                    input.set_text(draft, cx);
                }
            });
            cx.notify();
        })
        .detach();

        Self {
            store,
            connection,
            composer,
            list_state: ListState::new(0, ListAlignment::Bottom, px(VOICE_LIST_OVERDRAW_PX)),
            focus: cx.focus_handle(),
            synced_session_id: initial_session,
            synced_run_id: None,
            synced_rows: Rc::default(),
        }
    }

    /// Focuses the steer composer input (`Cmd+L`).
    pub fn focus_composer(&self, window: &mut Window, cx: &mut Context<Self>) {
        let handle = self.composer.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        self.store.update(cx, |s, cx| {
            s.focused_pane = FocusedPane::Agent;
            cx.notify();
        });
    }
}

impl Render for AgentDockView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (theme, active_run, rows, is_focused_pane, is_readonly) = {
            let s = self.store.read(cx);
            let run = s.active_run().cloned();
            let rows = run
                .as_ref()
                .and_then(|r| s.voice_streams.get(&r.id))
                .map(|stream| dock_rows(stream))
                .unwrap_or_default();
            (
                s.theme,
                run,
                Rc::new(rows),
                s.focused_pane == FocusedPane::Agent,
                s.active_run()
                    .map_or_else(|| s.is_read_only(), |r| !s.can_control_run(&r.id)),
            )
        };
        let entries_count = rows.len();
        let active_agent = active_run
            .as_ref()
            .and_then(|r| self.store.read(cx).live_agent(r));
        let can_control = active_agent.is_some()
            && !is_readonly
            && active_run
                .as_ref()
                .is_some_and(|r| !matches!(r.status, RunStatus::Finished | RunStatus::Closed));

        let next_run_id = active_run.as_ref().map(|r| r.id.as_str().to_string());
        if self.synced_run_id != next_run_id {
            self.list_state.reset(entries_count);
            self.synced_run_id = next_run_id;
        } else {
            // Outcomes can resize a disclosure above the tail.
            let common = self.synced_rows.len().min(entries_count);
            for (i, (before, after)) in self.synced_rows.iter().zip(rows.iter()).enumerate() {
                if before != after {
                    self.list_state.splice(i..i + 1, 1);
                }
            }
            if entries_count != self.synced_rows.len() {
                self.list_state
                    .splice(common..self.synced_rows.len(), entries_count - common);
            }
        }
        self.synced_rows = Rc::clone(&rows);

        let header_title = active_agent.map_or_else(
            || "Live".into(),
            |a| format!("{} · visit {}", a.node, a.visit),
        );
        let model_caption =
            active_agent.map_or_else(|| "No agent selected".into(), |a| a.model.clone());

        let conn_interrupt = self.connection.clone();
        let run_for_interrupt = active_run.as_ref().map(|r| r.id.clone());

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(theme.scaled(AGENT_HEADER_PX))
            .px(theme.space(surco_tokens::Space::Md))
            .bg(theme.surface_subtle())
            .border_b_1()
            .border_color(theme.border_subtle())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(surco_tokens::Space::Sm))
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.scaled(12.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(if is_focused_pane {
                                theme.ink_primary()
                            } else {
                                theme.ink_body()
                            })
                            .child(SharedString::from(header_title)),
                    )
                    .child(
                        div()
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(model_caption)),
                    ),
            )
            .child(
                div()
                    .id("agent-interrupt-btn")
                    .when(can_control, |el| el.cursor_pointer())
                    .px(theme.space(surco_tokens::Space::Sm))
                    .py(theme.space(surco_tokens::Space::Xxs))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                    .when(can_control, |el| {
                        el.hover(|s| s.bg(theme.control_highlight()))
                    })
                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                    .text_color(if can_control {
                        theme.ink_muted()
                    } else {
                        theme.ink_disabled()
                    })
                    .child("Interrupt")
                    .on_click(move |_, _, cx| {
                        if !can_control {
                            return;
                        }
                        if let Some(ref rid) = run_for_interrupt {
                            conn_interrupt.update(cx, |c, cx| c.interrupt_session(rid.clone(), cx));
                        }
                    }),
            );

        let worker_recovery_banner = active_run.as_ref().and_then(|run| {
            let rec = run.worker_recovery.as_ref()?;
            let conn_resume = self.connection.clone();
            let rid = run.id.clone();
            Some(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme.space(surco_tokens::Space::Xs))
                    .px(theme.space(surco_tokens::Space::Md))
                    .py(theme.space(surco_tokens::Space::Sm))
                    .bg(theme.tone_danger_bg())
                    .border_b_1()
                    .border_color(theme.border_subtle())
                    .child(
                        div()
                            .text_size(theme.scaled(12.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.tone_danger_fg())
                            .child(SharedString::from(format!(
                                "! Worker `{}` lost; checkpoint `{}` ready",
                                rec.lost_worker, rec.checkpoint_digest
                            ))),
                    )
                    .child(
                        div()
                            .id("agent-worker-resume-btn")
                            .when(!is_readonly, |el| el.cursor_pointer())
                            .px(theme.space(surco_tokens::Space::Sm))
                            .py(theme.space(surco_tokens::Space::Xs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .bg(theme.surface_base())
                            .border_1()
                            .border_color(theme.border_default())
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(if is_readonly {
                                theme.ink_disabled()
                            } else {
                                theme.ink_primary()
                            })
                            .child("Resume from checkpoint")
                            .when(!is_readonly, |el| {
                                el.on_click(move |_, _, cx| {
                                    conn_resume.update(cx, |c, cx| {
                                        c.run_lifecycle_action(Method::RunResume, rid.clone(), cx);
                                    });
                                })
                            }),
                    ),
            )
        });

        let stream_body: gpui::AnyElement = if let Some(ref run) = active_run {
            let run_id = run.id.clone();
            if entries_count == 0 {
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .px(theme.space(surco_tokens::Space::Md))
                    .text_size(theme.scaled(12.0))
                    .text_color(theme.ink_muted())
                    .child("Listening for live agent voice and tool calls...")
                    .into_any_element()
            } else {
                let store_for_list = self.store.clone();
                list(self.list_state.clone(), move |idx, _, cx| {
                    let s = store_for_list.read(cx);
                    let list_theme = s.theme;
                    let entries = s
                        .voice_streams
                        .get(&run_id)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    match rows.get(idx).copied() {
                        Some(DockRow::Entry { index, .. }) => entries.get(index).map_or_else(
                            || div().into_any_element(),
                            |entry| {
                                render_voice_row(
                                    index,
                                    entry,
                                    &run_id,
                                    &list_theme,
                                    store_for_list.clone(),
                                    cx,
                                )
                            },
                        ),
                        Some(DockRow::Group { index, stats, open }) => {
                            let rid = run_id.clone();
                            let store = store_for_list.clone();
                            div()
                                .id(("voice-group", index))
                                .cursor_pointer()
                                .px(list_theme.space(surco_tokens::Space::Md))
                                .py(list_theme.space(surco_tokens::Space::Sm))
                                .text_size(list_theme.scaled(12.))
                                .text_color(if stats.failed > 0 {
                                    list_theme.tone_danger_fg()
                                } else {
                                    list_theme.ink_muted()
                                })
                                .hover(|s| s.bg(list_theme.surface_raised()))
                                .on_click(move |_, _, cx| {
                                    store.update(cx, |s, cx| {
                                        if let Some(first) = s
                                            .voice_streams
                                            .get_mut(&rid)
                                            .and_then(|stream| stream.get_mut(index))
                                        {
                                            first.group_open = Some(!open);
                                            cx.notify();
                                        }
                                    });
                                })
                                .child(format!(
                                    "{}  {}",
                                    if open { "▾" } else { "▸" },
                                    stats.summary()
                                ))
                                .into_any_element()
                        }
                        None => div().into_any_element(),
                    }
                })
                .flex_1()
                .w_full()
                .into_any_element()
            }
        } else {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .px(theme.space(surco_tokens::Space::Md))
                .text_size(theme.scaled(12.0))
                .text_color(theme.ink_muted())
                .child("Select a run session to view its live agent stream.")
                .into_any_element()
        };

        let conn_send = self.connection.clone();
        let composer_for_send = self.composer.clone();
        let store_for_send = self.store.clone();

        let footer = div()
            .flex()
            .flex_col()
            .gap(theme.space(surco_tokens::Space::Sm))
            .p(theme.space(surco_tokens::Space::Md))
            .bg(theme.surface_subtle())
            .border_t_1()
            .border_color(theme.border_subtle())
            .child(self.composer.clone())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .h(theme.scaled(24.0))
                    .child(
                        div()
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_muted())
                            .child(if is_readonly {
                                "Read-only observer mode"
                            } else if !can_control
                                && self
                                    .store
                                    .read(cx)
                                    .active_session()
                                    .is_some_and(|s| !s.steer_draft.is_empty())
                            {
                                "Agent unavailable · copy or clear draft"
                            } else if !can_control {
                                "Steering inactive"
                            } else {
                                "Draft preserved across switches"
                            }),
                    )
                    .child(
                        div()
                            .id("agent-steer-send-btn")
                            .when(can_control, |el| el.cursor_pointer())
                            .px(theme.space(surco_tokens::Space::Md))
                            .py(theme.space(surco_tokens::Space::Xs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .bg(if can_control {
                                theme.control_primary_bg()
                            } else {
                                theme.surface_base()
                            })
                            .when(can_control, |el| {
                                el.hover(|s| s.bg(theme.control_primary_highlight()))
                            })
                            .text_size(theme.scaled(12.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(if can_control {
                                theme.control_primary_ink()
                            } else {
                                theme.ink_disabled()
                            })
                            .child("Send")
                            .on_click(move |_, _, cx| {
                                if !can_control {
                                    return;
                                }
                                let run_id =
                                    store_for_send.read(cx).active_run().map(|r| r.id.clone());
                                let draft = composer_for_send.read(cx).text().trim().to_string();
                                if let Some(rid) = run_id {
                                    if !draft.is_empty() {
                                        conn_send.update(cx, |c, cx| {
                                            c.steer_session(rid, draft, cx);
                                        });
                                    }
                                }
                            }),
                    ),
            );

        div()
            .id("agent-dock-root")
            .track_focus(&self.focus)
            .flex()
            .flex_col()
            .size_full()
            .bg(theme.surface_subtle())
            .border_l_1()
            .border_color(theme.border_subtle())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.store.update(cx, |s, cx| {
                        s.focused_pane = FocusedPane::Agent;
                        cx.notify();
                    });
                }),
            )
            .child(header)
            .children(worker_recovery_banner)
            .child(stream_body)
            .child(footer)
    }
}

fn render_voice_row(
    idx: usize,
    entry: &crate::workspace::VoiceEntry,
    run_id: &yunta_domain::id::RunId,
    theme: &DesktopTheme,
    store: Entity<DesktopStore>,
    cx: &gpui::App,
) -> gpui::AnyElement {
    let source = entry.source.as_ref().map(|id| {
        store
            .read(cx)
            .runs
            .iter()
            .find(|r| &r.id == run_id)
            .and_then(|r| r.sessions.iter().find(|a| &a.id == id))
            .map_or_else(
                || id.to_string(),
                |a| format!("{} · visit {}", a.node, a.visit),
            )
    });
    match &entry.kind {
        VoiceEntryKind::AgentProse => div()
            .px(theme.space(surco_tokens::Space::Md))
            .py(theme.space(surco_tokens::Space::Sm))
            .text_size(theme.scaled(13.0))
            .line_height(theme.code_line_px())
            .text_color(theme.ink_body())
            .children(source.map(|label| {
                div()
                    .text_size(theme.scaled(11.))
                    .text_color(theme.ink_muted())
                    .child(label)
            }))
            .child(SharedString::from(entry.text.clone()))
            .into_any_element(),
        VoiceEntryKind::OperatorSteer => div()
            .mx(theme.space(surco_tokens::Space::Md))
            .my(theme.space(surco_tokens::Space::Xs))
            .pl(theme.space(surco_tokens::Space::Sm))
            .border_l_2()
            .border_color(theme.control_selected_border())
            .flex()
            .flex_col()
            .gap(theme.space(surco_tokens::Space::Xxs))
            .child(
                div()
                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.ink_muted())
                    .child("You"),
            )
            .child(
                div()
                    .text_size(theme.scaled(13.0))
                    .text_color(theme.ink_primary())
                    .child(SharedString::from(entry.text.clone())),
            )
            .into_any_element(),
        VoiceEntryKind::ToolCall {
            tool,
            argument,
            status,
            duration,
            output,
        } => {
            let rid = run_id.clone();
            let expanded = entry.expanded;
            let caret = if expanded { "▾" } else { "▸" };
            let mut container = div()
                .w_full()
                .min_w_0()
                .px(theme.space(surco_tokens::Space::Md))
                .py(theme.space(surco_tokens::Space::Xxs))
                .flex()
                .flex_col()
                .child(
                    div()
                        .id(("voice-tool-row", idx))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .min_h(theme.scaled(28.0))
                        .px(theme.space(surco_tokens::Space::Sm))
                        .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                        .hover(|s| s.bg(theme.surface_raised()))
                        .on_click(move |_, _, cx| {
                            store.update(cx, |s, cx| {
                                s.toggle_voice_tool_expanded(&rid, idx);
                                cx.notify();
                            });
                        })
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(theme.space(surco_tokens::Space::Sm))
                                .overflow_hidden()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                        .text_color(theme.ink_muted())
                                        .child(caret),
                                )
                                .child(
                                    div()
                                        .text_size(theme.scaled(12.0))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.ink_primary())
                                        .min_w_0()
                                        .truncate()
                                        .child(SharedString::from(tool.clone())),
                                )
                                .child(
                                    div()
                                        .font_family(mono_font_family())
                                        .text_size(theme.mono_compact_px())
                                        .text_color(theme.ink_muted())
                                        .min_w_0()
                                        .truncate()
                                        .child(SharedString::from(argument.clone())),
                                ),
                        )
                        .child(
                            div()
                                .font_family(mono_font_family())
                                .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                .text_color(match status.as_str() {
                                    "failed" => theme.tone_danger_fg(),
                                    "finished" => theme.tone_success_fg(),
                                    _ => theme.ink_muted(),
                                })
                                .flex_shrink_0()
                                .ml(theme.space(surco_tokens::Space::Sm))
                                .child(SharedString::from(duration.as_ref().map_or_else(
                                    || status.clone(),
                                    |time| format!("{status} · {time}"),
                                ))),
                        ),
                );
            if expanded {
                container = container.child(
                    div()
                        .mt(theme.space(surco_tokens::Space::Xxs))
                        .ml(theme.space(surco_tokens::Space::Md))
                        .p(theme.space(surco_tokens::Space::Sm))
                        .bg(theme.surface_base())
                        .border_l_1()
                        .border_color(theme.border_subtle())
                        .font_family(mono_font_family())
                        .text_size(theme.mono_compact_px())
                        .text_color(theme.ink_muted())
                        .child(SharedString::from(output.clone())),
                );
            }
            container.into_any_element()
        }
        VoiceEntryKind::SystemNotice => div()
            .px(theme.space(surco_tokens::Space::Md))
            .py(theme.space(surco_tokens::Space::Xs))
            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
            .text_color(theme.ink_muted())
            .child(SharedString::from(entry.text.clone()))
            .into_any_element(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::id::{RunId, SessionId};
    use yunta_protocol::views::{ToolCallView, VoiceMessage};

    /// Reached by: `crates/desktop/src/workspace.rs`, `crates/render/src/voice.rs`
    #[test]
    fn successful_groups_fold_without_hiding_an_open_result_or_mixing_turns() {
        let mut calls: Vec<_> = (1..=4)
            .map(|seq| {
                VoiceEntry::from_protocol(VoiceMessage {
                    run_id: RunId::example(),
                    session_id: SessionId::example(),
                    seq,
                    turn: Some(if seq == 4 { 2 } else { 1 }),
                    kind: "tool_finished".into(),
                    text: "Read".into(),
                    tool_call: Some(Box::new(ToolCallView {
                        id: seq,
                        name: "Read".into(),
                        arguments: Some(r#"{"file_path":"src/title.txt"}"#.into()),
                        ..Default::default()
                    })),
                })
            })
            .collect();
        assert!(matches!(
            dock_rows(&calls).as_slice(),
            [
                DockRow::Group { open: false, .. },
                DockRow::Entry { index: 3, .. }
            ]
        ));
        if let Some(first) = calls.first_mut() {
            assert!(
                matches!(&first.kind,VoiceEntryKind::ToolCall{argument,..} if argument=="src/title.txt")
            );
            first.expanded = true;
        }
        assert_eq!(dock_rows(&calls).len(), 5);
    }
}
