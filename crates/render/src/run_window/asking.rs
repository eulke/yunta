//! The side chat: a person asks about the run and nothing here reaches it.
//!
//! The daemon pushes nothing of a chat, so the window waits for it: `side_chat.get` with the
//! mark of the chat it has answers as soon as the chat differs. It waits only while a question
//! is being answered and the pane is open. Otherwise it reads the chat once at each moment of the
//! run, since what is worth asking changes with it.
//!
//! A draft is words for the box. Taking it puts them there, after what the person wrote, and
//! sends nothing.

use yunta_domain::meter::MeterBar;
use yunta_domain::relay::Figure;
use yunta_domain::spend::MeterLevel;
use yunta_protocol::side_chat::{
    ExchangeState, ReferenceTarget, RunReference, SideChat, SideChatExchange,
};

use super::writing::Quoted;
use super::*;
use crate::usage::used_says;

pub const SIDE_CHAT_INTRO: &str = "Ask what it's doing, why, or what comes next. \
     This chat reads the run and can't change it. Only you see it.";

/// More than three suggestions are a menu to read instead of a question to ask.
const SUGGESTIONS_SHOWN: usize = 3;

#[derive(Debug, Clone, PartialEq)]
pub enum ChatAct {
    Open,
    Close,
    Write(String),
    /// `Ask about this`: the next question is about this place.
    About(Quoted),
    DropAbout,
    /// Asks what is written, or the question a quoted place asks by itself.
    Ask,
    Suggest(String),
    Stop,
    /// Asks a question that failed, or that somebody stopped, once more.
    AskAgain(u64),
    /// Puts the draft of an answer in the run's box.
    UseDraft(u64),
}

#[derive(Debug, Clone, Default)]
pub(super) struct SideChatPane {
    open: bool,
    chat: Option<SideChat>,
    /// The run is at another moment since the chat was last asked for.
    of_an_earlier_moment: bool,
    /// A `side_chat.get` is on its way.
    waits: bool,
    asked: Option<Asked>,
    text: String,
    about: Option<Quoted>,
    problem: Option<ProtocolError>,
    /// What became of the draft of an exchange, by its id.
    used: BTreeMap<u64, &'static str>,
}

/// A question on its way to the daemon.
#[derive(Debug, Clone)]
struct Asked {
    question: String,
    /// The place it is about, when the person quoted one.
    place: Option<Quoted>,
    about: Option<RunReference>,
    /// The last exchange there was when it went.
    after: Option<u64>,
    /// The connection dropped with it on its way, so only the chat says whether it arrived.
    lost: bool,
}

impl Asked {
    fn arrived_in(&self, chat: &SideChat) -> bool {
        let last = chat.exchanges.last();
        last.is_some_and(|last| Some(last.id) > self.after && last.question == self.question)
    }
}

impl SideChatPane {
    pub(super) const fn is_open(&self) -> bool {
        self.open
    }

    /// Whether a question could be asked from the box. Before the chat was read, `may_ask` says.
    pub(super) fn takes_questions(&self, may_ask: bool) -> bool {
        may_ask && (self.chat.as_ref()).is_none_or(|chat| chat.unavailable.is_none())
    }

    /// The window is hidden: nothing waits, and the pane stays as the person left it.
    pub(super) fn rest(&mut self) {
        self.waits = false;
    }

    pub(super) fn forget_the_read(&mut self) {
        self.waits = false;
        if let Some(asked) = &mut self.asked {
            asked.lost = true;
        }
    }

    /// A question that did not arrive goes back over what was begun since.
    fn give_the_question_back(&mut self) {
        let Some(asked) = self.asked.take() else {
            return;
        };
        let begun = std::mem::take(&mut self.text);
        self.text = if begun.trim().is_empty() {
            asked.question
        } else {
            format!("{}\n{begun}", asked.question)
        };
        self.about = self.about.take().or(asked.place);
    }

    fn lost_a_question(&self) -> bool {
        self.asked.as_ref().is_some_and(|asked| asked.lost)
    }

    fn answering(&self) -> bool {
        let last = self
            .chat
            .iter()
            .flat_map(|chat| &chat.exchanges)
            .next_back();
        self.asked.is_some()
            || last.is_some_and(|last| matches!(last.state, ExchangeState::Answering { .. }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatRow {
    /// Where the run was from here on.
    Moment(String),
    Exchange(Box<ExchangeView>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExchangeView {
    /// Absent while the question is on its way.
    pub id: Option<u64>,
    /// The place it is about.
    pub about: Option<String>,
    pub question: String,
    /// `Reading the diff`, while nothing is written yet.
    pub reading: Option<String>,
    pub answer: String,
    /// Who wrote it, when that is not the model that answers the chat now.
    pub by: Option<String>,
    pub cites: Vec<RunReference>,
    /// `Add to my note`, or what it does with what the box takes. Absent without a draft or a
    /// box.
    pub draft: Option<String>,
    /// What became of the draft.
    pub used: Option<&'static str>,
    /// Why it has no answer, or that somebody stopped it.
    pub problem: Option<String>,
    pub stops: bool,
    pub asks_again: bool,
    pub copies: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatBox {
    pub about: Option<String>,
    pub text: String,
    pub placeholder: &'static str,
    pub suggestions: Vec<String>,
    /// Why nothing can be asked at this time, or why the daemon refused the last question.
    pub off: Option<String>,
    /// There is something to ask and it can go. What the daemon refused can go again.
    pub can_ask: bool,
    /// What answers and what it cost. Absent when nothing can answer.
    pub cost: Option<ChatCost>,
}

/// What answers the side chat, and what it cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatCost {
    /// `Haiku 5.5`.
    pub answered_by: String,
    /// `$0.02 of $1 today`, or what this chat used where nothing limits a day. Absent when that is
    /// nothing.
    pub amount: Option<String>,
    /// How close the day is to its limit.
    pub level: MeterLevel,
    pub bar: Option<MeterBar>,
    /// For who hears it: `Haiku 5.5, $0.02 of $1, $0.98 left today`.
    pub reader: String,
}

impl RunWindow {
    pub(super) fn may_ask(&self) -> bool {
        self.role.can_invoke(Method::SideChatAsk)
    }

    pub(super) fn chat_act(&mut self, act: ChatAct) -> Reaction {
        match act {
            ChatAct::Open => {
                self.chat.open = true;
                Reaction::focus(Focus::ChatText).and(self.chat_wakes())
            }
            ChatAct::Close => {
                self.chat.open = false;
                self.chat.waits = false;
                // Back to the box, whatever it holds.
                Reaction::focus(if self.confirming.is_some() {
                    Focus::Confirmation
                } else {
                    Focus::Text
                })
            }
            ChatAct::Write(text) => {
                self.chat.text = text;
                Reaction::default()
            }
            ChatAct::About(place) => {
                self.chat.open = true;
                self.chat.about = Some(place);
                Reaction::focus(Focus::ChatText).and(self.chat_wakes())
            }
            ChatAct::DropAbout => {
                self.chat.about = None;
                Reaction::focus(Focus::ChatText)
            }
            ChatAct::Ask => {
                let typed = self.chat.text.trim().to_string();
                let question = if typed.is_empty() {
                    self.question_of_the_place().unwrap_or_default().to_string()
                } else {
                    typed
                };
                let reaction = self.ask(question, true);
                if !reaction.send.is_empty() {
                    self.chat.text.clear();
                }
                reaction
            }
            ChatAct::Suggest(question) => self.ask(question, true),
            ChatAct::Stop if self.chat.answering() && self.link == Link::Online => {
                Reaction::send(Call::StopChat(self.this_run()))
            }
            ChatAct::Stop => Reaction::default(),
            ChatAct::AskAgain(id) => {
                let failed = self.exchange(id).filter(|exchange| can_ask_again(exchange));
                match failed.map(|it| (it.question.clone(), it.about.clone())) {
                    Some((question, about)) => self.ask_about(question, None, about),
                    None => Reaction::default(),
                }
            }
            ChatAct::UseDraft(id) => self.use_draft(id),
        }
    }

    /// Asks the side chat what is written in the run's box and empties it. When the chat cannot
    /// take it yet, the words wait in the chat's own box.
    pub(super) fn ask_aside(&mut self) -> Reaction {
        let Some(draft) = self.draft_in_the_box() else {
            return Reaction::default();
        };
        let question = draft.take_message().trim().to_string();
        self.chat.open = true;
        let reaction = self.ask(question.clone(), false);
        if reaction.send.is_empty() {
            let held = std::mem::take(&mut self.chat.text);
            self.chat.text = if held.trim().is_empty() {
                question
            } else {
                format!("{}\n{question}", held.trim_end())
            };
            return Reaction::focus(Focus::ChatText).and(self.chat_wakes());
        }
        reaction
    }

    fn ask(&mut self, question: String, about_the_place: bool) -> Reaction {
        if question.is_empty() || self.chat_off().is_some() {
            return Reaction::default();
        }
        let place = if about_the_place {
            self.chat.about.take()
        } else {
            None
        };
        let about = (place.as_ref()).map(|place| place.reference(self.entries()));
        self.ask_about(question, place, about)
    }

    fn ask_about(
        &mut self,
        question: String,
        place: Option<Quoted>,
        about: Option<RunReference>,
    ) -> Reaction {
        if self.chat_off().is_some() {
            return Reaction::default();
        }
        self.chat.problem = None;
        let last = (self.chat.chat.iter()).flat_map(|chat| &chat.exchanges);
        self.chat.asked = Some(Asked {
            question: question.clone(),
            place,
            about: about.clone(),
            after: last.map(|exchange| exchange.id).next_back(),
            lost: false,
        });
        Reaction::send(Call::Ask(SideChatAskParams {
            run_id: self.id.clone(),
            question,
            about,
        }))
        .and(Reaction::focus(Focus::ChatText))
    }

    /// What a place asks by itself, when the person writes nothing.
    fn question_of_the_place(&self) -> Option<&'static str> {
        let place = self.chat.about.as_ref()?;
        Some(match place.reference(self.entries()).to {
            ReferenceTarget::Choice { .. } => "Why not the alternatives?",
            _ => "What does this do?",
        })
    }

    pub fn question_taken(&mut self, chat: SideChat) -> Reaction {
        self.chat.asked = None;
        self.chat_read(chat)
    }

    /// The daemon did not take the question. It goes back to its box, with why.
    pub fn question_refused(&mut self, error: ProtocolError) -> Reaction {
        self.chat.problem = Some(error);
        self.chat.give_the_question_back();
        Reaction::default()
    }

    /// The chat as the daemon has it: what `side_chat.get` and `side_chat.stop` answer. One that
    /// lacks a question this window shows is older and is dropped.
    pub fn chat_read(&mut self, chat: SideChat) -> Reaction {
        let newest = |chat: &SideChat| chat.exchanges.last().map(|exchange| exchange.id);
        self.chat.waits = false;
        let older = (self.chat.chat.as_ref()).is_some_and(|held| newest(&chat) < newest(held));
        if !older {
            match self.chat.asked.take() {
                Some(asked) if asked.lost && asked.arrived_in(&chat) => {}
                asked => self.chat.asked = asked,
            }
            if self.chat.lost_a_question() {
                self.chat.give_the_question_back();
            }
            self.chat.problem = None;
            if chat.unavailable.is_some() && self.chat.takes_questions(self.may_ask()) {
                self.keep_questions_private();
            }
            self.chat.chat = Some(chat);
        }
        self.chat_wakes()
    }

    /// The chat could not be read. What it showed stays.
    pub fn chat_unread(&mut self, error: ProtocolError) -> Reaction {
        self.chat.waits = false;
        self.chat.problem = Some(error);
        if self.chat.lost_a_question() {
            self.chat.give_the_question_back();
        }
        Reaction::default()
    }

    /// The daemon suggests questions by the moment of the run, and the thread says when it
    /// changes.
    pub(super) fn the_chat_follows_the_moment(&mut self, before: Option<&RunThread>) -> Reaction {
        let now = self.thread.as_ref().map(|thread| &thread.moment);
        if before.is_some_and(|before| now != Some(&before.moment)) {
            self.chat.of_an_earlier_moment = true;
        }
        self.chat_wakes()
    }

    /// Reads the chat when what it holds is not of now or a question was lost, and waits for the
    /// answer being written.
    pub(super) fn chat_wakes(&mut self) -> Reaction {
        let pane = &self.chat;
        let idle = !self.open || !pane.open || pane.waits || self.link != Link::Online;
        let lost = pane.lost_a_question();
        let held = (pane.chat.as_ref()).filter(|_| !lost && !pane.of_an_earlier_moment);
        let after = held.map(|chat| chat.mark.clone());
        if idle || (pane.asked.is_some() && !lost) || (after.is_some() && !pane.answering()) {
            return Reaction::default();
        }
        self.chat.waits = true;
        self.chat.of_an_earlier_moment = false;
        Reaction::send(Call::ReadChat(SideChatGetParams {
            run_id: self.id.clone(),
            after,
        }))
    }

    fn exchange(&self, id: u64) -> Option<&SideChatExchange> {
        let exchanges = self.chat.chat.iter().flat_map(|chat| &chat.exchanges);
        exchanges.into_iter().find(|exchange| exchange.id == id)
    }

    /// What taking a draft does and what it says afterwards, by what the box takes.
    fn draft_goes(&self) -> Option<(String, &'static str)> {
        let to = &self.addressee()?.to;
        Some(match to {
            AddresseeKind::Decision { .. } => ("Add to my note".to_string(), "Added to your note"),
            AddresseeKind::Session { .. } | AddresseeKind::NextAgent { .. } => {
                let agent = self.agent_in_the_box().unwrap_or("the agent");
                (format!("Draft it for {agent}"), "Left in the message box")
            }
            AddresseeKind::NextRun { .. } => (
                "Use it for a follow-up".to_string(),
                "Left as the next request",
            ),
        })
    }

    fn use_draft(&mut self, id: u64) -> Reaction {
        let words = self
            .exchange(id)
            .and_then(|exchange| exchange.draft.clone());
        let (Some(words), Some((_, used))) = (words, self.draft_goes()) else {
            return Reaction::default();
        };
        if self.is_signing() || self.chat.used.contains_key(&id) {
            return Reaction::default();
        }
        self.confirming = None;
        if let Some(draft) = self.draft_in_the_box() {
            draft.append(&words);
        }
        self.chat.used.insert(id, used);
        Reaction::focus(Focus::Text)
    }

    // What it says.

    #[must_use]
    pub const fn side_chat_is_open(&self) -> bool {
        self.chat.open
    }

    fn chat_off(&self) -> Option<String> {
        let chat = self.chat.chat.as_ref();
        if !self.may_ask() && chat.is_none() {
            return Some("You can read this run. Asking about it spends tokens.".to_string());
        }
        if let Some(line) = self.link_line() {
            return Some(line.text);
        }
        if let Some(refusal) = chat.and_then(|chat| chat.unavailable.as_ref()) {
            return Some(format!("{} {}", refusal.message, refusal.fix));
        }
        (self.chat.answering()).then(|| "It is still answering.".to_string())
    }

    /// The exchanges, with the run's moment wherever it changed between two of them, and once
    /// more after the last when the run moved since.
    #[must_use]
    pub fn side_chat(&self) -> Vec<ChatRow> {
        let mut rows = Vec::new();
        let mut at: Option<&str> = None;
        for exchange in self.chat.chat.iter().flat_map(|chat| &chat.exchanges) {
            if at.is_some_and(|at| at != exchange.moment) {
                rows.push(ChatRow::Moment(exchange.moment.clone()));
            }
            at = Some(&exchange.moment);
            rows.push(ChatRow::Exchange(Box::new(self.exchange_view(exchange))));
        }
        let moment = self.thread.as_ref().map(|thread| thread.moment.as_str());
        if let Some(moment) = moment.filter(|moment| at.is_some_and(|at| at != *moment)) {
            rows.push(ChatRow::Moment(moment.to_string()));
        }
        if let Some(asked) = &self.chat.asked {
            rows.push(ChatRow::Exchange(Box::new(ExchangeView {
                id: None,
                about: asked.about.as_ref().map(|about| about.label.clone()),
                question: asked.question.clone(),
                reading: Some("Reading the run".to_string()),
                answer: String::new(),
                by: None,
                cites: Vec::new(),
                draft: None,
                used: None,
                problem: None,
                stops: false,
                asks_again: false,
                copies: false,
            })));
        }
        rows
    }

    fn exchange_view(&self, exchange: &SideChatExchange) -> ExchangeView {
        let used = self.chat.used.get(&exchange.id).copied();
        let ended = !matches!(exchange.state, ExchangeState::Answering { .. });
        let offered = exchange.draft.as_ref().filter(|_| ended && used.is_none());
        ExchangeView {
            id: Some(exchange.id),
            about: exchange.about.as_ref().map(|about| about.label.clone()),
            question: exchange.question.clone(),
            // by hand: what the one who answers looks at
            reading: match &exchange.state {
                ExchangeState::Answering { reading } if exchange.answer.is_empty() => {
                    let what = reading.as_deref().unwrap_or("the run");
                    Some(format!("Reading {what}"))
                }
                _ => None,
            },
            answer: exchange.answer.clone(),
            by: (self.chat.chat.as_ref()).and_then(|chat| written_by(chat, exchange)),
            cites: exchange.cites.clone(),
            draft: offered
                .and_then(|_| self.draft_goes())
                .map(|(label, _)| label),
            used,
            problem: match &exchange.state {
                ExchangeState::Failed { reason, fix } => Some(format!("{reason} {fix}")),
                ExchangeState::Stopped => Some("You stopped it.".to_string()),
                _ => None,
            },
            stops: !ended && self.link == Link::Online,
            asks_again: can_ask_again(exchange) && self.chat_off().is_none(),
            copies: ended && !exchange.answer.is_empty(),
        }
    }

    #[must_use]
    pub fn chat_box(&self) -> ChatBox {
        let chat = self.chat.chat.as_ref();
        let off = self.chat_off();
        let problem = self.chat.problem.as_ref();
        let suggestions = match self.question_of_the_place() {
            Some(question) => vec![question.to_string()],
            None => {
                let held = chat.iter().flat_map(|chat| &chat.suggestions);
                held.take(SUGGESTIONS_SHOWN).cloned().collect()
            }
        };
        let asks = !self.chat.text.trim().is_empty() || self.chat.about.is_some();
        ChatBox {
            can_ask: off.is_none() && asks,
            about: self.chat.about.as_ref().map(Quoted::place),
            text: self.chat.text.clone(),
            placeholder: "Ask about this run…",
            suggestions: if off.is_none() {
                suggestions
            } else {
                Vec::new()
            },
            off: off.or_else(|| problem.map(|error| error.fix.clone())),
            cost: chat.and_then(ChatCost::of),
        }
    }
}

const fn can_ask_again(exchange: &SideChatExchange) -> bool {
    matches!(
        exchange.state,
        ExchangeState::Failed { .. } | ExchangeState::Stopped
    )
}

/// Who wrote the answer of `exchange`, when it is not the model that answers `chat` now:
/// `Haiku 5.5 → Opus 4.8 (flagged request)` where the CLI put another one in its place, and
/// `Haiku 5.5` where the chat answers with another one since then.
pub(crate) fn written_by(chat: &SideChat, exchange: &SideChatExchange) -> Option<String> {
    if let Some(stand_in) = &exchange.stand_in {
        return Some(Figure::of_stand_in(stand_in, None).to_string());
    }
    let asked = exchange.model_name.as_ref();
    let asked = asked.filter(|_| !exchange.answer.is_empty());
    asked
        .filter(|asked| chat.answered_by.as_ref() != Some(*asked))
        .cloned()
}

impl ChatCost {
    fn of(chat: &SideChat) -> Option<Self> {
        let answered_by = chat.answered_by.clone()?;
        let day = chat.day.as_ref();
        let used = || (!chat.spent.is_zero()).then(|| used_says(&chat.spent));
        let amount = day.map(|day| format!("{} today", day.amount)).or_else(used);
        let heard = day.map(|day| format!("{} today", day.reader));
        let heard = heard.or_else(|| amount.clone());
        Some(Self {
            reader: std::iter::once(answered_by.clone())
                .chain(heard)
                .collect::<Vec<_>>()
                .join(", "),
            level: day.map_or(MeterLevel::Clear, |day| day.level),
            bar: day.and_then(|day| day.bar),
            answered_by,
            amount,
        })
    }
}

/// [`ChatCost`] in one line, where nothing but words fits: `Haiku 5.5 · $0.02 of $1 today`. Empty
/// when nothing can answer.
#[must_use]
pub fn side_chat_cost(chat: &SideChat) -> String {
    let Some(cost) = ChatCost::of(chat) else {
        return String::new();
    };
    let says = std::iter::once(cost.answered_by).chain(cost.amount);
    says.collect::<Vec<_>>().join(" · ")
}
