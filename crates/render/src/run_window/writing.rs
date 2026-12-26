//! The one box of the window: whom it writes to, what each addressee keeps, and its buttons.
//!
//! The text belongs to its addressee. Choosing another one, a decision that opens or an agent
//! that ends changes which text shows and never where a text goes. When an addressee goes away
//! with words nobody sent, they become a message that did not arrive, whose [`TAKE_BACK`] puts
//! them in the box: words meant for one agent are never handed to another by themselves.
//!
//! A quoted place is a chip over the text only at a gate, whose notes have a place of their own.
//! Everywhere else it is the first line of the text, where the person sees what they send.

use yunta_domain::document::{Part, Passage};
use yunta_domain::id::Digest;
use yunta_protocol::methods::RunRequest;
use yunta_protocol::side_chat::{ReferenceTarget, RunReference};
use yunta_protocol::thread::DecisionDeadline;
use yunta_protocol::views::DecisionMenuEntry;

use super::deciding::Keeping;
use super::*;
use crate::next_model::{same_model_button, ModelPill};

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
    /// The words on its chip: `src/retry.rs:8`, `task cap`.
    #[must_use]
    pub fn place(&self) -> String {
        place_label(&self.part, self.passage)
    }

    /// What it reads as inside a text: `> src/retry.rs:8  .min(MAX_RETRY_DELAY_MS)`.
    fn as_line(&self) -> String {
        let first = self.words.trim().lines().next().unwrap_or_default().trim();
        format!("> {}  {first}", self.place())
            .trim_end()
            .to_string()
    }

    /// Words about it, under the line that says what they are about.
    fn under(&self, words: &str) -> String {
        format!("{}\n{words}", self.as_line())
    }

    /// A gate takes a note on it. A line that is no longer in the file has no number there.
    const fn has_a_place_in_a_note(&self) -> bool {
        !self.removed
    }

    /// The same place, as a question of the side chat names it.
    pub(super) fn reference(&self, entries: &[ThreadEntry]) -> RunReference {
        let of_plan = |target: fn(Digest, yunta_domain::id::TaskId) -> ReferenceTarget,
                       id: &yunta_domain::id::TaskId| {
            self.document.clone().map(|plan| target(plan, id.clone()))
        };
        let to = match inner(&self.part) {
            Part::Task { task }
            | Part::Change { task, .. }
            | Part::Proof { task }
            | Part::ProofFile { task, .. } => of_plan(
                |document, task| ReferenceTarget::Task { document, task },
                task,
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

/// A place as a person reads it: `src/retry.rs:8`, `task cap`, `the plan`, `risks 2`.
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
                Part::Task { task } => format!("task {task}"),
                Part::Proof { task } => format!("proof of {task}"),
                Part::Shape { name } => format!("shape {name}"),
                Part::Choices => "the choices".to_string(),
                Part::Choice { id } => format!("choice {id}"),
                Part::OutOfScope => "out of scope".to_string(),
                Part::Risks => "risks".to_string(),
                Part::Findings => "the findings".to_string(),
                Part::Finding { id } => format!("finding {id}"),
                Part::Shown { index } => format!("section {index}"),
                other => other.to_string(),
            };
            format!("{name}{}", lines(" "))
        }
    }
}

/// What a person wrote to one addressee and did not send.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Draft {
    /// Whom it is for, kept with it because the daemon stops listing them when they go.
    to: AddresseeKind,
    pub(super) addressed: String,
    pub(super) text: String,
    pub(super) quote: Option<Quoted>,
    /// Notes on other places, put aside when the person quoted another one. Nobody else has them.
    pub(super) aside: Vec<(Quoted, String)>,
}

impl Draft {
    fn new(to: &Addressee) -> Self {
        Self {
            to: to.to.clone(),
            addressed: addressed(to),
            text: String::new(),
            quote: None,
            aside: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.quote.is_none()
    }

    pub(super) fn append(&mut self, words: &str) {
        let held = self.text.trim_end();
        self.text = if held.is_empty() {
            words.to_string()
        } else {
            format!("{held}\n{words}")
        };
    }

    /// Everything it holds in one text, each note under the place it is about. Empty when the
    /// person wrote nothing: a quote alone is not their words.
    fn into_text(self) -> String {
        let words = self.text.trim();
        let in_the_box = match &self.quote {
            Some(quoted) if !words.is_empty() => quoted.under(words),
            _ => words.to_string(),
        };
        let aside = self.aside.iter().map(|(quoted, words)| quoted.under(words));
        let notes = std::iter::once(in_the_box).chain(aside);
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
    session: Option<SessionId>,
    addressed: String,
    text: String,
    state: MessageState,
    /// The connection dropped with it on its way, so the thread can still show it.
    lost: bool,
    /// The messages to that session the thread already held, so the one that is this one is told.
    seen: BTreeSet<String>,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Button {
    pub press: Press,
    pub label: String,
    /// The step an option leads to, painted after its label: `→ implement`.
    pub to: Option<String>,
    /// The one the box's own key presses. A box has one at most.
    pub main: bool,
    /// Somebody recommends this option. [`WritingBox::Writing`] says who and why.
    pub recommended: bool,
    /// Why it is off. A withheld option can be pressed all the same: it asks the daemon again.
    pub off: Option<String>,
    /// The model it goes on with, on a control painted before the button, which opens the picker.
    pub model: Option<ModelPill>,
}

/// Somebody the box can write to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recipient {
    pub to: AddresseeKind,
    pub label: String,
    pub chosen: bool,
}

/// The amount of a decision about a limit, filled with what the engine proposes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmountField {
    pub label: &'static str,
    pub text: String,
    /// What the engine proposes, which an empty field sends.
    pub proposed: String,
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
    /// In bold: the question of a decision, `This run is stopped.`
    pub heading: Option<String>,
    pub details: Vec<TonedLine>,
    /// What a published operation was given, under [`UNCHECKED_INPUTS`].
    pub unchecked_inputs: BTreeMap<String, String>,
    /// `1 of 2 decisions`, and the one that switching brings.
    pub which: Option<(String, DecisionId)>,
    pub amount: Option<AmountField>,
    pub notes: Vec<KeptNote>,
    /// The chip above the text.
    pub quote: Option<String>,
    pub keeps_note: bool,
    pub text: String,
    pub placeholder: String,
    /// The ones to show: all when there are several to choose from. One alone is a label and no
    /// choice, and only an agent needs it: what the box says over the text already tells whom an
    /// answer or another run is for.
    pub recipients: Vec<Recipient>,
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
    /// What the box's own key presses.
    #[must_use]
    pub fn main(&self) -> Option<&Button> {
        self.buttons.iter().find(|button| button.main)
    }

    /// What the box does with a place a person points at.
    #[must_use]
    pub fn quoting(&self) -> Quoting {
        Quoting {
            to: self.to.clone(),
            held: self.quote.clone(),
        }
    }
}

/// Whom a quote goes to and the place the box holds. It moves less than the box, whose text
/// changes with each letter, so a screen that draws the button in many places compares this.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quoting {
    to: AddresseeKind,
    held: Option<String>,
}

impl Quoting {
    /// What the button that takes `place` to the box reads: `Quote in note`, and `Quoted in note`
    /// once the box holds it.
    #[must_use]
    pub fn words(&self, place: &Quoted) -> String {
        let held = self.held.as_ref() == Some(&place.place());
        let does = if held { "Quoted" } else { "Quote" };
        let where_to = match &self.to {
            AddresseeKind::Decision { .. } => "note",
            AddresseeKind::Session { .. } | AddresseeKind::NextAgent { .. } => "message",
            AddresseeKind::NextRun { .. } => "request",
        };
        format!("{does} in {where_to}")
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
    /// What stands at the bottom of the window at `now`.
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
        if !is_ahead && run.decisions.iter().any(|decision| decision.open) {
            return AN_APPROVER_ANSWERS;
        }
        let goes_on = is_ahead || matches!(run.status, RunStatus::Running | RunStatus::Waiting);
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
            amount: None,
            notes: Vec::new(),
            quote: draft.and_then(|draft| draft.quote.as_ref().map(Quoted::place)),
            keeps_note: draft.is_some_and(|draft| {
                draft.quote.is_some() && !draft.text.trim().is_empty() && off.is_none()
            }),
            text: draft.map(|draft| draft.text.clone()).unwrap_or_default(),
            placeholder: to.prompt.clone(),
            recipients: self.recipients(to),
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
                writing.heading = Some(self.question_of(decision));
                writing.details = self.decision_details(run, decision, now);
                let view = self.desks.get(decision).and_then(|desk| desk.view.as_ref());
                writing.unchecked_inputs = view
                    .map(|view| view.operation_inputs.clone())
                    .unwrap_or_default();
                writing.which = self.which_decision(decision);
                writing.amount = self.amount_field(decision);
                writing.notes = self.kept_notes(decision);
            }
            AddresseeKind::NextRun { .. } if run.status == RunStatus::Stopped => {
                writing.heading = Some("This run is stopped.".to_string());
                let why = run.stop_reason.as_ref();
                let why = why.and_then(|reason| stop_words(reason, now));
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

    /// Somebody answered a failure with a retry and the run did not go on since.
    pub(super) fn retry_waits(&self, run: &RunView) -> bool {
        let mut answered = run.decisions.iter().rev().filter(|decision| !decision.open);
        let failure = answered.find(|decision| decision.kind == DecisionKind::Failure);
        run.status == RunStatus::Stopped
            && failure
                .and_then(|decision| decision.resolved_option.as_ref())
                .is_some_and(|option| option.as_str() == RETRY)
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

    /// The decision the box answers.
    #[must_use]
    pub fn decision_in_the_box(&self) -> Option<&DecisionId> {
        match &self.addressee()?.to {
            AddresseeKind::Decision { decision } => Some(decision),
            _ => None,
        }
    }

    fn recipients(&self, chosen: &Addressee) -> Vec<Recipient> {
        let listed = self.addressees();
        if listed.len() < 2 && !is_an_agent(&chosen.to) {
            return Vec::new();
        }
        listed
            .iter()
            .map(|to| Recipient {
                to: to.to.clone(),
                label: to.label.clone(),
                chosen: to.to == chosen.to,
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
        Reaction::focus(Focus::Text).and(self.the_box_shows())
    }

    fn which_decision(&self, at: &DecisionId) -> Option<(String, DecisionId)> {
        let open = self.answerable();
        let index = open.iter().position(|decision| *decision == at)?;
        let next = open.get((index + 1) % open.len())?;
        let words = format!("{} of {} decisions", index + 1, open.len());
        (open.len() > 1).then(|| (words, (*next).clone()))
    }

    /// A decision that opens takes a box nobody writes in.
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
        let empty =
            (self.addressee()).is_none_or(|to| self.draft(&to.to).is_none_or(Draft::is_empty));
        if opened && writes_to_an_agent && empty {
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

    pub(super) fn write(&mut self, text: String) -> Reaction {
        if self.confirming.is_none() {
            if let Some(draft) = self.draft_in_the_box() {
                draft.text = text;
            }
        }
        Reaction::default()
    }

    /// Quotes a place. A confirmation that was open goes back to the box, since what it was
    /// about to sign changes.
    pub(super) fn quote(&mut self, quoted: Quoted) -> Reaction {
        if !self.back_to_the_box() {
            return Reaction::default();
        }
        let as_note = self.box_takes_notes() && quoted.has_a_place_in_a_note();
        let Some(draft) = self.draft_in_the_box() else {
            return Reaction::default();
        };
        if as_note {
            let same = |held: &Quoted| held.part == quoted.part && held.passage == quoted.passage;
            if let Some(held) = draft.quote.take_if(|held| !same(held)) {
                let words = std::mem::take(&mut draft.text);
                if !words.trim().is_empty() {
                    draft.aside.push((held, words));
                }
            }
            if let Some(at) = draft.aside.iter().position(|(held, _)| same(held)) {
                let (_, words) = draft.aside.remove(at);
                draft.append(&words);
            }
            draft.quote = Some(quoted);
        } else {
            draft.text = quoted.under(&draft.text);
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

    /// Whether what is in the box is a gate, the one kind of decision whose notes have a place.
    fn box_takes_notes(&self) -> bool {
        let decision = self.decision_in_the_box();
        decision.is_some_and(|at| self.kind_of(at) == Some(DecisionKind::Gate))
    }

    pub(super) fn kind_of(&self, decision: &DecisionId) -> Option<DecisionKind> {
        let run = self.run.as_ref()?;
        let summary = run.decisions.iter().find(|held| held.id == *decision)?;
        Some(summary.kind)
    }

    /// The words an answer to `decision` takes with it: a text, or a note on the quoted place.
    pub(super) fn words_for(
        &self,
        decision: &DecisionId,
        entry: &DecisionMenuEntry,
    ) -> (Option<String>, Vec<yunta_protocol::methods::PartNote>) {
        let at = AddresseeKind::Decision {
            decision: decision.clone(),
        };
        let Some(draft) = self.draft(&at) else {
            return (None, Vec::new());
        };
        let text = Some(draft.text.trim()).filter(|text| !text.is_empty());
        let Some(quoted) = &draft.quote else {
            return (text.map(str::to_string), Vec::new());
        };
        let sends_back = entry.to_node.is_some();
        let words = text.or(sends_back.then_some(SEE_THE_PLACE));
        let note = words.map(|text| yunta_protocol::methods::PartNote {
            part: quoted.part.clone(),
            passage: quoted.passage,
            text: text.to_string(),
        });
        (None, note.into_iter().collect())
    }

    // Its buttons.

    fn buttons(&self, run: &RunView, to: &Addressee) -> Vec<Button> {
        let draft = self.draft(&to.to);
        let text = draft.map(|draft| draft.text.trim()).unwrap_or_default();
        let written = draft.is_some_and(|draft| !draft.is_empty());
        let asks = is_a_question(text) && self.chat.takes_questions(self.may_ask());
        let off_without_words = |why: &str| (!written).then(|| why.to_string());
        let mut buttons = Vec::new();
        if asks || (!text.is_empty() && !self.chat.is_open() && self.may_ask()) {
            buttons.push(Button {
                main: asks,
                ..button(Press::AskInSideChat, "Ask in side chat")
            });
        }
        if self.waits_for_models() {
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

    /// What going on with the stopped run and the model it has is called.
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
        let ticket = self.ticket();
        let seen = self.messages_to(session).collect();
        let text = match self.draft_in_the_box() {
            Some(draft) => std::mem::take(&mut draft.text).trim().to_string(),
            None => return Reaction::default(),
        };
        self.done.clear();
        self.outgoing.push(Outgoing {
            ticket,
            to: key(&to.to),
            session: Some(session.clone()),
            addressed: addressed(&to),
            text: text.clone(),
            state: MessageState::Sending,
            lost: false,
            seen,
        });
        Reaction {
            focus: Some(Focus::Text),
            ..Reaction::send(self.steer(ticket, session.clone(), text))
        }
    }

    fn steer(&self, ticket: Ticket, session: SessionId, text: String) -> Call {
        Call::Steer(
            ticket,
            SessionMessageParams {
                run_id: self.id.clone(),
                session_id: Some(session),
                message: Some(text),
                delegated_actor: None,
            },
        )
    }

    /// The ids of the messages to `session` the thread holds.
    fn messages_to<'a>(&'a self, session: &'a SessionId) -> impl Iterator<Item = String> + 'a {
        self.entries()
            .iter()
            .filter_map(move |entry| match &entry.body {
                ThreadEntryBody::Message { session: at, .. } if at == session => {
                    Some(entry.id.clone())
                }
                _ => None,
            })
    }

    pub fn message_accepted(&mut self, ticket: Ticket) -> Reaction {
        self.message_is(ticket, MessageState::Accepted);
        self.messages_arrive();
        self.read_thread()
    }

    /// The daemon did not take it. Its words stay, with why.
    pub fn message_refused(&mut self, ticket: Ticket, error: &ProtocolError) -> Reaction {
        let reason = error.fix.clone();
        self.message_is(ticket, MessageState::NotSent { reason });
        Reaction::default()
    }

    fn message_is(&mut self, ticket: Ticket, state: MessageState) {
        let mut outgoing = self.outgoing.iter_mut();
        if let Some(message) = outgoing.find(|message| message.ticket == ticket) {
            message.state = state;
            message.lost = false;
        }
    }

    /// Nobody knows whether the messages on their way arrived.
    pub(super) fn messages_are_lost(&mut self, why: &str) {
        for message in &mut self.outgoing {
            if message.state == MessageState::Sending {
                message.lost = true;
                message.state = MessageState::NotSent {
                    reason: why.to_string(),
                };
            }
        }
    }

    /// Lets go of every message the thread shows by itself. The daemon may word it otherwise
    /// than it was sent, so the first entry nobody saw before is the first message sent.
    pub(super) fn messages_arrive(&mut self) {
        let arrived: Vec<(SessionId, String)> = self
            .entries()
            .iter()
            .filter_map(|entry| match &entry.body {
                ThreadEntryBody::Message { session, .. } => {
                    Some((session.clone(), entry.id.clone()))
                }
                _ => None,
            })
            .collect();
        for (session, id) in arrived {
            let mut waits = self.outgoing.iter();
            let at = waits.position(|message| {
                message.session.as_ref() == Some(&session)
                    && !message.seen.contains(&id)
                    && (message.lost || !matches!(message.state, MessageState::NotSent { .. }))
            });
            if let Some(at) = at {
                self.outgoing.remove(at);
            }
            for message in &mut self.outgoing {
                if message.session.as_ref() == Some(&session) {
                    message.seen.insert(id.clone());
                }
            }
        }
    }

    pub(super) fn send_again(&mut self, ticket: Ticket) -> Reaction {
        let offered = self.outgoing().into_iter();
        let mut offered = offered.filter(|message| message.sends_again);
        if self.link != Link::Online || !offered.any(|message| message.ticket == ticket) {
            return Reaction::default();
        }
        self.message_is(ticket, MessageState::Sending);
        let message = self.outgoing.iter().find(|held| held.ticket == ticket);
        let sent = message.and_then(|held| Some((held.session.clone()?, held.text.clone())));
        match sent {
            Some((session, text)) => Reaction::send(self.steer(ticket, session, text)),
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
            let (came_of_it, refused) = match &message.state {
                MessageState::Sending => ("Sending".to_string(), false),
                MessageState::Accepted => ("Accepted by Yunta".to_string(), false),
                MessageState::NotSent { reason } => (format!("Not sent. {reason}"), true),
            };
            OutgoingMessage {
                ticket: message.ticket,
                text: message.text.clone(),
                state: message.state.clone(),
                says: format!("{} · {came_of_it}", message.addressed),
                sends_again: refused && message.session.is_some() && listed(&message.to),
            }
        });
        shown.collect()
    }

    /// What is written to somebody the daemon no longer lists: what waited for a step's agent
    /// goes to that agent, and the rest becomes a message that did not arrive. The words of a
    /// decision being signed wait for what the daemon says of it.
    pub(super) fn drafts_follow_their_addressee(&mut self) {
        let listed: BTreeSet<String> = (self.addressees().iter()).map(|to| key(&to.to)).collect();
        let signing = self.being_signed().map(|decision| {
            key(&AddresseeKind::Decision {
                decision: decision.clone(),
            })
        });
        let held = self.drafts.keys();
        let gone = held.filter(|at| !listed.contains(*at) && signing.as_ref() != Some(*at));
        let gone: Vec<String> = gone.cloned().collect();
        for at in gone {
            let Some(draft) = self.drafts.remove(&at) else {
                continue;
            };
            let started = match &draft.to {
                AddresseeKind::NextAgent { node } => self.agent_of(node).cloned(),
                _ => None,
            };
            if let Some(agent) = started {
                let agent_key = key(&agent.to);
                if self.chosen.as_ref() == Some(&at) {
                    self.chosen = Some(agent_key.clone());
                }
                let mut moved = Draft::new(&agent);
                moved.text = draft.text;
                self.drafts.entry(agent_key).or_insert(moved);
                continue;
            }
            let reason = self.why_nobody_got_it(&draft.to);
            let addressed = draft.addressed.clone();
            let text = draft.into_text();
            if text.is_empty() {
                continue;
            }
            self.did_not_go(at, Unsent { addressed, text }, reason);
        }
    }

    /// Why words to somebody the daemon no longer lists were not sent.
    pub(super) fn why_nobody_got_it(&self, to: &AddresseeKind) -> &'static str {
        match to {
            AddresseeKind::Decision { decision } if self.closed_with_its_run(decision) => {
                "The run ended before you sent this."
            }
            AddresseeKind::Decision { .. } => "It was answered before you sent this.",
            AddresseeKind::NextRun { .. } => "The run went on before you sent this.",
            AddresseeKind::Session { .. } | AddresseeKind::NextAgent { .. } => {
                "It finished before you sent this."
            }
        }
    }

    /// Words nobody sent become a message that did not arrive, so that the person has them.
    pub(super) fn did_not_go(&mut self, to: String, unsent: Unsent, reason: &str) {
        let ticket = self.ticket();
        self.outgoing.push(Outgoing {
            ticket,
            to,
            session: None,
            addressed: unsent.addressed,
            text: unsent.text,
            state: MessageState::NotSent {
                reason: reason.to_string(),
            },
            lost: false,
            seen: BTreeSet::new(),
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
                session: None,
                addressed: note.addressed,
                text: note.quoted.under(&note.text),
                state: match note.refused {
                    Some(reason) => MessageState::NotSent { reason },
                    None => MessageState::Sending,
                },
                lost: false,
                seen: BTreeSet::new(),
            });
        }
    }

    /// Whether `ticket` is one of the messages the thread does not have.
    pub(super) fn is_outgoing(&self, ticket: Ticket) -> bool {
        self.outgoing.iter().any(|message| message.ticket == ticket)
    }

    /// The daemon has what went with `ticket`, so no message stands for it.
    pub(super) fn settle(&mut self, ticket: Ticket) {
        self.outgoing.retain(|message| message.ticket != ticket);
    }

    /// The addressee that is the agent of `step`, once it started.
    fn agent_of(&self, step: &NodePath) -> Option<&Addressee> {
        let sessions = &self.run.as_ref()?.sessions;
        let works_there = |to: &&Addressee| match &to.to {
            AddresseeKind::Session { session } => sessions
                .iter()
                .any(|held| held.id == *session && held.node == *step),
            _ => false,
        };
        self.addressees().iter().find(works_there)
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
    pub(super) fn next_run(&self) -> Option<Call> {
        let run = self.run.as_ref()?;
        let at = self.addressees().iter().find(|to| key(&to.to) == "next")?;
        let request = self.draft(&at.to)?.text.trim().to_string();
        let workspace = run.target.as_ref().and_then(|at| at.workspace.clone());
        Some(Call::Start(Box::new(RunStartParams {
            follows: Some(self.id.clone()),
            run: RunRequest {
                workspace,
                project: run.project.clone(),
                workflow: run.workflow.clone(),
                request: Some(request),
                idempotency_key: Some(format!("{}-{}", self.starts_as, self.started)),
                ..RunRequest::default()
            },
            return_after_commit: true,
        })))
    }

    /// The run that follows this one exists: the screen goes there.
    pub fn started(&mut self, run: &RunId) -> Reaction {
        self.starts_a_follow_up = false;
        self.follow_up_refused = false;
        self.started += 1;
        self.confirming = None;
        self.done.clear();
        self.drafts.remove("next");
        Reaction {
            open: Some(Opens::Run(run.clone())),
            ..Reaction::default()
        }
    }

    // What a decision writes next to its notes.

    /// The deadline as the box words it at `now`.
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
