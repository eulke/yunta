//! How a person talks to the agents of a run: the box they write in, and what was said last.
//!
//! [`DesktopStore::recipient`] says whom a message goes to, and the store keeps what is written
//! with the agent it is for. One box shows on the page of a run and one in the agent dock, both
//! over the same draft, so a person goes on in one where they left the other.

use gpui::{
    div, prelude::*, AnyElement, App, Context, ElementId, Entity, FocusHandle, Focusable,
    FontWeight, Render, SharedString, Subscription, Window,
};
use yunta_domain::id::RunId;
use yunta_protocol::views::RunView;
use yunta_render::relay::{conversation_of, role_of, Said, Thread, ThreadLine};

use super::components::{agent_mark, figure_parts};
use super::text_input::{TextInput, TextInputEvent};
use super::writing_box::{send_button, writing_box, SendFace, LETTER, LINE, MOST_HEIGHT};
use crate::actions::SendMessage;
use crate::connection::DaemonConnection;
use crate::theme::DesktopTheme;
use crate::workspace::{DesktopStore, Recipient, VoiceEntryKind};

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
struct Shown {
    placeholder: String,
    /// Whom the message goes to, or why it goes nowhere.
    foot: String,
    /// Whether an agent reads what is written, today or when it comes.
    writable: bool,
    /// Whether an agent takes a message now.
    sendable: bool,
}

impl Shown {
    fn for_run(store: &DesktopStore, run: &RunView) -> Self {
        let recipient = if store.can_control_run(&run.id) {
            store.recipient(run)
        } else {
            Recipient::Nobody
        };
        let to = |step: &str, runner: &str| {
            (
                format!("Message {runner}…"),
                format!("To {step} · {runner}"),
            )
        };
        let (placeholder, foot) = match recipient {
            Recipient::Live(agent) => to(agent.node.as_str(), &agent.runner),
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
        if message.is_empty() || !Shown::for_run(store, run).sendable {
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
        let shown = Shown::for_run(store, run);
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
    store: &DesktopStore,
    run: &RunView,
    t: &DesktopTheme,
) -> Option<AnyElement> {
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
    let stream = store.voice_streams.get(&run.id);
    let stream = stream.map_or(&[][..], Vec::as_slice);
    let entries = stream.iter().enumerate();
    let entries = entries.filter_map(|(at, entry)| entry.of_conversation(at));
    let entries: Vec<_> = entries.collect();
    let thread = conversation.map(|it| Thread::of(&it, &entries));
    let is = |said: &Said, kind: fn(&VoiceEntryKind) -> bool| {
        stream.get(said.at).is_some_and(|entry| kind(&entry.kind))
    };
    let is_call = |said: &Said| is(said, |kind| matches!(kind, VoiceEntryKind::ToolCall { .. }));
    let lines = thread.iter().flat_map(|thread| &thread.lines);
    let mut said = lines.filter_map(|line| match line {
        ThreadLine::Said(said) => Some(said),
        ThreadLine::Relay(_) => None,
    });
    let heard = said
        .clone()
        .any(|said| !is(said, |kind| matches!(kind, VoiceEntryKind::OperatorSteer)));
    // A call that something was said after is over.
    let at_work = said.next_back().filter(|said| is_call(said));
    let at_work = at_work.and_then(|said| Some((said.at, stream.get(said.at)?)));
    let last = thread.map(|thread| thread.last(LAST_SAID, |said| !is_call(said)));
    let muted = |id: ElementId, words: String| {
        div()
            .mt(t.scaled(6.))
            .text_color(t.ink_muted())
            .child(gpui::Text::new(id, words.into()))
    };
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
            .when(!heard, |talk| {
                talk.child(muted(
                    "run-talk-waiting".into(),
                    "Waiting for the first update from this agent.".into(),
                ))
            })
            .children(
                last.into_iter()
                    .flatten()
                    .enumerate()
                    .filter_map(|(place, line)| {
                        let said = match line {
                            ThreadLine::Said(said) => said,
                            ThreadLine::Relay(relay) => {
                                let id =
                                    ElementId::NamedInteger("run-talk-relay".into(), place as u64);
                                return Some(muted(id, relay.sentence).text_size(t.scaled(13.)));
                            }
                        };
                        let entry = stream.get(said.at)?;
                        let id = said_id(said.at);
                        Some(match entry.kind {
                            VoiceEntryKind::OperatorSteer => own_words(id, &entry.text, t),
                            VoiceEntryKind::AgentProse => {
                                let author = said.author.filter(|author| !author.is_pick);
                                div()
                                    .mt(t.scaled(6.))
                                    .children(author.map(|author| {
                                        let id = "run-talk-author".into();
                                        let id = ElementId::NamedInteger(id, said.at as u64);
                                        written_by(id, &author.name, t).text_size(t.scaled(13.))
                                    }))
                                    .child(gpui::Text::new(id, entry.text.clone().into()))
                            }
                            VoiceEntryKind::ToolCall { .. } | VoiceEntryKind::SystemNotice => {
                                muted(id, entry.text.clone())
                            }
                        })
                    }),
            )
            .children(at_work.map(|(at, call)| muted(said_id(at), call.text.clone()).truncate()))
            .into_any_element(),
    )
}

/// The name above an answer, when a person did not pick the model that wrote it.
pub(crate) fn written_by(id: ElementId, name: &str, t: &DesktopTheme) -> gpui::Div {
    let name = gpui::Text::new(id, name.to_owned().into());
    div().text_color(t.ink_primary()).child(name)
}

/// By its place in the stream, because two sessions repeat a `seq`.
fn said_id(at: usize) -> ElementId {
    ElementId::NamedInteger("run-talk-said".into(), at as u64)
}

/// A message of the person, on their side of the column.
fn own_words(id: ElementId, text: &str, t: &DesktopTheme) -> gpui::Div {
    div().mt(t.scaled(14.)).flex().justify_end().child(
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
