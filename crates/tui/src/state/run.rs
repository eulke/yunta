//! The window of a run: the one screen where a person follows it, answers it, asks about it and
//! starts the next one.
//!
//! What the window holds, sends and says is [`yunta_render::run_window`], which every screen
//! shares. A [`RunScreen`] adds what only a terminal needs: where the keys go, what is folded,
//! what a person reads, and the evidence beside the thread. It does no I/O. A key, an answer or a
//! tick goes in, and a [`Turn`] comes out with the calls to send and what it wants from the app.
//!
//! Its parts:
//! - `laid`: the window as it was last painted, which is what the keys act on.
//! - `keys`: the one table of keys, which the row at the bottom and `?` show and which dispatches
//!   them, so what a person reads about a key is what the key does.
//! - `evidence`: what is open beside the thread and what was read for it.
//! - `plan`: the card of a plan: what its places say, where its words lead and which part is read.
//! - `opened`: the windows a person opened, among the other screens of the app.
//!
//! The app keeps a screen for every run a person opened, so what they wrote, folded and scrolled
//! to is there when they come back. One of them is on display, and it alone asks the daemon for
//! anything.
//!
//! What moves under a person who reads is a defect here. The thread follows its end until they
//! go up or put the cursor on something in it, and from then on it stands where they left it: a
//! step that ends stays open, a later visit to it has a row of its own, what arrives is counted
//! under the thread, and `G` goes back.

pub(crate) mod evidence;
pub(crate) mod keys;
pub(crate) mod laid;
pub(crate) mod opened;
pub(crate) mod plan;

use std::collections::{BTreeMap, BTreeSet};

use jiff::tz::TimeZone;
use serde::de::DeserializeOwned;
use serde_json::Value;
use yunta_domain::document::Part;
use yunta_domain::event::CapKind;
use yunta_domain::id::{DecisionId, FindingId, NodePath, RunId, SessionId, TaskId, Timestamp};
use yunta_domain::relay::Conversation;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{AckResult, DecisionMarkOpenedParams, Role, SideChatGetParams};
use yunta_protocol::side_chat::{ReferenceTarget, RunReference};
use yunta_protocol::thread::{AddresseeKind, RunThread, ThreadEntry, ThreadEntryBody};
use yunta_protocol::views::{
    Page, ProviderModelsView, ProviderStatusView, RunView, SessionView, VoiceMessage,
};
use yunta_render::model_picker::{ModelRef, ModelsView, PickerAction};
use yunta_render::relay::{conversation_of, role_of};
use yunta_render::run_window::{
    held_open, opens_by_itself, rows_kept, unread_says, visits_say, Action, AmountChoice, Call,
    ChatAct, ChatRow, Confirmation, Focus, Header, KeptNote, LeewayAct, LeewayRow, Link, MenuAct,
    ModelAct, NoteGoing, Opens, Press, Quoted, Reaction, Recipient, RunWindow, TonedLine,
    UsageCard, WaitingDecision, Writing, WritingBox,
};

use crate::intent::TextEditBuffer;
use crate::run_calls::RunCall;
use evidence::{About, Aim, Evidence, Item, ItemAct, Reads, Recorded, Section, Sheet};
use laid::{Laid, Memo, PieceId, Position, RelayAt, Stop};
use opened::StartsAt;

use super::model_picker::{as_open, ModelKeys, Step};

/// How long the entry a person was taken to stands out: long enough to find it, and gone before
/// it reads as a state.
const MARK_MS: i64 = 2_000;

/// How often the window reads the clock again: its times are in seconds.
const SECOND_MS: i64 = 1_000;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Fold {
    /// What a row has inside.
    Row(String),
    /// The rows that the visits before a row left.
    Visits(String),
    Words(String),
    Files(String),
    /// A round of a plan that another one replaced.
    Round(String),
    Tools(SessionId, u64),
    Call(SessionId, u64),
    /// Why another model came in.
    Relay(RelayAt),
}

impl Fold {
    /// Whether it is in `row`, and not in one that `row` has inside.
    fn is_in(&self, row: &ThreadEntry) -> bool {
        match self {
            Self::Row(id)
            | Self::Visits(id)
            | Self::Words(id)
            | Self::Files(id)
            | Self::Round(id) => *id == row.id,
            Self::Relay(at) => at.entry() == row.id,
            Self::Tools(session, _) | Self::Call(session, _) => {
                matches!(&row.body, ThreadEntryBody::Step { sessions, .. } if sessions.contains(session))
            }
        }
    }
}

/// Where a person was just taken to, which stands out for a moment.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Landing {
    entry: String,
    /// A block of a card, and one place of it.
    block: Option<(String, Option<String>)>,
    until: Timestamp,
}

impl Landing {
    fn on(entry: &str, block: Option<(String, Option<String>)>, now: Timestamp) -> Self {
        Self {
            entry: entry.to_string(),
            block,
            until: now.saturating_add_millis(MARK_MS),
        }
    }

    pub(crate) fn holds(&self, piece: &PieceId) -> bool {
        let here = match (&self.block, piece) {
            (None, _) => true,
            (Some((held, None)), _) => piece.block() == Some(held),
            (Some((held, Some(place))), PieceId::Block { block, row, .. }) => {
                held == block && place == row
            }
            (Some(_), _) => false,
        };
        here && piece.entry() == Some(&self.entry)
    }
}

/// Which part of the window takes the keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keyboard {
    /// The header, the thread and the box, one column from top to bottom.
    Run,
    Evidence,
    Chat,
}

/// A list open over the window.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Picking {
    pub(crate) title: &'static str,
    pub(crate) rows: Vec<String>,
    pub(crate) at: usize,
    takes: Takes,
}

#[derive(Debug, Clone, PartialEq)]
enum Takes {
    Recipient(Vec<AddresseeKind>),
    Cap(Vec<CapKind>),
    Node(Vec<Option<NodePath>>),
}

/// What a key or an answer wants from the app, beside the calls it sends.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Wants {
    /// Back to where the window was opened from.
    Out,
    Quit,
    Suspend,
    Palette,
    Keys,
    Inbox,
    /// The list of runs: this one is gone.
    Runs,
    Run(RunId),
    /// The run that a person started from this window, which says the warnings of its start.
    StartedRun {
        run: RunId,
        warnings: Vec<String>,
    },
    NewRun {
        request: String,
    },
    /// The list of who takes over from `agent_profile`, in Settings.
    WhoTakesOver {
        agent_profile: String,
    },
    /// The text of the box in the person's own editor.
    EditText,
    OpenFile {
        path: String,
        line: Option<u32>,
    },
    OpenWorkflow,
    /// The run's address for somebody else, which depends on the daemon this terminal follows.
    CopyLink,
    Copy {
        what: &'static str,
        words: String,
    },
    SaveReceipt,
    CompareInHealth,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Turn {
    pub(crate) calls: Vec<RunCall>,
    pub(crate) wants: Option<Wants>,
}

impl Turn {
    fn wants(wants: Wants) -> Self {
        Self {
            calls: Vec::new(),
            wants: Some(wants),
        }
    }

    fn calls(calls: impl IntoIterator<Item = RunCall>) -> Self {
        Self {
            calls: calls.into_iter().collect(),
            wants: None,
        }
    }

    fn and(mut self, other: Self) -> Self {
        self.calls.extend(other.calls);
        self.wants = other.wants.or(self.wants);
        self
    }
}

/// Where the keys were when a confirmation took the place of the box.
#[derive(Debug, Clone, PartialEq)]
struct Before {
    on: Option<Stop>,
    writes: bool,
}

/// The confirmation on display.
#[derive(Debug, Clone, PartialEq)]
struct Signing {
    before: Before,
    /// The rows of it the person has seen, from the top. `None` until it is painted, because one
    /// with no line over its buttons is seen whole at once.
    seen: Option<usize>,
    /// What they read. Other words are read again before they are signed.
    read: Option<ReadToSign>,
}

/// The words of a confirmation, without the amount the person types and the box they check.
#[derive(Debug, Clone, PartialEq)]
struct ReadToSign {
    lines: Vec<TonedLine>,
    inputs: BTreeMap<String, String>,
    answers: Vec<TonedLine>,
    notes: Vec<NoteGoing>,
    asks: Option<String>,
}

/// Where a person asked to be once the box can take them there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ComesTo {
    TheText,
    TheAnswer,
}

/// The texts being written, with their cursors. The model holds the words of each.
#[derive(Debug, Clone, Default)]
pub(crate) struct Texts {
    pub(crate) text: TextEditBuffer,
    pub(crate) amount: TextEditBuffer,
    pub(crate) limit: TextEditBuffer,
    pub(crate) answer: TextEditBuffer,
    pub(crate) question: TextEditBuffer,
}

#[derive(Debug, Clone)]
pub(crate) struct RunScreen {
    pub(crate) id: RunId,
    pub(crate) window: RunWindow,
    /// What stands at the bottom, as of the last turn.
    pub(crate) desk: WritingBox,
    pub(crate) keyboard: Keyboard,
    /// What the cursor is on in the run's own column.
    pub(crate) on: Option<Stop>,
    /// What the cursor is on in the side chat.
    pub(crate) chat_on: Stop,
    /// Printable keys go in the field the cursor is on.
    pub(crate) writes: bool,
    signing: Option<Signing>,
    comes_to: Option<ComesTo>,
    pub(crate) texts: Texts,
    pub(crate) picking: Option<Picking>,
    /// Where the keys are in the picker of models, while it is open.
    pub(crate) model_keys: ModelKeys,
    pub(crate) position: Position,
    pub(crate) chat_position: Position,
    /// The first row of the box that shows, over what stays put.
    pub(crate) desk_top: usize,
    /// The painter brings the cursor into view, and clears it.
    pub(crate) keeps_in_view: bool,
    folds: BTreeMap<Fold, bool>,
    /// The rows that are over and stay open, because the person reads them.
    held_open: BTreeSet<String>,
    pub(crate) mark: Option<Landing>,
    /// The blocks of cards that were on screen, by their entry.
    read_on_cards: BTreeSet<(String, String)>,
    pub(crate) evidence: Option<Evidence>,
    pub(crate) sheet: Sheet,
    pub(crate) reads: Reads,
    /// How many times the daemon said something, and how many of them an agent did. What is
    /// painted from what it said is painted again when they move.
    pub(crate) news: u64,
    pub(crate) talk: u64,
    listening: BTreeSet<SessionId>,
    /// The wait for the side chat whose answer still counts.
    waits_for_chat: Option<SideChatGetParams>,
    /// The places the daemon still has to be told were opened.
    unmarked: Vec<DecisionMarkOpenedParams>,
    pub(crate) laid: Laid,
    /// What the painter keeps from one frame to the next, of the thread and of the evidence.
    pub(crate) memo: Memo,
    pub(crate) talk_memo: Memo,
    /// What the last act did here, until the next key.
    pub(crate) says: Option<String>,
    pub(crate) now: Timestamp,
    /// Where the clock of whoever reads is, for the days the window names.
    zone: TimeZone,
    on_display: bool,
}

impl RunScreen {
    pub(crate) fn header(&self) -> Option<Header> {
        self.window.header(self.now, &self.zone)
    }

    /// `sends_as` names this window to the daemon, beside every message and start it sends.
    pub(crate) fn new(run: RunId, role: Role, sends_as: String, zone: TimeZone) -> Self {
        Self {
            window: RunWindow::new(run.clone(), role, sends_as),
            id: run,
            desk: WritingBox::Reading,
            keyboard: Keyboard::Run,
            on: None,
            chat_on: Stop::ChatText,
            writes: false,
            signing: None,
            comes_to: None,
            texts: Texts::default(),
            picking: None,
            model_keys: ModelKeys::default(),
            position: Position::Tail,
            chat_position: Position::Tail,
            desk_top: 0,
            keeps_in_view: false,
            folds: BTreeMap::new(),
            held_open: BTreeSet::new(),
            mark: None,
            read_on_cards: BTreeSet::new(),
            evidence: None,
            sheet: Sheet::default(),
            reads: Reads::default(),
            news: 0,
            talk: 0,
            listening: BTreeSet::new(),
            waits_for_chat: None,
            unmarked: Vec::new(),
            laid: Laid::default(),
            memo: Memo::default(),
            talk_memo: Memo::default(),
            says: None,
            now: Timestamp::from_millis(0),
            zone,
            on_display: false,
        }
    }

    /// `listed` is the run as a list has it, which the header shows until the daemon answers.
    pub(crate) fn open(&mut self, listed: Option<&RunView>, now: Timestamp) -> Turn {
        self.now = now;
        self.on_display = true;
        if let Some(run) = listed {
            // best-effort: opening asks for everything this could.
            let _ = self.window.run_read(run.clone(), now);
        }
        self.act(Action::Open)
    }

    /// Takes the person where they asked to start, now or as soon as the daemon says what the box
    /// answers.
    pub(crate) fn start_at(&mut self, at: StartsAt) -> Turn {
        match at {
            StartsAt::Reading => Turn::default(),
            StartsAt::Writing => {
                self.comes_to = Some(ComesTo::TheText);
                self.settle()
            }
            StartsAt::Decision(decision) => {
                if let Some(decision) = decision {
                    return self.go_to_decision(decision);
                }
                self.comes_to = Some(ComesTo::TheAnswer);
                self.settle()
            }
            StartsAt::Receipt { verifies } => {
                let receipt = Evidence::new(About::Record(Section::Receipt));
                let turn = self.open_evidence(receipt);
                if verifies {
                    return turn.and(self.verify());
                }
                turn
            }
            StartsAt::RaiseLimit => self.act(Action::Pick(MenuAct::RaiseLimit)),
        }
    }

    /// The person goes elsewhere. What they wrote, folded and opened stays.
    pub(crate) fn leave(&mut self, now: Timestamp) {
        self.now = now;
        // best-effort: nobody is left here to read an answer.
        let _ = self.act(Action::Leave);
        self.on_display = false;
        self.picking = None;
        self.comes_to = None;
        self.mark = None;
        self.waits_for_chat = None;
        self.reads.forget_what_was_asked();
        self.writes = false;
        self.on = None;
        self.keyboard = Keyboard::Run;
        self.position = Position::Tail;
    }

    pub(crate) fn read_as(&mut self, role: Role, now: Timestamp) -> Turn {
        self.now = now;
        self.window.read_as(role);
        self.settle()
    }

    pub(crate) fn linked(&mut self, link: Link, now: Timestamp) -> Turn {
        self.now = now;
        let mut again = Vec::new();
        if link == Link::Online {
            again.extend(self.unmarked.drain(..).map(Call::MarkOpened));
        } else {
            self.waits_for_chat = None;
            self.reads.forget_what_was_asked();
        }
        let mut reaction = self.window.linked(link);
        reaction.send.append(&mut again);
        self.take(reaction, Cause::Daemon)
    }

    pub(crate) fn tick(&mut self, now: Timestamp) -> Turn {
        self.now = now;
        if self.mark.as_ref().is_some_and(|mark| mark.until <= now) {
            self.mark = None;
        }
        let reaction = self.window.tick(now);
        self.take(reaction, Cause::Daemon)
    }

    /// When the window looks different with nothing else going on. A confirmation arms and a mark
    /// goes away sooner than the next second.
    pub(crate) fn next_tick(&self) -> i64 {
        let arms = match &self.desk {
            WritingBox::Confirming(open) => Some(open.armed_at),
            _ => None,
        };
        let marked = self.mark.as_ref().map(|mark| mark.until);
        let due = arms.into_iter().chain(marked);
        let left = due.map(|at| at.as_millis() - self.now.as_millis());
        left.filter(|left| *left > 0)
            .min()
            .unwrap_or(SECOND_MS)
            .min(SECOND_MS)
    }

    /// The run moved, by its own topic.
    pub(crate) fn run_moved(&mut self, run: RunView, now: Timestamp) -> Turn {
        self.now = now;
        self.news += 1;
        let reaction = self.window.run_read(run, now);
        self.take(reaction, Cause::Daemon)
    }

    pub(crate) fn heard(&mut self, frame: VoiceMessage, now: Timestamp) -> Turn {
        self.now = now;
        self.talk += 1;
        let reaction = self.window.heard(frame, now);
        self.take(reaction, Cause::Daemon)
    }

    pub(crate) fn answered(
        &mut self,
        call: RunCall,
        answer: Result<Value, ProtocolError>,
        now: Timestamp,
    ) -> Turn {
        self.now = now;
        self.news += 1;
        let call = match call {
            RunCall::Window(call) => *call,
            RunCall::Plan(params) => {
                let held = self.reads.plans.entry(params.document).or_default();
                held.take(decoded(answer));
                return self.settle();
            }
            RunCall::Changes(params) => {
                let path = params.path.unwrap_or_default();
                let held = self.reads.files.entry(path).or_default();
                held.take(decoded(answer));
                return self.settle();
            }
            RunCall::Receipt(_) => {
                self.reads.receipt.take(decoded(answer));
                return self.settle();
            }
            RunCall::Verify(_) => {
                self.reads.check.take(decoded(answer));
                return self.settle();
            }
            RunCall::Events(_) => {
                let page: Result<Page<Value>, _> = decoded(answer);
                self.reads.events.take(page.map(|page| page.items));
                return self.settle();
            }
        };
        if let Call::ReadChat(params) = &call {
            // A wait the pane gave up answers nobody: its answer would start a second one.
            if params.after.is_some() && self.waits_for_chat.as_ref() != Some(params) {
                return Turn::default();
            }
            self.waits_for_chat = None;
        }
        let reaction = self.answer_to(call, answer);
        self.take(reaction, Cause::Daemon)
    }

    fn answer_to(&mut self, call: Call, answer: Result<Value, ProtocolError>) -> Reaction {
        let now = self.now;
        let window = &mut self.window;
        match call {
            Call::ReadRun(_) => match decoded(answer) {
                Ok(run) => window.run_read(run, now),
                Err(error) => {
                    // Its header says it once there is a header.
                    if window.run().is_none() {
                        self.says = Some(unread_says("the run", &error));
                    }
                    window.run_unread(error)
                }
            },
            Call::Sync(_) => match decoded(answer) {
                Ok(run) => window.run_read(run, now),
                Err(error) => window.refused(error),
            },
            Call::ReadThread(_) => match decoded::<RunThread>(answer) {
                Ok(thread) => {
                    let thread = self.with_what_is_read(thread);
                    self.window.thread_read(thread)
                }
                Err(error) => window.thread_unread(error),
            },
            Call::ReadDecision(ticket, _) => match decoded(answer) {
                Ok(decision) => window.decision_read(ticket, decision, now),
                Err(error) => window.decision_unread(ticket, error),
            },
            Call::ReadVoice(params) => match decoded(answer) {
                Ok(page) => window.voice_read(&params, page, now),
                Err(error) => window.voice_unread(&params, error),
            },
            Call::KeepNote(ticket, _) => match decoded(answer) {
                Ok(decision) => window.note_kept(ticket, decision),
                Err(error) => window.note_refused(ticket, &error),
            },
            Call::MarkOpened(params) => {
                match decoded::<AckResult>(answer) {
                    Ok(ack) => window.opened_places(&params.decision_id, ack.opened_places()),
                    Err(error) if error.code == ErrorCode::Unavailable => {
                        self.unmarked.push(params);
                    }
                    // The daemon says the place is of no decision that is open.
                    Err(_) => {}
                }
                Reaction::default()
            }
            Call::Steer(ticket, _) => match answer {
                Ok(_) => window.message_accepted(ticket),
                Err(error) => window.message_refused(ticket, &error),
            },
            Call::Resolve(ticket, _) => match decoded(answer) {
                Ok(result) => window.answered(ticket, result, now),
                Err(error) => window.answer_refused(ticket, error),
            },
            Call::Interrupt(_) => match answer {
                Ok(_) => window.interrupted(),
                Err(error) => window.refused(error),
            },
            Call::Stop(_) | Call::Close(_) => match decoded(answer) {
                Ok(run) => window.run_acted(run, now),
                Err(error) => window.refused(error),
            },
            Call::Resume(_) => match decoded(answer) {
                Ok(result) => window.resumed(result, now),
                Err(error) => window.refused(error),
            },
            Call::Grant(_) => match decoded(answer) {
                Ok(result) => window.granted(result, now),
                Err(error) => window.refused(error),
            },
            Call::Delete(_) => match answer {
                Ok(_) => window.deleted(),
                Err(error) => window.refused(error),
            },
            Call::Start(_) => match decoded(answer) {
                Ok(result) => window.started(result),
                Err(error) => window.refused(error),
            },
            Call::ReadChat(_) | Call::StopChat(_) => match decoded(answer) {
                Ok(chat) => window.chat_read(chat),
                Err(error) => window.chat_unread(error),
            },
            Call::Ask(_) => match decoded(answer) {
                Ok(chat) => window.question_taken(chat),
                Err(error) => window.question_refused(error),
            },
            Call::ReadModels(refresh) => match decoded::<Vec<ProviderModelsView>>(answer) {
                Ok(lists) => window.models_read(refresh, &lists),
                Err(_) => window.models_unread(refresh),
            },
            Call::ReadProviders => match decoded::<Vec<ProviderStatusView>>(answer) {
                Ok(providers) => window.providers_read(&providers),
                // What stops a provider stays unknown, and every way on is still there.
                Err(_) => Reaction::default(),
            },
            Call::ReadQuotas(params) => match decoded(answer) {
                Ok(quotas) => window.quotas_read(params.refresh, quotas),
                Err(_) => {
                    window.quotas_unread();
                    Reaction::default()
                }
            },
            Call::PreviewGrant(ticket, _) => {
                match decoded(answer) {
                    Ok(preview) => window.grant_previewed(ticket, preview, now),
                    Err(error) => window.grant_unpreviewed(ticket, &error),
                }
                Reaction::default()
            }
        }
    }

    // The model, and what follows from it here.

    pub(crate) fn act(&mut self, action: Action) -> Turn {
        let cause = match &action {
            // The run is as the person left it when they went to the side chat.
            Action::Back | Action::Chat(ChatAct::Close) => Cause::Back,
            _ => Cause::Person,
        };
        let reaction = self.window.act(action, self.now);
        let to_the_end = reaction.to_the_end;
        let turn = self.take(reaction, cause);
        if !to_the_end {
            return turn;
        }
        self.follow();
        turn.and(self.uncover_the_thread())
    }

    fn take(&mut self, reaction: Reaction, cause: Cause) -> Turn {
        let mut turn = Turn::default();
        for call in reaction.send {
            if let Call::ReadChat(params) = &call {
                self.waits_for_chat = Some(params.clone());
            }
            turn.calls.push(call.into());
        }
        let open = matches!(self.window.writing_box(self.now), WritingBox::Confirming(_));
        match (&self.signing, open) {
            (None, true) => self.start_signing(),
            (Some(_), false) => self.end_signing(cause),
            _ => {}
        }
        match reaction.focus {
            // The run answered: the person goes on reading, and `m` writes.
            Some(Focus::Text) if cause == Cause::Person && !open => {
                self.keyboard = Keyboard::Run;
                self.on = Some(Stop::Text);
                self.writes = true;
            }
            Some(Focus::ChatText) => {
                self.keyboard = Keyboard::Chat;
                self.chat_on = Stop::ChatText;
            }
            Some(Focus::Confirmation) => self.keyboard = Keyboard::Run,
            _ => {}
        }
        turn.wants = match reaction.open {
            Some(Opens::Run { run, warnings }) => Some(Wants::StartedRun { run, warnings }),
            Some(Opens::NewRun { request, .. }) => Some(Wants::NewRun { request }),
            Some(Opens::Runs) => Some(Wants::Runs),
            Some(Opens::Usage) => {
                let usage = Evidence::new(About::Record(Section::Usage));
                return turn.and(self.open_evidence(usage));
            }
            None => None,
        };
        turn.and(self.settle())
    }

    fn start_signing(&mut self) {
        self.signing = Some(Signing {
            before: Before {
                on: self.on.take(),
                writes: self.writes,
            },
            seen: None,
            read: None,
        });
        self.writes = false;
        self.desk_top = 0;
        self.keyboard = Keyboard::Run;
        self.picking = None;
    }

    fn end_signing(&mut self, cause: Cause) {
        let signing = self.signing.take();
        let before = signing
            .map(|signing| signing.before)
            .filter(|_| cause == Cause::Back);
        self.on = before.as_ref().and_then(|before| before.on.clone());
        self.writes = before.is_some_and(|before| before.writes);
        self.desk_top = 0;
        self.picking = None;
    }

    /// Brings what this screen keeps in step with the model after it changed.
    fn settle(&mut self) -> Turn {
        self.desk = self.window.writing_box(self.now);
        self.read_again_what_changed();
        self.stand_somewhere();
        self.copy_the_texts();
        self.arrive();
        if !self.window.side_chat_is_open() {
            self.waits_for_chat = None;
            if self.keyboard == Keyboard::Chat {
                self.keyboard = Keyboard::Run;
            }
        }
        if !self.on_display {
            return Turn::default();
        }
        self.listen_to_the_open_steps()
            .and(self.tell_what_was_read())
            .and(self.read_the_evidence())
    }

    fn read_again_what_changed(&mut self) {
        let (Some(signing), WritingBox::Confirming(open)) = (&mut self.signing, &self.desk) else {
            return;
        };
        let read = Some(ReadToSign {
            lines: open.lines.clone(),
            inputs: open.unchecked_inputs.clone(),
            answers: open.answers.clone(),
            notes: open.notes.clone(),
            asks: open.acknowledge.as_ref().map(|asks| asks.heading.clone()),
        });
        if signing.read != read {
            signing.read = read;
            signing.seen = None;
        }
    }

    /// Puts the person where they asked to start, once the box is there. A run whose first step
    /// waits for an answer takes them to the answer.
    fn arrive(&mut self) {
        let Some(comes_to) = self.comes_to else {
            return;
        };
        let Some(writing) = self.writing() else {
            return;
        };
        let answers = matches!(writing.to, AddresseeKind::Decision { .. });
        let main = writing.main().map(|main| Stop::Button(main.press.clone()));
        match (comes_to, main) {
            (_, Some(main)) if answers => {
                self.on = Some(main);
                self.writes = false;
                self.keyboard = Keyboard::Run;
            }
            (ComesTo::TheText, _) if !answers => self.write(),
            // The daemon still says what the box is for, or what the decision offers.
            _ => return,
        }
        self.keeps_in_view = true;
        self.comes_to = None;
    }

    /// Keeps the cursor on something the box still has.
    fn stand_somewhere(&mut self) {
        match &self.desk {
            WritingBox::Confirming(open) => {
                let starts_at = if open.reads_again {
                    Stop::ReadAgain
                } else if open.limit.is_some() {
                    Stop::LimitAmount
                } else {
                    Stop::Confirm
                };
                let gone = match &self.on {
                    None => true,
                    Some(Stop::ReadAgain) => !open.reads_again,
                    // A run that moved has to be read again before anything else.
                    Some(Stop::Confirm) => open.reads_again,
                    Some(_) => false,
                };
                if gone {
                    self.writes = starts_at == Stop::LimitAmount;
                    self.on = Some(starts_at);
                    self.keeps_in_view = true;
                }
            }
            WritingBox::Writing(writing) => {
                let gone = match &self.on {
                    Some(Stop::Amount) => writing.amount.is_none(),
                    Some(Stop::Question { decision, .. } | Stop::Value { decision, .. }) => {
                        self.window.questions(decision).is_none()
                    }
                    Some(Stop::Button(press)) => {
                        !writing.buttons.iter().any(|button| button.press == *press)
                    }
                    Some(Stop::Model) => {
                        writing.buttons.iter().all(|button| button.model.is_none())
                    }
                    Some(Stop::Leeway) => writing.leeway.is_none(),
                    Some(Stop::Way(choice)) => !self.ways().iter().any(|way| way.choice == *choice),
                    Some(Stop::DropQuote) => writing.quote.is_none(),
                    Some(Stop::KeepNote) => !writing.keeps_note,
                    Some(Stop::OpenNote(at) | Stop::RemoveNote(at)) => *at >= writing.notes.len(),
                    Some(Stop::OtherDecision(_)) => writing.which.is_none(),
                    _ => false,
                };
                if gone {
                    self.on = None;
                    self.writes = false;
                }
            }
            WritingBox::Reading | WritingBox::ReadOnly(_) => {
                let in_the_box = matches!(
                    self.on,
                    Some(Stop::Text | Stop::Model | Stop::Button(_) | Stop::Leeway | Stop::Way(_))
                );
                if in_the_box {
                    self.on = None;
                }
                self.writes = false;
            }
        }
    }

    /// The model trims and moves the words of a box, and this copy keeps the cursor.
    fn copy_the_texts(&mut self) {
        fn follow(copy: &mut TextEditBuffer, words: &str) {
            if copy.as_str() != words {
                *copy = TextEditBuffer::from_lines(words);
            }
        }
        match &self.desk {
            WritingBox::Writing(writing) => {
                follow(&mut self.texts.text, &writing.text);
                if let Some(amount) = &writing.amount {
                    follow(&mut self.texts.amount, &amount.text);
                }
            }
            WritingBox::Confirming(open) => {
                if let Some(limit) = &open.limit {
                    follow(&mut self.texts.limit, &limit.amount.text);
                }
            }
            WritingBox::Reading | WritingBox::ReadOnly(_) => self.texts.text.clear(),
        }
        follow(&mut self.texts.question, &self.window.chat_box().text);
    }

    fn listen_to_the_open_steps(&mut self) -> Turn {
        let mut open = BTreeSet::new();
        for (row, _) in self.rows_shown().filter(|(_, is_open)| *is_open) {
            if let ThreadEntryBody::Step { sessions, .. } = &row.body {
                open.extend(sessions.iter().cloned());
            }
        }
        // The evidence of a step ends with what its agent said.
        open.extend(self.sessions_of_the_evidence());
        let closed: Vec<SessionId> = self.listening.difference(&open).cloned().collect();
        let opened: Vec<SessionId> = open.difference(&self.listening).cloned().collect();
        self.listening = open;
        let mut calls = Vec::new();
        for session in closed {
            calls.extend(
                self.window
                    .act(Action::StopListening(session), self.now)
                    .send,
            );
        }
        for session in opened {
            calls.extend(self.window.act(Action::ListenTo(session), self.now).send);
        }
        Turn::calls(calls.into_iter().map(RunCall::from))
    }

    fn sessions_of_the_evidence(&self) -> Vec<SessionId> {
        match self.evidence.as_ref().map(|open| &open.about) {
            Some(About::Step { document, step }) => self.work_on(document, step).sessions,
            _ => Vec::new(),
        }
    }

    /// Asks for what the open evidence lacks.
    fn read_the_evidence(&mut self) -> Turn {
        let mut calls = Vec::new();
        let open = self.evidence.as_ref().map(|open| open.about.clone());
        if let Some(document) = open.as_ref().and_then(About::plan) {
            calls.extend(self.ask_for_the_plan(document));
        }
        if let (Some(open), Some(run)) = (open, self.window.run()) {
            match open {
                About::Step { .. }
                | About::Proofs { .. }
                | About::Touches { .. }
                | About::Cost { .. }
                | About::Sources { .. }
                | About::Findings => {}
                About::File { path } => {
                    calls.extend(self.reads.ask_file(&self.id, &path, &run.head_commit));
                }
                // The steps say when each one ran, which the events do.
                About::Record(Section::Events | Section::Steps) => {
                    calls.extend(self.reads.ask_newer_events(&self.id, run.revision));
                }
                About::Record(Section::Receipt) => {
                    let receipt = run.receipt.as_ref();
                    calls.extend(
                        receipt.and_then(|receipt| self.reads.ask_receipt(&self.id, receipt)),
                    );
                }
                About::Record(Section::Usage | Section::Details) => {}
            }
        }
        Turn::calls(calls)
    }

    // What is folded.

    pub(crate) fn entries(&self) -> &[ThreadEntry] {
        (self.window.thread()).map_or(&[], |thread| thread.entries.as_slice())
    }

    /// The row called `id`, and the entry that has it inside when one does.
    fn row(&self, id: &str) -> Option<(&ThreadEntry, Option<&ThreadEntry>)> {
        self.entries().iter().find_map(|entry| {
            if entry.id == id {
                return Some((entry, None));
            }
            let row = entry.inside().iter().find(|row| row.id == id)?;
            Some((row, Some(entry)))
        })
    }

    /// The rows of the thread from top to bottom, each with whether it is open. The ones inside
    /// another are among them while their list is open.
    fn rows_shown(&self) -> impl DoubleEndedIterator<Item = (&ThreadEntry, bool)> {
        self.entries().iter().flat_map(|entry| {
            let is_open = self.is_entry_open(entry);
            let lists = is_open && self.is_open(&Fold::Visits(entry.id.clone()), false);
            let inside = if lists { entry.inside() } else { &[] };
            let inside = inside.iter().map(|row| (row, self.is_inside_open(row)));
            inside.chain(std::iter::once((entry, is_open)))
        })
    }

    /// Whether `entry` shows what it has inside.
    pub(crate) fn is_entry_open(&self, entry: &ThreadEntry) -> bool {
        let by_itself = opens_by_itself(entry) || self.held_open.contains(&entry.id);
        has_something_inside(entry) && self.is_open(&Fold::Row(entry.id.clone()), by_itself)
    }

    /// The same of a row inside another one, whose line says what came of it. None opens by itself.
    pub(crate) fn is_inside_open(&self, row: &ThreadEntry) -> bool {
        has_something_inside(row) && self.is_open(&Fold::Row(row.id.clone()), false)
    }

    pub(crate) fn is_row_open(&self, id: &str) -> Option<bool> {
        let (row, holder) = self.row(id)?;
        Some(match holder {
            Some(_) => self.is_inside_open(row),
            None => self.is_entry_open(row),
        })
    }

    pub(crate) fn is_open(&self, fold: &Fold, by_itself: bool) -> bool {
        self.folds.get(fold).copied().unwrap_or(by_itself)
    }

    fn fold(&mut self, fold: Fold, open: bool) {
        self.folds.insert(fold, open);
    }

    /// Which rows of the thread stay as they are, whatever arrives: every one of them for somebody
    /// who reads above the end, and at the end the one with the cursor and the ones they opened
    /// something in.
    fn keeps(&self) -> impl Fn(&ThreadEntry) -> bool + '_ {
        let on = self.row_with_the_cursor().map(str::to_string);
        move |entry| {
            let is_kept = |row: &ThreadEntry| {
                let mut opened = self.folds.iter().filter(|(_, is_open)| **is_open);
                on.as_ref() == Some(&row.id) || opened.any(|(fold, _)| fold.is_in(row))
            };
            !self.position.follows() || entry.with_inside().any(is_kept)
        }
    }

    /// The row of the thread the cursor is in, which can be inside another one.
    fn row_with_the_cursor(&self) -> Option<&str> {
        let on = self.on.as_ref()?;
        let roll = &self.laid.thread.roll;
        let (piece, _) = roll.shown(roll.row_with(on)?, 1).next()?;
        piece.id.entry()
    }

    /// `thread` with the rows that stay as they are, the open ones open.
    fn with_what_is_read(&mut self, thread: RunThread) -> RunThread {
        let (before, keeps) = (self.window.thread(), self.keeps());
        let thread = rows_kept(before, thread, &keeps);
        let held_open = held_open(before, &self.held_open, &thread, &keeps);
        drop(keeps);
        self.held_open = held_open;
        thread
    }

    // Going places.

    /// Takes the person to a row, and opens the one that has it inside.
    pub(crate) fn go_to_entry(&mut self, entry: &str) -> Turn {
        let Some((_, holder)) = self.row(entry) else {
            return Turn::default();
        };
        if let Some(holder) = holder.map(|holder| holder.id.clone()) {
            self.fold(Fold::Row(holder.clone()), true);
            self.fold(Fold::Visits(holder), true);
        }
        let piece = PieceId::Entry(entry.to_string());
        self.position = Position::on(piece, &self.laid.thread, &self.position);
        self.mark = Some(Landing::on(entry, None, self.now));
        self.keyboard = Keyboard::Run;
        if self.laid.covers == Some(Keyboard::Evidence) {
            self.evidence = None;
        }
        self.settle()
    }

    /// The open decision that `entry` is, for somebody who may answer it.
    fn waits_at(&self, entry: &str) -> Option<DecisionId> {
        let (entry, _) = self.row(entry)?;
        let ThreadEntryBody::Decision { decision, .. } = &entry.body else {
            return None;
        };
        let answers = |waits: WaitingDecision| waits.answerable && waits.decision == *decision;
        let waits = self.window.decision_in_the_box() == Some(decision)
            || self.window.waiting().into_iter().any(answers);
        waits.then(|| decision.clone())
    }

    pub(crate) fn open_evidence(&mut self, evidence: Evidence) -> Turn {
        let mut turn = Turn::default();
        for part in evidence.opens() {
            let document = evidence.about.plan().cloned();
            turn = turn.and(self.act(Action::Opened { part, document }));
        }
        self.sheet = Sheet::default();
        self.reads.try_again();
        self.evidence = Some(evidence);
        self.keyboard = Keyboard::Evidence;
        self.writes = false;
        turn.and(self.settle())
    }

    pub(crate) fn close_evidence(&mut self) -> Turn {
        self.evidence = None;
        self.keyboard = Keyboard::Run;
        self.settle()
    }

    /// Brings an open decision to the box, and what it is about to the thread.
    pub(crate) fn go_to_decision(&mut self, decision: DecisionId) -> Turn {
        self.evidence = None;
        self.keyboard = Keyboard::Run;
        self.position = Position::Tail;
        self.on = None;
        self.writes = false;
        let mut turn = Turn::default();
        if self.laid.covers == Some(Keyboard::Chat) {
            turn = self.act(Action::Chat(ChatAct::Close));
        }
        let turn = turn.and(self.act(Action::GoTo(decision)));
        self.comes_to = Some(ComesTo::TheAnswer);
        turn.and(self.settle())
    }

    /// The first question the decision in the box cannot be answered without, by what answers it
    /// in the thread.
    fn question_left(&self) -> Option<Stop> {
        let decision = self.window.decision_in_the_box()?;
        let card = self.window.questions(decision)?;
        let left = card.rows.into_iter().find(|row| row.is_missing())?;
        let mut stops = self.laid.thread.roll.stops().map(|(_, stop)| stop);
        let answers = stops.find(|stop| {
            matches!(stop, Stop::Question { question, .. } | Stop::Value { question, .. }
                if *question == left.id)
        });
        answers.cloned()
    }

    fn go_to_the_question_left(&mut self) -> Turn {
        let question = self.question_left();
        let turn = self.act(Action::Back);
        if let Some(question) = question {
            self.stand_on(question);
            self.keeps_in_view = true;
        }
        turn
    }

    /// Starts writing in the box, for somebody who just started this run.
    pub(crate) fn write(&mut self) {
        self.on = Some(Stop::Text);
        self.writes = true;
        self.keyboard = Keyboard::Run;
    }

    fn go_to_reference(&mut self, to: &ReferenceTarget) -> Turn {
        let covers = self.laid.covers == Some(Keyboard::Chat);
        match to {
            ReferenceTarget::Entry { id } => {
                let turn = self.go_to_entry(id);
                if covers {
                    return turn.and(self.act(Action::Chat(ChatAct::Close)));
                }
                turn
            }
            ReferenceTarget::Task { document, task } => {
                self.open_evidence(Evidence::new(About::Step {
                    document: document.clone(),
                    step: task.clone(),
                }))
            }
            ReferenceTarget::Choice { document, choice } => {
                self.go_to_the_choice(document, choice);
                if covers {
                    return self.act(Action::Chat(ChatAct::Close));
                }
                Turn::default()
            }
            ReferenceTarget::Line {
                path,
                line,
                removed,
            } => {
                let aim = Aim {
                    part: Part::ChangedFile { path: path.clone() },
                    line: u32::try_from(*line).ok(),
                    removed: *removed,
                };
                self.open_evidence(Evidence::at(About::File { path: path.clone() }, aim))
            }
            ReferenceTarget::File { path } => {
                self.open_evidence(Evidence::new(About::File { path: path.clone() }))
            }
            ReferenceTarget::Finding { id } => self.open_evidence(finding(id)),
            ReferenceTarget::Record => {
                self.open_evidence(Evidence::new(About::Record(Section::Events)))
            }
        }
    }

    /// What is beside the open evidence in its own card, in the order the card shows it.
    pub(crate) fn beside_the_evidence(&self) -> Vec<About> {
        let Some(open) = &self.evidence else {
            return Vec::new();
        };
        let entries = self.entries().iter().rev();
        match &open.about {
            About::Step { document, .. } => {
                let steps = self.steps_beside(document).into_iter();
                let steps = steps.map(|step| About::Step {
                    document: document.clone(),
                    step,
                });
                steps.collect()
            }
            About::File { path } => {
                let mut changes = entries.filter_map(|entry| match &entry.body {
                    ThreadEntryBody::Changes { files, .. }
                        if files.iter().any(|file| file.path == *path) =>
                    {
                        Some(files)
                    }
                    _ => None,
                });
                let files = changes.next().into_iter().flatten();
                files
                    .map(|file| About::File {
                        path: file.path.clone(),
                    })
                    .collect()
            }
            About::Record(_) => Section::ALL.into_iter().map(About::Record).collect(),
            About::Proofs { .. }
            | About::Touches { .. }
            | About::Cost { .. }
            | About::Sources { .. }
            | About::Findings => Vec::new(),
        }
    }

    fn step_beside(&mut self, by: isize) -> Turn {
        let all = self.beside_the_evidence();
        let at = (self.evidence.as_ref())
            .and_then(|open| all.iter().position(|about| *about == open.about));
        let next = at.and_then(|at| at.checked_add_signed(by));
        match next.and_then(|next| all.get(next)) {
            Some(about) => self.open_evidence(Evidence::new(about.clone())),
            None => Turn::default(),
        }
    }

    // What the painter reads.

    pub(crate) fn writing(&self) -> Option<&Writing> {
        match &self.desk {
            WritingBox::Writing(writing) => Some(writing),
            _ => None,
        }
    }

    pub(crate) fn confirmation(&self) -> Option<&Confirmation> {
        match &self.desk {
            WritingBox::Confirming(open) => Some(open),
            _ => None,
        }
    }

    /// The painter showed the confirmation as far as this row.
    pub(crate) fn saw(&mut self, rows: usize) {
        if let Some(signing) = &mut self.signing {
            signing.seen = signing.seen.max(Some(rows));
        }
    }

    fn saw_it_all(&self) -> bool {
        let rows = self.laid.above_text.roll.rows();
        let seen = self.signing.as_ref().and_then(|signing| signing.seen);
        seen.is_some_and(|seen| seen >= rows)
    }

    // The keys that move and press.

    /// The stops of the run's own column that are on screen or a scroll away.
    fn stops(&self) -> Vec<Stop> {
        self.each_stop().cloned().collect()
    }

    fn each_stop(&self) -> impl Iterator<Item = &Stop> {
        let laid = &self.laid;
        let confirming = self.confirmation().is_some();
        let thread = laid.thread.roll.stops().map(|(_, stop)| stop);
        let above = laid.above_text.roll.stops().map(|(_, stop)| stop);
        let reads = !confirming;
        (laid.header.iter().filter(move |_| reads))
            .chain(thread.filter(move |_| reads && laid.covers.is_none()))
            .chain(&laid.question)
            .chain(above)
            .chain(&laid.desk)
    }

    /// The stop Tab goes to first: the one at the top of what the person reads, and with the
    /// thread covered, the first of the box.
    fn first_in_view(&self, stops: &[Stop]) -> usize {
        let laid = &self.laid;
        if laid.covers.is_some() {
            return laid.header.len().min(stops.len().saturating_sub(1));
        }
        let mut thread = laid.thread.roll.stops();
        let shown = thread.find(|(row, _)| *row >= laid.thread.top);
        let shown = shown.map(|(_, stop)| stop);
        let at = shown.and_then(|shown| stops.iter().position(|stop| stop == shown));
        at.unwrap_or(0)
    }

    fn step(&mut self, by: isize) {
        self.keeps_in_view = true;
        match self.keyboard {
            Keyboard::Run => {}
            Keyboard::Chat => return self.step_in_chat(by),
            Keyboard::Evidence => {
                let chat = by > 0 && self.window.side_chat_is_open();
                self.keyboard = if chat { Keyboard::Chat } else { Keyboard::Run };
                return;
            }
        }
        let stops = self.stops();
        let at = (self.on.as_ref()).and_then(|on| stops.iter().position(|stop| stop == on));
        let next = match at {
            Some(at) => at.checked_add_signed(by),
            None => Some(self.first_in_view(&stops)),
        };
        self.writes = false;
        match next.and_then(|next| stops.get(next)) {
            Some(stop) => self.stand_on(stop.clone()),
            None => self.leave_the_column(by, &stops),
        }
    }

    /// Puts the cursor on something. A field is ready to write in only where nothing else can be
    /// done with it.
    fn stand_on(&mut self, stop: Stop) {
        self.writes = matches!(stop, Stop::LimitAmount);
        if self.laid.thread.roll.row_with(&stop).is_some() && self.position.follows() {
            let pane = &self.laid.thread;
            self.position = Position::at(pane, pane.top, &self.position);
        } else if self.laid.thread.ends() && self.is_in_the_box(&stop) {
            self.follow();
        }
        self.on = Some(stop);
    }

    fn is_in_the_box(&self, stop: &Stop) -> bool {
        let laid = &self.laid;
        laid.question.contains(stop)
            || laid.desk.contains(stop)
            || laid.above_text.roll.row_with(stop).is_some()
    }

    /// Whether Tab has somewhere to go from the run's column.
    fn has_something_to_stand_on(&self) -> bool {
        let beside = self.evidence.is_some() || self.window.side_chat_is_open();
        beside || self.each_stop().next().is_some()
    }

    /// Tab went past an end of the column: on to what is open beside it, else around. Whoever
    /// comes back from there starts over in the column.
    fn leave_the_column(&mut self, by: isize, stops: &[Stop]) {
        let evidence = self.evidence.is_some();
        let chat = self.window.side_chat_is_open();
        let confirming = self.confirmation().is_some();
        let beside = [(evidence, Keyboard::Evidence), (chat, Keyboard::Chat)];
        let mut beside = beside.into_iter().filter(|(open, _)| *open && !confirming);
        let next = if by > 0 {
            beside.next()
        } else {
            beside.next_back()
        };
        if let Some((_, part)) = next {
            self.keyboard = part;
            self.on = None;
            return;
        }
        let around = if by > 0 { stops.first() } else { stops.last() };
        if let Some(stop) = around.cloned() {
            self.stand_on(stop);
        }
    }

    fn chat_stops(&self) -> Vec<Stop> {
        let exchanges = self.laid.chat.roll.stops().map(|(_, stop)| stop);
        exchanges.chain(&self.laid.chat_desk).cloned().collect()
    }

    fn step_in_chat(&mut self, by: isize) {
        let stops = self.chat_stops();
        let at = stops.iter().position(|stop| *stop == self.chat_on);
        let next = at.and_then(|at| at.checked_add_signed(by));
        if let Some(stop) = next.and_then(|next| stops.get(next)) {
            self.chat_on = stop.clone();
            return;
        }
        self.chat_on = Stop::ChatText;
        self.keyboard = Keyboard::Run;
        self.on = None;
    }

    /// Closes what lies over the thread on a terminal too narrow for both.
    fn uncover_the_thread(&mut self) -> Turn {
        match self.laid.covers {
            Some(Keyboard::Evidence) => self.close_evidence(),
            Some(Keyboard::Chat) => self.act(Action::Chat(ChatAct::Close)),
            Some(Keyboard::Run) | None => Turn::default(),
        }
    }

    fn follow(&mut self) {
        self.position = Position::end(self.window.starts_at());
    }

    fn scroll(&mut self, by: isize) {
        self.keeps_in_view = false;
        match self.keyboard {
            Keyboard::Chat => {
                let pane = &self.laid.chat;
                let top = pane.scrolled(by);
                self.chat_position = if top >= pane.last_top() {
                    Position::Tail
                } else {
                    Position::at(pane, top, &self.chat_position)
                };
            }
            _ if self.reads_the_box() => {
                self.desk_top = self.laid.above_text.scrolled(by);
            }
            _ => {
                let pane = &self.laid.thread;
                let top = pane.scrolled(by);
                if top >= pane.last_top() && by >= 0 {
                    self.follow();
                } else {
                    self.position = Position::at(pane, top, &self.position);
                }
            }
        }
    }

    /// Whether the arrows go over what the box shows: there is a confirmation to read, or the
    /// person asked for what the box has no room for, or the thread is covered.
    pub(super) fn reads_the_box(&self) -> bool {
        self.confirmation().is_some() || self.on == Some(Stop::ReadOn) || self.laid.covers.is_some()
    }

    /// The rows a page goes: one less than what shows, so a row of the last page stays in sight.
    fn page(&self) -> isize {
        let pane = match self.keyboard {
            Keyboard::Chat => &self.laid.chat,
            _ if self.reads_the_box() => &self.laid.above_text,
            _ => &self.laid.thread,
        };
        isize::try_from(pane.height.saturating_sub(1).max(1)).unwrap_or(1)
    }

    fn move_line(&mut self, by: isize, extends: bool) {
        let Some(open) = &mut self.evidence else {
            return;
        };
        if extends {
            open.from.get_or_insert(open.on);
        } else {
            open.from = None;
        }
        open.on = self.sheet.step(open.on, by);
        self.keeps_in_view = true;
    }

    pub(crate) fn item(&self) -> Option<&Item> {
        self.sheet.items.get(self.evidence.as_ref()?.on)
    }

    /// What the cursor is on, as a note or a question about it quotes it.
    pub(crate) fn quoted(&self) -> Option<Quoted> {
        match self.keyboard {
            Keyboard::Evidence => self.sheet.quoted(self.evidence.as_ref()?.range()),
            Keyboard::Run => self.place_under_the_cursor(),
            Keyboard::Chat => None,
        }
    }

    fn press(&mut self, stop: Stop) -> Turn {
        match stop {
            Stop::Route(step) => {
                let entry = self.window.row_of(&step).map(str::to_string);
                let Some(entry) = entry else {
                    return Turn::default();
                };
                // One that waits for an answer is in the box, and the thread only names it.
                if let Some(decision) = self.waits_at(&entry) {
                    return self.go_to_decision(decision);
                }
                self.go_to_entry(&entry)
            }
            Stop::Checkpoint => self.act(Action::ResumeFromCheckpoint),
            Stop::OtherRun(run) => Turn::wants(Wants::Run(run)),
            Stop::Words(entry) => self.turn_over(Fold::Words(entry), false),
            Stop::Files(entry) => self.turn_over(Fold::Files(entry), false),
            Stop::Row(row) => {
                let open = self.is_row_open(&row).unwrap_or(false);
                self.fold(Fold::Row(row), !open);
                self.settle()
            }
            Stop::Visits(row) => self.turn_over(Fold::Visits(row), false),
            Stop::FurtherBack(session) => self.act(Action::ReadFurtherBack(session)),
            Stop::Relay(at) => {
                // What it says is short, so it comes into view with its line.
                self.keeps_in_view = true;
                self.turn_over(Fold::Relay(at), false)
            }
            Stop::TakesOver { agent_profile, .. } => {
                Turn::wants(Wants::WhoTakesOver { agent_profile })
            }
            Stop::Tools(session, call) => {
                let by_itself = self.rests_open(&session, call);
                self.turn_over(Fold::Tools(session, call), by_itself)
            }
            Stop::Call(session, call) => self.turn_over(Fold::Call(session, call), false),
            Stop::Finding { finding: id, .. } => self.open_evidence(finding(&id)),
            Stop::SendAgain(ticket) => self.act(Action::SendAgain(ticket)),
            Stop::TakeBack(ticket) => self.act(Action::TakeBack(ticket)),
            Stop::PlanRound(entry) => {
                let held = self.held_open.remove(&entry);
                self.turn_over(Fold::Round(entry), held)
            }
            Stop::PlanPart { entry, block } => {
                self.go_to_block(&entry, &block, None);
                Turn::default()
            }
            Stop::PlanPlace {
                entry,
                block,
                place,
                nth,
            } => self.press_the_place(&entry, &block, (&place, nth)),
            Stop::PlanLink { entry, to, .. } => self.follow_the_link(&entry, to),
            Stop::File { path, .. } | Stop::Warning(path) => {
                self.open_evidence(Evidence::new(About::File { path }))
            }
            Stop::Receipt => self.open_evidence(Evidence::new(About::Record(Section::Receipt))),
            Stop::Answer(decision) | Stop::OtherDecision(decision) => self.go_to_decision(decision),
            Stop::Question { decision, question } => {
                let card = self.window.questions(&decision);
                let rows = card.map(|card| card.rows).unwrap_or_default();
                let held = rows.into_iter().find(|row| row.id == question);
                let answer = held.map(|row| row.answer).unwrap_or_default();
                self.texts.answer = TextEditBuffer::from_text(answer);
                self.writes = true;
                Turn::default()
            }
            Stop::Value {
                decision,
                question,
                value,
                chosen,
            } => {
                let answer = (!chosen).then(|| value.clone());
                // The same answer goes by another name once it is chosen, or taken back.
                self.on = Some(Stop::Value {
                    decision: decision.clone(),
                    question: question.clone(),
                    value,
                    chosen: !chosen,
                });
                self.act(Action::AnswerQuestion {
                    decision,
                    question,
                    answer,
                })
            }
            Stop::OpenNote(at) => match self.note(at) {
                Some(note) => self.act(Action::OpenNote(note)),
                None => Turn::default(),
            },
            Stop::RemoveNote(at) => match self.note(at) {
                Some(note) => self.act(Action::RemoveNote(note)),
                None => Turn::default(),
            },
            Stop::ReadOn => {
                let pane = &self.laid.above_text;
                let page = isize::try_from(pane.height.max(1)).unwrap_or(1);
                self.desk_top = if pane.ends() { 0 } else { pane.scrolled(page) };
                Turn::default()
            }
            Stop::Leeway => self.show_the_ways(self.ways().is_empty()),
            Stop::Way(choice) => self.act(Action::Leeway(LeewayAct::Pick(choice))),
            Stop::DropQuote => self.act(Action::DropQuote),
            Stop::KeepNote => self.act(Action::KeepNote),
            Stop::Text | Stop::Amount | Stop::LimitAmount => {
                self.writes = true;
                Turn::default()
            }
            Stop::Recipient => {
                self.pick_recipient();
                Turn::default()
            }
            Stop::Model => self.open_the_models(),
            Stop::Button(press) => self.act(Action::Press(press)),
            Stop::ReadAgain => {
                if let Some(signing) = &mut self.signing {
                    signing.seen = None;
                }
                self.desk_top = 0;
                self.act(Action::ReadAgain)
            }
            Stop::Cap => {
                self.pick_cap();
                Turn::default()
            }
            Stop::Node => {
                self.pick_node();
                Turn::default()
            }
            Stop::Place(place) => self.open_place(&place),
            Stop::Accept => {
                let accepted = self
                    .confirmation()
                    .and_then(|open| open.acknowledge.as_ref())
                    .is_some_and(|asks| asks.accepted);
                self.act(Action::Accept(!accepted))
            }
            Stop::Confirm => self.act(Action::Confirm),
            Stop::Back => self.act(Action::Back),
            Stop::Cite { exchange, cite } => match self.cited(exchange, cite) {
                Some(cited) => self.go_to_reference(&cited.to),
                None => Turn::default(),
            },
            Stop::UseDraft(id) => self.act(Action::Chat(ChatAct::UseDraft(id))),
            Stop::CopyAnswer(id) => match self.answer_of(id) {
                Some(words) => Turn::wants(Wants::Copy {
                    what: "the answer",
                    words,
                }),
                None => Turn::default(),
            },
            Stop::EndAnswer => self.act(Action::Chat(ChatAct::Stop)),
            Stop::AskAgain(id) => self.act(Action::Chat(ChatAct::AskAgain(id))),
            Stop::Suggestion(at) => {
                let question = self.window.chat_box().suggestions.into_iter().nth(at);
                self.chat_on = Stop::ChatText;
                match question {
                    Some(question) => self.act(Action::Chat(ChatAct::Suggest(question))),
                    None => Turn::default(),
                }
            }
            Stop::DropAbout => self.act(Action::Chat(ChatAct::DropAbout)),
            Stop::ChatText => self.act(Action::Chat(ChatAct::Ask)),
        }
    }

    fn turn_over(&mut self, fold: Fold, by_itself: bool) -> Turn {
        let open = self.is_open(&fold, by_itself);
        self.fold(fold, !open);
        self.settle()
    }

    /// Whether a group of tool calls shows them before anybody asks.
    fn rests_open(&self, session: &SessionId, first: u64) -> bool {
        use yunta_render::run_window::{Said, TalkLine};
        let talk = self.window.talk(std::slice::from_ref(session), session);
        let mut groups = talk.iter().filter_map(|line| match line {
            TalkLine::Said {
                said: Said::Tools(group),
                ..
            } => Some(group),
            _ => None,
        });
        let group = groups.find(|group| group.calls.first().map(|row| row.call.id) == Some(first));
        group.is_some_and(|group| !group.rests_folded())
    }

    /// Opens every group of tool calls of the step the person is in, or folds them all.
    fn turn_the_tools_over(&mut self) -> Turn {
        let groups = self.tools_of_the_step();
        let open: Vec<bool> = groups
            .iter()
            .map(|(session, call)| {
                let fold = Fold::Tools(session.clone(), *call);
                self.is_open(&fold, self.rests_open(session, *call))
            })
            .collect();
        let opens = open.iter().any(|open| !open);
        for (session, call) in groups {
            self.fold(Fold::Tools(session, call), opens);
        }
        self.settle()
    }

    /// The groups of tool calls of the step the cursor is in, else of the last open one.
    pub(crate) fn tools_of_the_step(&self) -> Vec<(SessionId, u64)> {
        let at = self.row_with_the_cursor();
        let mut steps = self.rows_shown().rev().filter_map(|(row, is_open)| {
            let is_it = at.map_or(is_open, |at| row.id == at);
            match &row.body {
                ThreadEntryBody::Step { sessions, .. } if is_it => Some(sessions),
                _ => None,
            }
        });
        let Some(sessions) = steps.next() else {
            return Vec::new();
        };
        let groups = self
            .laid
            .thread
            .roll
            .stops()
            .filter_map(|(_, stop)| match stop {
                Stop::Tools(session, call) if sessions.contains(session) => {
                    Some((session.clone(), *call))
                }
                _ => None,
            });
        groups.collect()
    }

    fn note(&self, at: usize) -> Option<KeptNote> {
        self.writing()?.notes.get(at).cloned()
    }

    fn exchange(&self, id: u64) -> Option<yunta_render::run_window::ExchangeView> {
        self.window
            .side_chat()
            .into_iter()
            .find_map(|row| match row {
                ChatRow::Exchange(exchange) if exchange.id == Some(id) => Some(*exchange),
                _ => None,
            })
    }

    fn cited(&self, exchange: u64, cite: usize) -> Option<RunReference> {
        self.exchange(exchange)?.cites.into_iter().nth(cite)
    }

    fn answer_of(&self, id: u64) -> Option<String> {
        Some(self.exchange(id)?.answer)
    }

    /// Opens a place nobody opened, from the confirmation that lists it.
    fn open_place(&mut self, place: &str) -> Turn {
        let decision = self.window.decision_in_the_box();
        let document = decision.and_then(|decision| self.window.plan_of(decision));
        let document = document.cloned();
        let read = document.as_ref();
        let read = read.and_then(|document| self.block_of_the_place(document, place));
        if let Some((part, entry, block)) = read {
            self.go_to_block(&entry, &block, None);
            return self.act(Action::Opened { part, document });
        }
        let (kind, name) = place.split_once(':').unwrap_or((place, ""));
        let about = match (kind, document, TaskId::parse(name)) {
            ("file", ..) => About::File {
                path: name.to_string(),
            },
            ("findings", ..) => About::Findings,
            ("step", Some(document), Ok(step)) => About::Step { document, step },
            _ => return Turn::default(),
        };
        self.open_evidence(Evidence::new(about))
    }

    fn press_item(&mut self) -> Turn {
        let Some(does) = self.item().and_then(|item| item.does.clone()) else {
            return Turn::default();
        };
        match does {
            ItemAct::Fold { name, open } => {
                if let Some(evidence) = &mut self.evidence {
                    evidence.folds.insert(name, open);
                }
                Turn::default()
            }
            ItemAct::EventsFurtherBack => Turn::calls(self.reads.ask_older_events(&self.id)),
            ItemAct::NextStep => {
                self.filter_by_the_next_step();
                Turn::default()
            }
            ItemAct::NextKind => {
                self.filter_by_the_next_kind();
                Turn::default()
            }
            ItemAct::Verify => self.verify(),
            ItemAct::TryAgain => {
                self.reads.try_again();
                self.settle()
            }
            ItemAct::Press(stop) => self.press(stop),
            ItemAct::Copy { what, words } => Turn::wants(Wants::Copy { what, words }),
            ItemAct::SaveReceipt => Turn::wants(Wants::SaveReceipt),
            ItemAct::Open(evidence) => self.open_evidence(*evidence),
            ItemAct::Entry(entry) => self.go_to_entry(&entry),
            ItemAct::CompareInHealth => Turn::wants(Wants::CompareInHealth),
        }
    }

    pub(super) fn verify(&mut self) -> Turn {
        Turn::calls(self.reads.ask_to_verify(&self.id))
    }

    fn filter_by_the_next_step(&mut self) {
        let events = self.reads.events.held.iter();
        let steps = events.filter_map(|event| self.step_of(event)).collect();
        if let Some(open) = &mut self.evidence {
            open.step = next_of(steps, open.step.take());
        }
    }

    fn filter_by_the_next_kind(&mut self) {
        let events = self.reads.events.held.iter();
        let kinds = events.map(|event| event.kind.clone()).collect();
        if let Some(open) = &mut self.evidence {
            open.kind = next_of(kinds, open.kind.take());
        }
    }

    /// The step an event is about, by its own word or by the decision or the session it names.
    pub(crate) fn step_of(&self, event: &Recorded) -> Option<String> {
        let run = self.window.run();
        let decision = event.decision.as_deref().and_then(|id| {
            let mut decisions = run.iter().flat_map(|run| &run.decisions);
            decisions.find(|held| held.id.as_str() == id)
        });
        let session = event.session.as_deref().and_then(|id| {
            let mut sessions = run.iter().flat_map(|run| &run.sessions);
            sessions.find(|held| held.id.as_str() == id)
        });
        (event.node.clone())
            .or_else(|| Some(decision?.node.to_string()))
            .or_else(|| Some(session?.node.to_string()))
    }

    // The lists.

    /// The role the conversation starts with, even after a fallback takes over.
    pub(crate) fn session_role<'a>(&'a self, session: &'a SessionView) -> &'a str {
        if session.goes_on_from.is_some() {
            let talk = self
                .window
                .run()
                .and_then(|run| conversation_of(&run.sessions, &session.id));
            if let Some(talk) = talk {
                return role_of(&talk);
            }
        }
        role_of(&Conversation::of(session))
    }

    pub(crate) fn recipient_label(&self, to: &Recipient) -> String {
        let (Some(agent_profile), Some(_)) = (&to.agent_profile, to.icon) else {
            return to.label.clone();
        };
        let role = match (&to.to, self.window.run()) {
            (AddresseeKind::Session { session }, Some(run)) => run
                .sessions
                .iter()
                .find(|s| &s.id == session)
                .map(|s| self.session_role(s)),
            _ => Some(agent_profile.as_str()),
        };
        crate::theme::with_agent_profile(&to.label, role, agent_profile, to.icon)
    }

    fn pick_recipient(&mut self) {
        let Some(writing) = self.writing() else {
            return;
        };
        let recipients = &writing.recipients;
        self.picking = Some(Picking {
            title: "Write to",
            rows: recipients
                .iter()
                .map(|to| self.recipient_label(to))
                .collect(),
            at: recipients.iter().position(|to| to.chosen).unwrap_or(0),
            takes: Takes::Recipient(recipients.iter().map(|to| to.to.clone()).collect()),
        });
    }

    fn pick_cap(&mut self) {
        let Some(limit) = self.confirmation().and_then(|open| open.limit.as_ref()) else {
            return;
        };
        self.picking = Some(Picking {
            title: "Limit",
            rows: limit
                .caps
                .iter()
                .map(|(_, words)| (*words).to_string())
                .collect(),
            at: (limit.caps.iter())
                .position(|(cap, _)| *cap == limit.cap)
                .unwrap_or(0),
            takes: Takes::Cap(limit.caps.iter().map(|(cap, _)| *cap).collect()),
        });
    }

    fn pick_node(&mut self) {
        let Some(limit) = self.confirmation().and_then(|open| open.limit.as_ref()) else {
            return;
        };
        let nodes = std::iter::once(None).chain(limit.nodes.iter().cloned().map(Some));
        let nodes: Vec<Option<NodePath>> = nodes.collect();
        self.picking = Some(Picking {
            title: "Raise it for",
            rows: nodes.iter().map(|node| step_words(node.as_ref())).collect(),
            at: nodes
                .iter()
                .position(|node| *node == limit.node)
                .unwrap_or(0),
            takes: Takes::Node(nodes),
        });
    }

    fn take_the_pick(&mut self) -> Turn {
        let Some(picking) = self.picking.take() else {
            return Turn::default();
        };
        let at = picking.at;
        match picking.takes {
            Takes::Recipient(all) => match all.into_iter().nth(at) {
                Some(to) => self.act(Action::WriteTo(to)),
                None => Turn::default(),
            },
            Takes::Cap(all) => match all.into_iter().nth(at) {
                Some(cap) => self.act(Action::SetLimit { cap, node: None }),
                None => Turn::default(),
            },
            Takes::Node(all) => {
                let cap = self.confirmation().and_then(|open| open.limit.as_ref());
                match (cap.map(|limit| limit.cap), all.into_iter().nth(at)) {
                    (Some(cap), Some(node)) => self.act(Action::SetLimit { cap, node }),
                    _ => Turn::default(),
                }
            }
        }
    }

    // What the run uses.

    /// The card of the header's meter, while it is open.
    pub(crate) fn usage_card(&self) -> Option<UsageCard> {
        self.window.usage_card(self.now)
    }

    /// The amounts to choose from in the field the cursor is on.
    pub(crate) fn amounts(&self) -> &[AmountChoice] {
        let field = match (&self.desk, &self.on) {
            (WritingBox::Writing(writing), Some(Stop::Amount)) => writing.amount.as_ref(),
            (WritingBox::Confirming(open), Some(Stop::LimitAmount)) => {
                open.limit.as_ref().map(|limit| &limit.amount)
            }
            _ => None,
        };
        field.map_or(&[], |field| field.choices.as_slice())
    }

    /// The amount `by` places from the one in the field. An amount a person wrote is none of
    /// them, and goes to the first.
    fn amount_beside(&self, by: isize) -> Option<&AmountChoice> {
        let amounts = self.amounts();
        match amounts.iter().position(|choice| choice.chosen) {
            Some(at) => amounts.get(at.checked_add_signed(by)?),
            None => amounts.first(),
        }
    }

    fn choose_the_amount_beside(&mut self, by: isize) -> Turn {
        match self.amount_beside(by).map(|choice| choice.amount.clone()) {
            Some(amount) => self.act(Action::SetAmount(amount)),
            None => Turn::default(),
        }
    }

    // How far the run goes by itself once a plan is approved.

    /// The ways it can go, while they are open.
    pub(crate) fn ways(&self) -> &[LeewayRow] {
        let leeway = self.writing().and_then(|writing| writing.leeway.as_ref());
        let options = leeway.and_then(|leeway| leeway.options.as_ref());
        options.map_or(&[], |options| options.rows.as_slice())
    }

    /// Opens them with the cursor on the one that is picked, or closes them with it on the words
    /// that open them.
    fn show_the_ways(&mut self, open: bool) -> Turn {
        let turn = self.act(Action::Leeway(LeewayAct::Show(open)));
        let picked = self.ways().iter().find(|way| way.picked);
        self.on = Some(picked.map_or(Stop::Leeway, |way| Stop::Way(way.choice)));
        self.keyboard = Keyboard::Run;
        self.writes = false;
        self.keeps_in_view = true;
        turn
    }

    /// The way `by` places from the one the cursor is on.
    fn way_beside(&self, by: isize) -> Option<&LeewayRow> {
        let Some(Stop::Way(on)) = &self.on else {
            return None;
        };
        let ways = self.ways();
        let at = ways.iter().position(|way| way.choice == *on)?;
        ways.get(at.checked_add_signed(by)?)
    }

    /// Goes to the way beside this one. It picks nothing: a person reads what each one is first.
    fn go_to_the_way_beside(&mut self, by: isize) {
        if let Some(choice) = self.way_beside(by).map(|way| way.choice) {
            self.on = Some(Stop::Way(choice));
            self.keeps_in_view = true;
        }
    }

    // The model a stopped session goes on with.

    pub(crate) fn models(&self) -> Option<ModelsView> {
        self.window.models(self.now)
    }

    /// Opens the picker, whose end takes the person back to the pill.
    fn open_the_models(&mut self) -> Turn {
        self.keyboard = Keyboard::Run;
        self.on = Some(Stop::Model);
        self.writes = false;
        self.model_keys = ModelKeys::default();
        self.act(Action::Model(ModelAct::Open))
    }

    fn close_the_models(&mut self) -> Turn {
        self.act(Action::Model(ModelAct::Close))
    }

    fn step_in_the_models(&mut self, step: Step<ModelRef>) -> Turn {
        match step {
            Step::Act(action) => self.act(Action::Model(ModelAct::Step(action))),
            Step::TakeFirstMatch => {
                let first = ModelAct::Step(PickerAction::TakeFirstMatch);
                self.act(Action::Model(first)).and(self.close_the_models())
            }
            Step::Done | Step::Back => self.close_the_models(),
            // An exact version is picked here, so there is no family to follow.
            Step::Nothing | Step::FollowLatest => Turn::default(),
        }
    }

    // Writing.

    /// The field printable keys go in, if there is one.
    pub(crate) fn field(&self) -> Option<Stop> {
        if self.picking.is_some() {
            return None;
        }
        match self.keyboard {
            Keyboard::Run => self.on.clone().filter(|_| self.writes),
            Keyboard::Evidence => None,
            Keyboard::Chat => Some(Stop::ChatText).filter(|stop| self.chat_on == *stop),
        }
    }

    fn buffer(&mut self, field: &Stop) -> Option<&mut TextEditBuffer> {
        match field {
            Stop::Text => Some(&mut self.texts.text),
            Stop::Amount => Some(&mut self.texts.amount),
            Stop::LimitAmount => Some(&mut self.texts.limit),
            Stop::Question { .. } => Some(&mut self.texts.answer),
            Stop::ChatText => Some(&mut self.texts.question),
            _ => None,
        }
    }

    /// Tells the model what `field` says now.
    fn written(&mut self, field: &Stop) -> Turn {
        let Some(words) = self.buffer(field).map(|text| text.as_str().to_string()) else {
            return Turn::default();
        };
        let action = match field {
            Stop::Text => Action::Write(words),
            Stop::Amount | Stop::LimitAmount => Action::SetAmount(words),
            Stop::Question { decision, question } => Action::AnswerQuestion {
                decision: decision.clone(),
                question: question.clone(),
                answer: Some(words),
            },
            Stop::ChatText => Action::Chat(ChatAct::Write(words)),
            _ => return Turn::default(),
        };
        self.act(action)
    }

    /// Puts a pasted text in the field being written, or in none.
    pub(crate) fn paste(&mut self, raw: &str, now: Timestamp) -> Turn {
        self.now = now;
        self.comes_to = None;
        if let Some(models) = self.models() {
            let step = self.model_keys.paste(raw, &as_open(&models));
            return self.step_in_the_models(step);
        }
        let Some(field) = self.field() else {
            return Turn::default();
        };
        let many_lines = matches!(field, Stop::Text | Stop::ChatText);
        if let Some(text) = self.buffer(&field) {
            if many_lines {
                text.insert_lines(raw);
            } else {
                text.insert_paste(raw);
            }
        }
        self.written(&field)
    }

    /// The text of the box, back from the person's editor.
    pub(crate) fn text_edited(&mut self, words: &str, now: Timestamp) -> Turn {
        self.now = now;
        self.texts.text = TextEditBuffer::from_lines(words.trim_end());
        self.written(&Stop::Text)
    }

    pub(crate) fn pick(&mut self, act: MenuAct, now: Timestamp) -> Turn {
        self.now = now;
        match act {
            MenuAct::OpenWorkflow => Turn::wants(Wants::OpenWorkflow),
            MenuAct::CopyLink => Turn::wants(Wants::CopyLink),
            MenuAct::CopyRunId => Turn::wants(Wants::Copy {
                what: "the run id",
                words: self.id.to_string(),
            }),
            MenuAct::CompareInHealth => Turn::wants(Wants::CompareInHealth),
            act => {
                self.keyboard = Keyboard::Run;
                self.act(Action::Pick(act))
            }
        }
    }

    fn press_button(&mut self, press: Press) -> Turn {
        self.keyboard = Keyboard::Run;
        self.act(Action::Press(press))
    }
}

/// Whether a row of the thread is more than the line that stands for it.
pub(crate) fn has_something_inside(row: &ThreadEntry) -> bool {
    match &row.body {
        ThreadEntryBody::Step { .. } => true,
        ThreadEntryBody::Checks { failures, .. } => {
            !failures.is_empty() || visits_say(&row.body).is_some()
        }
        _ => false,
    }
}

/// Who moved the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
    Person,
    /// The person, out of a confirmation or of the side chat: the keys go back where they were.
    Back,
    Daemon,
}

/// The evidence of one finding, with the others around it.
fn finding(id: &str) -> Evidence {
    match FindingId::parse(id) {
        Ok(id) => Evidence::at(
            About::Findings,
            Aim {
                part: Part::Finding { id },
                line: None,
                removed: false,
            },
        ),
        Err(_) => Evidence::new(About::Findings),
    }
}

/// The words of a step in a list where none stands for the whole run.
pub(crate) fn step_words(step: Option<&NodePath>) -> String {
    step.map_or_else(|| "The whole run".to_string(), ToString::to_string)
}

/// The one after `held` in `all`, and none after the last.
fn next_of<T: Ord>(all: BTreeSet<T>, held: Option<T>) -> Option<T> {
    match held {
        Some(held) => all.into_iter().find(|next| *next > held),
        None => all.into_iter().next(),
    }
}

fn decoded<T: DeserializeOwned>(answer: Result<Value, ProtocolError>) -> Result<T, ProtocolError> {
    serde_json::from_value(answer?).map_err(|_| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("decode_response"),
            "The daemon's answer could not be read.",
        )
        .with_fix("Retry or check daemon compatibility.")
    })
}
