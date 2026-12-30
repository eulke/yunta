//! What the window of a run holds, sends and says: the state machine the web, the desktop app and
//! the terminal paint, with no I/O, no clock, no painting and no key names.
//!
//! One [`RunWindow`] is one run for one reader. What a person does goes in through
//! [`RunWindow::act`], what the daemon answers through one method per answer, and a [`Reaction`]
//! comes out: the calls to send, where the focus and the thread go, and what the screen opens.
//! Everything a screen paints is read from the other methods, already in words. A call that can
//! be answered out of order carries a [`Ticket`], and its answer brings it back.
//!
//! Its parts, one per thing a person deals with:
//! - `writing`: the one box, whom it writes to, and the text each addressee keeps.
//! - `deciding`: what a decision shows above its options, its places, its notes and questions.
//! - `approving`: how far the run goes by itself after the yes to a plan, picked for that plan.
//! - `confirming`: the one way to sign anything, a decision or an act on the run.
//! - `going_on`: the model a run goes on with after a session of it stopped.
//! - `listening`: what the agents say, kept rows and live frames as one conversation.
//! - `asking`: the side chat, which reads the run and never touches it.
//! - `spending`: what the run uses: the card of its meter, the plans behind it, and each step's
//!   amount.
//! - `saying`: the words of the thread's entries that the daemon sends as facts.
//! - [`evidence`]: what stands beside the thread says: a task and its proof, a finding, the round
//!   before.
//! - [`record`]: what the record of the run says: its sessions, its steps, its receipt.
//! - `earlier`: the visits to a step before the last one, as the row that has them inside says them.
//! - `rows_kept`: the rows of the thread that stay as they are because somebody reads them.
//!
//! The daemon decides who can do what: a reader writes to the addressees `run.thread` lists and
//! to nobody else. What a person typed stays with its addressee, so an entry that arrives, a
//! decision that opens or a run that moves never takes words away from under them.
//!
//! Nothing is signed by accident or blind: every act that spends, ends or answers something
//! turns the box into its confirmation, by the rules in `confirming`. What the model cannot see
//! stays with the screen: a key held down is not a second act, and a confirmation that does not
//! fit is confirmed after its last line was shown.
//!
//! The model has no clock. [`RunWindow::act`], [`RunWindow::tick`] and the methods that speak of
//! time take the reader's own.
//!
//! The web holds the same rules in `web/src/features/runs/runWindow.ts`.
//! `yunta_testkit::run_window` is the script every screen runs, both models included: a rule all
//! of them share is a case there.

mod approving;
mod asking;
mod confirming;
mod deciding;
mod earlier;
pub mod evidence;
mod going_on;
mod listening;
pub mod record;
mod rows_kept;
mod saying;
mod spending;
mod writing;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use jiff::tz::TimeZone;
use yunta_domain::breakdown::counted;
use yunta_domain::document::Part;
use yunta_domain::event::{CapKind, DecisionKind, RunOutcome, RunStatus, StopReason};
use yunta_domain::id::{DecisionId, Digest, NodePath, OptionId, RunId, SessionId, Timestamp};
use yunta_domain::mark::Marked;
use yunta_domain::meter::Meter;
use yunta_domain::plan::figures::resumes;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    DecisionGetParams, DecisionMarkOpenedParams, DecisionNoteParams, DecisionSubmission, Method,
    ProviderQuotasParams, Refresh, ResumeSubmission, Role, RunDeleteParams, RunGrantParams,
    RunGrantPreviewParams, RunIdParams, RunStartParams, RunSyncParams, RunVoiceParams,
    SessionMessageParams, SideChatAskParams, SideChatGetParams,
};
use yunta_protocol::thread::{
    Addressee, AddresseeKind, DecisionState, NotInThePlan, RunThread, ThreadEntry, ThreadEntryBody,
};
use yunta_protocol::usage::{LimitReachedView, LimitRoom};
use yunta_protocol::views::{DecisionView, RunView};

use crate::next_model::NextModel;
use crate::words::capital;

use confirming::{Confirming, RETRY_WAITS};
use deciding::Desk;
use going_on::Stop;
use listening::Listening;
use writing::{Drafts, Outgoing, SentStart};

pub(crate) use approving::approved_by;
pub use approving::{LeewayAct, LeewayField, LeewayOptions, LeewayRow};
pub(crate) use asking::written_by;
pub use asking::{
    side_chat_cost, ChatAct, ChatBox, ChatCost, ChatRow, ExchangeView, SIDE_CHAT_INTRO,
};
pub use confirming::{
    limit_to_raise, Acknowledge, Confirmation, LimitForm, NoteGoing, RunAct, ARMED_AFTER_MS,
};
pub use deciding::{
    KeptNote, NoteStanding, Place, QuestionControl, QuestionRow, QuestionsCard, UNCHECKED_INPUTS,
};
pub use earlier::{visits_say, EarlierRow};
pub use going_on::ModelAct;
pub use listening::{LiveLine, Said, TalkLine, ToolGroup, ToolRow, SILENT_AFTER_MS, TOOLS};
pub use rows_kept::{held_open, opens_by_itself, rows_kept};
pub use saying::{
    changes_say, checks_say, decision_says, due, failure_says, files_say, followed_says,
    follows_say, lines_changed, message_says, moved_says, opened_says, outcome_rows, reading_says,
    span, unread_says,
};
pub use spending::{StepAmount, UsageAct, UsageCard, OPEN_USAGE, RAISE_THE_LIMIT};
pub use writing::{
    AmountChoice, AmountField, Asks, Audience, Button, Destination, Granted, MessageState, NoteOn,
    OutgoingMessage, PlanFit, Press, Quoted, Quoting, Recipient, Writing, WritingBox,
};

/// The button of the row of an open decision that is not in the box.
pub const ANSWER: &str = "Answer";
/// The button that reads the run again after it moved under a confirmation.
pub const READ_AGAIN: &str = "Read again";
/// Beside the button that signs, while the end of what it signs was not in sight.
pub const READ_TO_THE_END: &str = "Read to the last line before you sign.";
/// The two buttons of a message that did not arrive.
pub const SEND_AGAIN: &str = "Send again";
pub const TAKE_BACK: &str = "Edit";
/// The button of the line that says a worker was lost.
pub const RESUME_FROM_CHECKPOINT: &str = "Resume from checkpoint";

/// The option of a failure that runs its step again, the one that takes a model.
const RETRY: &str = "retry";

/// Names one call until its answer comes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ticket(u64);

impl fmt::Display for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// How the screen reaches the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Link {
    Online,
    Offline,
    /// Back, and still behind what the run did meanwhile.
    Resyncing,
    /// The daemon answers and takes no work.
    Maintenance {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// The window shows, or its app comes back to the front. Reads everything it paints: what a
    /// person edits outside, like the configuration, moves no run.
    Open,
    /// The person goes elsewhere. What they wrote stays.
    Leave,
    /// Brings an open decision to the box: its address, its row, `1 of 2 decisions`.
    GoTo(DecisionId),
    WriteTo(AddresseeKind),
    /// Change who receives the current message without changing its draft.
    AddressMessage(Audience),
    Write(String),
    /// `Quote in note`, or in what the box takes.
    Quote(Quoted),
    DropQuote,
    KeepNote,
    /// What a link of a plan's card does: leaves the note `text` on `place` for the answer to its
    /// gate, and takes it out when it is there.
    Note {
        place: Quoted,
        text: String,
    },
    /// Brings a note of the reader back to the box.
    OpenNote(KeptNote),
    RemoveNote(KeptNote),
    /// Answers a question of a decision, or takes the answer back.
    AnswerQuestion {
        decision: DecisionId,
        question: String,
        answer: Option<String>,
    },
    SetAmount(String),
    /// How far the run goes by itself once the plan in the box is approved.
    Leeway(LeewayAct),
    Press(Press),
    Pick(MenuAct),
    /// The model a stopped session goes on with.
    Model(ModelAct),
    ResumeFromCheckpoint,
    /// What `Raise a limit…` raises, while it asks.
    SetLimit {
        cap: CapKind,
        node: Option<NodePath>,
    },
    /// The check that goes on without opening every place.
    Accept(bool),
    Confirm,
    /// Leaves the confirmation. The box is as it was.
    Back,
    ReadAgain,
    SendAgain(Ticket),
    /// Puts a message that did not arrive back in the box.
    TakeBack(Ticket),
    /// A place of what a decision shows is open in the evidence.
    Opened {
        part: Part,
        /// The plan it is of, when the screen knows it. The same part of another round is another
        /// place.
        document: Option<Digest>,
    },
    /// The row of this session is open: what it says shows.
    ListenTo(SessionId),
    StopListening(SessionId),
    ReadFurtherBack(SessionId),
    Chat(ChatAct),
    /// The card of the header's meter.
    Usage(UsageAct),
}

/// An entry of the header's menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAct {
    RefreshPullRequest,
    RaiseLimit,
    Stop,
    Close,
    Delete,
    /// The screen's own, like the three below: the model only names them.
    OpenWorkflow,
    CopyLink,
    CopyRunId,
    CompareInHealth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuItem {
    pub does: MenuAct,
    pub label: &'static str,
}

/// A request to the daemon. The ticket goes back with the answer. Each names the method that takes
/// its answer; a refusal goes to the one beside it (`run_unread`, `message_refused`,
/// `answer_refused`, `question_refused`), and to [`RunWindow::refused`] where there is none.
#[derive(Debug, Clone, PartialEq)]
pub enum Call {
    /// `run.get`, answered by [`RunWindow::run_read`].
    ReadRun(RunIdParams),
    /// `run.thread`, answered by [`RunWindow::thread_read`].
    ReadThread(RunIdParams),
    /// `decision.get`, answered by [`RunWindow::decision_read`].
    ReadDecision(Ticket, DecisionGetParams),
    /// `run.voice`, answered by [`RunWindow::voice_read`].
    ReadVoice(RunVoiceParams),
    /// `decision.note`, answered by [`RunWindow::note_kept`].
    KeepNote(Ticket, DecisionNoteParams),
    /// `decision.mark_opened`. Nothing waits for its answer.
    MarkOpened(DecisionMarkOpenedParams),
    /// `session.steer`, answered by [`RunWindow::message_accepted`].
    Steer(Ticket, SessionMessageParams),
    /// `decision.resolve`, answered by [`RunWindow::answered`].
    Resolve(Ticket, DecisionSubmission),
    /// `session.interrupt`, answered by [`RunWindow::interrupted`].
    Interrupt(SessionMessageParams),
    /// `run.stop`, answered by [`RunWindow::run_acted`], like the four below.
    Stop(RunIdParams),
    Close(RunIdParams),
    Resume(ResumeSubmission),
    /// `run.grant`.
    Grant(RunGrantParams),
    /// `run.delete`.
    Delete(RunDeleteParams),
    /// `run.start`, answered by [`RunWindow::started`].
    Start(Box<RunStartParams>),
    /// `run.sync`, answered by [`RunWindow::run_read`].
    Sync(RunSyncParams),
    /// `side_chat.get`, answered by [`RunWindow::chat_read`]: with an `after`, once the chat says
    /// more.
    ReadChat(SideChatGetParams),
    /// `side_chat.ask`, answered by [`RunWindow::question_taken`].
    Ask(SideChatAskParams),
    /// `side_chat.stop`, answered by [`RunWindow::chat_read`].
    StopChat(RunIdParams),
    /// `provider.models`, answered by [`RunWindow::models_read`]. Its error goes to
    /// [`RunWindow::models_unread`].
    ReadModels(Refresh),
    /// `provider.status`, answered by [`RunWindow::providers_read`]. Nothing waits for its answer.
    ReadProviders,
    /// `provider.quotas`, answered by [`RunWindow::quotas_read`]. Its error goes to
    /// [`RunWindow::quotas_unread`].
    ReadQuotas(ProviderQuotasParams),
    /// `run.grant_preview`, answered by [`RunWindow::grant_previewed`]. Its error goes to
    /// [`RunWindow::grant_unpreviewed`].
    PreviewGrant(Ticket, RunGrantPreviewParams),
}

impl Call {
    /// Whether the thread tells it, and what comes of it, at its end.
    const fn goes_to_the_run(&self) -> bool {
        matches!(
            self,
            Self::Steer(..)
                | Self::Resolve(..)
                | Self::Interrupt(..)
                | Self::Stop(..)
                | Self::Close(..)
                | Self::Resume(..)
                | Self::Grant(..)
        )
    }
}

/// What an act or an answer asks of the screen.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reaction {
    /// In order.
    pub send: Vec<Call>,
    /// Where the keyboard goes. `None` leaves it.
    pub focus: Option<Focus>,
    /// The thread goes to its end: the person did something to the run, and it shows there.
    pub to_the_end: bool,
    pub open: Option<Opens>,
}

impl Reaction {
    fn send(call: Call) -> Self {
        Self {
            send: vec![call],
            ..Self::default()
        }
    }

    fn focus(at: Focus) -> Self {
        Self {
            focus: Some(at),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn and(mut self, other: Self) -> Self {
        self.send.extend(other.send);
        self.focus = other.focus.or(self.focus);
        self.to_the_end |= other.to_the_end;
        self.open = other.open.or(self.open);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Focus {
    /// The text of the box, at its end.
    Text,
    /// The confirmation, whatever it holds.
    Confirmation,
    ChatText,
}

/// Something only the screen can open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Opens {
    /// The window of another run: the one that follows this one. It says the `warnings` of its
    /// start with [`RunWindow::began_with`].
    Run { run: RunId, warnings: Vec<String> },
    /// The New run screen, holding this run's follow-up: the daemon needs more than a text.
    NewRun { follows: RunId, request: String },
    /// The run is gone, and its window with it.
    Runs,
    /// The record of this run, at its usage.
    Usage,
}

/// How a line reads. Its words already say it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineTone {
    Plain,
    Good,
    Caution,
    Bad,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TonedLine {
    pub tone: LineTone,
    pub text: String,
    /// The file whose change its words open.
    pub opens: Option<String>,
}

impl TonedLine {
    fn plain(text: impl Into<String>) -> Self {
        Self::toned(LineTone::Plain, text)
    }

    fn good(text: impl Into<String>) -> Self {
        Self::toned(LineTone::Good, text)
    }

    fn caution(text: impl Into<String>) -> Self {
        Self::toned(LineTone::Caution, text)
    }

    fn bad(text: impl Into<String>) -> Self {
        Self::toned(LineTone::Bad, text)
    }

    /// Words in this tone, which open nothing.
    #[must_use]
    pub fn toned(tone: LineTone, text: impl Into<String>) -> Self {
        Self {
            tone,
            text: text.into(),
            opens: None,
        }
    }

    fn beside(files: &NotInThePlan) -> Self {
        Self {
            opens: Some(files.opens.clone()),
            ..Self::caution(&files.says)
        }
    }
}

/// The warnings of what a person gave the run.
fn warned(warnings: &[String]) -> Vec<TonedLine> {
    warnings.iter().map(TonedLine::caution).collect()
}

/// The run's status as its reader meets it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    Running,
    NeedsYou,
    WaitingForApprover,
    WatchingPullRequest,
    /// Nobody is asked and nothing works until a day comes.
    ResumesLater,
    Stopped,
    Delivered,
    FinishedWithoutChanges,
    Closed,
}

impl Standing {
    /// Its word as the header opens with it.
    #[must_use]
    pub fn words(self) -> String {
        capital(self.word())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub title: String,
    pub standing: Standing,
    /// The standing in words. One that waits for a day says which: `Resumes Friday at 9:30`.
    pub says: String,
    /// Whether the run needs the reader and when. Empty until the thread arrives.
    pub calm: String,
    /// What the run used, always in sight. Its card opens with [`UsageAct::Open`]. Absent when it
    /// used nothing and nothing limits it.
    pub meter: Option<Meter>,
    pub menu: Vec<MenuItem>,
    /// What is wrong between the reader and the run, one line each.
    pub lines: Vec<TonedLine>,
    /// The last line says a worker was lost, and the reader may take [`Action::ResumeFromCheckpoint`].
    pub offers_checkpoint: bool,
}

/// An open decision that is not in the box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingDecision {
    pub decision: DecisionId,
    pub question: String,
    /// What to know before an answer, a line each.
    pub detail: String,
    pub caution: Option<String>,
    pub not_in_the_plan: Option<NotInThePlan>,
    /// The reader is who answers it, or one of them.
    pub answerable: bool,
}

/// A read of which one is in flight at most, and one more waits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Reading {
    #[default]
    Idle,
    InFlight,
    /// Something changed while it was in flight.
    Queued,
}

impl Reading {
    /// Whether to send the read. When one is in flight, the next goes out on its answer.
    fn ask(&mut self) -> bool {
        let idle = *self == Self::Idle;
        *self = if idle { Self::InFlight } else { Self::Queued };
        idle
    }

    /// An answer or a failure came. Whether to send the one that waited.
    fn done(&mut self) -> bool {
        let queued = *self == Self::Queued;
        *self = if queued { Self::InFlight } else { Self::Idle };
        queued
    }
}

/// Why the run and its thread could not be read. Each failure stands until that one is read.
#[derive(Debug, Clone, Default)]
struct Unread {
    run: Option<ProtocolError>,
    thread: Option<ProtocolError>,
}

impl Unread {
    /// A person reads one run, so its thread has no name of its own here.
    fn line(&self) -> Option<TonedLine> {
        let error = self.run.as_ref().or(self.thread.as_ref())?;
        Some(TonedLine::bad(unread_says("the run", error)))
    }
}

#[derive(Debug, Clone)]
pub struct RunWindow {
    id: RunId,
    role: Role,
    link: Link,
    /// On screen. A hidden window asks for nothing and waits for nothing.
    open: bool,
    run: Option<RunView>,
    run_reading: Reading,
    thread: Option<RunThread>,
    thread_reading: Reading,
    unread: Unread,
    desks: BTreeMap<DecisionId, Desk>,
    drafts: Drafts,
    /// Whom the person chose to write to, by [`writing::key`]. `None` takes the first addressee.
    chosen: Option<String>,
    outgoing: Vec<Outgoing>,
    confirming: Option<Confirming>,
    /// The withheld option somebody pressed, while the daemon says whether it is still so.
    asked_again: Option<(Ticket, OptionId)>,
    /// A run that follows this one is on its way.
    starts_a_follow_up: bool,
    /// The last one was refused, and New run asks for what it lacked.
    follow_up_refused: bool,
    /// What everything this window sends is named after.
    sends_as: String,
    /// The start the daemon did not answer for, so the same request again starts no second run.
    unanswered_start: Option<SentStart>,
    /// What the last act did, until the next one.
    done: Vec<TonedLine>,
    listening: BTreeMap<SessionId, Listening>,
    /// The model each session that stopped goes on with, and the stop its lists were asked at.
    next_models: Vec<(Stop, NextModel)>,
    chat: asking::SideChatPane,
    spending: spending::Spending,
    tickets: u64,
}

impl RunWindow {
    /// The window of `run`, with nothing read. The messages and the starts it sends are named after
    /// `sends_as`, which no other window uses.
    #[must_use]
    pub fn new(run: RunId, role: Role, sends_as: String) -> Self {
        Self {
            id: run,
            role,
            link: Link::Online,
            open: false,
            run: None,
            run_reading: Reading::Idle,
            thread: None,
            thread_reading: Reading::Idle,
            unread: Unread::default(),
            desks: BTreeMap::new(),
            drafts: Drafts::default(),
            chosen: None,
            outgoing: Vec::new(),
            confirming: None,
            asked_again: None,
            starts_a_follow_up: false,
            follow_up_refused: false,
            sends_as,
            unanswered_start: None,
            done: Vec::new(),
            listening: BTreeMap::new(),
            next_models: Vec::new(),
            chat: asking::SideChatPane::default(),
            spending: spending::Spending::default(),
            tickets: 0,
        }
    }

    #[must_use]
    pub const fn role(&self) -> Role {
        self.role
    }

    /// Their role changed, or the grant on the project of the run. What they wrote stays.
    pub const fn read_as(&mut self, role: Role) {
        self.role = role;
    }

    // What the person does.

    /// Takes what a person does at `now`. An act the window does not offer changes nothing.
    pub fn act(&mut self, action: Action, now: Timestamp) -> Reaction {
        let mut reaction = self.take(action, now);
        reaction.to_the_end = reaction.send.iter().any(Call::goes_to_the_run);
        reaction
    }

    fn take(&mut self, action: Action, now: Timestamp) -> Reaction {
        match action {
            Action::Open => self.show(),
            Action::Leave => {
                self.open = false;
                self.back_to_the_box();
                self.chat.rest();
                self.spending.close();
                Reaction::default()
            }
            Action::GoTo(decision) => self.go_to(&decision),
            Action::WriteTo(to) => self.write_to(&to),
            Action::AddressMessage(audience) => self.address_message(audience),
            Action::Write(text) => self.write(text),
            Action::Quote(quoted) => self.quote(quoted),
            Action::DropQuote => self.drop_quote(),
            Action::KeepNote => self.keep_note(),
            Action::Note { place, text } => self.leave_note(place, text),
            Action::OpenNote(note) => self.open_note(&note),
            Action::RemoveNote(note) => self.remove_note(&note),
            Action::AnswerQuestion {
                decision,
                question,
                answer,
            } => self.answer_question(&decision, question, answer),
            Action::SetAmount(amount) => self.set_amount(amount),
            Action::Leeway(act) => self.leeway_act(act),
            Action::Press(press) => self.press(press, now),
            Action::Pick(item) => self.pick(item, now),
            Action::Model(act) => self.model_act(act),
            Action::ResumeFromCheckpoint => self.ask_to(RunAct::ResumeFromCheckpoint, now),
            Action::SetLimit { cap, node } => self.set_limit(cap, node),
            Action::Accept(accepted) => {
                if let Some(confirming) = &mut self.confirming {
                    confirming.accepted = accepted;
                }
                Reaction::default()
            }
            Action::Confirm => self.confirm(now),
            Action::Back => {
                if self.back_to_the_box() {
                    Reaction::focus(Focus::Text)
                } else {
                    Reaction::default()
                }
            }
            Action::ReadAgain => self.read_again(now),
            Action::SendAgain(ticket) => self.send_again(ticket),
            Action::TakeBack(ticket) => self.take_back(ticket),
            Action::Opened { part, document } => self.opened(&part, document.as_ref()),
            Action::ListenTo(session) => self.listen_to(session, now),
            Action::StopListening(session) => {
                if let Some(listening) = self.listening.get_mut(&session) {
                    listening.close();
                }
                Reaction::default()
            }
            Action::ReadFurtherBack(session) => self.read_further_back(&session),
            Action::Chat(act) => self.chat_act(act),
            Action::Usage(act) => self.usage_act(act, now),
        }
    }

    /// Time goes by. A screen calls it about once a second while the window is open: a session
    /// that works and went silent is read again.
    pub fn tick(&mut self, now: Timestamp) -> Reaction {
        self.read_the_silent(now)
    }

    fn pick(&mut self, item: MenuAct, now: Timestamp) -> Reaction {
        if !self.menu().iter().any(|offered| offered.does == item) || self.link != Link::Online {
            return Reaction::default();
        }
        self.close_the_picker();
        match item {
            MenuAct::RefreshPullRequest => Reaction::send(Call::Sync(RunSyncParams {
                run_id: self.id.clone(),
                return_after_commit: true,
            })),
            MenuAct::RaiseLimit => self.ask_to(RunAct::RaiseLimit, now),
            MenuAct::Stop => self.ask_to(RunAct::Stop, now),
            MenuAct::Close => self.ask_to(RunAct::Close, now),
            MenuAct::Delete => self.ask_to(RunAct::Delete, now),
            MenuAct::OpenWorkflow
            | MenuAct::CopyLink
            | MenuAct::CopyRunId
            | MenuAct::CompareInHealth => Reaction::default(),
        }
    }

    // What the daemon answers.

    /// The run as it is: `run.get`, `run.sync`, or a change pushed on its topic. One older than
    /// the run held is dropped. Another of the same revision takes its place, since the state of
    /// a pull request moves without a revision.
    pub fn run_read(&mut self, run: RunView, now: Timestamp) -> Reaction {
        let again = self.run_reading.done();
        let mut reaction = if again {
            Reaction::send(Call::ReadRun(self.this_run()))
        } else {
            Reaction::default()
        };
        let older = |held: &RunView| run.progress() < held.progress();
        if self.run.as_ref().is_some_and(older) {
            return reaction;
        }
        let same = self.run.as_ref() == Some(&run);
        let moved = (self.run.as_ref()).is_none_or(|held| held.revision != run.revision);
        let went_on = (self.run.as_ref()).is_some_and(|held| !held.status.is_final());
        if went_on && run.status.is_final() {
            // It says what the run went on with, and the run is over.
            self.done.clear();
        }
        self.run = Some(run);
        self.unread.run = None;
        if same {
            return reaction;
        }
        if moved {
            self.the_run_moved(now);
            reaction = reaction
                .and(self.read_decisions())
                .and(self.ask_after_answers());
        }
        reaction
            .and(self.read_thread())
            .and(self.read_the_silent(now))
    }

    /// The run could not be read. What is on screen stays.
    pub fn run_unread(&mut self, error: ProtocolError) -> Reaction {
        self.unread.run = Some(error);
        if self.run_reading.done() {
            return Reaction::send(Call::ReadRun(self.this_run()));
        }
        Reaction::default()
    }

    /// The thread as it is, by the same rule as [`RunWindow::run_read`]: the words of an agent
    /// change without a revision too.
    pub fn thread_read(&mut self, thread: RunThread) -> Reaction {
        let reaction = self.next_thread_read();
        let older = |held: &RunThread| thread.revision < held.revision;
        if self.thread.as_ref().is_some_and(older) {
            return reaction;
        }
        self.unread.thread = None;
        let before = self.thread.replace(thread);
        let reaction = reaction.and(self.go_on_once_told());
        self.drafts_follow_their_addressee();
        self.a_decision_takes_an_empty_box(before.as_ref());
        self.messages_arrive();
        reaction
            .and(self.read_unread_decisions())
            .and(self.the_box_shows())
            .and(self.the_chat_follows_the_moment(before.as_ref()))
    }

    pub fn thread_unread(&mut self, error: ProtocolError) -> Reaction {
        self.unread.thread = Some(error);
        let reaction = self.next_thread_read();
        reaction.and(self.go_on_once_told())
    }

    pub fn linked(&mut self, link: Link) -> Reaction {
        let back = link == Link::Online && self.link != Link::Online;
        if link != Link::Online {
            self.the_link_dropped();
        }
        self.link = link;
        if !back {
            return Reaction::default();
        }
        // An answer to what was asked before the link dropped never comes.
        self.run_reading = Reading::Idle;
        self.thread_reading = Reading::Idle;
        for desk in self.desks.values_mut() {
            desk.forget_the_read();
        }
        for listening in self.listening.values_mut() {
            listening.forget_the_read();
        }
        self.chat.forget_the_read();
        self.spending.forget_the_read();
        self.show()
    }

    // What the header says.

    /// The line of the header that says why there is no thread, while there is none to show.
    #[must_use]
    pub fn untold(&self) -> Option<TonedLine> {
        let tells_nothing = self.run.is_some() && self.thread.is_none();
        self.unread.line().filter(|_| tells_nothing)
    }

    /// The top of the window at `now`, or `None` until the run arrives. `zone` is the reader's.
    #[must_use]
    pub fn header(&self, now: Timestamp, zone: &TimeZone) -> Option<Header> {
        let run = self.run.as_ref()?;
        let asked = run.request.as_deref().unwrap_or_default().trim();
        let title = asked.lines().next().unwrap_or(&run.workflow);
        let offers_checkpoint = self.allows(&RunAct::ResumeFromCheckpoint);
        let lost = run.worker_recovery.as_ref();
        let mut lines: Vec<TonedLine> = Vec::new();
        lines.extend(self.link_state());
        lines.extend(self.unread.line());
        if let Some(recovery) = lost.filter(|_| confirming::waits_for_a_worker(run)) {
            lines.push(TonedLine::caution(format!(
                "Worker {} lost; checkpoint ready",
                recovery.lost_worker
            )));
        }
        let standing = self.standing(run);
        Some(Header {
            title: title.to_string(),
            standing,
            says: self.says(standing, now, zone),
            calm: self.calm(standing, now),
            meter: run.usage.meter.clone(),
            menu: self.menu(),
            lines,
            offers_checkpoint,
        })
    }

    fn standing(&self, run: &RunView) -> Standing {
        match (run.status, run.outcome) {
            (RunStatus::Stopped, _) => Standing::Stopped,
            (RunStatus::Closed, _) => Standing::Closed,
            (RunStatus::Finished, Some(RunOutcome::NoChanges)) => Standing::FinishedWithoutChanges,
            (RunStatus::Finished, _) => Standing::Delivered,
            (RunStatus::Running | RunStatus::Waiting | RunStatus::Held, _) => {
                let mut open = run.decisions.iter().filter(|decision| decision.open);
                let waits = run.status == RunStatus::Waiting && !self.is_ahead_of_its_thread(run);
                if run.watching_pull_request() {
                    Standing::WatchingPullRequest
                } else if open.any(|decision| self.may_answer(&decision.id)) {
                    Standing::NeedsYou
                } else if waits {
                    Standing::WaitingForApprover
                } else if run.status == RunStatus::Held {
                    Standing::ResumesLater
                } else {
                    Standing::Running
                }
            }
        }
    }

    /// Whether the thread still tells an earlier `run`. The thread says who may answer, so until it
    /// comes nobody knows whether the reader is the one a decision waits for.
    fn is_ahead_of_its_thread(&self, run: &RunView) -> bool {
        self.thread
            .as_ref()
            .is_some_and(|thread| thread.revision < run.revision)
    }

    fn says(&self, standing: Standing, now: Timestamp, zone: &TimeZone) -> String {
        let outlook = self.thread.as_ref().map(|thread| &thread.outlook);
        match (standing, outlook.and_then(|outlook| outlook.at)) {
            (Standing::ResumesLater, Some(at)) => resumes(at, now, zone),
            _ => standing.words().to_owned(),
        }
    }

    fn calm(&self, standing: Standing, now: Timestamp) -> String {
        let Some(outlook) = self.thread.as_ref().map(|thread| &thread.outlook) else {
            return String::new();
        };
        match outlook.at {
            // The standing says when.
            Some(_) if standing == Standing::ResumesLater => String::new(),
            Some(at) => format!("{} {}", outlook.text, saying::due(at, now)),
            None if outlook.text == standing.words() => String::new(),
            None => outlook.text.clone(),
        }
    }

    /// Every act on the run the reader may take, in the order the menu shows them.
    #[must_use]
    pub fn menu(&self) -> Vec<MenuItem> {
        let Some(run) = &self.run else {
            return Vec::new();
        };
        let may = |method| self.role.can_invoke(method);
        let acts = [
            (
                MenuAct::RefreshPullRequest,
                "Refresh pull request",
                run.pull_request.is_some() && may(Method::RunSync),
            ),
            (
                MenuAct::RaiseLimit,
                "Raise a limit…",
                self.allows(&RunAct::RaiseLimit),
            ),
            (MenuAct::Stop, "Stop run…", self.allows(&RunAct::Stop)),
            (MenuAct::Close, "Close run…", self.allows(&RunAct::Close)),
            (MenuAct::Delete, "Delete run…", self.allows(&RunAct::Delete)),
            (MenuAct::OpenWorkflow, "Open workflow", true),
            (MenuAct::CopyLink, "Copy link", true),
            (MenuAct::CopyRunId, "Copy run id", true),
            (MenuAct::CompareInHealth, "Compare in Health", true),
        ];
        let offered = acts.into_iter().filter(|(_, _, offered)| *offered);
        offered
            .map(|(does, label, _)| MenuItem { does, label })
            .collect()
    }

    // The thread.

    #[must_use]
    pub fn run(&self) -> Option<&RunView> {
        self.run.as_ref()
    }

    /// The thread as the daemon words it, with the rows its screen kept: see [`rows_kept()`].
    /// [`RunWindow::waiting`] and [`RunWindow::outgoing`] add what only this window knows.
    #[must_use]
    pub fn thread(&self) -> Option<&RunThread> {
        self.thread.as_ref()
    }

    /// The open decisions that are not in the box, in the thread's order. Each is a row that says
    /// what it asks, with [`ANSWER`] where the reader can.
    #[must_use]
    pub fn waiting(&self) -> Vec<WaitingDecision> {
        let in_the_box = self.decision_in_the_box();
        let answerable = self.answerable();
        let waits = |entry: &ThreadEntry| match &entry.body {
            ThreadEntryBody::Decision {
                decision,
                question,
                detail,
                caution,
                not_in_the_plan,
                state: DecisionState::Open { .. },
                ..
            } if Some(decision) != in_the_box => Some(WaitingDecision {
                decision: decision.clone(),
                question: question.clone(),
                detail: detail.clone(),
                caution: caution.clone(),
                not_in_the_plan: not_in_the_plan.clone(),
                answerable: answerable.contains(&decision),
            }),
            _ => None,
        };
        self.entries().iter().filter_map(waits).collect()
    }

    /// The entry a long thread starts at: what the decision in the box is about, the failure, the
    /// outcome. `None` starts at the tail.
    #[must_use]
    pub fn starts_at(&self) -> Option<&str> {
        let entries = || self.entries().iter().rev();
        let run = self.run.as_ref()?;
        if run.status.is_final() {
            let ended =
                |entry: &&ThreadEntry| matches!(entry.body, ThreadEntryBody::Outcome { .. });
            return entries().find(ended).map(|entry| entry.id.as_str());
        }
        let decision = self.decision_in_the_box()?;
        let summary = run.decisions.iter().find(|held| held.id == *decision)?;
        let failed_step = |entry: &&ThreadEntry| match &entry.body {
            ThreadEntryBody::Step { node, .. } => *node == summary.node,
            ThreadEntryBody::Checks { failed, .. } => *failed > 0,
            _ => false,
        };
        // The question comes after the card it is about, and it is the card that has to be read.
        let card = |entry: &&ThreadEntry| match &entry.body {
            ThreadEntryBody::Plan { decision: at, .. }
            | ThreadEntryBody::Changes { decision: at, .. } => at.as_ref() == Some(decision),
            _ => false,
        };
        let question = |entry: &&ThreadEntry| match &entry.body {
            ThreadEntryBody::Decision { decision: at, .. } => at == decision,
            _ => false,
        };
        let failure = matches!(summary.kind, DecisionKind::Failure | DecisionKind::Cap);
        let at = (failure.then(|| entries().find(failed_step)).flatten())
            .or_else(|| entries().find(card))
            .or_else(|| entries().find(question))?;
        Some(at.id.as_str())
    }

    /// The entry a stop of the rail goes to: the last one of its step, or the one that has it
    /// inside.
    #[must_use]
    pub fn entry_of(&self, step: &NodePath) -> Option<&str> {
        let mut entries = self.entries().iter().rev();
        let at = entries.find(|entry| entry.with_inside().any(|row| row.is_of(step)))?;
        Some(at.id.as_str())
    }

    /// The last row of `step`, for a screen that opens the entry it is inside of.
    #[must_use]
    pub fn row_of(&self, step: &NodePath) -> Option<&str> {
        let mut rows = self.entries().iter().flat_map(ThreadEntry::with_inside);
        let at = rows.rfind(|row| row.is_of(step))?;
        Some(at.id.as_str())
    }

    // What the parts share.

    fn show(&mut self) -> Reaction {
        self.open = true;
        let mut reaction = Reaction::default();
        if self.run_reading.ask() {
            reaction.send.push(Call::ReadRun(self.this_run()));
        }
        reaction = reaction
            .and(self.read_thread())
            .and(self.read_decisions())
            .and(self.ask_after_answers());
        for session in self.sessions_listened_to() {
            reaction = reaction.and(self.read_voice(&session));
        }
        reaction
            .and(self.ask_for_models_again())
            .and(self.chat_wakes())
            .and(self.read_the_plans())
    }

    /// What follows from what the box shows now: the places of its decision count as opened, and
    /// a session that stopped asks what it can go on with.
    fn the_box_shows(&mut self) -> Reaction {
        self.mark_what_the_box_shows().and(self.follow_the_stops())
    }

    fn read_thread(&mut self) -> Reaction {
        if self.open && self.thread_reading.ask() {
            return Reaction::send(Call::ReadThread(self.this_run()));
        }
        Reaction::default()
    }

    fn next_thread_read(&mut self) -> Reaction {
        if self.thread_reading.done() && self.open {
            return Reaction::send(Call::ReadThread(self.this_run()));
        }
        self.thread_reading = Reading::Idle;
        Reaction::default()
    }

    fn this_run(&self) -> RunIdParams {
        RunIdParams {
            run_id: self.id.clone(),
        }
    }

    fn ticket(&mut self) -> Ticket {
        self.tickets += 1;
        Ticket(self.tickets)
    }

    /// What the daemon knows `ticket` by, so that a request sent again is done once.
    fn key_for(&self, ticket: Ticket) -> String {
        format!("{}-{ticket}", self.sends_as)
    }

    fn revision(&self) -> Option<u64> {
        self.run.as_ref().map(|run| run.revision)
    }

    fn entries(&self) -> &[ThreadEntry] {
        self.thread
            .as_ref()
            .map_or(&[], |thread| thread.entries.as_slice())
    }

    fn addressees(&self) -> &[Addressee] {
        self.thread
            .as_ref()
            .map_or(&[], |thread| thread.addressees.as_slice())
    }

    /// The open decisions the daemon lets the reader answer, in its order.
    fn answerable(&self) -> Vec<&DecisionId> {
        let decisions = self.addressees().iter().filter_map(|to| match &to.to {
            AddresseeKind::Decision { decision } => Some(decision),
            _ => None,
        });
        decisions.collect()
    }

    /// Whether the reader can answer it. Before the thread arrives the run's own word counts.
    fn may_answer(&self, decision: &DecisionId) -> bool {
        if self.thread.is_some() {
            return self.answerable().contains(&decision);
        }
        let held = self.run.iter().flat_map(|run| &run.decisions);
        let mut held = held.filter(|summary| summary.id == *decision);
        held.any(|summary| summary.can_resolve == Some(true))
    }

    fn question_of(&self, decision: &DecisionId) -> String {
        let asked = self.entries().iter().find_map(|entry| match &entry.body {
            ThreadEntryBody::Decision {
                decision: at,
                question,
                ..
            } if at == decision => Some(question),
            _ => None,
        });
        let read = || self.desks.get(decision).and_then(Desk::question);
        asked.or_else(read).cloned().unwrap_or_default()
    }

    /// What keeps the screen from the run, for the header, which somebody who only reads has too.
    fn link_state(&self) -> Option<TonedLine> {
        let says = match &self.link {
            Link::Online => return None,
            Link::Offline => "Disconnected".to_string(),
            Link::Resyncing => "Reconnected. Catching up with the run.".to_string(),
            Link::Maintenance { reason } => format!("Yunta is in maintenance: {reason}"),
        };
        Some(TonedLine::caution(says))
    }

    /// The same where a person writes or signs, with what becomes of their words. The header may be
    /// out of sight there, so it is said whole.
    fn link_line(&self) -> Option<TonedLine> {
        let state = self.link_state()?;
        Some(match &self.link {
            Link::Offline => {
                TonedLine::caution("Disconnected. What you wrote stays here until you reconnect.")
            }
            Link::Maintenance { .. } => {
                TonedLine::caution(format!("{} What you wrote stays here.", state.text))
            }
            Link::Online | Link::Resyncing => state,
        })
    }
}

/// Why a run stopped, as the box says it under `This run is stopped.`, one line each. The thread
/// says who stopped it when a person did.
fn stop_words(run: &RunView, now: Timestamp) -> Vec<String> {
    let line = match &run.stop_reason {
        None | Some(StopReason::Person) => return Vec::new(),
        Some(StopReason::Cap { .. } | StopReason::ProjectLimit(_)) => {
            let Some(limit) = &run.limit_reached else {
                return vec!["It reached a limit.".to_string()];
            };
            let mut says = vec![format!("{}.", limit.in_a_line())];
            if let LimitRoom::NextPeriod { starts_at } = &limit.room {
                says.push(if *starts_at > now {
                    format!("It starts again {}.", saying::due(*starts_at, now))
                } else {
                    "It started again, so the run can go on.".to_string()
                });
            }
            return says;
        }
        Some(StopReason::ProviderLimit { come_back_at }) if *come_back_at > now => {
            format!(
                "Its provider has quota again {}.",
                saying::due(*come_back_at, now)
            )
        }
        Some(StopReason::ProviderLimit { .. }) => "Its provider had no quota left.".to_string(),
        Some(StopReason::EngineFault { fault_id }) => {
            format!("Something failed inside Yunta ({fault_id}).")
        }
    };
    vec![line]
}

/// What to know before resuming a run whose limit still has no room.
fn stops_again(limit: &LimitReachedView, now: Timestamp) -> Option<String> {
    let title = &limit.title;
    match &limit.room {
        LimitRoom::Grant { given: false, .. } => {
            Some(format!("{title}. Raise it first, or it stops there again."))
        }
        LimitRoom::NextPeriod { starts_at } if *starts_at > now => Some(format!(
            "{title}. It starts again {}, and until then the run stops there again.",
            saying::due(*starts_at, now)
        )),
        LimitRoom::Grant { given: true, .. } | LimitRoom::NextPeriod { .. } => None,
    }
}

/// The places a person opened, by the names `decision.mark_opened` takes.
type OpenedPlaces = BTreeSet<String>;
