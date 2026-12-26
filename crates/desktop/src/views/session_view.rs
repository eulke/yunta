//! Right Agent Dock: virtualized variable-height `list` voice stream, collapsible
//! tool-call rows, `worker_lost` recovery banner, and the box to write to the agent while the page
//! of the run, which has it too, is not on screen.
//!
//! Renders agent prose at `13px` under who wrote it, and left-aligned operator steer turns with
//! a `2px` accent bar (never chat bubbles), scaling smoothly to 10,000+ entries. Each entry is a
//! row of its own, and [`Talk`] draws the piece of the dashed line that goes beside it.

use std::rc::Rc;

use gpui::{
    div, list, prelude::*, px, Context, Entity, FocusHandle, Focusable, ListAlignment, ListState,
    MouseButton, Render, SharedString, Window,
};
use yunta_domain::event::RunStatus;
use yunta_protocol::methods::Method;
use yunta_protocol::views::{RunView, SessionView};
use yunta_render::relay::{conversation_of, Along, Beside, BesideEntry, Relay};

use crate::connection::DaemonConnection;
use crate::relays::{key_of, Relays};
use crate::theme::{mono_font_family, DesktopTheme};
use crate::views::components::model_figure;
use crate::views::relay::{RelayRow, Signed, Talk, HALF_GAP, INDENT};
use crate::views::talk::MessageBoxView;
use crate::workspace::{DesktopStore, FocusedPane, Recipient, VoiceEntry, VoiceEntryKind};
use yunta_render::voice::Group;

/// Agent dock header height in logical pixels (`32px`), with the figure of the agent on one line.
const AGENT_HEADER_PX: f32 = 32.0;

/// Overdraw buffer in logical pixels for virtualized variable-height voice rows (`320px`).
const VOICE_LIST_OVERDRAW_PX: f32 = 320.0;

/// Keep the original indices for actions while the virtual list hides folded calls.
#[derive(Clone, PartialEq, Eq)]
enum DockRow {
    Entry {
        index: usize,
        sequence: u64,
        expanded: bool,
        length: usize,
        /// Who wrote it, when it is an answer.
        signed: Option<Signed>,
        along: Option<Along>,
    },
    /// Another model comes in here.
    Relay {
        relay: Relay,
        along: Along,
        open: bool,
    },
    Group {
        index: usize,
        stats: Group,
        open: bool,
        along: Option<Along>,
    },
}

fn dock_rows(stream: &[VoiceEntry], sessions: &[SessionView], relays: &Relays) -> Vec<DockRow> {
    let mut rows = Vec::with_capacity(stream.len());
    let entries = stream.iter().enumerate();
    let entries = entries.filter_map(|(at, entry)| entry.of_conversation(at));
    let beside = Beside::of(sessions, &entries.collect::<Vec<_>>());
    let relay = |(relay, along): &(Relay, Along)| DockRow::Relay {
        relay: relay.clone(),
        along: *along,
        open: relays.is_open(&key_of(relay)),
    };
    let signed = |row: &VoiceEntry, beside: &BesideEntry| {
        let session = sessions
            .iter()
            .find(|it| Some(&it.id) == row.source.as_ref());
        let author = beside.author.as_ref();
        author
            .zip(session)
            .map(|(author, session)| Signed::new(&beside.role, session, author))
    };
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
        let before = beside.entry(start).into_iter().flat_map(|it| &it.relays);
        rows.extend(before.map(relay));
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
            // Closed, it is in the place of all its calls.
            let last = beside.entry(end - 1).and_then(|it| it.along);
            rows.push(DockRow::Group {
                index: start,
                stats,
                open,
                along: last.map(|last| if open { Along::Through } else { last }),
            });
            if !open {
                start = end;
                continue;
            }
        }
        for (offset, row) in group.iter().enumerate() {
            let beside = beside.entry(start + offset);
            rows.push(DockRow::Entry {
                index: start + offset,
                sequence: row.cursor.as_ref().map_or(row.seq, |c| c.sequence()),
                expanded: row.expanded,
                length: row.text.len(),
                signed: beside.and_then(|beside| signed(row, beside)),
                along: beside.and_then(|beside| beside.along),
            });
        }
        start = end;
    }
    rows.extend(beside.at_the_end.iter().map(relay));
    rows
}

/// GPUI view driving the right-hand Agent Voice Stream.
pub struct AgentDockView {
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    message_box: Entity<MessageBoxView>,
    list_state: ListState,
    focus: FocusHandle,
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
        let message_box = cx.new(|cx| MessageBoxView::new(store.clone(), connection.clone(), cx));
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        Self {
            store,
            connection,
            message_box,
            list_state: ListState::new(0, ListAlignment::Bottom, px(VOICE_LIST_OVERDRAW_PX)),
            focus: cx.focus_handle(),
            synced_run_id: None,
            synced_rows: Rc::default(),
        }
    }

    pub(crate) fn message_box(&self) -> &Entity<MessageBoxView> {
        &self.message_box
    }

    /// Whether the dock has the box to write to `run`, which its page has while it is on screen.
    fn has_box(store: &DesktopStore, run: &RunView) -> bool {
        store.takes_messages(run) && !store.main_window_shows_run(&run.id)
    }

    /// Puts the person in the box (`Cmd+L`), or in the dock when it has none.
    pub fn focus_message(&self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let writes = (store.active_run()).is_some_and(|run| Self::has_box(store, run));
        let handle = if writes {
            self.message_box.read(cx).focus_handle(cx)
        } else {
            self.focus.clone()
        };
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
                .and_then(|r| {
                    let stream = s.voice_streams.get(&r.id)?;
                    Some(dock_rows(stream, &r.sessions, &s.relays))
                })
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
        let sessions = active_run.as_ref().map(|run| run.sessions.as_slice());
        let conversation = sessions
            .zip(active_agent)
            .and_then(|(sessions, agent)| conversation_of(sessions, &agent.id));
        let model = conversation.map_or_else(
            || div().child("No agent selected").into_any_element(),
            |conversation| {
                model_figure("agent-dock-model", &conversation.head(), 16., &theme)
                    .debug_selector(|| "agent-dock-model".into())
                    .into_any_element()
            },
        );

        let conn_interrupt = self.connection.clone();
        let run_for_interrupt = active_run.as_ref().map(|r| r.id.clone());

        let header = div()
            .debug_selector(|| "agent-dock-head".into())
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .min_h(theme.scaled(AGENT_HEADER_PX))
            .px(theme.space(surco_tokens::Space::Md))
            .py(theme.space(surco_tokens::Space::Xs))
            .bg(theme.surface_subtle())
            .border_b_1()
            .border_color(theme.border_subtle())
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(theme.space(surco_tokens::Space::Sm))
                    .child(
                        div()
                            .flex_shrink_0()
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
                            .min_w_0()
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_muted())
                            .child(model),
                    ),
            )
            .child(
                div()
                    .id("agent-interrupt-btn")
                    .debug_selector(|| "agent-interrupt-btn".into())
                    .when(can_control, |el| el.cursor_pointer())
                    .flex_shrink_0()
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
                    .child(match self.store.read(cx).recipient(run) {
                        Recipient::Nobody => "No agent is live on this run.",
                        Recipient::Live(_) | Recipient::Coming(_) | Recipient::Unchosen => {
                            "Listening for live agent voice and tool calls..."
                        }
                    })
                    .into_any_element()
            } else {
                let store_for_list = self.store.clone();
                let connection = self.connection.clone();
                list(self.list_state.clone(), move |idx, _, cx| {
                    let s = store_for_list.read(cx);
                    let list_theme = s.theme;
                    let talk = Talk {
                        id: "voice",
                        letter: 13.,
                        side: list_theme.space(surco_tokens::Space::Md),
                        surface: list_theme.surface_subtle(),
                        mark: list_theme.surface_base(),
                        theme: list_theme,
                    };
                    let entries = s
                        .voice_streams
                        .get(&run_id)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    match rows.get(idx).cloned() {
                        Some(DockRow::Entry {
                            index,
                            signed,
                            along,
                            ..
                        }) => entries.get(index).map_or_else(
                            || div().into_any_element(),
                            |entry| {
                                let (air, content) = voice_row(
                                    index,
                                    entry,
                                    signed.as_ref(),
                                    &talk,
                                    &run_id,
                                    store_for_list.clone(),
                                );
                                talk.row(index, along, air, content).into_any_element()
                            },
                        ),
                        Some(DockRow::Relay { relay, along, .. }) => RelayRow {
                            talk,
                            run: run_id.clone(),
                            relay,
                            along,
                            store: store_for_list.clone(),
                            connection: connection.clone(),
                        }
                        .into_any_element(),
                        Some(DockRow::Group {
                            index,
                            stats,
                            open,
                            along,
                        }) => {
                            let rid = run_id.clone();
                            let store = store_for_list.clone();
                            let group = beside_line(&list_theme)
                                .id(("voice-group", index))
                                .cursor_pointer()
                                .py(list_theme.space(surco_tokens::Space::Xs))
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
                                ));
                            let air = list_theme.space(surco_tokens::Space::Xs);
                            talk.row(index, along, air, group).into_any_element()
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

        let written_here = active_run
            .as_ref()
            .filter(|run| Self::has_box(self.store.read(cx), run))
            .map(|run| run.id.clone());
        let message_box = written_here.map(|run| {
            self.message_box.update(cx, |view, _| view.bind(run));
            div()
                .flex_shrink_0()
                .p(theme.space(surco_tokens::Space::Md))
                .child(self.message_box.clone())
        });

        div()
            .id("agent-dock-root")
            .track_focus(&self.focus)
            .flex()
            .flex_col()
            .size_full()
            .when(message_box.is_none(), |dock| {
                dock.pb(theme.space(surco_tokens::Space::Sm))
            })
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
            .children(message_box)
    }
}

/// A row that a person presses, with its words at the indent of the conversation and its
/// background clear of the line.
fn beside_line(t: &DesktopTheme) -> gpui::Div {
    let air = t.space(surco_tokens::Space::Sm);
    div()
        .ml(t.scaled(INDENT) - air)
        .px(air)
        .rounded(t.radius(surco_tokens::RadiusStep::Xs))
}

/// What the entry `idx` shows, with the air over and under it.
fn voice_row(
    idx: usize,
    entry: &VoiceEntry,
    signed: Option<&Signed>,
    talk: &Talk,
    run_id: &yunta_domain::id::RunId,
    store: Entity<DesktopStore>,
) -> (gpui::Pixels, gpui::Div) {
    let theme = &talk.theme;
    let (half_gap, close, closest) = (
        theme.scaled(HALF_GAP),
        theme.space(surco_tokens::Space::Xs),
        theme.space(surco_tokens::Space::Xxs),
    );
    match &entry.kind {
        VoiceEntryKind::AgentProse => {
            let words = gpui::Text::new(("voice-said", idx).into(), entry.text.clone().into());
            (half_gap, talk.answer(idx, signed, words))
        }
        VoiceEntryKind::OperatorSteer => {
            let steer = div()
                .ml(theme.scaled(INDENT))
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
                );
            (close, steer)
        }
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
            let mut container = div().w_full().min_w_0().flex().flex_col().child(
                beside_line(theme)
                    .id(("voice-tool-row", idx))
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .min_h(theme.scaled(28.0))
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
                        .ml(theme.scaled(INDENT))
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
            (closest, container)
        }
        VoiceEntryKind::SystemNotice => {
            let notice = div()
                .pl(theme.scaled(INDENT))
                .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                .text_color(theme.ink_muted())
                .child(SharedString::from(entry.text.clone()));
            (close, notice)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::relays::{said, session, stand_in};
    use yunta_domain::config::KnownCli;
    use yunta_domain::id::{RunId, SessionId};
    use yunta_domain::session_model::RelayCause;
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
                    stand_in: None,
                })
            })
            .collect();
        assert!(matches!(
            dock_rows(&calls, &[], &Relays::default()).as_slice(),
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
        assert_eq!(dock_rows(&calls, &[], &Relays::default()).len(), 5);
    }

    /// The stream holds what two reviewers say as it comes. Each one keeps its own relays and its
    /// own line, past the entries of the other, and a relay nobody has spoken after is the last
    /// row.
    ///
    /// Reached by: `crates/render/src/relay.rs`
    #[test]
    fn two_conversations_keep_their_own_relays_and_lines() {
        let seat = |id, runner| session(id, "review", runner, KnownCli::Claude, "Opus 5.6");
        let mut first = seat("01ARZ3NDEKTSV4RRFFQ69G5FT1", "reviewer");
        let mut other = seat("01ARZ3NDEKTSV4RRFFQ69G5FT2", "reviewer-alt");
        let opus = stand_in(&first, "Opus 4.8", RelayCause::Flagged);
        first.earlier_stand_ins = vec![opus.clone()];
        other.stand_in = Some(opus.clone());
        let answer = |seq| vec![VoiceEntry::agent(seq, "An answer.")];
        let call = vec![VoiceEntry::tool(3, "Read", "src/lib.rs", "finished", "")];
        let stream = [
            said(&first, None, answer(1)),
            said(&first, Some(&opus), answer(2)),
            said(&other, None, answer(1)),
            said(&first, Some(&opus), call),
            said(&first, None, answer(4)),
            said(&first, Some(&opus), answer(5)),
            said(&first, None, answer(6)),
        ];
        let sessions = [first, other];
        let rows = dock_rows(&stream.concat(), &sessions, &Relays::default());
        let rows = rows.iter().map(|row| match row {
            DockRow::Entry { index, along, .. } => (format!("{index}"), *along),
            DockRow::Relay { relay, along, .. } => {
                let of = sessions.iter().position(|it| it.id == relay.session);
                (format!("relay {of:?} {}", relay.nth), Some(*along))
            }
            DockRow::Group { .. } => ("group".to_owned(), None),
        });
        let rows: Vec<_> = rows.collect();
        let seen: Vec<_> = rows.iter().map(|(what, along)| (&**what, *along)).collect();
        assert_eq!(
            seen,
            [
                ("0", None),
                ("relay Some(0) 0", Some(Along::Through)),
                ("1", Some(Along::Through)),
                ("2", None),
                ("3", Some(Along::Ends)),
                ("4", None),
                ("relay Some(0) 1", Some(Along::Through)),
                ("5", Some(Along::Ends)),
                ("6", None),
                ("relay Some(1) 0", Some(Along::GoesOn)),
            ]
        );
    }
}
