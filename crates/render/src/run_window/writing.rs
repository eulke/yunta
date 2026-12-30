//! The one box of the window: whom it writes to, what each addressee keeps, and its buttons.
//!
//! The text belongs to its addressee. Choosing another one, a decision that opens or an agent
//! that ends changes which text shows and never where a text goes. When an addressee goes away
//! with words nobody sent, they become a message that did not arrive, whose [`TAKE_BACK`] puts
//! them in the box: words meant for one agent are never handed to another by themselves. The
//! agent that goes on with the same step is no other one.
//!
//! What was sent has a key, which the thread gives back to whoever sent it. A message stands here
//! until the thread has its key, whatever happened to the connection or to its answer.
//!
//! A quoted place is a chip over the text only at a gate, whose notes have a place of their own.
//! Everywhere else it is the first line of the text, where the person sees what they send. A gate
//! that the pull request answers takes none. The parts of a plan have the same names in every
//! round, so a place counts only with its plan: one of a round that another replaced is no place
//! of the gate that waits, and goes in the text with its round.

use yunta_domain::config::AgentProfileIcon;
use yunta_domain::document::{Part, Passage};
use yunta_domain::plan::card::PlanStanding;
use yunta_protocol::methods::{DecisionResolveParams, PartNote, RunRequest, RunStartResult};
use yunta_protocol::side_chat::{ReferenceTarget, RunReference};
use yunta_protocol::thread::DecisionDeadline;
use yunta_protocol::usage::PlanFitView;
use yunta_protocol::views::{DecisionMenuEntry, DecisionSummaryView, GrantProposalView};

use super::deciding::Keeping;
use super::*;
use crate::next_model::{same_model_button, ModelPill};
use crate::relay::agent_profile_of;

/// Why words for a decision went nowhere, when somebody else's answer closed it.
pub(super) const ANSWERED_BEFORE: &str = "It was answered before you sent this.";
/// What a quoted line stands for when the person sends work back with no word of their own.
const SEE_THE_PLACE: &str = "See the quoted line.";
/// The one line of a reader who can neither answer nor write, while something waits.
const AN_APPROVER_ANSWERS: &str = "You can read this run. An approver answers it.";
/// The same while nothing waits for anybody.
const READING_ONLY: &str = "You can read this run.";
/// What stands for the box while a command runs, or while whom to write to next is on its way.
const NOBODY_WORKS: &str = "No agent is working now.";
/// The last line over the text while what can be done is on its way, for a moment.
pub(super) const READING_OPTIONS: &str = "Reading what it offers…";

/// Something of the evidence a person points at, to quote it or to ask about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quoted {
    pub part: Part,
    pub passage: Option<Passage>,
    /// The plan it is of. `None` for a changed file and a finding.
    pub document: Option<Digest>,
    /// The line is one the run took out, numbered as the base has it.
    pub removed: bool,
    /// What it says: the line, the title of the task, the choice.
    pub words: String,
}

impl Quoted {
    /// The words on its chip.
    #[must_use]
    pub fn place(&self) -> String {
        place_label(&self.part, self.passage)
    }

    fn under(&self, words: &str) -> String {
        self.under_the_name(&self.place(), words)
    }

    /// `words` under a line that says what they are about, where `name` says which place it is:
    /// `> src/retry.rs:8  .min(MAX_RETRY_DELAY_MS)`.
    fn under_the_name(&self, name: &str, words: &str) -> String {
        let first = self.words.trim().lines().next().unwrap_or_default().trim();
        let line = format!("> {name}  {first}");
        format!("{}\n{words}", line.trim_end())
    }

    pub(super) fn is_at(&self, part: &Part, passage: Option<Passage>) -> bool {
        self.part == *part && self.passage == passage
    }

    fn is_where(&self, other: &Self) -> bool {
        self.is_at(&other.part, other.passage)
    }

    /// Everything the reader `said` of this place, in the one note an answer has room for.
    fn note(&self, said: [Option<&str>; 2]) -> PartNote {
        let mut words: Vec<&str> = Vec::new();
        for said in said.into_iter().flatten() {
            if !words.contains(&said) {
                words.push(said);
            }
        }
        PartNote {
            part: self.part.clone(),
            passage: self.passage,
            text: words.join("\n"),
        }
    }

    /// The same place, as a question of the side chat names it.
    pub(super) fn reference(&self, entries: &[ThreadEntry]) -> RunReference {
        let of_plan = |target: fn(Digest, yunta_domain::id::TaskId) -> ReferenceTarget,
                       id: &yunta_domain::id::TaskId| {
            self.document.clone().map(|plan| target(plan, id.clone()))
        };
        let to = match inner(&self.part) {
            Part::Step { step }
            | Part::Change { step, .. }
            | Part::Proof { step }
            | Part::ProofFile { step, .. } => of_plan(
                |document, task| ReferenceTarget::Task { document, task },
                step,
            ),
            Part::Choice { id } => of_plan(
                |document, choice| ReferenceTarget::Choice { document, choice },
                id,
            ),
            Part::Finding { id } => Some(ReferenceTarget::Finding { id: id.to_string() }),
            Part::ChangedFile { path } => Some(match self.passage {
                Some(lines) => ReferenceTarget::Line {
                    path: path.clone(),
                    line: lines.start as usize,
                    removed: self.removed,
                },
                None => ReferenceTarget::File { path: path.clone() },
            }),
            _ => None,
        };
        let its_plan = || {
            let shows_it = |entry: &&ThreadEntry| match &entry.body {
                ThreadEntryBody::Plan { document, .. } => {
                    self.document.as_ref().is_none_or(|at| at == document)
                }
                _ => false,
            };
            let entry = entries.iter().rev().find(shows_it)?;
            Some(ReferenceTarget::Entry {
                id: entry.id.clone(),
            })
        };
        RunReference {
            label: self.place(),
            to: to.or_else(its_plan).unwrap_or(ReferenceTarget::Record),
        }
    }
}

/// The part itself, for one shown beside others.
pub(super) fn inner(part: &Part) -> &Part {
    match part {
        Part::QualifiedShown { inner: part, .. } => inner(part),
        part => part,
    }
}

/// A place as a person reads it: `src/retry.rs:8`, `step cap`, `the plan`, `risks 2`.
pub(super) fn place_label(part: &Part, passage: Option<Passage>) -> String {
    let lines = |between: &str| match passage {
        Some(at) if at.start == at.end => format!("{between}{}", at.start),
        Some(at) => format!("{between}{}-{}", at.start, at.end),
        None => String::new(),
    };
    match inner(part) {
        Part::ChangedFile { path } | Part::Change { path, .. } | Part::ProofFile { path, .. } => {
            format!("{path}{}", lines(":"))
        }
        named => {
            let name = match named {
                Part::Decision => "the whole decision".to_string(),
                Part::Plan => "the plan".to_string(),
                Part::Claim => "the claim".to_string(),
                Part::Why => "the reason".to_string(),
                Part::Picture => "the picture".to_string(),
                Part::LookFirst => "look first".to_string(),
                Part::Outcomes => "outcomes".to_string(),
                Part::How => "how it works".to_string(),
                Part::Money => "the money".to_string(),
                Part::Step { step } => format!("step {step}"),
                Part::Proof { step } => format!("proof of {step}"),
                Part::Shape { name } => format!("shape {name}"),
                Part::Choices => "the choices".to_string(),
                Part::Choice { id } => format!("choice {id}"),
                Part::Risks => "risks".to_string(),
                Part::Same => "what stays the same".to_string(),
                Part::LeftOut => "left out".to_string(),
                Part::Unchecked => "not checked".to_string(),
                Part::Findings => "the findings".to_string(),
                Part::Finding { id } => format!("finding {id}"),
                Part::Shown { index } => format!("section {index}"),
                other => other.to_string(),
            };
            format!("{name}{}", lines(" "))
        }
    }
}

/// Who receives a message typed in an agent's box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audience {
    Agent,
    SideChat,
}

/// What a person wrote to one addressee and did not send.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Draft {
    /// Whom it is for, kept with it because the daemon stops listing them when they go.
    to: AddresseeKind,
    /// What the daemon calls them: `To overflow · builder`.
    label: String,
    pub(super) addressed: String,
    pub(super) text: String,
    audience: Option<Audience>,
    pub(super) quote: Option<Quoted>,
    /// Notes left with the links of a plan's card, one for each place. They go with an answer.
    pub(super) marked: Vec<(Quoted, String)>,
    /// Notes on other places, put aside when the person quoted another one. Nobody else has them.
    pub(super) aside: Vec<(Quoted, String)>,
}

impl Draft {
    fn new(to: &Addressee) -> Self {
        Self {
            to: to.to.clone(),
            label: to.label.clone(),
            addressed: addressed(to),
            text: String::new(),
            audience: None,
            quote: None,
            marked: Vec::new(),
            aside: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.quote.is_none() && self.marked.is_empty()
    }

    /// A recipient reserves the box before the first word, but cannot enable Send.
    fn is_unused(&self) -> bool {
        self.audience.is_none() && self.is_empty()
    }

    pub(super) fn take_message(&mut self) -> String {
        self.audience = None;
        std::mem::take(&mut self.text)
    }

    pub(super) fn append(&mut self, words: &str) {
        let held = self.text.trim_end();
        self.text = if held.is_empty() {
            words.to_string()
        } else {
            format!("{held}\n{words}")
        };
    }

    /// Lets go of what `answer` carries: the text, or the note on the place it quotes, and the
    /// notes left on a card. What an answer says of a place can be several notes.
    pub(super) fn let_go_of(&mut self, answer: &DecisionResolveParams) {
        let went = |place: &Quoted, words: &str| {
            let mut notes = answer.notes.iter();
            notes.any(|note| place.is_at(&note.part, note.passage) && note.text.contains(words))
        };
        let words = self.text.trim();
        let is_gone = match &self.quote {
            Some(quoted) => went(quoted, words),
            None => answer.text.as_deref() == Some(words),
        };
        if is_gone {
            self.text.clear();
            self.quote = None;
        }
        self.marked.retain(|(place, words)| !went(place, words));
    }

    pub(super) fn unmark(&mut self, part: &Part, passage: Option<Passage>) {
        self.marked.retain(|(place, _)| !place.is_at(part, passage));
    }

    /// Everything it holds in one text, each note under the place it is about. Empty when the
    /// person wrote nothing: a quote alone is not their words.
    fn into_text(self) -> String {
        let words = self.text.trim();
        let in_the_box = match &self.quote {
            Some(quoted) if !words.is_empty() => quoted.under(words),
            _ => words.to_string(),
        };
        let others = self.marked.iter().chain(&self.aside);
        let others = others.map(|(quoted, words)| quoted.under(words));
        let notes = std::iter::once(in_the_box).chain(others);
        let notes: Vec<String> = notes.filter(|note| !note.is_empty()).collect();
        notes.join("\n")
    }
}

pub(super) type Drafts = BTreeMap<String, Draft>;

/// Names an addressee while the daemon words it again and again.
pub(super) fn key(to: &AddresseeKind) -> String {
    match to {
        AddresseeKind::Decision { decision } => format!("decision:{decision}"),
        AddresseeKind::Session { session } => format!("session:{session}"),
        AddresseeKind::NextAgent { node } => format!("agent:{node}"),
        AddresseeKind::NextRun { .. } => "next".to_string(),
    }
}

/// Who it is, out of `To overflow · builder`.
fn name_in(label: &str) -> &str {
    let last = label.rsplit(" · ").next().unwrap_or(label);
    last.strip_prefix("To ").unwrap_or(last)
}

/// Whom a message is for, on the line under it: `To builder`, `Answer approve-plan`.
pub(super) fn addressed(to: &Addressee) -> String {
    match &to.to {
        AddresseeKind::Session { .. } | AddresseeKind::NextAgent { .. } => {
            format!("To {}", name_in(&to.label))
        }
        AddresseeKind::Decision { .. } | AddresseeKind::NextRun { .. } => to.label.clone(),
    }
}

/// Words of a person that nobody sent, and whom they are for: `Answer approve-plan`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Unsent {
    pub(super) addressed: String,
    pub(super) text: String,
}

/// A message on its way, or one that did not arrive.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Outgoing {
    ticket: Ticket,
    /// Whom it was for, by [`key`].
    to: String,
    /// `None` for words nobody sent.
    sent: Option<SentTo>,
    addressed: String,
    text: String,
    state: MessageState,
}

/// The agent a message went to, and the key the thread gives back.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SentTo {
    session: SessionId,
    key: String,
}

/// A run asked for with `request`, by the key the daemon knows it by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SentStart {
    request: String,
    key: String,
}

impl Outgoing {
    /// What sends it. `None` for words nobody sent.
    pub(super) fn params(&self, run: &RunId) -> Option<SessionMessageParams> {
        let to = self.sent.as_ref()?;
        Some(SessionMessageParams {
            run_id: run.clone(),
            session_id: Some(to.session.clone()),
            message: Some(self.text.clone()),
            idempotency_key: Some(to.key.clone()),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageState {
    Sending,
    Accepted,
    NotSent { reason: String },
}

/// A bubble the thread does not have yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingMessage {
    pub ticket: Ticket,
    pub text: String,
    pub state: MessageState,
    /// The line under it.
    pub says: String,
    /// It offers [`SEND_AGAIN`]. One that did not arrive always offers [`TAKE_BACK`].
    pub sends_again: bool,
}

/// A button of the box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Press {
    Send,
    Interrupt,
    Option(OptionId),
    AskInSideChat,
    StartOver,
    /// Goes on with the stopped run and the model it has.
    Resume,
    /// Goes on with the model on the pill: resumes the run, or answers its failure with a retry.
    Continue,
    StartFollowUp,
    /// Opens New run with what a start from here lacks.
    SetUpFollowUp,
}

/// The step an option leads to and whether the run sends work back there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    Forward(String),
    Return(String),
}

impl Destination {
    #[must_use]
    pub fn node(&self) -> &str {
        match self {
            Self::Forward(node) | Self::Return(node) => node,
        }
    }

    #[must_use]
    pub fn is_return(&self) -> bool {
        matches!(self, Self::Return(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Button {
    pub press: Press,
    pub label: String,
    /// Painted after the label when the option names a destination.
    pub to: Option<Destination>,
    /// The one the box's own key presses. A box has one at most.
    pub main: bool,
    /// Somebody recommends this option. [`WritingBox::Writing`] says who and why.
    pub recommended: bool,
    /// Why it is off. A withheld option can be pressed all the same: it asks the daemon again.
    pub off: Option<String>,
    /// The model it goes on with, on a control painted before the button, which opens the picker.
    pub model: Option<ModelPill>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recipient {
    pub to: AddresseeKind,
    pub label: String,
    pub chosen: bool,
    pub agent_profile: Option<String>,
    pub icon: Option<AgentProfileIcon>,
}

fn recipient_agent_profile(
    run: &RunView,
    to: &AddresseeKind,
) -> (Option<String>, Option<AgentProfileIcon>) {
    match to {
        AddresseeKind::Session { session } => run
            .sessions
            .iter()
            .find(|it| it.id == *session)
            .map(agent_profile_of)
            .unwrap_or_default(),
        AddresseeKind::NextAgent { node } => {
            let step = run.route.nodes.iter().find(|it| it.path == *node);
            match step.map(|it| it.seats.as_slice()) {
                Some([seat]) => (Some(seat.agent_profile.to_string()), seat.icon),
                _ => (None, None),
            }
        }
        AddresseeKind::Decision { .. } | AddresseeKind::NextRun { .. } => (None, None),
    }
}

/// The amount that raises a limit, filled with what the engine proposes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmountField {
    pub label: &'static str,
    pub text: String,
    /// What the engine proposes, which an empty field sends.
    pub proposed: String,
    /// The amounts to tap, each with [`Action::SetAmount`], which signs nothing. Empty for a limit
    /// that counts neither dollars nor tokens.
    pub choices: Vec<AmountChoice>,
    /// Where the amount of the field leaves the limit. Absent while nobody said it: the daemon
    /// words it for the amounts to tap, and for another one when it reads it.
    pub granted: Option<Granted>,
}

impl AmountField {
    /// The field of `grant`, with `text` as the person left it.
    pub(super) fn of(grant: &GrantProposalView, text: Option<&str>) -> Self {
        let text = text.unwrap_or(&grant.amount);
        let goes = Self::sends(text, &grant.amount);
        let choices = grant.choices.iter().map(|choice| AmountChoice {
            amount: choice.amount.clone(),
            chosen: choice.amount == goes,
        });
        let tapped = grant.choices.iter().find(|choice| choice.amount == goes);
        Self {
            label: "Amount to add",
            text: text.to_string(),
            proposed: grant.amount.clone(),
            choices: choices.collect(),
            granted: tapped.map(|choice| Granted::of(grant, &choice.line, choice.then.as_ref())),
        }
    }

    /// The amount that goes with what is in the field: one left empty sends what is `proposed`.
    pub(super) fn sends<'a>(text: &'a str, proposed: &'a str) -> &'a str {
        match text.trim() {
            "" => proposed,
            text => text,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmountChoice {
    /// `$7`.
    pub amount: String,
    pub chosen: bool,
}

/// Where a grant leaves the limit it raises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Granted {
    /// `New limit $32, $5.55 left`.
    pub line: String,
    /// The meter as it would be. Absent for a limit of every session, which no meter shows.
    pub meter: Option<Meter>,
    /// Where the limit stands before it, in the unit of the meter's bar, for the mark that shows
    /// how far it moves.
    pub was: Option<u64>,
}

impl Granted {
    /// `line` and `meter` are the daemon's words for one amount of `grant`.
    pub(super) fn of(grant: &GrantProposalView, line: &str, meter: Option<&Meter>) -> Self {
        // For who may not see prices the bar is a share, and says nothing of where it was.
        let was = meter
            .filter(|meter| Some(meter.measure) == grant.cap.measure())
            .and_then(|meter| meter.bar)
            .filter(|bar| (1..bar.limit).contains(&grant.allowed))
            .map(|_| grant.allowed);
        Self {
            line: line.to_string(),
            meter: meter.cloned(),
            was,
        }
    }
}

/// The plan a person is about to approve, or the one the run is at, may not fit in its limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanFit {
    pub title: &'static str,
    /// `$9.40 left. At the average so far, the 4 steps that did not start may use about $11.20.`
    pub line: String,
    /// What the run used of that limit.
    pub meter: Meter,
    /// What the rest of the plan may use, after what the run used and in the unit of the meter's
    /// bar: the one length that is an estimate.
    pub expected: u64,
}

/// What a [`PlanFit`] says over its line.
const MAY_NOT_FIT: &str = "The rest of the plan may not fit in the limit";

impl PlanFit {
    pub(super) fn of(fit: &PlanFitView) -> Self {
        Self {
            title: MAY_NOT_FIT,
            line: fit.line.clone(),
            meter: fit.meter.clone(),
            expected: fit.expected,
        }
    }
}

/// The place at the bottom of the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WritingBox {
    /// The thread is on its way.
    Reading,
    /// The reader cannot write here. One line in place of the box.
    ReadOnly(&'static str),
    Writing(Box<Writing>),
    Confirming(Box<Confirmation>),
}

/// What the box asks of a person, which its sign shows beside the heading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asks {
    Nothing,
    Decision,
    Questions,
    Failure,
}

/// The box, from top to bottom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Writing {
    pub to: AddresseeKind,
    pub asks: Asks,
    /// What the last act did, and why a start was refused.
    pub done: Vec<TonedLine>,
    /// In bold: the question of a decision, what the yes to a plan starts, `This run is stopped.`
    pub heading: Option<String>,
    pub details: Vec<TonedLine>,
    pub unchecked_inputs: BTreeMap<String, String>,
    /// `1 of 2 decisions`, and the one that switching brings.
    pub which: Option<(String, DecisionId)>,
    pub may_not_fit: Option<PlanFit>,
    pub amount: Option<AmountField>,
    /// Right under the heading, before the details.
    pub leeway: Option<LeewayField>,
    pub notes: Vec<KeptNote>,
    /// The chip above the text.
    pub quote: Option<String>,
    pub keeps_note: bool,
    pub text: String,
    pub placeholder: String,
    /// A lone agent still has a name beside the message. The heading already names a lone
    /// decision or follow-up.
    pub recipients: Vec<Recipient>,
    /// Whether the recipient menu can also offer a private question.
    pub may_ask: bool,
    /// What to know before writing: `From this run's branch`.
    pub note: Option<String>,
    /// In the order they stand: `Ask in side chat` first and apart, what goes forward last.
    pub buttons: Vec<Button>,
    /// Why every button is off.
    pub off: Option<TonedLine>,
    /// Why each button that is off is, in the order they stand and after its name where another one
    /// stands beside it. Empty while `off` says it for all.
    pub why_off: Vec<String>,
}

impl Writing {
    #[must_use]
    pub fn main(&self) -> Option<&Button> {
        self.buttons.iter().find(|button| button.main)
    }

    /// A message has a single destination. Decisions and follow-ups have their own actions.
    #[must_use]
    pub fn audience(&self) -> Option<Audience> {
        if !is_an_agent(&self.to) {
            return None;
        }
        match self.main()?.press {
            Press::AskInSideChat => Some(Audience::SideChat),
            Press::Send => Some(Audience::Agent),
            _ => None,
        }
    }
}

/// Whom a quote goes to and the place the box holds. It moves less than the box, whose text
/// changes with each letter, so a screen that draws the button in many places compares this.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quoting {
    to: AddresseeKind,
    held: Option<String>,
    /// The plan the place it holds is of.
    of: Option<Digest>,
}

impl Quoting {
    /// What the button that takes `place` to the box reads: `Quote in note`, and `Quoted in note`
    /// once the box holds it.
    #[must_use]
    pub fn words(&self, place: &Quoted) -> String {
        let of_that_plan = place.document.is_none() || place.document == self.of;
        let held = of_that_plan && self.held.as_ref() == Some(&place.place());
        let does = if held { "Quoted" } else { "Quote" };
        let where_to = match &self.to {
            AddresseeKind::Decision { .. } => "note",
            AddresseeKind::Session { .. } | AddresseeKind::NextAgent { .. } => "message",
            AddresseeKind::NextRun { .. } => "request",
        };
        format!("{does} in {where_to}")
    }
}

/// How the box stands with the note a link of a plan's card leaves there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteOn {
    /// A press leaves it.
    Offered,
    /// A press takes it out.
    Held,
}

impl NoteOn {
    /// What the link says, where `label` is what it offers.
    #[must_use]
    pub const fn says(self, label: &str) -> &str {
        match self {
            Self::Offered => label,
            Self::Held => "In your note",
        }
    }
}

/// The reasons of the buttons of a box that writes `to` somebody, each one once. That something has
/// to be written shows by itself, so an empty box says it of no button that waits for words.
fn why_off(to: &AddresseeKind, buttons: &[Button], written: bool) -> Vec<String> {
    let aside = |button: &&Button| button.press == Press::AskInSideChat;
    let others: Vec<&Button> = buttons.iter().filter(|button| !aside(button)).collect();
    let waits = matches!(to, AddresseeKind::NextAgent { .. });
    let mut says: Vec<String> = Vec::new();
    for button in &others {
        let shows = written || waits || matches!(button.press, Press::Option(_));
        let Some(off) = button.off.as_ref().filter(|_| shows) else {
            continue;
        };
        let why = if others.len() > 1 {
            format!("{}: {off}", button.label)
        } else {
            off.clone()
        };
        if !says.contains(&why) {
            says.push(why);
        }
    }
    says
}

const fn is_an_agent(to: &AddresseeKind) -> bool {
    matches!(
        to,
        AddresseeKind::Session { .. } | AddresseeKind::NextAgent { .. }
    )
}

/// A text that asks for an answer rather than for work.
fn is_a_question(text: &str) -> bool {
    text.trim_end().ends_with(['?', '？'])
}

impl RunWindow {
    #[must_use]
    pub fn writing_box(&self, now: Timestamp) -> WritingBox {
        if let Some(confirmation) = self.confirmation(now) {
            return WritingBox::Confirming(Box::new(confirmation));
        }
        let (Some(run), Some(_)) = (&self.run, &self.thread) else {
            return WritingBox::Reading;
        };
        let Some(to) = self.addressee() else {
            return WritingBox::ReadOnly(self.nobody_listens(run));
        };
        WritingBox::Writing(Box::new(self.writing(run, to, now)))
    }

    /// Why what the reader writes has nobody to go to.
    fn nobody_listens(&self, run: &RunView) -> &'static str {
        let is_ahead = self.is_ahead_of_its_thread(run);
        if run.watching_pull_request() {
            return "Yunta checks the pull request automatically. No answer is needed here.";
        }
        if !is_ahead && run.decisions.iter().any(|decision| decision.open) {
            return AN_APPROVER_ANSWERS;
        }
        let goes_on = is_ahead || run.status.is_live();
        if goes_on && self.role.can_invoke(Method::SessionSteer) {
            NOBODY_WORKS
        } else {
            READING_ONLY
        }
    }

    fn writing(&self, run: &RunView, to: &Addressee, now: Timestamp) -> Writing {
        let draft = self.draft(&to.to);
        let off = self.link_line();
        let buttons = self.buttons(run, to);
        let written = draft.is_some_and(|draft| !draft.is_empty());
        let mut writing = Writing {
            to: to.to.clone(),
            asks: Asks::Nothing,
            done: self.done.clone(),
            heading: None,
            details: Vec::new(),
            unchecked_inputs: BTreeMap::new(),
            which: None,
            may_not_fit: None,
            amount: None,
            leeway: None,
            notes: Vec::new(),
            quote: draft.and_then(|draft| draft.quote.as_ref().map(Quoted::place)),
            keeps_note: draft.is_some_and(|draft| {
                draft.quote.is_some() && !draft.text.trim().is_empty() && off.is_none()
            }),
            text: draft.map(|draft| draft.text.clone()).unwrap_or_default(),
            placeholder: to.prompt.clone(),
            recipients: self.recipients(run, to),
            may_ask: is_an_agent(&to.to) && self.may_ask(),
            // Of an agent that has not started, it is why nothing can be sent, and the button has it.
            note: (to.note.clone()).filter(|_| !matches!(to.to, AddresseeKind::NextAgent { .. })),
            why_off: if off.is_none() {
                why_off(&to.to, &buttons, written)
            } else {
                Vec::new()
            },
            buttons,
            off: None,
        };
        match &to.to {
            AddresseeKind::Decision { decision } => {
                writing.asks = match self.kind_of(decision) {
                    Some(DecisionKind::Failure) => Asks::Failure,
                    Some(DecisionKind::Questions) => Asks::Questions,
                    _ => Asks::Decision,
                };
                let approval = self.approval_of(decision);
                let starts = approval.map(|approval| approval.starts.clone());
                writing.heading = starts.or_else(|| Some(self.question_of(decision)));
                writing.details = self.decision_details(decision, now);
                let view = self.desks.get(decision).and_then(|desk| desk.view.as_ref());
                writing.unchecked_inputs = view
                    .map(|view| view.operation_inputs.clone())
                    .unwrap_or_default();
                writing.which = self.which_decision(decision);
                let fit = view.and_then(|view| view.may_not_fit.as_ref());
                writing.may_not_fit = fit.map(PlanFit::of);
                writing.amount = self.amount_field(decision);
                writing.leeway = self.leeway_field(decision);
                writing.notes = self.kept_notes(decision);
            }
            AddresseeKind::NextRun { .. } if run.status == RunStatus::Stopped => {
                writing.heading = Some("This run is stopped.".to_string());
                let why = stop_words(run, now).into_iter();
                writing.details.extend(why.map(TonedLine::plain));
                if self.retry_waits(run) {
                    writing.details.push(TonedLine::plain(super::RETRY_WAITS));
                }
                let stopped = run.stopped_on.as_ref();
                let was_using = stopped.and_then(|stopped| {
                    let name = &stopped.model.as_ref()?.name;
                    Some(format!("The {} step was using {name}.", stopped.step))
                });
                writing.details.extend(was_using.map(TonedLine::plain));
            }
            _ => {}
        }
        if self.waits_for_models() {
            writing.details.push(TonedLine::plain(READING_OPTIONS));
        }
        if let Some(line) = off {
            for button in &mut writing.buttons {
                button.off.get_or_insert_with(|| line.text.clone());
            }
            writing.off = Some(line);
        }
        writing
    }

    /// Somebody answered a failure with a retry, and what failed did not start again since.
    pub(super) fn retry_waits(&self, run: &RunView) -> bool {
        let mut answered = run.decisions.iter().rev().filter(|decision| !decision.open);
        let failure = answered.find(|decision| decision.kind == DecisionKind::Failure);
        let retried = failure.filter(|decision| {
            let option = decision.resolved_option.as_ref();
            option.is_some_and(|option| option.as_str() == RETRY)
        });
        run.status == RunStatus::Stopped
            && retried.is_some_and(|decision| !self.started_since(decision))
    }

    /// What `failure` is about has a row of the thread after its own.
    fn started_since(&self, failure: &DecisionSummaryView) -> bool {
        let its_own = |entry: &&ThreadEntry| match &entry.body {
            ThreadEntryBody::Decision { decision, .. } => *decision == failure.id,
            _ => false,
        };
        let entries = self.thread.iter().flat_map(|thread| &thread.entries);
        let later = entries.skip_while(|entry| !its_own(entry)).skip(1);
        let mut later = later.flat_map(ThreadEntry::with_inside);
        later.any(|entry| match &entry.body {
            ThreadEntryBody::Step { node, .. } | ThreadEntryBody::Plan { node, .. } => {
                let of_it = *node == failure.node || node.strip_prefix(&failure.node).is_some();
                of_it && !failure.about_the_checks
            }
            ThreadEntryBody::Checks { .. } => failure.about_the_checks,
            _ => false,
        })
    }

    // Whom it writes to.

    /// The one the box writes to: the one the person chose while the daemon lists it, else the
    /// first.
    pub(super) fn addressee(&self) -> Option<&Addressee> {
        let listed = self.addressees();
        let chosen = self.chosen.as_ref();
        let chosen = chosen.and_then(|chosen| listed.iter().find(|to| key(&to.to) == *chosen));
        chosen.or_else(|| listed.first())
    }

    #[must_use]
    pub fn decision_in_the_box(&self) -> Option<&DecisionId> {
        match &self.addressee()?.to {
            AddresseeKind::Decision { decision } => Some(decision),
            _ => None,
        }
    }

    fn recipients(&self, run: &RunView, chosen: &Addressee) -> Vec<Recipient> {
        let listed = self.addressees();
        if listed.len() < 2 && !is_an_agent(&chosen.to) {
            return Vec::new();
        }
        listed
            .iter()
            .map(|to| {
                let (agent_profile, icon) = recipient_agent_profile(run, &to.to);
                Recipient {
                    to: to.to.clone(),
                    label: to.label.clone(),
                    chosen: to.to == chosen.to,
                    agent_profile,
                    icon,
                }
            })
            .collect()
    }

    /// Who would read a message, by name: `builder`.
    pub(super) fn agent_in_the_box(&self) -> Option<&str> {
        let to = self.addressee()?;
        is_an_agent(&to.to).then(|| name_in(&to.label))
    }

    pub(super) fn go_to(&mut self, decision: &DecisionId) -> Reaction {
        let to = AddresseeKind::Decision {
            decision: decision.clone(),
        };
        // Its address can open the window before the thread says who answers what.
        self.back_to_the_box();
        self.chosen = Some(key(&to));
        self.the_box_shows()
    }

    pub(super) fn write_to(&mut self, to: &AddresseeKind) -> Reaction {
        let listed = self.addressees().iter().any(|listed| listed.to == *to);
        if !listed || !self.back_to_the_box() {
            return Reaction::default();
        }
        self.chosen = Some(key(to));
        if is_an_agent(to) {
            if let Some(draft) = self.draft_in_the_box().filter(|draft| draft.is_unused()) {
                draft.audience = Some(Audience::Agent);
            }
        }
        Reaction::focus(Focus::Text).and(self.the_box_shows())
    }

    fn which_decision(&self, at: &DecisionId) -> Option<(String, DecisionId)> {
        let open = self.answerable();
        let index = open.iter().position(|decision| *decision == at)?;
        let next = open.get((index + 1) % open.len())?;
        let all = counted(open.len(), "decision", "decisions");
        let words = format!("{} of {all}", index + 1);
        (open.len() > 1).then(|| (words, (*next).clone()))
    }

    pub(super) fn a_decision_takes_an_empty_box(&mut self, before: Option<&RunThread>) {
        let Some(before) = before else {
            return;
        };
        let held = |to: &Addressee| before.addressees.iter().any(|was| was.to == to.to);
        let opened = self
            .addressees()
            .iter()
            .any(|to| matches!(to.to, AddresseeKind::Decision { .. }) && !held(to));
        let writes_to_an_agent = self.agent_in_the_box().is_some();
        let unused =
            (self.addressee()).is_none_or(|to| self.draft(&to.to).is_none_or(Draft::is_unused));
        if opened && writes_to_an_agent && unused {
            self.chosen = None;
        }
    }

    // What it holds.

    pub(super) fn draft(&self, to: &AddresseeKind) -> Option<&Draft> {
        self.drafts.get(&key(to))
    }

    /// The draft of the addressee in the box, which writing in it makes the chosen one: the box
    /// never turns to somebody else under a person's hands.
    pub(super) fn draft_in_the_box(&mut self) -> Option<&mut Draft> {
        let to = self.addressee()?.clone();
        let at = key(&to.to);
        self.chosen = Some(at.clone());
        Some(self.drafts.entry(at).or_insert_with(|| Draft::new(&to)))
    }

    pub(super) fn address_message(&mut self, audience: Audience) -> Reaction {
        if self.confirming.is_some()
            || self.addressee().is_none_or(|to| !is_an_agent(&to.to))
            || (audience == Audience::SideChat && !self.may_ask())
        {
            return Reaction::default();
        }
        if let Some(draft) = self.draft_in_the_box() {
            draft.audience = Some(audience);
        }
        Reaction::focus(Focus::Text)
    }

    pub(super) fn keep_questions_private(&mut self) {
        for draft in self.drafts.values_mut() {
            if draft.audience.is_none() && is_an_agent(&draft.to) && is_a_question(&draft.text) {
                draft.audience = Some(Audience::SideChat);
            }
        }
    }

    pub(super) fn write(&mut self, text: String) -> Reaction {
        if self.confirming.is_none() {
            if let Some(draft) = self.draft_in_the_box() {
                draft.text = text;
            }
        }
        Reaction::default()
    }

    /// What the box does with a place a person points at. `None` where nothing can be quoted. A
    /// box that confirms takes a quote too, and goes back to its words.
    #[must_use]
    pub fn quoting(&self) -> Option<Quoting> {
        let to = &self.addressee().filter(|to| !to.external)?.to;
        let held = self.draft(to).and_then(|draft| draft.quote.as_ref());
        let decision = self.decision_in_the_box().filter(|_| held.is_some());
        Some(Quoting {
            to: to.clone(),
            held: held.map(Quoted::place),
            of: decision.and_then(|decision| self.plan_of(decision).cloned()),
        })
    }

    /// Quotes a place. A confirmation that was open goes back to the box, since what it was
    /// about to sign changes.
    pub(super) fn quote(&mut self, quoted: Quoted) -> Reaction {
        if self.addressee().is_none_or(|to| to.external) || !self.back_to_the_box() {
            return Reaction::default();
        }
        let as_note = self.box_takes_a_note_on(&quoted);
        let name = match self.round_replaced(&quoted) {
            Some(round) => format!("round {round}, {}", quoted.place()),
            None => quoted.place(),
        };
        let Some(draft) = self.draft_in_the_box() else {
            return Reaction::default();
        };
        if as_note {
            if let Some(held) = draft.quote.take_if(|held| !held.is_where(&quoted)) {
                let words = std::mem::take(&mut draft.text);
                if !words.trim().is_empty() {
                    draft.aside.push((held, words));
                }
            }
            let is_there = |(held, _): &(Quoted, String)| held.is_where(&quoted);
            if let Some(at) = draft.aside.iter().position(is_there) {
                let (_, words) = draft.aside.remove(at);
                draft.append(&words);
            }
            draft.quote = Some(quoted);
        } else {
            draft.text = quoted.under_the_name(&name, &draft.text);
        }
        Reaction::focus(Focus::Text)
    }

    pub(super) fn drop_quote(&mut self) -> Reaction {
        if self.confirming.is_none() {
            if let Some(draft) = self.draft_in_the_box() {
                draft.quote = None;
            }
        }
        Reaction::focus(Focus::Text)
    }

    /// Whether the box holds the note `text` on `place`, for the link of a plan's card that leaves
    /// it there. `None` where nobody takes a note on that plan.
    #[must_use]
    pub fn note_on(&self, place: &Quoted, text: &str) -> Option<NoteOn> {
        let decision = self.decision_on(place)?;
        let held = self.is_written_on(&decision, place, text)
            || self.row_with(&decision, place, text).is_some();
        Some(if held { NoteOn::Held } else { NoteOn::Offered })
    }

    /// Leaves the note `text` on `place` for the answer to the plan's gate, or takes it out when
    /// it is there. The box turns to that gate.
    pub(super) fn leave_note(&mut self, place: Quoted, text: String) -> Reaction {
        let Some(decision) = self.decision_on(&place).filter(|_| self.back_to_the_box()) else {
            return Reaction::default();
        };
        let written = self.is_written_on(&decision, &place, &text);
        let row = self.row_with(&decision, &place, &text);
        self.chosen = Some(key(&AddresseeKind::Decision { decision }));
        let shows = self.the_box_shows();
        if let Some(row) = row.filter(|_| !written) {
            return shows.and(self.remove_note(&row));
        }
        let Some(draft) = self.draft_in_the_box() else {
            return shows;
        };
        if written {
            let left = draft.text.split('\n').filter(|line| *line != text);
            draft.text = left.collect::<Vec<_>>().join("\n");
            if draft.text.trim().is_empty() {
                draft.quote = None;
            }
        } else {
            draft.unmark(&place.part, place.passage);
            draft.marked.push((place, text));
        }
        shows
    }

    /// The gate that takes notes on the plan `place` is of, while the reader can answer it.
    fn decision_on(&self, place: &Quoted) -> Option<DecisionId> {
        let mut plans = self.entries().iter().rev();
        let decision = plans.find_map(|entry| match &entry.body {
            ThreadEntryBody::Plan {
                document, decision, ..
            } if place.document.as_ref() == Some(document) => Some(decision),
            _ => None,
        });
        let decision = decision?.as_ref()?;
        let mut answers = self.addressees().iter().filter(|to| !to.external);
        let is_it = |to: &Addressee| matches!(&to.to, AddresseeKind::Decision { decision: at } if at == decision);
        let takes_notes = self.kind_of(decision) == Some(DecisionKind::Gate);
        (takes_notes && answers.any(is_it)).then(|| decision.clone())
    }

    /// The note the person writes in the box is on `place`, and has `text` on a line of its own.
    fn is_written_on(&self, decision: &DecisionId, place: &Quoted, text: &str) -> bool {
        let at = AddresseeKind::Decision {
            decision: decision.clone(),
        };
        self.draft(&at).is_some_and(|draft| {
            let quoted = draft.quote.as_ref();
            quoted.is_some_and(|quoted| quoted.is_where(place))
                && draft.text.split('\n').any(|line| line == text)
        })
    }

    /// The row above the text with the reader's own note `text` on `place`.
    fn row_with(&self, decision: &DecisionId, place: &Quoted, text: &str) -> Option<KeptNote> {
        let mut rows = self.kept_notes(decision).into_iter();
        rows.find(|row| row.editable() && place.is_at(&row.part, row.passage) && row.words == text)
    }

    /// Whether what is in the box is a gate, the one kind of decision whose notes have a place, and
    /// `quoted` is a place of what it shows. A line that is no longer in the file has no number
    /// there.
    fn box_takes_a_note_on(&self, quoted: &Quoted) -> bool {
        self.decision_in_the_box().is_some_and(|at| {
            self.kind_of(at) == Some(DecisionKind::Gate)
                && !quoted.removed
                && self.is_about(at, quoted.document.as_ref())
        })
    }

    /// Whether a place `of` a plan is one `decision` shows. A place of no plan, as a changed file or
    /// a finding, is of every decision that has its name.
    pub(super) fn is_about(&self, decision: &DecisionId, of: Option<&Digest>) -> bool {
        of.is_none() || self.plan_of(decision) == of
    }

    /// The plan `decision` is about: the one whose gate it is or, for any other decision, the last
    /// one the run has.
    #[must_use]
    pub fn plan_of(&self, decision: &DecisionId) -> Option<&Digest> {
        let plans = || {
            let entries = self.entries().iter().rev();
            entries.filter_map(|entry| match &entry.body {
                ThreadEntryBody::Plan {
                    document, decision, ..
                } => Some((document, decision.as_ref())),
                _ => None,
            })
        };
        let its_own = plans().find(|(_, gate)| *gate == Some(decision));
        let (document, _) = its_own.or_else(|| plans().next())?;
        Some(document)
    }

    /// The round of the plan `quoted` is of, when another one replaced it.
    fn round_replaced(&self, quoted: &Quoted) -> Option<u32> {
        let of = quoted.document.as_ref()?;
        let mut plans = self.entries().iter().rev();
        plans.find_map(|entry| match &entry.body {
            ThreadEntryBody::Plan {
                document,
                round,
                card,
                ..
            } if document == of => {
                Some((card.standing == PlanStanding::Replaced).then_some(*round))
            }
            _ => None,
        })?
    }

    pub(super) fn kind_of(&self, decision: &DecisionId) -> Option<DecisionKind> {
        let run = self.run.as_ref()?;
        let summary = run.decisions.iter().find(|held| held.id == *decision)?;
        Some(summary.kind)
    }

    /// The words an answer to `decision` takes with it: a text or a note on the quoted place, and
    /// what the links of a plan's card left. A note takes the place of the one the daemon has
    /// there, so one the person did not write anew carries that one's words too.
    pub(super) fn words_for(
        &self,
        decision: &DecisionId,
        entry: &DecisionMenuEntry,
    ) -> (Option<String>, Vec<PartNote>) {
        let at = AddresseeKind::Decision {
            decision: decision.clone(),
        };
        let Some(draft) = self.draft(&at) else {
            return (None, Vec::new());
        };
        let text = Some(draft.text.trim()).filter(|text| !text.is_empty());
        let quoted = draft.quote.as_ref();
        let is_quoted = |place: &Quoted| quoted.is_some_and(|quoted| quoted.is_where(place));
        let marked = draft.marked.iter().map(|(place, left)| {
            let left = Some(left.as_str());
            if is_quoted(place) {
                return place.note([left, text]);
            }
            let mut kept = self.notes_held(decision).filter(|note| note.mine);
            let before = kept.find(|note| place.is_at(&note.part, note.passage));
            place.note([before.map(|note| note.text.as_str()), left])
        });
        let mut notes: Vec<PartNote> = marked.collect();
        let Some(quoted) = quoted else {
            return (text.map(str::to_string), notes);
        };
        let sends_back = entry.to_node.is_some();
        let words = text.or(sends_back.then_some(SEE_THE_PLACE));
        let is_marked = draft.marked.iter().any(|(place, _)| is_quoted(place));
        if words.is_some() && !is_marked {
            notes.push(quoted.note([words, None]));
        }
        (None, notes)
    }

    // Its buttons.

    fn buttons(&self, run: &RunView, to: &Addressee) -> Vec<Button> {
        let draft = self.draft(&to.to);
        let text = draft.map(|draft| draft.text.trim()).unwrap_or_default();
        let written = draft.is_some_and(|draft| !draft.is_empty());
        let audience = draft.and_then(|draft| draft.audience);
        let asks = match audience {
            Some(audience) => audience == Audience::SideChat,
            None => is_a_question(text) && self.chat.takes_questions(self.may_ask()),
        };
        let off_without_words = |why: &str| (!written).then(|| why.to_string());
        let mut buttons = Vec::new();
        if asks || (!text.is_empty() && !self.chat.is_open() && self.may_ask()) {
            buttons.push(Button {
                main: asks,
                off: text
                    .is_empty()
                    .then(|| "Write a question first.".to_string()),
                ..button(Press::AskInSideChat, "Ask in side chat")
            });
        }
        if audience == Some(Audience::SideChat) || self.waits_for_models() {
            return buttons;
        }
        match &to.to {
            AddresseeKind::Session { session } => {
                if self.allows(&RunAct::Interrupt {
                    session: session.clone(),
                }) {
                    buttons.push(button(Press::Interrupt, "Interrupt turn…"));
                }
                buttons.push(Button {
                    main: !asks,
                    off: off_without_words("Write a message first."),
                    ..button(Press::Send, "Send")
                });
            }
            AddresseeKind::NextAgent { .. } => buttons.push(Button {
                main: !asks,
                off: Some(
                    to.note
                        .clone()
                        .unwrap_or_else(|| "It has not started yet".into()),
                ),
                ..button(Press::Send, "Send")
            }),
            AddresseeKind::Decision { decision } => {
                buttons.extend(self.option_buttons(decision, written, asks));
            }
            AddresseeKind::NextRun { .. } if run.status == RunStatus::Stopped => {
                if self.follow_up_refused {
                    buttons.push(button(Press::SetUpFollowUp, "Set it up in New run"));
                }
                buttons.push(Button {
                    main: written && !asks,
                    off: off_without_words("Say what should change first."),
                    ..button(Press::StartOver, "Start over")
                });
                if self.allows(&RunAct::Resume) {
                    buttons.extend(self.ways_on(Button {
                        main: !written,
                        ..button(Press::Resume, self.resume_word(run))
                    }));
                }
            }
            AddresseeKind::NextRun { .. } => {
                if self.follow_up_refused {
                    buttons.push(button(Press::SetUpFollowUp, "Set it up in New run"));
                }
                let starting = self.starts_a_follow_up;
                buttons.push(Button {
                    main: !asks,
                    off: if starting {
                        Some("Starting…".to_string())
                    } else {
                        off_without_words("Say what should change next first.")
                    },
                    ..button(Press::StartFollowUp, "Start follow-up")
                });
            }
        }
        buttons
    }

    pub(super) fn resume_word(&self, run: &RunView) -> &'static str {
        // The box says that a retry waits for the resume, so it must have one.
        if self.retry_waits(run) {
            "Resume"
        } else {
            same_model_button(run)
        }
    }

    pub(super) fn press(&mut self, press: Press, now: Timestamp) -> Reaction {
        self.close_the_picker();
        let WritingBox::Writing(writing) = self.writing_box(now) else {
            return Reaction::default();
        };
        let pressed = writing.buttons.iter().find(|button| button.press == press);
        let Some(button) = pressed else {
            return Reaction::default();
        };
        if writing.off.is_some() {
            return Reaction::default();
        }
        if let Press::Option(option) = &press {
            return self.press_option(option, now);
        }
        if button.off.is_some() {
            return Reaction::default();
        }
        match press {
            Press::Send => self.send(),
            Press::Interrupt => match writing.to {
                AddresseeKind::Session { session } => {
                    self.ask_to(RunAct::Interrupt { session }, now)
                }
                _ => Reaction::default(),
            },
            Press::AskInSideChat => self.ask_aside(),
            Press::StartOver => self.ask_to(RunAct::StartOver, now),
            Press::Resume => self.ask_to(RunAct::Resume, now),
            Press::Continue => self.ask_to_continue(now),
            Press::StartFollowUp => self.start_follow_up(),
            Press::SetUpFollowUp => Reaction {
                open: Some(Opens::NewRun {
                    follows: self.id.clone(),
                    request: writing.text.trim().to_string(),
                }),
                ..Reaction::default()
            },
            Press::Option(_) => Reaction::default(),
        }
    }

    // Messages.

    fn send(&mut self) -> Reaction {
        let Some(to) = self.addressee().cloned() else {
            return Reaction::default();
        };
        let AddresseeKind::Session { session } = &to.to else {
            return Reaction::default();
        };
        let Some(message) = self.message_to(session) else {
            return Reaction::default();
        };
        if let Some(draft) = self.draft_in_the_box() {
            draft.take_message();
        }
        self.done.clear();
        let call = message
            .params(&self.id)
            .map(|params| Call::Steer(message.ticket, params));
        self.outgoing.push(message);
        Reaction {
            send: call.into_iter().collect(),
            focus: Some(Focus::Text),
            ..Reaction::default()
        }
    }

    /// What is written to `session`, as the message that goes to it. `None` while nothing is.
    pub(super) fn message_to(&mut self, session: &SessionId) -> Option<Outgoing> {
        let to = AddresseeKind::Session {
            session: session.clone(),
        };
        let draft = self.draft(&to)?;
        let text = draft.text.trim().to_string();
        let addressed = draft.addressed.clone();
        if text.is_empty() {
            return None;
        }
        let ticket = self.ticket();
        Some(Outgoing {
            ticket,
            to: key(&to),
            sent: Some(SentTo {
                session: session.clone(),
                key: self.key_for(ticket),
            }),
            addressed,
            text,
            state: MessageState::Sending,
        })
    }

    pub fn message_accepted(&mut self, ticket: Ticket) -> Reaction {
        self.message_is(ticket, MessageState::Accepted);
        self.messages_arrive();
        self.read_thread()
    }

    /// The daemon did not take it. Its words stay, with why.
    pub fn message_refused(&mut self, ticket: Ticket, error: &ProtocolError) -> Reaction {
        let reason = saying::present_inline(error);
        self.message_is(ticket, MessageState::NotSent { reason });
        Reaction::default()
    }

    fn message_is(&mut self, ticket: Ticket, state: MessageState) {
        let mut outgoing = self.outgoing.iter_mut();
        if let Some(message) = outgoing.find(|message| message.ticket == ticket) {
            message.state = state;
        }
    }

    /// Nobody knows whether the messages on their way arrived, until the thread has their keys.
    pub(super) fn messages_are_lost(&mut self, why: &str) {
        for message in &mut self.outgoing {
            if message.state == MessageState::Sending {
                message.state = MessageState::NotSent {
                    reason: why.to_string(),
                };
            }
        }
    }

    /// The words that went with an interrupt leave the box when nobody knows if they arrived.
    pub(super) fn leaves_the_box_unsent(&mut self, message: Outgoing, why: &str) {
        self.drafts.remove(&message.to);
        self.outgoing.push(Outgoing {
            state: MessageState::NotSent {
                reason: why.to_string(),
            },
            ..message
        });
    }

    /// Lets go of every message whose key the thread has. The daemon may word it otherwise than it
    /// was sent, and it may have refused a message it recorded.
    pub(super) fn messages_arrive(&mut self) {
        let keys = self.entries().iter().filter_map(|entry| match &entry.body {
            ThreadEntryBody::Message {
                idempotency_key, ..
            } => idempotency_key.clone(),
            _ => None,
        });
        let arrived: BTreeSet<String> = keys.collect();
        self.outgoing
            .retain(|message| (message.sent.as_ref()).is_none_or(|to| !arrived.contains(&to.key)));
    }

    pub(super) fn send_again(&mut self, ticket: Ticket) -> Reaction {
        let offered = self.outgoing().into_iter();
        let mut offered = offered.filter(|message| message.sends_again);
        if self.link != Link::Online || !offered.any(|message| message.ticket == ticket) {
            return Reaction::default();
        }
        self.message_is(ticket, MessageState::Sending);
        let mut held = self.outgoing.iter();
        let message = held.find(|message| message.ticket == ticket);
        match message.and_then(|message| message.params(&self.id)) {
            Some(params) => Reaction::send(Call::Steer(ticket, params)),
            None => Reaction::default(),
        }
    }

    pub(super) fn take_back(&mut self, ticket: Ticket) -> Reaction {
        let lost = |message: &Outgoing| {
            message.ticket == ticket && matches!(message.state, MessageState::NotSent { .. })
        };
        let Some(at) = self.outgoing.iter().position(lost) else {
            return Reaction::default();
        };
        if self.confirming.is_some() || self.addressee().is_none() {
            return Reaction::default();
        }
        let words = self.outgoing.remove(at).text;
        if let Some(draft) = self.draft_in_the_box() {
            draft.append(&words);
        }
        Reaction::focus(Focus::Text)
    }

    /// The messages the thread does not have: on their way, or not sent. They go after its last
    /// entry, oldest first.
    #[must_use]
    pub fn outgoing(&self) -> Vec<OutgoingMessage> {
        let listed = |at: &str| self.addressees().iter().any(|to| key(&to.to) == at);
        let shown = self.outgoing.iter().map(|message| {
            let came_of_it = capital(message.state.word());
            let (came_of_it, refused) = match &message.state {
                MessageState::Sending | MessageState::Accepted => (came_of_it, false),
                MessageState::NotSent { reason } => (format!("{came_of_it}. {reason}"), true),
            };
            OutgoingMessage {
                ticket: message.ticket,
                text: message.text.clone(),
                state: message.state.clone(),
                says: format!("{} · {came_of_it}", message.addressed),
                sends_again: refused && message.sent.is_some() && listed(&message.to),
            }
        });
        shown.collect()
    }

    /// What is written to somebody the daemon no longer lists goes to the agent that goes on with
    /// their step, and becomes a message that did not arrive when there is none. The words of an
    /// answer nobody knows the end of wait for what the daemon says of it.
    pub(super) fn drafts_follow_their_addressee(&mut self) {
        let listed: BTreeSet<String> = (self.addressees().iter()).map(|to| key(&to.to)).collect();
        let stays = |at: &String, draft: &Draft| {
            listed.contains(at)
                || matches!(&draft.to, AddresseeKind::Decision { decision }
                    if self.waits_for_its_end(decision))
        };
        let gone = self.drafts.iter().filter(|(at, draft)| !stays(at, draft));
        let gone: Vec<String> = gone.map(|(at, _)| at.clone()).collect();
        for at in gone {
            let Some(draft) = self.drafts.remove(&at) else {
                continue;
            };
            if let Some(agent) = self.who_goes_on_for(&draft).cloned() {
                let agent_key = key(&agent.to);
                if self.chosen.as_ref() == Some(&at) {
                    self.chosen = Some(agent_key.clone());
                }
                let goes_on = self.drafts.entry(agent_key);
                let goes_on = goes_on.or_insert_with(|| Draft::new(&agent));
                if goes_on.is_unused() || draft.audience == Some(Audience::SideChat) {
                    goes_on.audience = draft.audience;
                }
                if !draft.is_empty() {
                    goes_on.append(&draft.text);
                }
                continue;
            }
            let reason = self.why_nobody_got_it(&draft.to);
            self.stays_unsent(at, draft, reason);
        }
    }

    /// Why words to somebody the daemon no longer lists were not sent.
    pub(super) fn why_nobody_got_it(&self, to: &AddresseeKind) -> &'static str {
        match to {
            AddresseeKind::Decision { decision } if self.closed_with_its_run(decision) => {
                "The run ended before you sent this."
            }
            AddresseeKind::Decision { .. } => ANSWERED_BEFORE,
            AddresseeKind::NextRun { .. } if self.is_closed() => {
                "The run was closed before you sent this."
            }
            AddresseeKind::NextRun { .. } => "The run went on before you sent this.",
            AddresseeKind::Session { .. } => "Its turn ended before you sent this.",
            AddresseeKind::NextAgent { .. } => "It had not started when you wrote this.",
        }
    }

    fn is_closed(&self) -> bool {
        (self.run.as_ref()).is_some_and(|run| run.status == RunStatus::Closed)
    }

    /// Everything `draft` holds, as a message that did not arrive.
    pub(super) fn stays_unsent(&mut self, to: String, draft: Draft, reason: &str) {
        let addressed = draft.addressed.clone();
        let text = draft.into_text();
        if !text.is_empty() {
            self.did_not_go(to, Unsent { addressed, text }, reason);
        }
    }

    pub(super) fn did_not_go(&mut self, to: String, unsent: Unsent, reason: &str) {
        let ticket = self.ticket();
        self.outgoing.push(Outgoing {
            ticket,
            to,
            sent: None,
            addressed: unsent.addressed,
            text: unsent.text,
            state: MessageState::NotSent {
                reason: reason.to_string(),
            },
        });
    }

    /// The notes of a decision that closed before the daemon answered for them, or after it
    /// refused them. They are messages from here on, and the answer to each still settles it.
    pub(super) fn notes_outlive(&mut self, decision: DecisionId, notes: Vec<Keeping>) {
        let to = key(&AddresseeKind::Decision { decision });
        for note in notes {
            self.outgoing.push(Outgoing {
                ticket: note.ticket,
                to: to.clone(),
                sent: None,
                addressed: note.addressed,
                text: note.quoted.under(&note.text),
                state: match note.refused {
                    Some(reason) => MessageState::NotSent { reason },
                    None => MessageState::Sending,
                },
            });
        }
    }

    pub(super) fn is_outgoing(&self, ticket: Ticket) -> bool {
        self.outgoing.iter().any(|message| message.ticket == ticket)
    }

    /// The daemon has what went with `ticket`, so no message stands for it.
    pub(super) fn settle(&mut self, ticket: Ticket) {
        self.outgoing.retain(|message| message.ticket != ticket);
    }

    /// The agent that goes on with the step `draft` was for: the one that started there, or the
    /// one that has the step now.
    fn who_goes_on_for(&self, draft: &Draft) -> Option<&Addressee> {
        let sessions = self.run.iter().flat_map(|run| &run.sessions);
        let started = |to: &Addressee| match (&draft.to, &to.to) {
            (AddresseeKind::NextAgent { node }, AddresseeKind::Session { session }) => sessions
                .clone()
                .any(|held| held.id == *session && held.node == *node),
            _ => false,
        };
        let same_step = |to: &Addressee| is_an_agent(&to.to) && to.label == draft.label;
        let mut listed = self.addressees().iter().filter(|_| is_an_agent(&draft.to));
        listed.find(|to| started(to) || same_step(to))
    }

    // The next run.

    fn start_follow_up(&mut self) -> Reaction {
        let Some(call) = self.next_run() else {
            return Reaction::default();
        };
        self.starts_a_follow_up = true;
        self.follow_up_refused = false;
        self.done.clear();
        Reaction::send(call)
    }

    /// The start of a run that follows this one with what the box says. It names no base: the
    /// daemon knows whether the project has this run's change already.
    pub(super) fn next_run(&mut self) -> Option<Call> {
        let at = self.addressees().iter().find(|to| key(&to.to) == "next")?;
        let request = self.draft(&at.to)?.text.trim().to_string();
        let idempotency_key = Some(self.name_of_the_start(&request));
        let run = self.run.as_ref()?;
        let workspace = run.target.as_ref().and_then(|at| at.workspace.clone());
        Some(Call::Start(Box::new(RunStartParams {
            follows: Some(self.id.clone()),
            run: RunRequest {
                workspace,
                project: run.project.clone(),
                workflow: run.workflow.clone(),
                request: Some(request),
                idempotency_key,
                ..RunRequest::default()
            },
            return_after_commit: true,
        })))
    }

    /// The daemon answers a key it knows with the run it has, whatever the request says now, so
    /// each request has its own.
    fn name_of_the_start(&mut self, request: &str) -> String {
        let sent = self.unanswered_start.take();
        let sent = sent.filter(|sent| sent.request == request);
        let start = sent.unwrap_or_else(|| {
            let ticket = self.ticket();
            SentStart {
                request: request.to_string(),
                key: self.key_for(ticket),
            }
        });
        self.unanswered_start.insert(start).key.clone()
    }

    /// The run that follows this one exists: the screen goes there.
    pub fn started(&mut self, result: RunStartResult) -> Reaction {
        self.starts_a_follow_up = false;
        self.follow_up_refused = false;
        self.unanswered_start = None;
        self.confirming = None;
        self.done.clear();
        self.drafts.remove("next");
        Reaction {
            open: Some(Opens::Run {
                run: result.run.id,
                warnings: result.warnings,
            }),
            ..Reaction::default()
        }
    }

    /// This run is one that a person started just now, with these warnings of what they gave it.
    pub fn began_with(&mut self, warnings: &[String]) {
        self.done = warned(warnings);
    }

    // What a decision writes next to its notes.

    pub(super) fn deadline_says(deadline: &DecisionDeadline, now: Timestamp) -> TonedLine {
        if deadline.at.as_millis() <= now.as_millis() {
            return TonedLine::caution("Deadline reached");
        }
        let left = saying::due(deadline.at, now);
        TonedLine::caution(match &deadline.takes {
            Some(option) => format!("Answers itself with {option} {left}"),
            None => format!("Due {left}"),
        })
    }
}

pub(super) fn button(press: Press, label: &str) -> Button {
    Button {
        press,
        label: label.to_string(),
        to: None,
        main: false,
        recommended: false,
        off: None,
        model: None,
    }
}
