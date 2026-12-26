//! How a person talks to the agents of a run: the box they write in, and what was said last.
//!
//! [`DesktopStore::recipient`] says whom a message goes to, and the store keeps what is written
//! with the agent it is for. One box shows on the page of a run and one in the agent dock, both
//! over the same draft, so a person goes on in one where they left the other.

use gpui::{
    div, prelude::*, px, AnyElement, App, Context, ElementId, Entity, FocusHandle, Focusable,
    FontWeight, Render, SharedString, Subscription, Window,
};
use yunta_domain::id::RunId;
use yunta_protocol::views::RunView;
use yunta_render::relay::{
    conversation_of, role_of, visit_of, Along, Said, Shown, Thread, ThreadLine,
};

use super::components::{agent_mark, figure_parts};
use super::relay::{RelayRow, Signed, Talk, HALF_GAP, INDENT};
use super::text_input::{TextInput, TextInputEvent};
use super::writing_box::{send_button, writing_box, SendFace, LETTER, LINE, MOST_HEIGHT};
use crate::actions::SendMessage;
use crate::connection::DaemonConnection;
use crate::theme::DesktopTheme;
use crate::workspace::{DesktopStore, Recipient, VoiceEntry, VoiceEntryKind};

/// Two rows: a message to an agent is mostly shorter than what a run begins with.
const LEAST_HEIGHT: f32 = 48.;

/// Room for a word of the agent, the person's answer and what it says to that. The agent dock has
/// the rest.
const LAST_SAID: usize = 3;

/// The box a person writes to the agents of one run in.
pub struct MessageBoxView {
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    run: Option<RunId>,
    /// The run whose draft the text field holds.
    held_for: Option<RunId>,
    text: Entity<TextInput>,
    send: FocusHandle,
    _text_events: Subscription,
}

/// What the box says for the run it is on, and what it takes.
struct BoxFace {
    placeholder: String,
    /// Whom the message goes to, or why it goes nowhere.
    foot: String,
    /// Whether an agent reads what is written, today or when it comes.
    writable: bool,
    /// Whether an agent takes a message now.
    sendable: bool,
}

impl BoxFace {
    fn for_run(store: &DesktopStore, run: &RunView) -> Self {
        let recipient = if store.can_control_run(&run.id) {
            store.recipient(run)
        } else {
            Recipient::Nobody
        };
        let to =
            |step: &str, role: &str| (format!("Message {role}…"), format!("To {step} · {role}"));
        let (placeholder, foot) = match recipient {
            Recipient::Live(agent) => {
                let conversation = conversation_of(&run.sessions, &agent.id);
                let role = conversation.as_ref().map_or(&*agent.runner, role_of);
                to(agent.node.as_str(), role)
            }
            Recipient::Coming(stop) => stop.only_runner().map_or_else(
                || ("Message agent…".to_string(), format!("To {}", stop.label)),
                |runner| to(&stop.label, runner.as_str()),
            ),
            Recipient::Unchosen => (
                "Select a live agent in the run map".to_string(),
                "No agent selected".to_string(),
            ),
            Recipient::Nobody => (
                String::new(),
                "Agent unavailable · copy or clear draft".to_string(),
            ),
        };
        let online = store.online();
        Self {
            placeholder,
            foot: if online {
                foot
            } else {
                "Disconnected. Wait for reconnection before sending.".to_string()
            },
            writable: matches!(recipient, Recipient::Live(_) | Recipient::Coming(_)),
            sendable: online && matches!(recipient, Recipient::Live(_)),
        }
    }
}

impl MessageBoxView {
    pub fn new(
        store: Entity<DesktopStore>,
        connection: Entity<DaemonConnection>,
        cx: &mut Context<Self>,
    ) -> Self {
        let theme = store.read(cx).theme;
        let text = cx.new(|cx| {
            TextInput::new("", true, theme, cx)
                .into_form_field("Message to agent")
                .with_submit_on_enter(false)
                .plain(LETTER, LINE)
                .growing(LEAST_HEIGHT, MOST_HEIGHT)
        });
        let text_events = cx.subscribe(&text, |view, _, event, cx| {
            if let (TextInputEvent::Changed(text), Some(run)) = (event, &view.run) {
                view.store.update(cx, |store, cx| {
                    store.set_steer_draft(run, text.clone());
                    cx.notify();
                });
            }
        });
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        Self {
            store,
            connection,
            run: None,
            held_for: None,
            text,
            send: cx.focus_handle().tab_stop(true),
            _text_events: text_events,
        }
    }

    /// Puts the box on `run`, whose draft it shows.
    pub(crate) fn bind(&mut self, run: RunId) {
        self.run = Some(run);
    }

    fn send(&self, cx: &mut Context<Self>) {
        let message = self.text.read(cx).text().trim().to_string();
        let store = self.store.read(cx);
        let Some(run) = self.held_run(store) else {
            return;
        };
        if message.is_empty() || !BoxFace::for_run(store, run).sendable {
            return;
        }
        let run = run.id.clone();
        self.connection.update(cx, |connection, cx| {
            connection.steer_session(run, message, cx);
        });
    }

    fn held_run<'a>(&self, store: &'a DesktopStore) -> Option<&'a RunView> {
        let id = self.run.as_ref()?;
        store.runs.iter().find(|run| run.id == *id)
    }
}

impl Focusable for MessageBoxView {
    /// The text: whoever comes to the box comes to write.
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.text.focus_handle(cx)
    }
}

impl Render for MessageBoxView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.clone();
        let store = store.read(cx);
        let t = store.theme;
        let Some(run) = self.held_run(store) else {
            return div();
        };
        let shown = BoxFace::for_run(store, run);
        let draft = store.steer_draft(&run.id).to_string();
        let off = !shown.sendable || draft.trim().is_empty();
        let moved = self.held_for != self.run;
        self.held_for.clone_from(&self.run);
        self.text.update(cx, |text, cx| {
            text.set_theme(t);
            // What stays written to an agent that is gone can be copied and cleared.
            text.set_disabled(!shown.writable && draft.is_empty(), Some(shown.placeholder));
            if moved {
                text.reset_text(draft, cx);
            } else {
                text.set_text(draft, cx);
            }
        });
        let writing = self.text.focus_handle(cx).is_focused(window);
        let message_box = writing_box("message-box", "Message", writing, &t)
            .key_context("MessageBox")
            .on_action(cx.listener(|view, _: &SendMessage, _, cx| view.send(cx)))
            .child(
                div()
                    .debug_selector(|| "message-text".to_string())
                    .px(t.scaled(14.))
                    .pt(t.scaled(12.))
                    .child(self.text.clone()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(t.scaled(8.))
                    .pt(t.scaled(4.))
                    .pr(t.scaled(10.))
                    .pb(t.scaled(10.))
                    .pl(t.scaled(14.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(t.scaled(13.))
                            .line_height(t.scaled(20.))
                            .text_color(t.ink_muted())
                            .child(gpui::Text::new("message-foot".into(), shown.foot.into())),
                    )
                    .child(
                        send_button("message-send", SendFace::Arrow("Send".into()), off, &t)
                            .track_focus(&self.send)
                            .when(!off, |button| {
                                button.on_click(cx.listener(|view, _, _, cx| view.send(cx)))
                            }),
                    ),
            );
        div().w_full().child(message_box)
    }
}

/// Who answers in the conversation with the agent of `run`, and what was said last there, or that
/// the agent is still to say something. `None` when no agent is at work and none comes.
pub(crate) fn last_said(
    entity: &Entity<DesktopStore>,
    connection: &Entity<DaemonConnection>,
    run: &RunView,
    cx: &App,
) -> Option<AnyElement> {
    let store = entity.read(cx);
    let t = &store.theme;
    let (who, conversation) = match store.recipient(run) {
        Recipient::Live(agent) => {
            let conversation = conversation_of(&run.sessions, &agent.id)?;
            (role_of(&conversation).to_owned(), Some(conversation))
        }
        Recipient::Coming(stop) => {
            let runner = stop.only_runner().map(ToString::to_string);
            (runner.unwrap_or_else(|| stop.label.clone()), None)
        }
        Recipient::Unchosen | Recipient::Nobody => return None,
    };
    let figure = conversation.as_ref().map(|it| it.head());
    let visit = conversation.as_ref().map(visit_of);
    let stream = store.voice_streams.get(&run.id);
    let stream = stream.map_or(&[][..], Vec::as_slice);
    let entries = stream.iter().enumerate();
    let entries = entries.filter_map(|(at, entry)| entry.of_conversation(at));
    let entries: Vec<_> = entries.collect();
    let (lines, goes_on) = conversation.map_or((Vec::new(), false), |it| {
        let thread = Thread::of(&it, &entries);
        let goes_on = thread.goes_on;
        (last_lines(thread, stream), goes_on)
    });
    let heard = lines.iter().any(|line| match line {
        ThreadLine::Said(said) => stream
            .get(said.at)
            .is_some_and(|it| !matches!(it.kind, VoiceEntryKind::OperatorSteer)),
        ThreadLine::Relay(_) => false,
    });
    let talk = Talk {
        id: "run-talk",
        letter: 14.,
        side: px(0.),
        surface: t.surface_base(),
        mark: t.surface_subtle(),
        theme: *t,
    };
    let muted = |id: ElementId, words: String| {
        div()
            .pl(t.scaled(INDENT))
            .text_color(t.ink_muted())
            .child(gpui::Text::new(id, words.into()))
    };
    let mut rows = Vec::new();
    for line in Shown::all(lines, goes_on) {
        let (said, along) = match line {
            Shown::Said(said, along) => (said, along),
            Shown::Relay(relay, along) => {
                // What it waits for goes along the line, under it.
                let waits = !heard && along == Along::GoesOn;
                let relay = RelayRow {
                    talk,
                    run: run.id.clone(),
                    relay,
                    along: if waits { Along::Through } else { along },
                    store: entity.clone(),
                    connection: connection.clone(),
                };
                rows.push(relay.into_any_element());
                continue;
            }
        };
        let Some(entry) = stream.get(said.at) else {
            continue;
        };
        let id = said_id(said.at);
        let content = match entry.kind {
            VoiceEntryKind::OperatorSteer => own_words(id, &entry.text, t),
            VoiceEntryKind::AgentProse => {
                let signed = said.author.as_ref().zip(visit.as_ref());
                let signed = signed.map(|(author, visit)| Signed::new(&who, visit, author));
                let words = gpui::Text::new(id, entry.text.clone().into());
                talk.answer(said.at, signed.as_ref(), words)
            }
            VoiceEntryKind::ToolCall { .. } => muted(id, entry.text.clone()).truncate(),
            VoiceEntryKind::SystemNotice => muted(id, entry.text.clone()),
        };
        rows.push(
            talk.row(said.at, along, t.scaled(HALF_GAP), content)
                .into_any_element(),
        );
    }
    if !heard {
        let words = "Waiting for the first update from this agent.";
        let waiting = muted("run-talk-waiting".into(), words.into());
        let along = goes_on.then_some(Along::GoesOn);
        rows.push(
            talk.row(stream.len(), along, t.scaled(HALF_GAP), waiting)
                .into_any_element(),
        );
    }
    Some(
        div()
            .id("run-talk")
            .role(gpui::Role::Log)
            .aria_label("Recent activity")
            .mt(t.scaled(5.))
            .pt(t.scaled(16.))
            .border_t_1()
            .border_color(t.border_subtle())
            .flex()
            .flex_col()
            .text_size(t.scaled(14.))
            .line_height(t.scaled(21.))
            .text_color(t.ink_body())
            .child(
                div()
                    .id("run-talk-who")
                    .role(gpui::Role::Label)
                    .aria_label(SharedString::from(figure.as_ref().map_or_else(
                        || who.clone(),
                        |figure| format!("{who} · {}", figure.spoken()),
                    )))
                    .mb(t.scaled(HALF_GAP))
                    .flex()
                    .flex_wrap()
                    .gap_x(t.scaled(6.))
                    .text_size(t.scaled(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.ink_primary())
                    .when(figure.is_none(), |head| {
                        head.child(agent_mark(None, t, 16., t.ink_primary()))
                    })
                    .child(SharedString::from(who))
                    .when_some(figure, |head, figure| {
                        head.child("·").children(figure_parts(&figure, 21., t))
                    }),
            )
            .children(rows)
            .into_any_element(),
    )
}

/// The last things said of `thread` among the ones of `stream`, with the relays among them. A call
/// shows while it is at work: one that something was said after is over, and so is the one of a
/// model that stopped.
fn last_lines(thread: Thread, stream: &[VoiceEntry]) -> Vec<ThreadLine> {
    let is_call = |said: &Said| {
        let entry = stream.get(said.at);
        entry.is_some_and(|it| matches!(it.kind, VoiceEntryKind::ToolCall { .. }))
    };
    let at_work = match thread.lines.last() {
        Some(ThreadLine::Said(said)) if is_call(said) => Some(said.at),
        _ => None,
    };
    let count = LAST_SAID + usize::from(at_work.is_some());
    thread.last(count, |said| !is_call(said) || Some(said.at) == at_work)
}

/// By its place in the stream, because two sessions repeat a `seq`.
fn said_id(at: usize) -> ElementId {
    ElementId::NamedInteger("run-talk-said".into(), at as u64)
}

/// A message of the person, on their side of the column.
fn own_words(id: ElementId, text: &str, t: &DesktopTheme) -> gpui::Div {
    div().flex().justify_end().child(
        div()
            .max_w(gpui::relative(0.8))
            .px(t.scaled(12.))
            .py(t.scaled(8.))
            .rounded(t.scaled(10.))
            .bg(t.control_highlight())
            .text_color(t.ink_primary())
            .child(gpui::Text::new(id, text.to_string().into())),
    )
}
