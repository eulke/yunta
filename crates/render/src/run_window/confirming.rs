//! The one way to sign: an answer to a decision, or an act on the run.
//!
//! An answer stands for one revision of the run. It is read with `decision.get` and the very words
//! that would go with it, and is signed against the revision that read stood on, so nobody signs a
//! destination they did not see. The run says part of it too, so a window whose run is older waits
//! for that one. The notes a person just sent go before it, because each moves the run once the
//! daemon has it. Whatever changes under it makes it unsignable: a run that went past it asks to be
//! read again, and an offer that changed (the option's consequences, or the configuration `rebind`
//! applies) closes it, since the person chose something that is no longer there. An act on a run
//! that stands still is signed the same way, for the revision it was opened on.
//!
//! What a person does to a run while it works stands for none. To stop it means the same whatever
//! it did since, and a run that moves several times a second would never let itself be stopped.
//!
//! The first act opens it and the second signs, [`ARMED_AFTER_MS`] after the last thing it says
//! appeared.
//!
//! What a grant would do is the daemon's to say, in a decision with `decision.get` and for a limit
//! a person raises by themselves with `run.grant_preview`. That one is asked for when the form
//! opens, for each limit they pick and for each amount they type. Only the last thing asked counts,
//! and an amount to tap is worded already. It is not asked again when the run moves: a grant adds
//! to the limit, whatever was used meanwhile.
//!
//! An answer the connection dropped with may be the one that closed its decision. The window never
//! guesses: once the decision is closed it sends the very same answer again, see
//! [`RunWindow::ask_after_answers`].

use yunta_domain::plan::approval::PlanApproval;
use yunta_protocol::methods::{
    DecisionGetParams, DecisionResolveParams, DecisionResolveResult, PartNote, RunGrantResult,
    RunResumeParams, RunResumeResult,
};
use yunta_protocol::views::{
    ConfigDriftView, DecisionMenuEntry, DecisionSummaryView, DecisionView, GrantProposalView,
    NoteDestination, WrittenAmount,
};

use super::approving::approved_by;
use super::deciding::{
    drift_lines, open_major_findings, proposes, repeats_its_step, return_with_note, written_by,
    Place,
};
use super::going_on::NextPick;
use super::writing::{key, place_label, ANSWERED_BEFORE};
use super::*;
use crate::plan::{applied_lines, finding_severity_label, goes_on_lines, what_a_retry_repeats};
use crate::usage::drawn_against;
use yunta_domain::spend::Measure;

/// A key pressed twice by a tired hand falls inside 400 ms, and a person who read a line does
/// not.
pub const ARMED_AFTER_MS: i64 = 400;

pub(super) const RETRY_WAITS: &str = "Retry recorded. The step runs again when you resume.";
const ALREADY_ANSWERED: &str = "What you were about to sign is already answered.";
const MOVED: &str = "The run moved while this was open. Read it again before you sign.";
const NOBODY_KNOWS: &str = "Nobody knows whether it counted. Read it again before you sign.";
const DROPPED: &str = "The connection dropped before Yunta answered.";

/// How many characters of a checkpoint tell it from another on a line.
const SHORT_DIGEST_CHARS: usize = 12;

/// A worker was lost and nobody took its run on yet.
pub(super) fn waits_for_a_worker(run: &RunView) -> bool {
    let lost = run.worker_recovery.as_ref();
    !run.status.is_final() && lost.is_some_and(|lost| lost.resumed_worker == "pending")
}

/// An act on the run that asks once more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunAct {
    /// Ends the turn of an agent. What is in the box goes with it.
    Interrupt {
        session: SessionId,
    },
    Stop,
    Resume,
    ResumeFromCheckpoint,
    Close,
    Delete,
    RaiseLimit,
    /// Another run with what is in the box.
    StartOver,
}

impl RunAct {
    /// Whether what it does depends on how the run stands, so that a run that moved has to be read
    /// again.
    const fn stands_for_a_revision(&self) -> bool {
        match self {
            Self::Resume | Self::ResumeFromCheckpoint | Self::Delete | Self::StartOver => true,
            Self::Interrupt { .. } | Self::Stop | Self::Close | Self::RaiseLimit => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Asking {
    Answer {
        decision: DecisionId,
        option: OptionId,
    },
    Act(RunAct),
}

/// What the person chose, apart from what their words do: another note or another amount moves
/// that and nothing else.
#[derive(Debug, Clone, PartialEq)]
struct Offer {
    entry: DecisionMenuEntry,
    drift: Option<ConfigDriftView>,
    approval: Option<PlanApproval>,
}

impl Offer {
    fn of(view: &DecisionView, option: &OptionId) -> Option<Self> {
        let entry = view.menu.iter().find(|entry| entry.option == *option)?;
        Some(Self {
            entry: DecisionMenuEntry {
                note_routing: Vec::new(),
                grant: entry.grant.clone().map(|grant| GrantProposalView {
                    written: None,
                    ..grant
                }),
                ..entry.clone()
            },
            drift: view.config_drift.clone(),
            approval: approved_by(view, option).cloned(),
        })
    }
}

/// The limit a person raises by themselves, while [`RunAct::RaiseLimit`] asks.
#[derive(Debug, Clone, PartialEq)]
struct Limit {
    cap: CapKind,
    node: Option<NodePath>,
    /// As the person left it. `None` holds what the engine proposes.
    amount: Option<String>,
    /// What a grant of it would do. Only a limit in dollars or in tokens has one.
    preview: Option<GrantProposalView>,
    /// Why nobody could say it.
    unread: Option<String>,
}

impl Limit {
    const fn of(cap: CapKind) -> Self {
        Self {
            cap,
            node: None,
            amount: None,
            preview: None,
            unread: None,
        }
    }

    /// What the field of the form shows.
    fn field(&self) -> AmountField {
        let text = self.amount.as_deref();
        let Some(preview) = &self.preview else {
            return AmountField {
                label: "Amount to add",
                text: text.unwrap_or_default().to_string(),
                proposed: String::new(),
                choices: Vec::new(),
                granted: None,
            };
        };
        let mut field = AmountField::of(preview, text);
        if field.granted.is_none() {
            field.granted = match &preview.written {
                Some(WrittenAmount::Grants { line, then, .. }) => {
                    Some(Granted::of(preview, line, then.as_deref()))
                }
                Some(WrittenAmount::Refused { .. }) | None => None,
            };
        }
        field
    }

    /// The amount that would be granted. Empty when there is none.
    fn sends(&self) -> &str {
        let proposed = self.preview.as_ref().map_or("", |view| &view.amount);
        AmountField::sends(self.amount.as_deref().unwrap_or_default(), proposed)
    }

    /// The daemon worded this amount before anybody wrote it.
    fn is_known(&self) -> bool {
        let known = |preview: &GrantProposalView| {
            let amount = self.sends();
            let mut choices = preview.choices.iter();
            amount == preview.amount || choices.any(|choice| choice.amount == amount)
        };
        self.preview.as_ref().is_some_and(known)
    }

    /// What the button that grants it says.
    fn label(&self) -> String {
        let named = self.preview.as_ref().and_then(|preview| {
            let mut choices = preview.choices.iter();
            if let Some(choice) = choices.find(|choice| choice.amount == self.sends()) {
                return Some(&choice.label);
            }
            match preview.written.as_ref().filter(|_| !self.is_known())? {
                WrittenAmount::Grants { label, .. } => Some(label),
                WrittenAmount::Refused { .. } => None,
            }
        });
        named.map_or_else(|| "Raise limit".to_string(), Clone::clone)
    }
}

/// What was signed. The person sees it as it was until the box goes on.
#[derive(Debug, Clone)]
struct Signed {
    it: Confirmation,
    /// The words that went with an interrupt, which the box holds until the daemon answers.
    words: Option<Outgoing>,
    /// The revision the daemon left the run at, once it did it. The box waits for a thread as new,
    /// because an older one would give back the box of before.
    left: Option<u64>,
}

/// An answer that went, until the daemon says what became of it.
#[derive(Debug, Clone)]
pub(super) struct Went {
    submission: DecisionSubmission,
    /// `None` once the connection dropped with it on its way.
    ticket: Option<Ticket>,
}

impl Went {
    pub(super) fn is_lost(&mut self) {
        self.ticket = None;
    }
}

/// An open confirmation.
#[derive(Debug, Clone)]
pub(super) struct Confirming {
    asks: Asking,
    /// When the last thing it says appeared.
    since: Timestamp,
    /// The revision of the run an act was opened on, when it stands for one.
    opened_on: Option<u64>,
    /// The read of what it would do, while it is on its way: the decision with the words that go,
    /// or the preview of a grant.
    waits_for: Option<Ticket>,
    /// What that read brought. An answer stands for the revision of the run it was read at.
    shown: Option<DecisionView>,
    chose: Option<Offer>,
    /// Why it has to be read again, whatever revision the run held here is at.
    outdated: Option<String>,
    pub(super) accepted: bool,
    signed: Option<Signed>,
    refused: Option<ProtocolError>,
    limit: Limit,
    /// The model a resume or a retry goes on with. `None` keeps the one the session had.
    with: Option<NextPick>,
}

impl Confirming {
    fn new(asks: Asking, revision: Option<u64>, now: Timestamp) -> Self {
        let stands_for_it = match &asks {
            Asking::Act(act) => act.stands_for_a_revision(),
            Asking::Answer { .. } => false,
        };
        Self {
            asks,
            since: now,
            opened_on: revision.filter(|_| stands_for_it),
            waits_for: None,
            shown: None,
            chose: None,
            outdated: None,
            accepted: false,
            signed: None,
            refused: None,
            limit: Limit::of(CapKind::WallTime),
            with: None,
        }
    }

    fn act(&self) -> Option<&RunAct> {
        match &self.asks {
            Asking::Act(act) => Some(act),
            Asking::Answer { .. } => None,
        }
    }

    /// The revision of the run it stands for. `None` for an act that stands for none, and for an
    /// answer until its decision is read.
    fn revision(&self) -> Option<u64> {
        let read_at = self.shown.as_ref().map(|view| view.revision);
        read_at.or(self.opened_on)
    }

    /// It was read at a later revision than the run held here, which is at `held`.
    fn waits_for_its_run(&self, held: Option<u64>) -> bool {
        self.revision() > held
    }

    /// What it would do is not known: an answer whose decision was not read with the words that
    /// go, or a grant whose amount nobody worded yet.
    fn is_unread(&self) -> bool {
        match &self.asks {
            Asking::Answer { .. } => self.shown.is_none(),
            Asking::Act(RunAct::RaiseLimit) => {
                self.limit.cap.measure().is_some()
                    && (self.waits_for.is_some() || self.limit.preview.is_none())
            }
            Asking::Act(_) => false,
        }
    }

    /// The run held here, at `held`, went past the revision it stands for.
    fn is_outrun(&self, held: Option<u64>) -> bool {
        self.revision()
            .is_some_and(|revision| Some(revision) < held)
    }

    /// The daemon has not answered to what was signed.
    fn is_on_its_way(&self) -> bool {
        let signed = self.signed.as_ref();
        signed.is_some_and(|signed| signed.left.is_none())
    }
}

/// What the box says before anything is signed, from top to bottom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirmation {
    pub title: String,
    pub lines: Vec<TonedLine>,
    pub unchecked_inputs: BTreeMap<String, String>,
    pub answers: Vec<TonedLine>,
    pub notes: Vec<NoteGoing>,
    /// Where the grant that is about to be signed leaves the limit. The form of a limit a person
    /// raises by themselves has its own, in its amount.
    pub granted: Option<Granted>,
    /// The places nobody opened, with the check that goes on without them.
    pub acknowledge: Option<Acknowledge>,
    pub limit: Option<LimitForm>,
    /// What it stands for: `fragua · 7KD2QX · revision 42`. Without the revision when it stands
    /// for none.
    pub signs: String,
    /// The label of its button.
    pub confirm: String,
    pub ends_something: bool,
    /// Why it cannot be signed at this time.
    pub blocked: Option<String>,
    /// When it can be, if nothing but its own delay blocks it.
    pub armed_at: Timestamp,
    /// It offers [`READ_AGAIN`].
    pub reads_again: bool,
    pub refused: Option<String>,
    pub sending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteGoing {
    pub place: String,
    pub words: String,
    pub goes: TonedLine,
    /// What the agent there cannot do about it.
    pub warning: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Acknowledge {
    pub heading: String,
    pub places: Vec<Place>,
    /// Beside the check, whose act is [`Action::Accept`].
    pub words: &'static str,
    pub accepted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitForm {
    pub caps: Vec<(CapKind, &'static str)>,
    pub cap: CapKind,
    /// The steps whose own limit it can raise. Empty for a limit that is the run's alone, and
    /// the whole run is no step.
    pub nodes: Vec<NodePath>,
    pub node: Option<NodePath>,
    pub amount: AmountField,
    pub placeholder: &'static str,
}

const fn cap_name(cap: CapKind) -> &'static str {
    match cap {
        CapKind::Cost => "Cost of the run",
        CapKind::Tokens => "Tokens of the run",
        CapKind::SessionCost => "Cost of one session",
        CapKind::SessionTokens => "Tokens in one session",
        CapKind::WallTime => "Wall time",
        CapKind::Visits => "Visits of the run",
        CapKind::Memory => "Memory",
        CapKind::Processes => "Processes",
        CapKind::Disk => "Disk space",
    }
}

const fn amount_example(cap: CapKind) -> &'static str {
    match cap {
        CapKind::Cost | CapKind::SessionCost => "$5",
        CapKind::Tokens | CapKind::SessionTokens => "10M",
        CapKind::WallTime => "10m or 1h 30m",
        CapKind::Memory | CapKind::Disk => "512MiB",
        CapKind::Visits | CapKind::Processes => "10",
    }
}

impl RunWindow {
    // Opening one.

    pub(super) fn allows(&self, act: &RunAct) -> bool {
        let Some(run) = &self.run else {
            return false;
        };
        let may = |method| self.role.can_invoke(method);
        let ended = run.status.is_final();
        let stopped = run.status == RunStatus::Stopped;
        match act {
            RunAct::Interrupt { session } => {
                let listed = self.addressees().iter().any(
                    |to| matches!(&to.to, AddresseeKind::Session { session: at } if at == session),
                );
                let active = run
                    .sessions
                    .iter()
                    .any(|held| held.id == *session && held.active);
                listed && active
            }
            RunAct::Stop => !ended && !stopped && may(Method::RunStop),
            RunAct::Resume => stopped && may(Method::RunResume),
            RunAct::ResumeFromCheckpoint => waits_for_a_worker(run) && may(Method::RunResume),
            RunAct::Close => !ended && may(Method::RunClose),
            RunAct::Delete => (ended || stopped) && may(Method::RunDelete),
            RunAct::RaiseLimit => !ended && may(Method::RunGrant),
            RunAct::StartOver => {
                let next = self.addressees().iter();
                let mut next = next.filter(|to| matches!(to.to, AddresseeKind::NextRun { .. }));
                stopped && next.next().is_some()
            }
        }
    }

    pub(super) fn ask_to(&mut self, act: RunAct, now: Timestamp) -> Reaction {
        let limit = self.run.as_ref().and_then(limit_to_raise);
        self.open(act, limit, now)
    }

    /// Opens the form of a limit on what the whole run may use, whatever limit was reached.
    pub(super) fn raise_the_limit_of_the_run(&mut self, now: Timestamp) -> Reaction {
        self.close_the_picker();
        let of_the_run = self.run.as_ref().and_then(closest_limit);
        self.open(RunAct::RaiseLimit, of_the_run.map(|cap| (cap, None)), now)
    }

    fn open(
        &mut self,
        act: RunAct,
        limit: Option<(CapKind, Option<NodePath>)>,
        now: Timestamp,
    ) -> Reaction {
        if !self.allows(&act) || self.link != Link::Online || self.is_signing() {
            return Reaction::default();
        }
        self.done.clear();
        let mut confirming = Confirming::new(Asking::Act(act), self.revision(), now);
        if let Some((cap, node)) = limit {
            confirming.limit = Limit {
                node,
                ..Limit::of(cap)
            };
        }
        self.confirming = Some(confirming);
        self.preview_the_grant()
            .and(Reaction::focus(Focus::Confirmation))
    }

    /// Asks what a grant of the limit in the form would do, unless it is known.
    fn preview_the_grant(&mut self) -> Reaction {
        let open = self.confirming.as_mut();
        let Some(open) = open.filter(|open| open.act() == Some(&RunAct::RaiseLimit)) else {
            return Reaction::default();
        };
        // What was asked about another limit says nothing of this one.
        open.waits_for = None;
        open.limit.unread = None;
        if open.limit.cap.measure().is_none() || open.limit.is_known() {
            return Reaction::default();
        }
        let text = open.limit.amount.as_deref().map(str::trim);
        let preview = RunGrantPreviewParams {
            run_id: self.id.clone(),
            cap: open.limit.cap,
            node: open.limit.node.clone(),
            text: text.filter(|text| !text.is_empty()).map(str::to_string),
        };
        let ticket = self.ticket();
        if let Some(open) = &mut self.confirming {
            open.waits_for = Some(ticket);
        }
        Reaction::send(Call::PreviewGrant(ticket, preview))
    }

    /// What a grant would do. One about a limit or an amount that is no longer in the form is
    /// dropped.
    pub fn grant_previewed(&mut self, ticket: Ticket, preview: GrantProposalView, now: Timestamp) {
        if let Some(open) = (self.confirming.as_mut()).filter(|it| it.waits_for == Some(ticket)) {
            open.waits_for = None;
            open.since = now;
            open.limit.preview = Some(preview);
        }
    }

    pub fn grant_unpreviewed(&mut self, ticket: Ticket, error: &ProtocolError) {
        if let Some(open) = (self.confirming.as_mut()).filter(|it| it.waits_for == Some(ticket)) {
            open.waits_for = None;
            open.limit.unread = Some(unread_says("the limit", error));
        }
    }

    /// The confirmation that just opened goes on with this model.
    pub(super) fn confirm_with(&mut self, with: NextPick) {
        if let Some(confirming) = &mut self.confirming {
            confirming.with = Some(with);
        }
    }

    /// Opens the confirmation of `option`. A withheld one asks the daemon first, because what
    /// withholds it can be gone: a person who edits the configuration gets `rebind` back.
    pub(super) fn press_option(&mut self, option: &OptionId, now: Timestamp) -> Reaction {
        let Some(decision) = self.decision_in_the_box().cloned() else {
            return Reaction::default();
        };
        let view = self
            .desks
            .get(&decision)
            .and_then(|desk| desk.view.as_ref());
        let chose = view.and_then(|view| Offer::of(view, option));
        let Some(chose) = chose else {
            return Reaction::default();
        };
        self.done.clear();
        if !chose.entry.offered {
            let ticket = self.ticket();
            self.asked_again = Some((ticket, option.clone()));
            let read = DecisionGetParams {
                run_id: self.id.clone(),
                decision_id: decision,
                text: None,
                notes: Vec::new(),
            };
            return Reaction::send(Call::ReadDecision(ticket, read));
        }
        let asks = Asking::Answer {
            decision,
            option: option.clone(),
        };
        self.confirming = Some(Confirming {
            chose: Some(chose),
            ..Confirming::new(asks, self.revision(), now)
        });
        self.read_with_the_words()
            .and(Reaction::focus(Focus::Confirmation))
    }

    /// The answer to a press on a withheld option.
    pub(super) fn withheld_read(&mut self, option: &OptionId, now: Timestamp) -> Reaction {
        let decision = self.decision_in_the_box();
        let view = decision.and_then(|at| self.desks.get(at)?.view.as_ref());
        let Some(entry) = view.and_then(|view| {
            let mut menu = view.menu.iter();
            menu.find(|entry| entry.option == *option)
        }) else {
            return Reaction::default();
        };
        if entry.offered {
            return self.press_option(option, now);
        }
        let reason = entry.not_offered_reason.as_deref().unwrap_or("it is off");
        self.done = vec![TonedLine::caution(format!(
            "{} is unavailable: {reason}",
            entry.label
        ))];
        Reaction::default()
    }

    /// Asks what the words that go with the answer would do: where each one goes, and what an
    /// amount adds. While a note is on its way it asks nothing: a read that got there first would
    /// stand for a run that the note is about to move, whichever decision the note is of.
    fn read_with_the_words(&mut self) -> Reaction {
        let Some((decision, entry)) = self.chosen_entry().map(|(at, e)| (at.clone(), e.clone()))
        else {
            return Reaction::default();
        };
        if self.desks.values().any(Desk::has_notes_on_their_way) {
            return Reaction::default();
        }
        let (text, notes) = self.what_goes(&decision, &entry);
        let ticket = self.ticket();
        if let Some(confirming) = &mut self.confirming {
            confirming.waits_for = Some(ticket);
        }
        Reaction::send(Call::ReadDecision(
            ticket,
            DecisionGetParams {
                run_id: self.id.clone(),
                decision_id: decision,
                // The daemon said already what the amount it proposes adds.
                text: text.filter(|text| !proposes(&entry, text)),
                notes,
            },
        ))
    }

    /// The text and the notes that go with an answer. A grant's text is its amount.
    fn what_goes(
        &self,
        decision: &DecisionId,
        entry: &DecisionMenuEntry,
    ) -> (Option<String>, Vec<PartNote>) {
        if entry.grant.is_none() {
            return self.words_for(decision, entry);
        }
        let amount = self.amount_field(decision).map(|field| field.text);
        let amount = amount.map(|amount| amount.trim().to_string());
        (amount.filter(|amount| !amount.is_empty()), Vec::new())
    }

    /// A note got its answer. The confirmation that waited for it is read.
    pub(super) fn read_once_the_notes_arrive(&mut self) -> Reaction {
        let open = self.confirming.as_ref();
        let waited = open.is_some_and(|open| {
            open.is_unread() && open.waits_for.is_none() && open.outdated.is_none()
        });
        if waited {
            return self.read_with_the_words();
        }
        Reaction::default()
    }

    /// The option about to be signed, as last read.
    fn chosen_entry(&self) -> Option<(&DecisionId, &DecisionMenuEntry)> {
        let confirming = self.confirming.as_ref()?;
        let Asking::Answer { decision, option } = &confirming.asks else {
            return None;
        };
        let view = self.view_to_sign(confirming, decision)?;
        let entry = view.menu.iter().find(|entry| entry.option == *option)?;
        Some((decision, entry))
    }

    /// The decision as `open` read it, and as the box had it until then.
    fn view_to_sign<'a>(
        &'a self,
        open: &'a Confirming,
        decision: &DecisionId,
    ) -> Option<&'a DecisionView> {
        let held = || self.desks.get(decision)?.view.as_ref();
        open.shown.as_ref().or_else(held)
    }

    /// What the daemon says that the amount a person wrote would do. Only the confirmation's own
    /// read says it, because the one the desk holds can be about another amount.
    fn written_amount(&self) -> Option<&WrittenAmount> {
        let open = self.confirming.as_ref()?;
        if open.act() == Some(&RunAct::RaiseLimit) {
            let written = open.limit.preview.as_ref()?.written.as_ref();
            return written.filter(|_| !open.limit.is_known());
        }
        open.shown.as_ref()?;
        self.chosen_entry()?.1.grant.as_ref()?.written.as_ref()
    }

    // What reaches it.

    pub(super) fn confirmation_waits_for(&self, ticket: Ticket) -> bool {
        let confirming = self.confirming.as_ref();
        confirming.is_some_and(|confirming| confirming.waits_for == Some(ticket))
    }

    pub(super) fn confirmation_read(&mut self, view: DecisionView, now: Timestamp) -> Reaction {
        let Some(confirming) = &mut self.confirming else {
            return Reaction::default();
        };
        let Asking::Answer { option, .. } = &confirming.asks else {
            return Reaction::default();
        };
        let offer = Offer::of(&view, option);
        confirming.waits_for = None;
        confirming.since = now;
        confirming.shown = Some(view);
        // `Read again` forgets what was chosen, so whatever it reads is what is on offer.
        let chose = confirming.chose.take().or_else(|| offer.clone());
        confirming.chose = chose;
        self.close_unless_offered(offer);
        let held = self.revision();
        let open = self.confirming.as_ref();
        if open.is_some_and(|open| open.waits_for_its_run(held)) && self.run_reading.ask() {
            return Reaction::send(Call::ReadRun(self.this_run()));
        }
        Reaction::default()
    }

    pub(super) fn confirmation_unread(&mut self, error: &ProtocolError) {
        if let Some(confirming) = &mut self.confirming {
            confirming.waits_for = None;
            confirming.outdated = Some(unread_says("the decision", error));
        }
    }

    /// A read of `decision` arrived beside the confirmation's own.
    pub(super) fn the_offer_may_have_changed(&mut self, decision: &DecisionId) {
        let Some(Asking::Answer {
            decision: at,
            option,
        }) = self.confirming.as_ref().map(|confirming| &confirming.asks)
        else {
            return;
        };
        if at != decision {
            return;
        }
        let view = self.desks.get(decision).and_then(|desk| desk.view.as_ref());
        let offer = view.and_then(|view| Offer::of(view, option));
        self.close_unless_offered(offer);
    }

    fn close_unless_offered(&mut self, offer: Option<Offer>) {
        let Some(confirming) = &self.confirming else {
            return;
        };
        if confirming.signed.is_some() || confirming.chose.is_none() {
            return;
        }
        let same = offer.is_some() && offer == confirming.chose;
        if !same || offer.is_some_and(|offer| !offer.entry.offered) {
            self.confirming = None;
            self.done = vec![TonedLine::caution(
                "What this answer does changed. Read it and choose again.",
            )];
        }
    }

    /// The run has another revision. What it no longer allows closes. What is being sent moves the
    /// run by itself.
    pub(super) fn the_run_moved(&mut self, now: Timestamp) {
        let at = self.revision();
        let Some(confirming) = &mut self.confirming else {
            return;
        };
        if confirming.signed.is_some() {
            return;
        }
        if confirming.revision() == at {
            // The run it waited for is here, and what the run says of it shows from now on.
            confirming.since = now;
        }
        let asks = confirming.asks.clone();
        let with = confirming.with.clone();
        let gone = match &asks {
            Asking::Act(act) => !self.allows(act),
            Asking::Answer { decision, .. } => !self.is_open(decision),
        };
        if gone || with.is_some_and(|with| !self.waits_for(&with)) {
            self.confirming = None;
            self.done = match &asks {
                Asking::Act(_) => {
                    vec![TonedLine::caution(
                        "The run moved on, and this no longer applies.",
                    )]
                }
                // The answer that closed it can be the one signed here.
                Asking::Answer { decision, .. } if self.waits_for_its_end(decision) => Vec::new(),
                Asking::Answer { decision, .. } if self.closed_with_its_run(decision) => {
                    vec![TonedLine::caution("The run ended before you signed.")]
                }
                Asking::Answer { .. } => vec![TonedLine::caution(ALREADY_ANSWERED)],
            };
        }
    }

    /// Whether nobody knows yet what became of an answer to `decision` this window sent: it is on
    /// its way, or its connection dropped and the decision closed.
    pub(super) fn waits_for_its_end(&self, decision: &DecisionId) -> bool {
        let went = |desk: &Desk| desk.went.is_some();
        self.being_signed() == Some(decision)
            || self.desks.get(decision).is_some_and(went) && self.is_answered(decision)
    }

    fn is_open(&self, decision: &DecisionId) -> bool {
        self.decision(decision).is_some_and(|held| held.open)
    }

    /// Somebody's answer closed it.
    fn is_answered(&self, decision: &DecisionId) -> bool {
        let answered = |held: &DecisionSummaryView| held.resolved_option.is_some();
        self.decision(decision).is_some_and(answered)
    }

    /// The run ended, and nobody had answered `decision`.
    pub(super) fn closed_with_its_run(&self, decision: &DecisionId) -> bool {
        let ended = (self.run.as_ref()).is_some_and(|run| run.status.is_final());
        ended && !self.is_answered(decision)
    }

    fn decision(&self, decision: &DecisionId) -> Option<&DecisionSummaryView> {
        let mut decisions = self.run.iter().flat_map(|run| &run.decisions);
        decisions.find(|held| held.id == *decision)
    }

    /// Nobody knows what happened to what was on its way. What the daemon did is known, and the
    /// thread that was to tell it does not come.
    pub(super) fn the_link_dropped(&mut self) {
        if self.left_at().is_some() {
            self.leave_what_is_done();
        }
        let dropped =
            ProtocolError::new(yunta_protocol::error::ErrorCode::Unavailable, None, DROPPED);
        let signed = self.confirming.as_mut().and_then(|confirming| {
            if confirming.waits_for.is_some() && confirming.act().is_some() {
                confirming.limit.unread = Some(unread_says("the limit", &dropped));
            } else if confirming.is_unread() && confirming.act().is_none() {
                let unread = || unread_says("the decision", &dropped);
                confirming.outdated.get_or_insert_with(unread);
            }
            confirming.waits_for = None;
            let signed = confirming.signed.take()?;
            confirming.outdated = Some(NOBODY_KNOWS.to_string());
            confirming.refused = Some(dropped);
            Some(signed)
        });
        if let Some(words) = signed.and_then(|signed| signed.words) {
            self.leaves_the_box_unsent(words, DROPPED);
        }
        if std::mem::take(&mut self.starts_a_follow_up) {
            self.done = vec![TonedLine::bad(DROPPED)];
        }
        self.asked_again = None;
        for next in self.every_next_model() {
            next.close();
            next.connection_dropped();
        }
        self.messages_are_lost(DROPPED);
        for desk in self.desks.values_mut() {
            desk.notes_are_lost(DROPPED);
            if let Some(went) = &mut desk.went {
                went.is_lost();
            }
        }
    }

    pub(super) fn is_signing(&self) -> bool {
        (self.confirming.as_ref()).is_some_and(|open| open.signed.is_some())
    }

    pub(super) fn being_signed(&self) -> Option<&DecisionId> {
        let confirming = (self.confirming.as_ref()).filter(|open| open.signed.is_some())?;
        match &confirming.asks {
            Asking::Answer { decision, .. } => Some(decision),
            Asking::Act(_) => None,
        }
    }

    /// Leaves the confirmation. One whose answer is on its way stays until it comes. Whether the
    /// box is there.
    pub(super) fn back_to_the_box(&mut self) -> bool {
        if self.is_signing() {
            return false;
        }
        self.confirming = None;
        self.close_the_picker();
        true
    }

    /// A question answered under the confirmation of its decision takes the person back to the
    /// box: what they were about to sign changed by their own hand.
    pub(super) fn leave_the_confirmation_of(&mut self, decision: &DecisionId) {
        let asks = self.confirming.as_ref().map(|confirming| &confirming.asks);
        if matches!(asks, Some(Asking::Answer { decision: at, .. }) if at == decision) {
            self.back_to_the_box();
        }
    }

    pub(super) fn read_again(&mut self, now: Timestamp) -> Reaction {
        let revision = self.revision();
        if self.link != Link::Online || self.is_signing() || !self.asks_to_be_read_again() {
            return Reaction::default();
        }
        let Some(confirming) = &mut self.confirming else {
            return Reaction::default();
        };
        let asks = confirming.asks.clone();
        // The grant nobody knows about may have moved the limit.
        let limit = Limit {
            preview: None,
            unread: None,
            ..confirming.limit.clone()
        };
        let with = confirming.with.take();
        *confirming = Confirming {
            limit,
            with,
            ..Confirming::new(asks, revision, now)
        };
        self.read_with_the_words().and(self.preview_the_grant())
    }

    fn asks_to_be_read_again(&self) -> bool {
        let open = self.confirming.as_ref();
        open.is_some_and(|open| self.why_read_again(open).is_some())
    }

    /// Why nobody signs `open` before reading it again.
    fn why_read_again(&self, open: &Confirming) -> Option<String> {
        let held = self.revision();
        if open.is_outrun(held) {
            return Some(MOVED.to_string());
        }
        let gave_up = open.waits_for_its_run(held) && self.run_reading == Reading::Idle;
        let unread = self.unread.run.as_ref().filter(|_| gave_up);
        let outdated = open.outdated.as_ref().or(open.limit.unread.as_ref());
        let run_unread = || unread.map(|error| unread_says("the run", error));
        outdated.cloned().or_else(run_unread)
    }

    // The amounts.

    pub(super) fn set_limit(&mut self, cap: CapKind, node: Option<NodePath>) -> Reaction {
        let Some(confirming) = &mut self.confirming else {
            return Reaction::default();
        };
        let node = node.filter(|_| !cap.belongs_to_run());
        let held = &confirming.limit;
        if (held.cap, &held.node) == (cap, &node) {
            return Reaction::default();
        }
        // An amount in one unit says nothing in another. Of another step it still does.
        let amount = held.amount.clone().filter(|_| held.cap == cap);
        confirming.limit = Limit {
            node,
            amount,
            ..Limit::of(cap)
        };
        self.preview_the_grant()
    }

    pub(super) fn set_amount(&mut self, amount: String) -> Reaction {
        match &mut self.confirming {
            Some(confirming) if confirming.act() == Some(&RunAct::RaiseLimit) => {
                confirming.limit.amount = Some(amount);
                return self.preview_the_grant();
            }
            Some(_) => {}
            None => {
                if let Some(decision) = self.decision_in_the_box().cloned() {
                    self.desk(&decision).amount = Some(amount);
                }
            }
        }
        Reaction::default()
    }

    // Signing.

    pub(super) fn confirm(&mut self, now: Timestamp) -> Reaction {
        let signs = self.confirmation(now).filter(|it| it.blocked.is_none());
        let (Some(it), Some(confirming)) = (signs, self.confirming.clone()) else {
            return Reaction::default();
        };
        let words = match confirming.act() {
            Some(RunAct::Interrupt { session }) => self.message_to(session),
            _ => None,
        };
        let Some(call) = self.what_it_sends(&confirming, words.as_ref()) else {
            return Reaction::default();
        };
        self.confirming = Some(Confirming {
            refused: None,
            signed: Some(Signed {
                it: Confirmation {
                    blocked: Some("Sending…".to_string()),
                    refused: None,
                    sending: true,
                    ..it
                },
                words,
                left: None,
            }),
            ..confirming
        });
        Reaction::send(call)
    }

    /// An answer and a resume ask for their early answer: the daemon drives the run on, and the
    /// window goes on with the person. `words` go with an interrupt.
    fn what_it_sends(&mut self, confirming: &Confirming, words: Option<&Outgoing>) -> Option<Call> {
        let run_id = self.id.clone();
        let on_the_run = || RunIdParams {
            run_id: run_id.clone(),
        };
        let model = confirming.with.as_ref().map(|with| with.pick.clone());
        let resume = |model| ResumeSubmission {
            resume: RunResumeParams {
                run_id: run_id.clone(),
                grant: None,
                agent_profile_override: None,
                model,
            },
            return_after_commit: true,
        };
        let act = match &confirming.asks {
            Asking::Act(act) => act,
            Asking::Answer { option, .. } => {
                let (decision, entry) = self.chosen_entry()?;
                let (text, notes) = self.what_goes(decision, entry);
                let view = self.view_to_sign(confirming, decision)?;
                let picked = self.picked_with(view, option);
                let submission = DecisionSubmission {
                    answer: DecisionResolveParams {
                        run_id,
                        decision_id: decision.clone(),
                        option: option.clone(),
                        text,
                        answers: self.desks.get(decision)?.answers_to_send(),
                        notes,
                        model,
                        expected_revision: confirming.revision(),
                        outside_plan: picked.map(|picked| picked.value.clone()),
                    },
                    return_after_commit: true,
                    supports_criterion_scopes: true,
                };
                return Some(self.send_answer(submission));
            }
        };
        Some(match act {
            RunAct::Interrupt { session } => {
                let words = words.and_then(|words| words.params(&run_id));
                Call::Interrupt(words.unwrap_or_else(|| SessionMessageParams {
                    run_id,
                    session_id: Some(session.clone()),
                    message: None,
                    idempotency_key: None,
                }))
            }
            RunAct::Stop => Call::Stop(on_the_run()),
            RunAct::Close => Call::Close(on_the_run()),
            RunAct::Resume => Call::Resume(resume(model)),
            RunAct::ResumeFromCheckpoint => Call::Resume(resume(None)),
            RunAct::Delete => Call::Delete(RunDeleteParams {
                run_id,
                force: self.run.as_ref()?.status == RunStatus::Stopped,
            }),
            RunAct::RaiseLimit => Call::Grant(RunGrantParams {
                run_id,
                cap: confirming.limit.cap,
                amount: confirming.limit.sends().to_string(),
                node: confirming.limit.node.clone(),
            }),
            RunAct::StartOver => self.next_run()?,
        })
    }

    fn send_answer(&mut self, submission: DecisionSubmission) -> Call {
        let ticket = self.ticket();
        self.desk(&submission.answer.decision_id).went = Some(Went {
            submission: submission.clone(),
            ticket: Some(ticket),
        });
        Call::Resolve(ticket, submission)
    }

    /// Sends again every answer the connection dropped with, once its decision is closed. The
    /// daemon alone can tell it from somebody else's, and an answer to a closed decision signs
    /// nothing.
    pub(super) fn ask_after_answers(&mut self) -> Reaction {
        if !self.open || self.link != Link::Online {
            return Reaction::default();
        }
        let went = self.desks.iter().filter_map(|(decision, desk)| {
            let went = desk.went.as_ref().filter(|went| went.ticket.is_none())?;
            let closed = self.waits_for_its_end(decision);
            closed.then(|| went.submission.clone())
        });
        let went: Vec<DecisionSubmission> = went.collect();
        Reaction {
            send: (went.into_iter())
                .map(|submission| self.send_answer(submission))
                .collect(),
            ..Reaction::default()
        }
    }

    fn answered_with(&self, ticket: Ticket) -> Option<DecisionId> {
        let mut desks = self.desks.iter();
        let waits = |desk: &Desk| {
            let went = desk.went.as_ref();
            went.is_some_and(|went| went.ticket == Some(ticket))
        };
        let (decision, _) = desks.find(|(_, desk)| waits(desk))?;
        Some(decision.clone())
    }

    /// The answer is recorded, by this call or by the one the connection dropped with. The box
    /// goes on to whoever comes next.
    pub fn answered(
        &mut self,
        ticket: Ticket,
        mut result: DecisionResolveResult,
        now: Timestamp,
    ) -> Reaction {
        let Some(decision) = self.answered_with(ticket) else {
            return self.run_read(result.run, now);
        };
        let warnings = std::mem::take(&mut result.warnings);
        let applied = applied_lines(&result).into_iter().map(TonedLine::good);
        let applied = applied.chain(warned(&warnings));
        if self.being_signed() != Some(&decision) {
            self.done.extend(applied);
            self.the_answer_is_in(&decision);
            return self.run_read(result.run, now);
        }
        self.done = applied.collect();
        let asks = self.confirming.as_ref().map(|confirming| &confirming.asks);
        let retries =
            matches!(asks, Some(Asking::Answer { option, .. }) if option.as_str() == RETRY);
        if retries && result.run.status == RunStatus::Stopped {
            self.done.push(TonedLine::plain(RETRY_WAITS));
        }
        self.run_acted(result.run, now)
    }

    pub fn granted(&mut self, result: RunGrantResult, now: Timestamp) -> Reaction {
        self.done = vec![TonedLine::good(result.granted)];
        self.run_acted(result.run, now)
    }

    pub fn resumed(&mut self, result: RunResumeResult, now: Timestamp) -> Reaction {
        let goes_on = goes_on_lines(result.model.as_ref(), &[]).into_iter();
        let goes_on = goes_on.map(TonedLine::good);
        self.done = goes_on.chain(warned(&result.warnings)).collect();
        self.run_acted(result.run, now)
    }

    /// What was signed is done, and left the run at `run`.
    pub fn run_acted(&mut self, run: RunView, now: Timestamp) -> Reaction {
        let confirming = self.confirming.as_mut();
        if let Some(signed) = confirming.and_then(|open| open.signed.as_mut()) {
            signed.left = Some(run.revision);
        }
        let reads = self.run_read(run, now);
        reads.and(self.go_on_once_told())
    }

    fn left_at(&self) -> Option<u64> {
        self.confirming.as_ref()?.signed.as_ref()?.left
    }

    /// Goes on from what the daemon did once the thread tells the run as it was left. With no
    /// thread on its way there is nothing to wait for.
    pub(super) fn go_on_once_told(&mut self) -> Reaction {
        let Some(left) = self.left_at() else {
            return Reaction::default();
        };
        let told = (self.thread.as_ref()).is_some_and(|thread| thread.revision >= left);
        if told || self.thread_reading == Reading::Idle {
            self.leave_what_is_done()
        } else {
            Reaction::default()
        }
    }

    /// The confirmation had the keyboard and is gone, so the box takes it.
    fn leave_what_is_done(&mut self) -> Reaction {
        match self.confirming.take().map(|confirming| confirming.asks) {
            Some(Asking::Answer { decision, .. }) => self.the_answer_is_in(&decision),
            // Whatever the box held, it says now that the run is stopped.
            Some(Asking::Act(RunAct::Stop)) => self.chosen = None,
            Some(Asking::Act(_)) | None => {}
        }
        Reaction::focus(Focus::Text)
    }

    /// What went with the answer to `decision` leaves the window with it. What stayed out of it is
    /// still the person's.
    fn the_answer_is_in(&mut self, decision: &DecisionId) {
        let went = self.desks.get(decision).and_then(|desk| desk.went.clone());
        let went = went.map(|went| went.submission.answer);
        self.the_decision_is_over(decision, went.as_ref(), "You signed without it.");
    }

    /// The daemon refused an answer. When it is the one the connection dropped with, sent again,
    /// somebody else's closed the decision.
    pub fn answer_refused(&mut self, ticket: Ticket, error: ProtocolError) -> Reaction {
        let Some(decision) = self.answered_with(ticket) else {
            return Reaction::default();
        };
        if self.being_signed() == Some(&decision) {
            self.desk(&decision).went = None;
            return self.refused(error);
        }
        let behind = error.code == yunta_protocol::error::ErrorCode::Conflict;
        let inline = saying::present_inline(&error);
        let reason = if behind { ANSWERED_BEFORE } else { &inline };
        self.the_decision_is_over(&decision, None, reason);
        self.done.push(TonedLine::caution(ALREADY_ANSWERED));
        Reaction::default()
    }

    /// The agent ended its turn, with the words that went.
    pub fn interrupted(&mut self) -> Reaction {
        let signed = self.confirming.take_if(|confirming| {
            let interrupts = matches!(confirming.act(), Some(RunAct::Interrupt { .. }));
            interrupts && confirming.is_on_its_way()
        });
        let Some(Asking::Act(RunAct::Interrupt { session })) = signed.map(|signed| signed.asks)
        else {
            return self.read_thread();
        };
        self.drafts
            .remove(&key(&AddresseeKind::Session { session }));
        Reaction::focus(Focus::Text).and(self.read_thread())
    }

    pub fn deleted(&mut self) -> Reaction {
        self.confirming = None;
        self.open = false;
        Reaction {
            open: Some(Opens::Runs),
            ..Reaction::default()
        }
    }

    /// The daemon refused what was signed, a follow-up or a refresh. What the person wrote stays.
    /// A refusal because the run moved leaves only reading it again.
    pub fn refused(&mut self, error: ProtocolError) -> Reaction {
        let behind = error.code == yunta_protocol::error::ErrorCode::Conflict;
        match &mut self.confirming {
            Some(confirming) if confirming.is_on_its_way() => {
                confirming.signed = None;
                confirming.outdated = behind.then(|| MOVED.to_string());
                confirming.refused = Some(error);
                self.follow_up_refused |= confirming.act() == Some(&RunAct::StartOver);
                if behind && self.run_reading.ask() {
                    return Reaction::send(Call::ReadRun(self.this_run()));
                }
            }
            _ => {
                let follow_up = std::mem::take(&mut self.starts_a_follow_up);
                self.follow_up_refused |= follow_up;
                let line = if follow_up {
                    crate::new_run::present_start_error(&error).inline_text()
                } else {
                    saying::present_inline(&error)
                };
                self.done = vec![TonedLine::bad(line)];
            }
        }
        Reaction::default()
    }

    // What it says.

    pub(super) fn confirmation(&self, now: Timestamp) -> Option<Confirmation> {
        let confirming = self.confirming.as_ref()?;
        if let Some(signed) = &confirming.signed {
            return Some(signed.it.clone());
        }
        let run = self.run.as_ref()?;
        let armed_at = confirming.since.saturating_add_millis(ARMED_AFTER_MS);
        let mut it = Confirmation {
            title: String::new(),
            lines: Vec::new(),
            unchecked_inputs: BTreeMap::new(),
            answers: Vec::new(),
            notes: Vec::new(),
            granted: None,
            acknowledge: None,
            limit: None,
            signs: signs(run, confirming.revision()),
            confirm: String::new(),
            ends_something: false,
            blocked: None,
            armed_at,
            reads_again: self.asks_to_be_read_again(),
            refused: confirming.refused.as_ref().map(saying::present_inline),
            sending: false,
        };
        match &confirming.asks {
            Asking::Act(act) => self.act_says(&mut it, act, run, confirming, now),
            Asking::Answer { .. } => self.answer_says(&mut it, run, confirming)?,
        }
        it.blocked = self.blocked(confirming, now, armed_at);
        Some(it)
    }

    fn blocked(&self, open: &Confirming, now: Timestamp, armed_at: Timestamp) -> Option<String> {
        let link = self.link_line().map(|line| line.text);
        let stops = link.or_else(|| self.why_read_again(open));
        let fixed = |words: &str| Some(words.to_string());
        if stops.is_some() {
            stops
        } else if open.is_unread() || open.waits_for_its_run(self.revision()) {
            fixed("Reading what follows from it…")
        } else if let Some(missing) = self.missing_questions(open) {
            Some(missing)
        } else if let Some(WrittenAmount::Refused { reason }) = self.written_amount() {
            Some(reason.clone())
        } else if !open.accepted && !self.unopened(open).is_empty() {
            fixed("Open the places left, or say that you go on without them.")
        } else if open.act() == Some(&RunAct::RaiseLimit) && open.limit.sends().is_empty() {
            fixed("Say how much to add.")
        } else if now < armed_at {
            fixed("Arming confirmation…")
        } else {
            None
        }
    }

    fn missing_questions(&self, open: &Confirming) -> Option<String> {
        let Asking::Answer { decision, .. } = &open.asks else {
            return None;
        };
        let missing = self.desks.get(decision)?.missing();
        let texts: Vec<&str> = missing.iter().map(|asked| asked.text.as_str()).collect();
        let questions = counted(missing.len(), "required question", "required questions");
        (!missing.is_empty()).then(|| format!("Answer {questions} first: {}", texts.join(" ")))
    }

    fn unopened(&self, open: &Confirming) -> Vec<Place> {
        let Asking::Answer { decision, .. } = &open.asks else {
            return Vec::new();
        };
        let desk = self.desks.get(decision);
        desk.map(Desk::unopened).unwrap_or_default()
    }

    fn answer_says(&self, it: &mut Confirmation, run: &RunView, open: &Confirming) -> Option<()> {
        let (decision, entry) = self.chosen_entry()?;
        let desk = self.desks.get(decision)?;
        let view = self.view_to_sign(open, decision)?;
        let (text, notes) = self.what_goes(decision, entry);
        let written = self.written_amount();
        let refused = matches!(written, Some(WrittenAmount::Refused { .. }));
        let grant = entry.grant.as_ref().filter(|_| !refused);
        it.granted = grant.and_then(|grant| {
            grant.cap.measure()?;
            match written {
                Some(WrittenAmount::Grants { line, then, .. }) => {
                    Some(Granted::of(grant, line, then.as_deref()))
                }
                _ => AmountField::of(grant, text.as_deref()).granted,
            }
        });
        let adds = grant.filter(|_| it.granted.is_none());
        let adds = adds.map(|grant| text.as_deref().unwrap_or(&grant.amount));
        // Who may not see prices is not told the amount. The name of the answer says its share.
        let adds = adds.filter(|amount| !amount.is_empty());
        it.lines = what_follows(view, entry, run, adds);
        let picked = self.picked_with(view, &entry.option);
        let how_far = picked.map(|picked| picked.how_far.to_string());
        it.lines.extend(how_far.map(TonedLine::plain));
        if let Some(with) = &open.with {
            it.title = format!("Confirm: Continue with {}", with.name);
            it.confirm = "Continue".to_string();
            it.lines.push(TonedLine::plain(with.reaches()));
        } else {
            let mut name = match written {
                Some(WrittenAmount::Grants { label, .. }) => label.clone(),
                _ => self.name_of(decision, entry),
            };
            if entry.to_node.is_some() && (text.is_some() || !notes.is_empty()) {
                name = return_with_note(view).map_or(name, str::to_string);
            }
            it.title = format!("Confirm: {name}");
            it.confirm = name;
        }
        let others = self.open_decisions().len().saturating_sub(1);
        if others > 0 {
            let more = counted(others, "more decision", "more decisions");
            let needs = format!("The run still needs {more}.");
            it.lines.push(TonedLine::plain(needs));
        }
        it.lines
            .extend(self.where_it_goes(decision, view, entry, (text.as_deref(), &notes)));
        if entry.to_node.is_none() {
            it.lines.extend(open_major_findings(view).map(|finding| {
                TonedLine::bad(format!(
                    "Accepts {} as it is: {} ({}).",
                    finding_severity_label(finding.severity),
                    finding.summary,
                    finding.id
                ))
            }));
        }
        it.unchecked_inputs = view.operation_inputs.clone();
        let private = self.aside(decision).len() + desk.notes_refused();
        it.lines.extend(match private {
            0 => None,
            1 => Some(TonedLine::caution(
                "One private note stays here. Go back to send it with your answer.",
            )),
            many => {
                let private = counted(many, "private note", "private notes");
                Some(TonedLine::caution(format!(
                    "{private} stay here. Go back to send them with your answer."
                )))
            }
        });
        it.answers = desk.answers_said();
        if open.shown.is_some() {
            it.notes = notes_going(entry, view, text.as_deref(), &notes);
        }
        let unopened = desk.unopened();
        if !unopened.is_empty() {
            let places = counted(unopened.len(), "place", "places");
            it.acknowledge = Some(Acknowledge {
                heading: format!("You have not opened {places}"),
                places: unopened,
                words: "I understand unopened places remain and want to sign anyway.",
                accepted: open.accepted,
            });
        }
        Some(())
    }

    /// What becomes of a text that is no note, or that nothing goes with the answer.
    fn where_it_goes(
        &self,
        decision: &DecisionId,
        view: &DecisionView,
        entry: &DecisionMenuEntry,
        (text, notes): (Option<&str>, &[PartNote]),
    ) -> Option<TonedLine> {
        if entry.grant.is_some() {
            let wrote = self.words_for(decision, entry).0.is_some();
            return wrote.then(|| {
                TonedLine::caution("What you wrote is not sent. A grant carries only its amount.")
            });
        }
        let routed = entry
            .note_routing
            .iter()
            .any(|to| to.part == Part::Decision);
        // A note on its way has no route until the daemon says where it goes.
        let carries = !entry.note_routing.is_empty()
            || !notes.is_empty()
            || (self.desks.get(decision)).is_some_and(Desk::has_notes_on_their_way);
        match text {
            Some(_) if routed => None,
            Some(_) if view.kind == DecisionKind::Gate => Some(TonedLine::caution(
                "What you wrote is kept with your answer. No agent reads it.",
            )),
            Some(_) => Some(TonedLine::plain("What you wrote goes with your answer.")),
            None if entry.to_node.is_some() && !carries => Some(TonedLine::caution(
                "Nothing goes with it. The agent only learns that you sent it back.",
            )),
            None => None,
        }
    }

    fn act_says(
        &self,
        it: &mut Confirmation,
        act: &RunAct,
        run: &RunView,
        open: &Confirming,
        now: Timestamp,
    ) {
        let short = run.id.short_id();
        let wrote = |to: &AddresseeKind| {
            let draft = self.draft(to);
            draft.is_some_and(|draft| !draft.text.trim().is_empty())
        };
        let mut says = |title: String, confirm: String, ends: bool, lines: Vec<TonedLine>| {
            it.title = title;
            it.confirm = confirm;
            it.ends_something = ends;
            it.lines = lines;
        };
        match act {
            RunAct::Interrupt { session } => {
                let mut lines = vec![TonedLine::plain(
                    "The agent ends its current turn. The run stays open.",
                )];
                let to = AddresseeKind::Session {
                    session: session.clone(),
                };
                if wrote(&to) {
                    lines.push(TonedLine::plain("What you wrote goes with it."));
                }
                says(
                    "Interrupt this turn?".into(),
                    "Interrupt turn".into(),
                    true,
                    lines,
                );
            }
            RunAct::Stop => says(
                "Stop this run?".into(),
                "Stop run".into(),
                true,
                vec![TonedLine::plain(
                    "This interrupts active work. Any open decision stays pending.",
                )],
            ),
            RunAct::Resume => {
                let mut lines = vec![TonedLine::plain(
                    "This continues the same run and can spend more tokens. Start over to test a \
                     new commit.",
                )];
                let with = open.with.as_ref();
                lines.extend(with.map(|with| TonedLine::plain(with.reaches())));
                let limit = run.limit_reached.as_ref();
                let caution = limit.and_then(|limit| stops_again(limit, now));
                lines.extend(caution.map(TonedLine::caution));
                let next = self.addressees().iter().map(|to| &to.to);
                if next.filter(|to| key(to) == "next").any(wrote) {
                    lines.push(TonedLine::caution(
                        "What you wrote does not go with it. Start over to send it.",
                    ));
                }
                let (title, confirm) = match (with, self.resume_word(run)) {
                    (Some(with), _) => (format!("Continue with {}?", with.name), "Continue"),
                    (None, "Resume") => ("Resume on this commit?".into(), "Resume run"),
                    (None, word) => (format!("{word} on this commit?"), word),
                };
                says(title, confirm.into(), false, lines);
            }
            RunAct::ResumeFromCheckpoint => {
                let lost = run.worker_recovery.as_ref();
                let digest = lost.map(|lost| short_digest(&lost.checkpoint_digest));
                let mut lines = vec![TonedLine::plain(format!(
                    "Another worker goes on from checkpoint {}.",
                    digest.unwrap_or_default()
                ))];
                if lost.is_some_and(|lost| lost.interrupted_non_repeatable) {
                    lines.push(TonedLine::caution(
                        "A step that must not run twice was interrupted. Check what it did first.",
                    ));
                }
                says(
                    "Resume from checkpoint?".into(),
                    RESUME_FROM_CHECKPOINT.into(),
                    false,
                    lines,
                );
            }
            RunAct::Close => says(
                format!("Close run {short}?"),
                "Close run".into(),
                true,
                vec![
                    TonedLine::plain(
                        "Terminates live sessions and removes the run worktree and exclusively \
                         owned local branch.",
                    ),
                    TonedLine::plain("The recorded history stays available."),
                ],
            ),
            RunAct::Delete => {
                let mut lines = vec![TonedLine::plain(
                    "Permanently deletes the event log, snapshots, worktrees, and unreferenced \
                     blobs for this run.",
                )];
                let stopped = run.status == RunStatus::Stopped;
                if stopped {
                    lines.push(TonedLine::bad(
                        "This run is still stopped and resumable. Deleting it discards its \
                         worktree and branch permanently.",
                    ));
                }
                let confirm = if stopped {
                    "Force delete stopped run"
                } else {
                    "Delete run"
                };
                says(format!("Delete run {short}?"), confirm.into(), true, lines);
            }
            RunAct::RaiseLimit => {
                let mut lines = Vec::new();
                let used = open.limit.preview.as_ref();
                let used = used.and_then(|preview| preview.now.as_ref());
                lines.extend(used.map(|used| {
                    let whose = whose_limit(open.limit.node.as_ref(), open.limit.cap);
                    TonedLine::plain(format!("{whose} has used {}.", used.amount))
                }));
                if run.status == RunStatus::Stopped {
                    lines.push(TonedLine::plain(
                        "After a grant the run stays stopped. Resume it separately.",
                    ));
                }
                let title = if open.limit.cap.belongs_to_run() {
                    "Raise the limit of this run"
                } else {
                    "Raise a limit"
                };
                says(title.into(), open.limit.label(), false, lines);
                it.limit = Some(limit_form(run, &open.limit));
            }
            RunAct::StartOver => {
                let next = self.addressees().iter().find(|to| key(&to.to) == "next");
                let from = next.and_then(|to| to.note.as_deref());
                let from = from.map_or(String::new(), |from| format!(" {from}."));
                says(
                    "Start over?".into(),
                    "Start over".into(),
                    false,
                    vec![
                        TonedLine::plain(format!("Starts another run with what you wrote.{from}")),
                        TonedLine::plain("This run stays stopped, as it is."),
                    ],
                );
            }
        }
    }
}

fn limit_form(run: &RunView, limit: &Limit) -> LimitForm {
    let nodes = run.route.nodes.iter().map(|node| node.path.clone());
    let caps = CapKind::ALL.into_iter().filter(|cap| can_raise(run, *cap));
    LimitForm {
        caps: caps.map(|cap| (cap, cap_name(cap))).collect(),
        cap: limit.cap,
        nodes: nodes.filter(|_| !limit.cap.belongs_to_run()).collect(),
        node: limit.node.clone(),
        amount: limit.field(),
        placeholder: amount_example(limit.cap),
    }
}

/// The limit somebody who raises one means: the one that was reached, with its step, else the one
/// the run is closest to. `None` when nothing stopped the run and it has no limit of its own.
#[must_use]
pub fn limit_to_raise(run: &RunView) -> Option<(CapKind, Option<NodePath>)> {
    let asked = run.decisions.iter().filter(|decision| decision.open);
    let asked = asked.filter_map(|decision| decision.limit_reached.as_ref());
    let mut reached = run.limit_reached.iter().chain(asked);
    let reached = reached.find_map(|limit| match &limit.room {
        LimitRoom::Grant { cap, node, .. } => Some((*cap, node.clone())),
        LimitRoom::NextPeriod { .. } => None,
    });
    reached.or_else(|| Some((closest_limit(run)?, None)))
}

/// The limit in dollars or in tokens the run is closest to. `None` when it has none.
pub(super) fn closest_limit(run: &RunView) -> Option<CapKind> {
    let meter = run.usage.meter.as_ref()?;
    let mut limited = Measure::ALL.into_iter();
    let limited = limited.find(|measure| meter.limit.of(*measure).is_some());
    drawn_against(meter).or(limited).map(CapKind::of_run)
}

/// Whether something of the run has a limit of `cap`: a grant raises one and sets none.
fn can_raise(run: &RunView, cap: CapKind) -> bool {
    let Some(measure) = cap.measure() else {
        return true;
    };
    let limits =
        |meter: &Meter| meter.limit.of(measure).is_some() || drawn_against(meter) == Some(measure);
    if cap.belongs_to_run() {
        run.usage.meter.as_ref().is_some_and(limits)
    } else {
        let mut counts = run.sessions.iter().filter_map(|it| it.accounting.as_ref());
        counts.any(|counts| counts.meter.as_ref().is_some_and(limits))
    }
}

/// Who used what a preview says, at the start of a sentence.
fn whose_limit(node: Option<&NodePath>, cap: CapKind) -> String {
    match node.filter(|_| !cap.belongs_to_run()) {
        Some(node) => format!("A session of {node}"),
        None => "This run".to_string(),
    }
}

fn short_digest(digest: &str) -> String {
    digest.chars().take(SHORT_DIGEST_CHARS).collect()
}

fn signs(run: &RunView, revision: Option<u64>) -> String {
    let (workflow, short) = (&run.workflow, run.id.short_id());
    let revision = revision.map(|at| format!(" · revision {at}"));
    format!("{workflow} · {short}{}", revision.unwrap_or_default())
}

/// What an option does to the run. `adds` is the amount that a grant adds.
fn what_follows(
    view: &DecisionView,
    entry: &DecisionMenuEntry,
    run: &RunView,
    adds: Option<&str>,
) -> Vec<TonedLine> {
    let mut lines = Vec::new();
    let option = entry.option.as_str();
    let is_stopped = run.status == RunStatus::Stopped;
    // The line over it says that a failed step repeats.
    let is_said = view.kind == DecisionKind::Failure && repeats_its_step(view, entry);
    match (view.kind, option) {
        (DecisionKind::Failure, RETRY) if is_stopped => {
            lines.push(TonedLine::plain(
                "Retry records your choice. The run stays stopped until you resume on this commit.",
            ));
        }
        (DecisionKind::Failure, RETRY) => {
            lines.push(TonedLine::plain(what_a_retry_repeats(view)));
        }
        (DecisionKind::Failure | DecisionKind::Cap, "stop") => {
            lines.push(TonedLine::plain(if is_stopped {
                "The run stays stopped."
            } else {
                "Stops this run and keeps it in its history."
            }));
        }
        (DecisionKind::Failure, "rebind") => {
            lines.push(TonedLine::plain(format!(
                "Repeats {} with what the configuration says when you sign.",
                view.node
            )));
            lines.extend(view.config_drift.iter().flat_map(drift_lines));
        }
        (DecisionKind::OutsidePlan | DecisionKind::Contest, _) => {
            lines.push(TonedLine::plain(view.question.clone()));
            let resumes = "The agent receives your answer when the step resumes.";
            lines.push(TonedLine::plain(resumes));
        }
        _ => {}
    }
    if let Some((grant, amount)) = entry.grant.as_ref().zip(adds) {
        let whose = (grant.node.as_ref()).map_or("the run".to_string(), |node| format!("{node}"));
        lines.push(TonedLine::plain(format!(
            "Adds {amount} to the limit of {} of {whose}.",
            grant.cap.noun()
        )));
    }
    if let Some(back) = &entry.to_node {
        let left = match entry.returns_left() {
            None => String::new(),
            Some(0) => " You cannot send it back again after this.".to_string(),
            Some(left) => {
                let times = counted(left as usize, "more time", "more times");
                format!(" You can send it back {times} after this.")
            }
        };
        lines.push(TonedLine::plain(format!("Goes back to {back}.{left}")));
    } else if !entry.next_nodes.is_empty() && !is_said {
        let next: Vec<&str> = entry.next_nodes.iter().map(NodePath::as_str).collect();
        let steps = entry.next_task_count;
        let steps = steps.map(|count| format!(" ({})", counted(count, "step", "steps")));
        lines.push(TonedLine::plain(format!(
            "Goes on to {}{}.",
            next.join(", "),
            steps.unwrap_or_default()
        )));
    }
    lines.extend(entry.leaves_undone.clone().map(TonedLine::plain));
    if !entry.settles_findings.is_empty() {
        let settled = entry.settles_findings.iter();
        let settled: Vec<String> = settled.map(|(kind, n)| format!("{n} {kind}")).collect();
        lines.push(TonedLine::plain(format!(
            "Settles findings: {}.",
            settled.join(", ")
        )));
    }
    // An amount that is refused grants nothing, and the button says why.
    if lines.is_empty() && entry.grant.is_none() {
        lines.push(TonedLine::plain("Records your answer on this run."));
    }
    if is_stopped
        && !matches!(
            (view.kind, option),
            (_, "stop") | (DecisionKind::Failure, RETRY)
        )
    {
        lines.push(TonedLine::plain(
            "The run stays stopped until somebody resumes it.",
        ));
    }
    lines
}

/// Every note that goes with the answer. The daemon says where each one goes, so it names a place
/// once for each person who left a note there.
fn notes_going(
    entry: &DecisionMenuEntry,
    view: &DecisionView,
    text: Option<&str>,
    sent: &[PartNote],
) -> Vec<NoteGoing> {
    let mut going = Vec::new();
    let mut said: Vec<&NoteDestination> = Vec::new();
    for to in &entry.note_routing {
        let is_here = |part: &Part, passage| *part == to.part && passage == to.passage;
        if said.iter().any(|said| is_here(&said.part, said.passage)) {
            continue;
        }
        said.push(to);
        if to.part == Part::Decision {
            going.push(note_going(to, None, text.unwrap_or_default()));
            continue;
        }
        let sent = sent.iter().find(|note| is_here(&note.part, note.passage));
        let kept = view.notes.iter();
        let kept = kept.filter(|note| is_here(&note.part, note.passage));
        // What the reader sends takes the place of what they kept there.
        let kept = kept.filter(|note| !note.mine || sent.is_none());
        going.extend(kept.map(|note| {
            let by = (!note.mine).then_some(note.author.as_str());
            note_going(to, by, &note.text)
        }));
        going.extend(sent.map(|note| note_going(to, None, &note.text)));
    }
    going
}

/// `by` wrote it, or the reader did.
fn note_going(to: &NoteDestination, by: Option<&str>, words: &str) -> NoteGoing {
    let mut goes = match (to.target_kind.as_str(), &to.target_name) {
        ("task", Some(name)) => TonedLine::plain(format!("Goes to step {name}.")),
        ("no_session" | "none", _) | (_, None) => TonedLine::caution("Reaches nobody."),
        (_, Some(name)) => TonedLine::plain(format!("Goes to {name}.")),
    };
    if let Some(name) = by {
        goes.text = format!("{}. {}", written_by(name), goes.text);
    }
    NoteGoing {
        place: place_label(&to.part, to.passage),
        words: words.to_string(),
        goes,
        warning: to
            .builder_cannot_edit_proof
            .then_some("The builder cannot edit a proof. Adjust the plan to change it."),
    }
}
