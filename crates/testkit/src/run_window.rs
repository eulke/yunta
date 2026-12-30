//! The script of a run's window: one run at the moments it goes through, and the cases every
//! screen runs, read from `data/run_window_script.json`. The web suite reads that file from disk;
//! the Rust suites read it through [`RunWindowScript::load`].
//!
//! A case is a list of steps in order: something a person does, an answer the daemon gives, or
//! something the screen must have sent or must show. Each suite has one driver that maps every
//! [`Step`] to its own helpers and runs every case on a fresh window of the script's one run, at
//! the case's first moment, for the case's reader. A step a driver cannot run is that driver's
//! failure, never a skip.
//!
//! The driver keeps the moment the run is at, what the daemon keeps of each session, the side chat
//! it has, and what the screen sent to an agent, in [`SentWords`]. From them it answers every read
//! by itself, at once, the way the daemon would: `run.get`, `run.thread`, `run.voice`, a
//! `side_chat.get` that waits for nothing, a `decision.get` that carries no words,
//! `provider.models`, `provider.quotas`, and `provider.status`, for which every provider starts. No
//! step mentions those, except in a case that starts with [`Step::HoldReads`]. `decision.mark_opened` is
//! answered and stated by nobody but [`Step::MarkedOpened`].
//!
//! Every other request waits for a step. A `*_sent` step takes the oldest one not yet taken, and
//! a case ends with none left, so every request a case causes is one it states. A daemon step
//! answers the oldest request of its method that has no answer.
//!
//! A step a person does is what the person does, whether or not the screen takes it: while an
//! answer is on its way the box holds still, and a case says so by doing the step and then
//! stating that nothing was sent and nothing shown changed. A control a step names by its words
//! is one the screen shows, and a case that presses one it does not show fails.
//!
//! Time stands still but for [`Step::Wait`]. A `shows` step states only the fields it has: one
//! left out may read anything, and `""` or `[]` states that there is nothing. A [`ShownNewLimit`]
//! or a [`ShownPlanFit`] whose `line` is `""` states the same.
//!
//! Not a fake daemon: nothing here judges a value. Each moment is one the engine leaves a run at,
//! in the engine's own words, but for `told_in_full`: its thread has one entry of every kind whose
//! row counts or names something, for the cases that state those words.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Map, Value};
use yunta_domain::document::{Part, Passage};
use yunta_domain::event::CapKind;
use yunta_domain::id::{DecisionId, Digest, NodePath, ProviderId, RunId, SessionId, Timestamp};
use yunta_domain::model::{ExactModel, ModelPick};
use yunta_domain::outside_plan::OutsidePlan;
use yunta_domain::spend::MeterLevel;
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{PartNote, Role};
use yunta_protocol::side_chat::SideChat;
use yunta_protocol::thread::{
    Addressee, Outlook, RunThread, ThreadEntry, ThreadEntryBody, Visited,
};
use yunta_protocol::usage::ProviderQuotasView;
use yunta_protocol::views::{
    DecisionView, GrantProposalView, NoteDestination, Page, ProviderModelsView, RunView,
    VoiceMessage, WrittenAmount,
};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunWindowScript {
    /// The clock when a case starts.
    pub now: Timestamp,
    /// What `run.get` answers, but for what a moment says otherwise.
    run: Map<String, Value>,
    /// What `provider.models` answers, but for the account a moment says ran out.
    models: Vec<ProviderModelsView>,
    /// What `provider.quotas` answers.
    pub quotas: ProviderQuotasView,
    /// The entries of the thread, the visits it lists and the addressees, by the names a moment
    /// lists them with.
    entries: BTreeMap<String, ThreadEntry>,
    visits: BTreeMap<String, Visited>,
    addressees: BTreeMap<String, Addressee>,
    /// What `decision.get` answers, but for the revision it is read at, which a moment says.
    decisions: BTreeMap<String, Map<String, Value>>,
    moments: BTreeMap<String, ScriptMoment>,
    /// What `run.voice` answers. A page is read further back at the page its cursor names.
    voices: BTreeMap<String, Page<VoiceMessage>>,
    /// What the side chat is. The one called `empty` is what a case starts with.
    chats: BTreeMap<String, SideChat>,
    /// What `run.grant_preview` answers.
    previews: BTreeMap<String, GrantProposalView>,
    pub cases: Vec<ScriptCase>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptMoment {
    /// The fields of the run that differ from [`RunWindowScript::run`].
    run: Map<String, Value>,
    outlook: Outlook,
    says: String,
    entries: Vec<String>,
    /// The targets of the run whose visits a case looks at.
    #[serde(default)]
    visits: Vec<String>,
    addressees: Vec<String>,
    #[serde(default)]
    decisions: Vec<String>,
    /// The provider whose account has no quota left.
    #[serde(default)]
    out_of_quota: Option<ProviderId>,
}

#[derive(Debug, Clone)]
pub struct Moment {
    pub run: RunView,
    pub thread: RunThread,
    pub decisions: Vec<DecisionView>,
    /// What `provider.models` answers.
    pub models: Vec<ProviderModelsView>,
}

/// One case: the rule it proves, in a sentence, and its steps.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptCase {
    pub name: String,
    pub rule: String,
    /// Where the run is when the window opens.
    pub at: String,
    /// An approver when a case does not say.
    #[serde(default = "approver")]
    pub role: Role,
    pub steps: Vec<Step>,
}

const fn approver() -> Role {
    Role::Approver
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    // What the person does.
    /// Starts this run from another screen, whose start gave these warnings. It goes before the
    /// window opens.
    BeganWith {
        warnings: Vec<String>,
    },
    /// Goes to the window, for the first time or again.
    Open {},
    Leave {},
    /// Follows the address of `decision`.
    GoTo {
        decision: DecisionId,
    },
    /// Chooses the addressee whose label is `to`.
    WriteTo {
        to: String,
    },
    /// Makes the text of the box `text`.
    Write {
        text: String,
    },
    Quote(ScriptPlace),
    /// What the button that takes the place to the box reads.
    QuoteOffers(ScriptOffer),
    /// Takes the chip off.
    DropQuote {},
    /// `Keep note`.
    KeepNote {},
    /// `Open` on the note over the text that is about `place` and reads `words`.
    OpenNote {
        place: String,
        words: String,
    },
    /// `Remove` on it.
    RemoveNote {
        place: String,
        words: String,
    },
    /// Answers the question with id `question`, or takes the answer back when it names none.
    AnswerQuestion {
        decision: DecisionId,
        question: String,
        answer: Option<String>,
    },
    /// Writes the amount that raises a limit.
    SetAmount {
        amount: String,
    },
    /// Taps the amount that reads `amount`.
    TapAmount {
        amount: String,
    },
    /// Presses the words of the box that open how far the run goes by itself, or closes it when it
    /// is not `open`.
    ShowLeeway {
        open: bool,
    },
    /// Picks the option of it that reads `option`, and looks at the options still.
    PickLeeway {
        option: String,
    },
    /// Presses the button of the box that reads `button`.
    Press {
        button: String,
    },
    /// Picks the entry of the header's menu that reads `item`.
    Pick {
        item: String,
    },
    /// Opens the picker from the model beside a button.
    OpenModels {},
    /// Picks the row that reads `model` under `provider`.
    PickModel {
        provider: String,
        model: String,
    },
    CloseModels {},
    ResumeFromCheckpoint {},
    /// Opens the card of the header's meter.
    OpenUsage {},
    CloseUsage {},
    /// `Raise the limit` on the card.
    RaiseTheLimit {},
    /// `Open Usage` on the card.
    OpenUsageInTheRecord {},
    SetLimit {
        cap: CapKind,
        node: Option<NodePath>,
    },
    /// Takes the check that goes on without opening every place, or takes it off.
    Accept {
        on: bool,
    },
    /// The button that signs the confirmation.
    Confirm {},
    Back {},
    ReadAgain {},
    /// `Send again` on the message that says `text`.
    SendAgain {
        text: String,
    },
    /// `Edit` on it.
    TakeBack {
        text: String,
    },
    OpenPlace {
        part: Part,
    },
    OpenRow {
        session: SessionId,
    },
    CloseRow {
        session: SessionId,
    },
    ReadFurtherBack {
        session: SessionId,
    },
    OpenChat {},
    CloseChat {},
    WriteInChat {
        text: String,
    },
    /// `Ask about this` on a place of the evidence.
    AskAbout(ScriptPlace),
    Ask {},
    /// Asks the suggestion that reads `question`.
    Suggest {
        question: String,
    },
    StopChat {},
    AskAgain {
        question: String,
    },
    UseDraft {
        question: String,
    },
    /// Lets `ms` go by, with the screen's own tick each second.
    Wait {
        ms: i64,
    },

    // What the daemon answers.
    /// The run is at this moment, and the daemon says it moved.
    RunMoves {
        to: String,
    },
    /// An answer about an earlier moment arrives late. The run stays where it is.
    LateAnswer {
        of: String,
    },
    /// The daemon takes its time: every read waits for [`Step::AnswerReads`], this step's own
    /// moment on.
    HoldReads {},
    /// Every read that waits is answered. Those the answers cause wait again.
    AnswerReads {
        /// The moment the daemon did them at, for answers the run went past on their way.
        #[serde(default)]
        as_at: Option<String>,
    },
    FailReads {
        fix: String,
    },
    Link {
        state: ScriptLink,
        #[serde(default)]
        reason: String,
    },
    /// Answers the `decision.get` that carries words with [`Moment::read_with_words`].
    WordsWouldGo(WordsGo),
    /// Answers a `run.grant_preview` with `preview`.
    GrantWouldDo {
        preview: String,
    },
    AcceptMessage {},
    /// `decision.note` is recorded and leaves the run at `to`. The screen learns that the run
    /// moved from [`Step::RunMoves`], or from what it reads.
    NoteKept {
        to: String,
    },
    /// Refuses the oldest request that waits, whatever its method.
    Refuse {
        code: ErrorCode,
        fix: String,
    },
    /// `decision.resolve` is recorded and leaves the run at `to`.
    Answered {
        to: String,
        #[serde(default)]
        granted: Option<String>,
        /// The model a retry goes on with, when the person picked one.
        #[serde(default)]
        picked: Option<ExactModel>,
        #[serde(default)]
        warnings: Vec<String>,
    },
    /// `run.stop`, `run.close` or `run.sync` leaves the run at `to`.
    Acted {
        to: String,
    },
    /// `run.resume` leaves the run at `to`.
    Resumed {
        to: String,
        /// The model it goes on with, when the person gave it one or an agent profile.
        #[serde(default)]
        model: Option<ExactModel>,
        #[serde(default)]
        warnings: Vec<String>,
    },
    Granted {
        to: String,
        granted: String,
    },
    Interrupted {},
    Deleted {},
    /// `run.start` started `run`.
    Started {
        run: RunId,
        #[serde(default)]
        warnings: Vec<String>,
    },
    /// What the daemon keeps of `session` is `voice`.
    Keeps {
        session: SessionId,
        voice: String,
    },
    /// Live frames arrive, in this order.
    Hears {
        frames: Vec<VoiceMessage>,
    },
    /// The daemon says that live frames were lost.
    Lags {},
    /// The side chat is `chat`: whatever asked, stopped or waited for it is answered.
    ChatIs {
        chat: String,
    },
    /// `side_chat.ask` is refused.
    ChatRefuses {
        code: ErrorCode,
        fix: String,
    },

    // What the screen sent and shows.
    /// The reads sent since [`Step::HoldReads`] or the last step like this one, by method, in any
    /// order.
    ReadsSent {
        methods: Vec<String>,
    },
    /// A `decision.get` with the words that would go with an answer.
    WordsRead {
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        notes: Vec<PartNote>,
    },
    /// A `run.grant_preview`, with the amount as the person wrote it.
    GrantRead {
        cap: CapKind,
        #[serde(default)]
        node: Option<NodePath>,
        #[serde(default)]
        text: Option<String>,
    },
    /// `again` says that it is the message before it, by its key.
    MessageSent {
        session: SessionId,
        text: String,
        #[serde(default)]
        again: bool,
    },
    NoteSent {
        part: Part,
        #[serde(default)]
        passage: Option<Passage>,
        text: String,
    },
    AnswerSent(SentAnswer),
    InterruptSent {
        session: SessionId,
        text: Option<String>,
    },
    /// `run.stop`, `run.close`, `run.resume`, `run.sync` or `run.delete`, by method.
    ActSent {
        method: String,
        /// The one a `run.resume` goes on with. Absent for the one the run has.
        #[serde(default)]
        model: Option<ModelPick>,
        /// `run.delete` of a run that did not end.
        #[serde(default)]
        force: bool,
    },
    GrantSent {
        cap: CapKind,
        amount: String,
        node: Option<NodePath>,
    },
    /// `run.start` of the run that follows this one, with this request. `again` says that it is
    /// named after the same key as the start before it.
    StartSent {
        request: String,
        #[serde(default)]
        again: bool,
    },
    QuestionSent {
        question: String,
        /// The label of the place it is about.
        #[serde(default)]
        about: Option<String>,
    },
    StopChatSent {},
    /// Every request the screen sent is taken.
    NothingSent {},
    /// Whether a `side_chat.get` waits for the chat to change.
    ChatWaits {
        waits: bool,
    },
    /// The places marked as opened since the case started, in any order.
    MarkedOpened {
        places: Vec<String>,
    },
    HeaderShows(ShownHeader),
    /// The meter of the header.
    MeterShows(ShownMeter),
    /// The header has no meter.
    NoMeter {},
    UsageCardShows(ShownUsageCard),
    /// The card is closed.
    NoUsageCard {},
    /// What the row of the step `entry` says it cost, beside its time. With `level`, it is what
    /// its agent used of a limit of its own.
    StepAmount {
        entry: String,
        says: String,
        #[serde(default)]
        level: Option<MeterLevel>,
    },
    /// The box is a box to write in, and shows this.
    BoxShows(ShownBox),
    /// Whether the picker of models is open.
    ModelsOpen {
        open: bool,
    },
    /// One line stands in place of the box, or nothing yet for `""`.
    NoBox {
        words: String,
    },
    ConfirmationShows(ShownConfirmation),
    /// The open decisions that are rows of the thread.
    WaitingShows {
        decisions: Vec<ShownWaiting>,
    },
    QuestionsShow {
        decision: DecisionId,
        /// How many of its questions have an answer, and of how many: `1/3`.
        answered: String,
        rows: Vec<ShownQuestion>,
    },
    /// The messages the thread does not have, after its last entry.
    OutgoingShows {
        messages: Vec<ShownMessage>,
    },
    /// The entry a long thread starts at, `""` for its tail.
    ThreadStartsAt {
        entry: String,
    },
    /// What the row of `entry` says of its counts, times and names, and an open step of why its
    /// work is not done. A row whose words are all the daemon's says nothing here.
    EntrySays {
        entry: String,
        lines: Vec<String>,
    },
    /// What its row shows of `session`.
    SessionSays {
        session: SessionId,
        said: Vec<ShownSaid>,
        /// There is more before it.
        #[serde(default)]
        further_back: bool,
    },
    LiveLineSays {
        session: SessionId,
        does: String,
        beat: String,
    },
    ChatShows {
        rows: Vec<ShownChatRow>,
    },
    ChatBoxShows(ShownChatBox),
    FocusOn {
        at: ShownFocus,
    },
    /// What the last step made the screen open.
    ScreenOpens {
        opens: ShownOpens,
    },
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptPlace {
    pub part: Part,
    #[serde(default)]
    pub passage: Option<Passage>,
    /// The plan it is of.
    #[serde(default)]
    pub document: Option<Digest>,
    #[serde(default)]
    pub removed: bool,
    pub words: String,
}

/// A [`ScriptPlace`] with what the button that quotes it reads.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptOffer {
    part: Part,
    #[serde(default)]
    passage: Option<Passage>,
    #[serde(default)]
    document: Option<Digest>,
    #[serde(default)]
    removed: bool,
    words: String,
    pub says: String,
}

impl ScriptOffer {
    #[must_use]
    pub fn place(&self) -> ScriptPlace {
        ScriptPlace {
            part: self.part.clone(),
            passage: self.passage,
            document: self.document.clone(),
            removed: self.removed,
            words: self.words.clone(),
        }
    }
}

/// What the words that go with an answer would do.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WordsGo {
    /// Where each option would take them.
    #[serde(default)]
    by_option: BTreeMap<String, Vec<NoteDestination>>,
    /// What they would do as the amount of a grant.
    #[serde(default)]
    amount: Option<WrittenAmount>,
}

impl Moment {
    /// # Errors
    ///
    /// Returns that the run has no such decision open.
    pub fn decision(&self, decision: &DecisionId) -> Result<&DecisionView, String> {
        let mut held = self.decisions.iter();
        held.find(|view| view.id == *decision)
            .ok_or_else(|| format!("`{decision}` is not open"))
    }

    /// What the daemon answers when it is asked about `decision` with words that would do `words`.
    ///
    /// # Errors
    ///
    /// Returns what `words` names and the decision does not have.
    pub fn read_with_words(
        &self,
        decision: &DecisionId,
        words: &WordsGo,
    ) -> Result<DecisionView, String> {
        let mut view = self.decision(decision)?.clone();
        for (option, routes) in &words.by_option {
            let mut menu = view.menu.iter_mut();
            let entry = menu.find(|entry| entry.option.as_str() == option);
            let entry = entry.ok_or_else(|| format!("the menu has no `{option}`"))?;
            entry.note_routing.clone_from(routes);
        }
        if let Some(amount) = &words.amount {
            let grant = view.menu.iter_mut().find_map(|entry| entry.grant.as_mut());
            grant.ok_or("no option grants anything")?.written = Some(amount.clone());
        }
        Ok(view)
    }
}

/// The words a screen sent to an agent, as the daemon keeps them for whoever sent them.
#[derive(Debug, Clone, Default)]
pub struct SentWords(Vec<Sent>);

#[derive(Debug, Clone)]
struct Sent {
    words: String,
    key: String,
    /// The revision of the run they were sent at. The daemon records them later than that.
    at: u64,
}

impl SentWords {
    /// `words` went with `key` while the run was at `moment`. Whether they went with it before.
    pub fn went(&mut self, words: &str, key: &str, moment: &Moment) -> bool {
        let again = self.0.iter().any(|sent| sent.key == key);
        self.0.push(Sent {
            words: words.to_string(),
            key: key.to_string(),
            at: moment.run.revision,
        });
        again
    }

    /// The thread of `moment` with the keys of the messages that came from here.
    #[must_use]
    pub fn thread(&self, moment: &Moment) -> RunThread {
        let mut thread = moment.thread.clone();
        for entry in &mut thread.entries {
            let recorded = entry.id.strip_prefix("message:");
            let recorded = recorded.and_then(|revision| revision.parse::<u64>().ok());
            if let ThreadEntryBody::Message {
                text,
                idempotency_key,
                ..
            } = &mut entry.body
            {
                let is_it = |sent: &&Sent| sent.words == *text && Some(sent.at) < recorded;
                *idempotency_key = self.0.iter().find(is_it).map(|sent| sent.key.clone());
            }
        }
        thread
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptLink {
    Online,
    Offline,
    Resyncing,
    Maintenance,
}

/// Everything a `decision.resolve` carries. A field a step leaves out is one the request does not
/// hold.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SentAnswer {
    pub decision: DecisionId,
    pub option: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub notes: Vec<PartNote>,
    #[serde(default)]
    pub answers: BTreeMap<String, Value>,
    #[serde(default)]
    pub model: Option<ModelPick>,
    /// How far the run goes by itself, picked for the plan it approves.
    #[serde(default)]
    pub outside_plan: Option<OutsidePlan>,
    /// The revision of the run it stands for.
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownHeader {
    pub title: Option<String>,
    pub standing: Option<String>,
    pub calm: Option<String>,
    pub menu: Option<Vec<String>>,
    pub lines: Option<Vec<String>>,
}

/// What a meter says, and how close it is to its limit.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownMeter {
    /// `$22.31 of $25`.
    pub amount: String,
    pub level: MeterLevel,
    /// What reads beside it with less weight.
    #[serde(default)]
    pub aside: Option<String>,
    #[serde(default)]
    pub left: Option<String>,
    /// What who hears it hears.
    #[serde(default)]
    pub reader: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownUsageCard {
    pub meter: Option<ShownMeter>,
    /// `Spent $16.75`, in the order they stand.
    pub parts: Option<Vec<String>>,
    pub models: Option<Vec<ShownModelUse>>,
    pub plans: Option<Vec<ShownPlan>>,
    pub who_pays: Option<String>,
    /// It has the button `Raise the limit`.
    pub raises_the_limit: Option<bool>,
}

/// What one model used.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownModelUse {
    /// `Claude Code`.
    pub provider: String,
    pub model: String,
    pub used: String,
    #[serde(default)]
    pub in_progress: String,
}

/// A window of a plan a person has.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownPlan {
    pub provider: String,
    pub name: String,
    pub used: String,
    pub level: MeterLevel,
    #[serde(default)]
    pub resets_at: Option<Timestamp>,
}

/// Where a grant leaves the limit it raises.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownNewLimit {
    /// `New limit $32, $5.55 left`.
    pub line: String,
    /// What the meter would read.
    #[serde(default)]
    pub amount: String,
    /// The mark of the limit before it, in the unit of the bar.
    #[serde(default)]
    pub was: Option<u64>,
}

/// The notice that the rest of the plan may not fit in the limit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownPlanFit {
    #[serde(default)]
    pub title: String,
    pub line: String,
    /// What the meter under it reads.
    #[serde(default)]
    pub amount: String,
    /// How long the part that is an estimate is, in the unit of the bar.
    #[serde(default)]
    pub expected: u64,
}

/// What the box shows. The buttons are all of them, in the order they stand.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownBox {
    /// The label of the addressee it writes to.
    pub to: Option<String>,
    /// The ones it shows: none when what it asks already says whom the answer is for.
    pub recipients: Option<Vec<String>>,
    pub asks: Option<ShownAsks>,
    pub done: Option<Vec<String>>,
    pub heading: Option<String>,
    /// How far the run goes by itself after the yes, the whole line.
    pub leeway: Option<String>,
    /// The ways it can go, while they show.
    pub leeway_options: Option<Vec<ShownLeeway>>,
    pub details: Option<Vec<String>>,
    /// What a published operation was given.
    pub unchecked_inputs: Option<BTreeMap<String, String>>,
    /// `1 of 2 decisions`.
    pub which: Option<String>,
    /// The amount its field holds.
    pub amount: Option<String>,
    /// The ones a person can tap, and which of them the field holds.
    pub amounts: Option<Vec<String>>,
    pub chosen: Option<String>,
    pub new_limit: Option<ShownNewLimit>,
    pub may_not_fit: Option<ShownPlanFit>,
    pub notes: Option<Vec<ShownNote>>,
    pub quote: Option<String>,
    pub text: Option<String>,
    pub placeholder: Option<String>,
    pub note: Option<String>,
    pub buttons: Option<Vec<ShownButton>>,
    /// Why each button that is off is, one line each.
    pub why_off: Option<Vec<String>>,
    /// Why every button is off.
    pub off: Option<String>,
}

/// What the box asks of a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShownAsks {
    Nothing,
    Decision,
    Questions,
    Failure,
}

/// One way for the run to go on after the yes to a plan.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownLeeway {
    pub name: String,
    pub says: String,
    #[serde(default)]
    pub picked: bool,
    /// Why nobody can pick it.
    #[serde(default)]
    pub blocked: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownButton {
    pub label: String,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub main: bool,
    #[serde(default)]
    pub recommended: bool,
    /// Why it is off.
    #[serde(default)]
    pub off: Option<String>,
    /// What the control before it reads, which picks the model it goes on with:
    /// `GPT 6.2 Sol · High`.
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownNote {
    pub place: String,
    pub words: String,
    #[serde(default)]
    pub says: String,
    #[serde(default = "yes")]
    pub editable: bool,
}

const fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownConfirmation {
    pub title: Option<String>,
    pub lines: Option<Vec<String>>,
    pub unchecked_inputs: Option<BTreeMap<String, String>>,
    pub answers: Option<Vec<String>>,
    pub notes: Option<Vec<ShownGoing>>,
    pub unopened: Option<Vec<String>>,
    pub accepted: Option<bool>,
    pub new_limit: Option<ShownNewLimit>,
    pub limit: Option<ShownLimit>,
    pub signs: Option<String>,
    /// The label of the button that signs.
    pub confirm: Option<String>,
    /// Why it cannot be signed at this time.
    pub blocked: Option<String>,
    pub reads_again: Option<bool>,
    pub refused: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownGoing {
    pub place: String,
    pub words: String,
    pub goes: String,
    #[serde(default)]
    pub warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownLimit {
    pub cap: CapKind,
    /// The names of the limits it can raise. One left out may read anything.
    #[serde(default)]
    pub caps: Option<Vec<String>>,
    pub amount: String,
    #[serde(default)]
    pub amounts: Vec<String>,
    #[serde(default)]
    pub chosen: String,
    /// `""` when nobody said where the amount leaves the limit.
    #[serde(default)]
    pub new_limit: ShownNewLimit,
    pub placeholder: String,
    pub nodes: Vec<NodePath>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownQuestion {
    pub text: String,
    pub answer: String,
    pub says: String,
}

/// A row of the thread for an open decision that is not in the box.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownWaiting {
    pub question: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub caution: String,
    /// It has the button that brings it to the box. It does when a step leaves it out.
    #[serde(default = "yes")]
    pub answerable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownMessage {
    pub text: String,
    pub says: String,
    #[serde(default)]
    pub sends_again: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ShownSaid {
    /// Another model comes in here, or came in before the row began.
    Relay {
        /// `Opus 5.6 → Opus 4.8`.
        models: String,
        /// `flagged request`.
        label: String,
        /// What it opens on.
        sentence: String,
        /// The agent profile whose list `Choose who takes over` opens, where it is offered.
        #[serde(default)]
        choose: Option<String>,
        along: ShownAlong,
    },
    Prose {
        text: String,
        /// The model that wrote it, when it is not the one a person picked.
        #[serde(default)]
        by: Option<String>,
        #[serde(default)]
        along: Option<ShownAlong>,
    },
    Tools {
        /// The total and its exceptions: `7 tools · 1 failed`. `""` for a call alone.
        summary: String,
        folded: bool,
        calls: Vec<ShownCall>,
        #[serde(default)]
        along: Option<ShownAlong>,
    },
    Output {
        text: String,
        #[serde(default)]
        along: Option<ShownAlong>,
    },
}

/// How far the line along what another model did goes beside one thing of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShownAlong {
    Through,
    Ends,
    GoesOn,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownCall {
    pub about: String,
    pub status: String,
    #[serde(default)]
    pub took: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ShownChatRow {
    Moment {
        words: String,
    },
    Exchange {
        question: String,
        #[serde(default)]
        about: Option<String>,
        #[serde(default)]
        reading: Option<String>,
        #[serde(default)]
        answer: String,
        /// `Haiku 5.5 → Opus 4.8 (flagged request)`, when another model wrote it.
        #[serde(default)]
        by: Option<String>,
        /// What its draft offers.
        #[serde(default)]
        draft: Option<String>,
        /// What became of it.
        #[serde(default)]
        used: Option<String>,
        #[serde(default)]
        problem: Option<String>,
        /// `Stop`, `Ask again` and `Copy`, those it offers.
        offers: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownChatBox {
    pub about: Option<String>,
    pub text: Option<String>,
    pub suggestions: Option<Vec<String>>,
    /// Why nothing can be asked, or what became of the last question.
    pub off: Option<String>,
    /// `Ask` can be pressed.
    pub can_ask: Option<bool>,
    pub cost: Option<ShownChatCost>,
}

/// Who answers, and what it used.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownChatCost {
    /// `""` when nobody does, and then nothing stands there.
    pub answered_by: String,
    /// `$0.02 of $1 today`.
    #[serde(default)]
    pub amount: String,
    /// Clear when a step leaves it out.
    #[serde(default)]
    pub level: MeterLevel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShownFocus {
    Text,
    Confirmation,
    ChatText,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ShownOpens {
    /// The window of the run that a start began, with the warnings it says.
    Run {
        id: RunId,
        #[serde(default)]
        warnings: Vec<String>,
    },
    /// New run, holding this request.
    NewRun(String),
    Runs,
    /// The section of the record that says what the run used.
    Usage,
}

impl RunWindowScript {
    /// The script every screen of a run runs.
    ///
    /// # Errors
    ///
    /// Returns the parse error when the file does not hold a script.
    pub fn load() -> Result<Self, serde_json::Error> {
        serde_json::from_str(include_str!("../data/run_window_script.json"))
    }

    /// The run at the moment called `name`.
    ///
    /// # Errors
    ///
    /// Returns what the moment names and the script does not have, or why its run does not read.
    pub fn moment(&self, name: &str) -> Result<Moment, String> {
        let moment = named(&self.moments, name)?;
        let mut run = self.run.clone();
        run.extend(moment.run.clone());
        let run: RunView = serde_json::from_value(Value::Object(run))
            .map_err(|error| format!("the run at `{name}`: {error}"))?;
        let mut models = self.models.clone();
        if let Some(provider) = &moment.out_of_quota {
            let mut lists = models.iter_mut();
            let list = lists.find(|list| list.provider == *provider);
            let list = list.ok_or_else(|| format!("`{name}`: `{provider}` lists no model"))?;
            list.out_of_quota_at = Some(self.now);
        }
        let entries = moment.entries.iter();
        let visits = moment.visits.iter();
        let addressees = moment.addressees.iter();
        let decisions = moment.decisions.iter();
        Ok(Moment {
            thread: RunThread {
                run: run.id.clone(),
                revision: run.revision,
                outlook: moment.outlook.clone(),
                moment: moment.says.clone(),
                entries: entries
                    .map(|entry| named(&self.entries, entry).cloned())
                    .collect::<Result<_, _>>()?,
                visits: visits
                    .map(|visited| named(&self.visits, visited).cloned())
                    .collect::<Result<_, _>>()?,
                addressees: addressees
                    .map(|to| named(&self.addressees, to).cloned())
                    .collect::<Result<_, _>>()?,
            },
            decisions: decisions
                .map(|decision| self.decision(decision, run.revision))
                .collect::<Result<_, _>>()?,
            models,
            run,
        })
    }

    fn decision(&self, name: &str, revision: u64) -> Result<DecisionView, String> {
        let mut decision = named(&self.decisions, name)?.clone();
        decision.insert("revision".to_string(), revision.into());
        serde_json::from_value(Value::Object(decision))
            .map_err(|error| format!("the decision `{name}`: {error}"))
    }

    /// # Errors
    ///
    /// Returns that the script has no page of this name.
    pub fn voice(&self, name: &str) -> Result<Page<VoiceMessage>, String> {
        named(&self.voices, name).cloned()
    }

    /// # Errors
    ///
    /// Returns that the script has no side chat of this name.
    pub fn chat(&self, name: &str) -> Result<SideChat, String> {
        named(&self.chats, name).cloned()
    }

    /// # Errors
    ///
    /// Returns that the script has no preview of this name.
    pub fn preview(&self, name: &str) -> Result<GrantProposalView, String> {
        named(&self.previews, name).cloned()
    }
}

fn named<'a, T>(all: &'a BTreeMap<String, T>, name: &str) -> Result<&'a T, String> {
    all.get(name)
        .ok_or_else(|| format!("the script has no `{name}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The moment a step names, whether the run goes there or an answer comes from it.
    fn moment_of(step: &Step) -> Option<&str> {
        match step {
            Step::RunMoves { to }
            | Step::Answered { to, .. }
            | Step::Acted { to }
            | Step::Resumed { to, .. }
            | Step::Granted { to, .. }
            | Step::NoteKept { to }
            | Step::AnswerReads { as_at: Some(to) }
            | Step::LateAnswer { of: to } => Some(to),
            _ => None,
        }
    }

    /// A name a step or a moment gives is one the script declares, and the run a moment says is
    /// one the protocol reads: a misspelled one is a step no screen can take.
    #[test]
    fn the_script_names_only_what_it_declares() {
        let script = RunWindowScript::load().expect("the script of a run's window parses");
        assert!(!script.cases.is_empty());
        let run = script.run.get("id").and_then(Value::as_str);
        for name in script.moments.keys() {
            let moment = script.moment(name).unwrap_or_else(|why| panic!("{why}"));
            assert_eq!(Some(moment.run.id.as_str()), run, "{name}");
            for decision in &moment.decisions {
                let mut listed = moment.run.decisions.iter();
                let summary = listed.find(|summary| summary.id == decision.id);
                let summary = summary.unwrap_or_else(|| panic!("{name}: {}", decision.id));
                assert_eq!(summary.kind, decision.kind, "{name}: {}", decision.id);
                assert_eq!(summary.node, decision.node, "{name}: {}", decision.id);
            }
        }
        for case in &script.cases {
            let at = &case.name;
            script
                .moment(&case.at)
                .unwrap_or_else(|why| panic!("{at}: {why}"));
            for step in &case.steps {
                let found = match step {
                    Step::Keeps { voice, .. } => script.voice(voice).map(drop),
                    Step::ChatIs { chat } => script.chat(chat).map(drop),
                    Step::GrantWouldDo { preview } => script.preview(preview).map(drop),
                    _ => moment_of(step).map_or(Ok(()), |to| script.moment(to).map(drop)),
                };
                found.unwrap_or_else(|why| panic!("{at}: {step:?}: {why}"));
            }
        }
        for (name, page) in &script.voices {
            let further = page.next_cursor.as_deref();
            let found = further.is_none_or(|further| script.voices.contains_key(further));
            assert!(found, "{name}: nothing is further back");
        }
        assert!(script.chat("empty").is_ok());
    }

    /// What nothing uses proves nothing, and a reader takes it for a case that is there.
    #[test]
    fn a_case_uses_every_moment_every_chat_and_every_preview() {
        let script = RunWindowScript::load().expect("the script of a run's window parses");
        let steps = || script.cases.iter().flat_map(|case| &case.steps);
        for name in script.moments.keys() {
            let used = |step: &Step| moment_of(step) == Some(name);
            let starts = script.cases.iter().any(|case| case.at == *name);
            assert!(starts || steps().any(used), "no case is at `{name}`");
        }
        for name in script.chats.keys().filter(|name| *name != "empty") {
            let used = |step: &Step| matches!(step, Step::ChatIs { chat } if chat == name);
            assert!(steps().any(used), "no case has the side chat `{name}`");
        }
        for name in script.previews.keys() {
            let used =
                |step: &Step| matches!(step, Step::GrantWouldDo { preview } if preview == name);
            assert!(steps().any(used), "no case has the preview `{name}`");
        }
    }

    #[test]
    fn a_step_with_a_field_its_kind_does_not_have_does_not_read() {
        for refused in [
            r#"{"step": "confirm", "option": "approve"}"#,
            r#"{"step": "box_shows", "title": "Approve?"}"#,
            r#"{"step": "message_sent", "text": "hello"}"#,
        ] {
            assert!(serde_json::from_str::<Step>(refused).is_err(), "{refused}");
        }
        let read: Step = serde_json::from_str(r#"{"step": "wait", "ms": 400}"#).expect("it reads");
        assert_eq!(read, Step::Wait { ms: 400 });
    }
}
