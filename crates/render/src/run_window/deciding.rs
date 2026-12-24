//! What an open decision puts in the box above its options, and what the reader has for it: the
//! answers to its questions, the notes on its places and which of them they opened.
//!
//! Every open decision the reader can answer is read when the run moves, not only the one in the
//! box: the card with the questions stands in the thread, and an answer must be ready to sign
//! when a person turns to it.

use yunta_domain::document::{parse_bool_answer, Passage, QuestionItem, QuestionType};
use yunta_protocol::methods::DecisionGetParams;
use yunta_protocol::thread::DecisionState;
use yunta_protocol::views::{
    ConfigDriftView, DecisionMenuEntry, DecisionView, FindingView, NoteState,
};

use super::writing::{inner, place_label, AmountField, Button, Press, Quoted};
use super::*;
use crate::plan::runner_change_line;

/// What a failure's retry does, as the box and the confirmation say it.
pub(super) const RETRY_REPEATS: &str = "Retry runs the same step again on the same commit.";
/// The same while the run is stopped.
pub(super) const RETRY_IS_RECORDED: &str =
    "Retry records your choice. The run stays stopped until you resume on this commit.";
/// The heading over what a published operation was given. Somebody outside wrote those values, so
/// each screen paints them with its own way to show a hidden character.
pub const UNCHECKED_INPUTS: &str =
    "Nobody checked the values submitted for this operation. Verify them before you sign.";

/// One decision, as the window holds it.
#[derive(Debug, Clone, Default)]
pub(super) struct Desk {
    pub(super) view: Option<DecisionView>,
    reading: Reading,
    /// The read whose answer is the one to keep.
    asked: Option<Ticket>,
    unread: Option<ProtocolError>,
    /// By question, only where the person said something.
    answers: BTreeMap<String, String>,
    /// The amount as the person left it. `None` holds what the engine proposes.
    pub(super) amount: Option<String>,
    opened: OpenedPlaces,
    /// The notes on their way to the daemon, or that it did not keep.
    keeping: Vec<Keeping>,
}

impl Desk {
    pub(super) fn question(&self) -> Option<&String> {
        self.view.as_ref().map(|view| &view.question)
    }

    pub(super) fn forget_the_read(&mut self) {
        self.reading = Reading::Idle;
        self.asked = None;
    }

    fn questions(&self) -> &[QuestionItem] {
        let document = self.view.as_ref().and_then(|view| view.questions.as_ref());
        document.map_or(&[], |document| document.questions.as_slice())
    }

    /// What a question is answered with: the person's words, else what the agent assumes.
    fn answer(&self, question: &QuestionItem) -> Answer {
        if let Some(said) = self.answers.get(question.id.as_str()) {
            return Answer::Said(said.clone());
        }
        let assumed = question.assumes.as_deref().map(str::trim);
        match assumed.filter(|assumed| !assumed.is_empty()) {
            Some(assumed) => Answer::Assumed(assumed.to_string()),
            None => Answer::Missing,
        }
    }

    /// The questions that must be answered and are not.
    pub(super) fn missing(&self) -> Vec<&QuestionItem> {
        let questions = self.questions().iter();
        questions
            .filter(|asked| asked.required && self.answer(asked) == Answer::Missing)
            .collect()
    }

    /// Every answer, as `decision.resolve` takes it. An assumption the person left standing goes
    /// too: it was on screen as the answer.
    pub(super) fn answers_to_send(&self) -> BTreeMap<String, serde_json::Value> {
        let answered = self.questions().iter().filter_map(|asked| {
            let words = self.answer(asked).words()?;
            let value = match (asked.kind, parse_bool_answer(&words)) {
                (QuestionType::Bool, Some(yes)) => serde_json::Value::Bool(yes),
                _ => serde_json::Value::String(words),
            };
            Some((asked.id.to_string(), value))
        });
        answered.collect()
    }

    /// `2 of 3 answered`, and the texts of the required ones that are not. Empty without
    /// questions.
    pub(super) fn answered_lines(&self) -> Vec<TonedLine> {
        let questions = self.questions();
        if questions.is_empty() {
            return Vec::new();
        }
        let missing = |asked: &&QuestionItem| self.answer(asked) != Answer::Missing;
        let answered = questions.iter().filter(missing).count();
        let mut lines = vec![TonedLine::plain(format!(
            "{answered} of {} answered",
            questions.len()
        ))];
        let required = self.missing().into_iter();
        lines.extend(required.map(|asked| TonedLine::caution(format!("Required: {}", asked.text))));
        lines
    }

    /// Each answer that goes, the assumed ones marked.
    pub(super) fn answers_said(&self) -> Vec<TonedLine> {
        let questions = self.questions().iter();
        let said = questions.filter_map(|asked| {
            let answer = self.answer(asked);
            let assumed = matches!(answer, Answer::Assumed(_));
            let mark = if assumed { " (assumed)" } else { "" };
            Some(TonedLine::plain(format!(
                "{} {}{mark}",
                asked.text,
                shown_answer(asked, &answer.words()?)
            )))
        });
        said.collect()
    }

    /// Every place of what the decision shows, in the order a person reads them.
    pub(super) fn places(&self) -> Vec<Place> {
        let Some(view) = &self.view else {
            return Vec::new();
        };
        let place = |id: String, label: String| Place {
            opened: self.opened.contains(&id),
            id,
            label,
        };
        let named = |id: &str, label: &str| place(id.to_string(), label.to_string());
        let mut places = vec![named("overview", "The change")];
        if let Some(plan) = &view.plan {
            for task in &plan.tasks {
                places.push(place(format!("task:{}", task.id), task.title.clone()));
            }
        }
        for path in view.diff_files.keys() {
            places.push(place(format!("file:{path}"), path.clone()));
        }
        if let Some(plan) = &view.plan {
            for (id, label, held) in [
                ("choices", "Choices made for you", !plan.choices.is_empty()),
                (
                    "out_of_scope",
                    "Out of scope",
                    !plan.out_of_scope.is_empty(),
                ),
                ("risks", "Risks", !plan.risks.is_empty()),
            ] {
                if held {
                    places.push(named(id, label));
                }
            }
        }
        if !view.findings.is_empty() {
            places.push(named("findings", "Findings"));
        }
        if !self.questions().is_empty() {
            places.push(named("questions", "Questions"));
        }
        places
    }

    pub(super) fn unopened(&self) -> Vec<Place> {
        let places = self.places().into_iter();
        places.filter(|place| !place.opened).collect()
    }

    /// The notes of the person nobody else has: put aside in the box, on their way, or refused.
    pub(super) fn notes_not_kept(&self) -> usize {
        self.keeping.len()
    }

    /// Nobody knows whether the notes on their way arrived.
    pub(super) fn notes_are_lost(&mut self, why: &str) {
        for note in &mut self.keeping {
            note.refused.get_or_insert_with(|| why.to_string());
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Answer {
    Said(String),
    Assumed(String),
    Missing,
}

impl Answer {
    fn words(self) -> Option<String> {
        match self {
            Self::Said(words) | Self::Assumed(words) => Some(words),
            Self::Missing => None,
        }
    }
}

/// `Yes` or `No` for a question that takes nothing else.
fn shown_answer(question: &QuestionItem, words: &str) -> String {
    match (question.kind, parse_bool_answer(words)) {
        (QuestionType::Bool, Some(true)) => "Yes".to_string(),
        (QuestionType::Bool, Some(false)) => "No".to_string(),
        _ => words.to_string(),
    }
}

/// A place of what a decision shows, by the name `decision.mark_opened` takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub id: String,
    pub label: String,
    pub opened: bool,
}

/// The place `part` is in.
fn place_of(part: &Part) -> String {
    match inner(part) {
        Part::Task { task }
        | Part::Change { task, .. }
        | Part::Proof { task }
        | Part::ProofFile { task, .. } => format!("task:{task}"),
        Part::ChangedFile { path } => format!("file:{path}"),
        Part::Choices | Part::Choice { .. } => "choices".to_string(),
        Part::OutOfScope => "out_of_scope".to_string(),
        Part::Risks => "risks".to_string(),
        Part::Findings | Part::Finding { .. } => "findings".to_string(),
        _ => "overview".to_string(),
    }
}

/// A note on its way to the daemon, or one it did not keep.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Keeping {
    pub(super) ticket: Ticket,
    /// The name of the decision it is for.
    pub(super) to: String,
    pub(super) quoted: Quoted,
    pub(super) text: String,
    pub(super) refused: Option<String>,
}

/// A note above the text, with [`Action::OpenNote`] and [`Action::RemoveNote`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptNote {
    pub part: Part,
    pub passage: Option<Passage>,
    pub place: String,
    pub words: String,
    pub standing: NoteStanding,
}

impl KeptNote {
    /// What the row adds to its place and words. Empty for the reader's own kept note.
    #[must_use]
    pub fn says(&self) -> String {
        match &self.standing {
            NoteStanding::Kept { by: None } => String::new(),
            NoteStanding::Kept { by: Some(name) } => format!("{name} wrote it"),
            NoteStanding::Keeping => "Keeping it…".to_string(),
            NoteStanding::NotKept { reason } => format!("Not kept. {reason}"),
            NoteStanding::Private => "Only here. It does not go with your answer.".to_string(),
        }
    }

    /// Whether the reader can take it away: a note of somebody else is theirs.
    #[must_use]
    pub const fn removable(&self) -> bool {
        !matches!(
            self.standing,
            NoteStanding::Kept { by: Some(_) } | NoteStanding::Keeping
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoteStanding {
    /// The daemon has it, and it goes with any answer. `by` is absent for the reader's own.
    Kept {
        by: Option<String>,
    },
    Keeping,
    NotKept {
        reason: String,
    },
    /// In this window alone.
    Private,
}

/// The card with the questions of a decision, which stands in the thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionsCard {
    pub decision: DecisionId,
    /// `2 of 3 answered`.
    pub answered: String,
    pub rows: Vec<QuestionRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionRow {
    pub id: String,
    pub text: String,
    pub control: QuestionControl,
    /// What it is answered with. Empty when nobody said anything.
    pub answer: String,
    /// `Required`, `Assumed`, or nothing.
    pub says: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionControl {
    Text,
    /// The values, each one its own answer.
    Choice(Vec<String>),
    /// Answered with `true` and `false`, shown as `Yes` and `No`.
    YesOrNo,
}

impl RunWindow {
    // Reading decisions.

    /// Reads every open decision the reader can answer, those whose last read is still on its
    /// way once more after it.
    pub(super) fn read_decisions(&mut self) -> Reaction {
        let open = self.open_decisions();
        let signing = self.being_signed().cloned();
        let held = self.desks.keys();
        let closed = held.filter(|id| !open.contains(id) && signing.as_ref() != Some(*id));
        for decision in closed.cloned().collect::<Vec<_>>() {
            if let Some(desk) = self.desks.remove(&decision) {
                self.notes_outlive(decision, desk.keeping);
            }
        }
        if !self.open {
            return Reaction::default();
        }
        let mut reaction = Reaction::default();
        for decision in open {
            if self.may_answer(&decision) {
                reaction = reaction.and(self.read_decision(&decision));
            }
        }
        reaction
    }

    /// Reads the decisions the reader turns out to be able to answer and nobody read.
    pub(super) fn read_unread_decisions(&mut self) -> Reaction {
        let mut reaction = Reaction::default();
        for decision in self.open_decisions() {
            let unread = self.desks.get(&decision).is_none_or(|desk| {
                desk.view.is_none() && desk.reading == Reading::Idle && desk.unread.is_none()
            });
            if self.open && unread && self.may_answer(&decision) {
                reaction = reaction.and(self.read_decision(&decision));
            }
        }
        reaction
    }

    pub(super) fn open_decisions(&self) -> Vec<DecisionId> {
        let decisions = self.run.iter().flat_map(|run| &run.decisions);
        let open = decisions.filter(|decision| decision.open);
        open.map(|decision| decision.id.clone()).collect()
    }

    fn read_decision(&mut self, decision: &DecisionId) -> Reaction {
        let ticket = self.ticket();
        let desk = self.desks.entry(decision.clone()).or_default();
        if !desk.reading.ask() {
            return Reaction::default();
        }
        desk.asked = Some(ticket);
        Reaction::send(Call::ReadDecision(ticket, self.plain_read(decision)))
    }

    fn plain_read(&self, decision: &DecisionId) -> DecisionGetParams {
        DecisionGetParams {
            run_id: self.id.clone(),
            decision_id: decision.clone(),
            text: None,
            notes: Vec::new(),
        }
    }

    /// A decision as it is. An answer to a read nobody waits for changes nothing.
    pub fn decision_read(
        &mut self,
        ticket: Ticket,
        view: DecisionView,
        now: Timestamp,
    ) -> Reaction {
        let decision = view.id.clone();
        let again = self.asked_again.take_if(|(asked, _)| *asked == ticket);
        if let Some((_, option)) = again {
            self.desk(&decision).view = Some(view);
            return self.withheld_read(&option, now);
        }
        if self.confirmation_waits_for(ticket) {
            self.desk(&decision).view = Some(view.clone());
            self.confirmation_read(view, now);
            return self.mark_what_the_box_shows();
        }
        let desk = self.desk(&decision);
        if desk.asked != Some(ticket) {
            return Reaction::default();
        }
        let next = desk.reading.done();
        desk.asked = None;
        desk.unread = None;
        desk.view = Some(view);
        self.the_offer_may_have_changed(&decision);
        let mut reaction = self.mark_what_the_box_shows();
        if next {
            // `done` left the next read in flight.
            self.desk(&decision).reading = Reading::Idle;
            reaction = reaction.and(self.read_decision(&decision));
        }
        reaction
    }

    pub fn decision_unread(&mut self, ticket: Ticket, error: ProtocolError) -> Reaction {
        let again = self.asked_again.take_if(|(asked, _)| *asked == ticket);
        if again.is_some() {
            self.done = vec![TonedLine::bad(error.fix)];
            return Reaction::default();
        }
        if self.confirmation_waits_for(ticket) {
            self.confirmation_unread(error);
            return Reaction::default();
        }
        let asked = (self.desks.iter()).find(|(_, desk)| desk.asked == Some(ticket));
        let Some(decision) = asked.map(|(id, _)| id.clone()) else {
            return Reaction::default();
        };
        let desk = self.desk(&decision);
        let next = desk.reading.done();
        desk.reading = Reading::Idle;
        desk.asked = None;
        desk.unread = Some(error);
        if next {
            return self.read_decision(&decision);
        }
        Reaction::default()
    }

    pub(super) fn desk(&mut self, decision: &DecisionId) -> &mut Desk {
        self.desks.entry(decision.clone()).or_default()
    }

    // What the box shows of it.

    /// The lines between the question and the options.
    pub(super) fn decision_details(
        &self,
        run: &RunView,
        decision: &DecisionId,
        now: Timestamp,
    ) -> Vec<TonedLine> {
        let mut lines = Vec::new();
        let entry = self.entries().iter().find_map(|entry| match &entry.body {
            ThreadEntryBody::Decision {
                decision: at,
                detail,
                state,
                ..
            } if at == decision => Some((detail, state)),
            _ => None,
        });
        if let Some((detail, _)) = entry.filter(|(detail, _)| !detail.is_empty()) {
            lines.push(TonedLine::plain(detail));
        }
        let Some(desk) = self.desks.get(decision) else {
            return lines;
        };
        if let Some(view) = &desk.view {
            lines.extend(recommended(view));
            lines.extend(desk.answered_lines());
            lines.extend(look_first(view));
            lines.extend(match view.kind {
                DecisionKind::Failure => failure_lines(view, run),
                DecisionKind::Scope | DecisionKind::Contest => budget_risk(view, run),
                _ => Vec::new(),
            });
        } else if let Some(error) = &desk.unread {
            lines.push(TonedLine::bad(format!(
                "Could not read what it offers. {}",
                error.fix
            )));
        } else {
            lines.push(TonedLine::plain("Reading what it offers…"));
        }
        if let Some((
            _,
            DecisionState::Open {
                deadline: Some(due),
            },
        )) = entry
        {
            lines.push(Self::deadline_says(due, now));
        }
        lines
    }

    pub(super) fn option_buttons(
        &self,
        decision: &DecisionId,
        written: bool,
        asks: bool,
    ) -> Vec<Button> {
        let view = self.desks.get(decision).and_then(|desk| desk.view.as_ref());
        let Some(view) = view else {
            return Vec::new();
        };
        let main = main_option(&view.menu, written).filter(|_| !asks);
        let options = view.menu.iter().map(|entry| {
            let words = option_words(&entry.option, entry.label.as_deref());
            let carries = written && entry.to_node.is_some();
            let to = entry.to_node.as_ref().or_else(|| entry.next_nodes.first());
            Button {
                press: Press::Option(entry.option.clone()),
                label: if carries {
                    format!("{words} with this note")
                } else {
                    words
                },
                to: to.map(ToString::to_string),
                main: main == Some(&entry.option),
                recommended: entry.recommended,
                off: (!entry.offered).then(|| {
                    let reason = entry.not_offered_reason.clone();
                    reason.unwrap_or_else(|| "It is not available.".to_string())
                }),
            }
        });
        options.collect()
    }

    pub(super) fn amount_field(&self, decision: &DecisionId) -> Option<AmountField> {
        let desk = self.desks.get(decision)?;
        let grant = desk
            .view
            .as_ref()?
            .menu
            .iter()
            .find_map(|entry| entry.grant.as_ref())?;
        Some(AmountField {
            label: "Amount to add",
            text: desk.amount.clone().unwrap_or_else(|| grant.amount.clone()),
            proposed: grant.amount.clone(),
        })
    }

    // Questions.

    /// The questions of `decision` with what they are answered with, for its card in the thread.
    #[must_use]
    pub fn questions(&self, decision: &DecisionId) -> Option<QuestionsCard> {
        let desk = self.desks.get(decision)?;
        let answered = desk.answered_lines().into_iter().next()?.text;
        let rows = desk.questions().iter().map(|asked| {
            let answer = desk.answer(asked);
            QuestionRow {
                id: asked.id.to_string(),
                text: asked.text.clone(),
                control: match asked.kind {
                    QuestionType::Text => QuestionControl::Text,
                    QuestionType::Choice => QuestionControl::Choice(asked.values.clone()),
                    QuestionType::Bool => QuestionControl::YesOrNo,
                },
                says: match &answer {
                    Answer::Assumed(_) => "Assumed",
                    Answer::Missing if asked.required => "Required",
                    _ => "",
                },
                answer: (answer.words())
                    .map(|words| shown_answer(asked, &words))
                    .unwrap_or_default(),
            }
        });
        Some(QuestionsCard {
            decision: decision.clone(),
            answered,
            rows: rows.collect(),
        })
    }

    pub(super) fn answer_question(
        &mut self,
        decision: &DecisionId,
        question: String,
        answer: Option<String>,
    ) -> Reaction {
        self.leave_the_confirmation_of(decision);
        if let Some(desk) = self.desks.get_mut(decision) {
            match answer.filter(|words| !words.trim().is_empty()) {
                Some(words) => desk.answers.insert(question, words),
                None => desk.answers.remove(&question),
            };
        }
        Reaction::default()
    }

    // Places.

    /// The places of what `decision` shows, with the ones the reader opened.
    #[must_use]
    pub fn places(&self, decision: &DecisionId) -> Vec<Place> {
        self.desks
            .get(decision)
            .map(Desk::places)
            .unwrap_or_default()
    }

    /// The places the reader opened before, on this screen or on another.
    pub fn opened_places(&mut self, decision: &DecisionId, places: Vec<String>) {
        self.desk(decision).opened.extend(places);
    }

    /// A place of the evidence is open: every decision that shows it takes note.
    pub(super) fn opened(&mut self, part: &Part) -> Reaction {
        let place = place_of(part);
        let decisions: Vec<DecisionId> = self.answerable().into_iter().cloned().collect();
        let mut reaction = Reaction::default();
        for decision in decisions {
            reaction = reaction.and(self.mark_opened(&decision, &place));
        }
        reaction
    }

    /// What the thread shows of the decision in the box counts as opened: the whole of it, and
    /// its questions.
    pub(super) fn mark_what_the_box_shows(&mut self) -> Reaction {
        let Some(decision) = self.decision_in_the_box().filter(|_| self.open).cloned() else {
            return Reaction::default();
        };
        let overview = self.mark_opened(&decision, "overview");
        overview.and(self.mark_opened(&decision, "questions"))
    }

    fn mark_opened(&mut self, decision: &DecisionId, place: &str) -> Reaction {
        let desk = self.desk(decision);
        let unopened = desk.unopened().iter().any(|held| held.id == place);
        if !unopened {
            return Reaction::default();
        }
        desk.opened.insert(place.to_string());
        Reaction::send(Call::MarkOpened(DecisionMarkOpenedParams {
            run_id: self.id.clone(),
            decision_id: decision.clone(),
            place: place.to_string(),
            delegated_actor: None,
        }))
    }

    // Notes.

    /// The notes above the text: the kept ones, then those on their way or refused, then the
    /// private ones.
    pub(super) fn kept_notes(&self, decision: &DecisionId) -> Vec<KeptNote> {
        let Some(desk) = self.desks.get(decision) else {
            return Vec::new();
        };
        let row = |part: &Part, passage, words: &str, standing| KeptNote {
            part: part.clone(),
            passage,
            place: place_label(part, passage),
            words: words.to_string(),
            standing,
        };
        let held = desk.view.iter().flat_map(|view| &view.notes);
        let kept = held
            .filter(|note| {
                note.state == NoteState::Pending || note.state == NoteState::WaitingForTask
            })
            .map(|note| {
                let by = (!self.is_the_reader(&note.author)).then(|| note.author.clone());
                row(
                    &note.part,
                    note.passage,
                    &note.text,
                    NoteStanding::Kept { by },
                )
            });
        let keeping = desk.keeping.iter().map(|note| {
            let standing = match &note.refused {
                Some(reason) => NoteStanding::NotKept {
                    reason: reason.clone(),
                },
                None => NoteStanding::Keeping,
            };
            row(&note.quoted.part, note.quoted.passage, &note.text, standing)
        });
        let aside = self
            .aside(decision)
            .iter()
            .map(|(quoted, text)| row(&quoted.part, quoted.passage, text, NoteStanding::Private));
        kept.chain(keeping).chain(aside).collect()
    }

    /// The notes of `decision` only this window has.
    pub(super) fn aside(&self, decision: &DecisionId) -> &[(Quoted, String)] {
        let at = AddresseeKind::Decision {
            decision: decision.clone(),
        };
        self.draft(&at).map_or(&[], |draft| draft.aside.as_slice())
    }

    /// The daemon names nobody on this machine's own socket.
    fn is_the_reader(&self, author: &str) -> bool {
        match &self.reader.name {
            Some(name) => author == name,
            None => matches!(author, "" | "local" | "person"),
        }
    }

    pub(super) fn keep_note(&mut self) -> Reaction {
        if self.confirming.is_some() || self.link != Link::Online {
            return Reaction::default();
        }
        let Some(decision) = self.decision_in_the_box().cloned() else {
            return Reaction::default();
        };
        let ticket = self.ticket();
        let Some(draft) = self.draft_in_the_box() else {
            return Reaction::default();
        };
        if draft.text.trim().is_empty() {
            return Reaction::default();
        }
        let Some(quoted) = draft.quote.take() else {
            return Reaction::default();
        };
        let text = std::mem::take(&mut draft.text).trim().to_string();
        let to = draft.name.clone();
        let call = self.note_call(ticket, &decision, &quoted.part, quoted.passage, &text);
        self.desk(&decision).keeping.push(Keeping {
            ticket,
            to,
            quoted,
            text,
            refused: None,
        });
        Reaction::send(call).and(Reaction::focus(Focus::Text))
    }

    fn note_call(
        &self,
        ticket: Ticket,
        decision: &DecisionId,
        part: &Part,
        passage: Option<Passage>,
        text: &str,
    ) -> Call {
        Call::KeepNote(
            ticket,
            DecisionNoteParams {
                run_id: self.id.clone(),
                decision_id: decision.clone(),
                part: part.clone(),
                passage,
                text: text.to_string(),
                delegated_actor: None,
            },
        )
    }

    /// The daemon has the note, or let go of it.
    pub fn note_kept(&mut self, ticket: Ticket, view: DecisionView) -> Reaction {
        self.settle(ticket);
        if let Some(desk) = self.desks.get_mut(&view.id) {
            desk.keeping.retain(|note| note.ticket != ticket);
            desk.view = Some(view);
        }
        Reaction::default()
    }

    /// The daemon did not keep it. Its words stay, with why.
    pub fn note_refused(&mut self, ticket: Ticket, error: &ProtocolError) -> Reaction {
        let mut notes = self.desks.values_mut().flat_map(|desk| &mut desk.keeping);
        if let Some(note) = notes.find(|note| note.ticket == ticket) {
            note.refused = Some(error.fix.clone());
        } else if self.is_outgoing(ticket) {
            return self.message_refused(ticket, error);
        } else {
            self.done = vec![TonedLine::bad(format!(
                "The note is still there. {}",
                error.fix
            ))];
        }
        Reaction::default()
    }

    /// Puts a note back in the box to be written on. A kept one stays kept until its new words
    /// take its place.
    pub(super) fn open_note(&mut self, part: &Part, passage: Option<Passage>) -> Reaction {
        let Some(decision) = self.decision_in_the_box().cloned() else {
            return Reaction::default();
        };
        let at = |quoted: &Quoted| quoted.part == *part && quoted.passage == passage;
        if self.aside(&decision).iter().any(|(quoted, _)| at(quoted)) {
            // Quoting its place brings its words back.
            let held = self.aside(&decision).iter().find(|(quoted, _)| at(quoted));
            return match held.map(|(quoted, _)| quoted.clone()) {
                Some(quoted) => self.quote(quoted),
                None => Reaction::default(),
            };
        }
        let desk = self.desk(&decision);
        let refused = |note: &Keeping| note.refused.is_some() && at(&note.quoted);
        let (quoted, words) = if let Some(index) = desk.keeping.iter().position(refused) {
            let note = desk.keeping.remove(index);
            (note.quoted, note.text)
        } else {
            let notes = desk.view.iter().flat_map(|view| &view.notes);
            let mut notes = notes.filter(|note| note.part == *part && note.passage == passage);
            let Some(note) = notes.next() else {
                return Reaction::default();
            };
            let quoted = Quoted {
                part: note.part.clone(),
                passage: note.passage,
                document: None,
                removed: false,
                words: (note.quoted_lines.first())
                    .map(|(_, line)| line.clone())
                    .unwrap_or_default(),
            };
            (quoted, note.text.clone())
        };
        let reaction = self.quote(quoted);
        if let Some(draft) = self.draft_in_the_box() {
            draft.append(&words);
        }
        reaction
    }

    pub(super) fn remove_note(&mut self, part: &Part, passage: Option<Passage>) -> Reaction {
        let Some(decision) = self.decision_in_the_box().cloned() else {
            return Reaction::default();
        };
        let notes = self.kept_notes(&decision);
        let mut here = notes
            .iter()
            .filter(|note| note.part == *part && note.passage == passage && note.removable());
        let Some(note) = here.next() else {
            return Reaction::default();
        };
        match note.standing {
            NoteStanding::Kept { .. } if self.link == Link::Online => {
                let ticket = self.ticket();
                Reaction::send(self.note_call(ticket, &decision, part, passage, ""))
            }
            NoteStanding::NotKept { .. } => {
                let desk = self.desk(&decision);
                desk.keeping.retain(|note| {
                    note.refused.is_none()
                        || note.quoted.part != *part
                        || note.quoted.passage != passage
                });
                Reaction::default()
            }
            NoteStanding::Private => {
                let at = AddresseeKind::Decision { decision };
                if let Some(draft) = self.drafts.get_mut(&writing::key(&at)) {
                    draft
                        .aside
                        .retain(|(quoted, _)| quoted.part != *part || quoted.passage != passage);
                }
                Reaction::default()
            }
            _ => Reaction::default(),
        }
    }
}

/// The option the box's own key presses. With words it is the one that sends work back, since it
/// is the one an agent reads them in; without, the one that goes forward. Among several, the
/// recommended one, else the first of the menu.
fn main_option(menu: &[DecisionMenuEntry], written: bool) -> Option<&OptionId> {
    let first = |back: bool| {
        let offered = || {
            let entries = menu.iter().filter(|entry| entry.offered);
            entries.filter(move |entry| entry.to_node.is_some() == back)
        };
        let recommended = offered().find(|entry| entry.recommended);
        recommended.or_else(|| offered().next())
    };
    let entry = first(written).or_else(|| first(!written))?;
    Some(&entry.option)
}

fn recommended(view: &DecisionView) -> Option<TonedLine> {
    let advice = view.recommendation.as_ref()?;
    let entry = view.menu.iter().find(|entry| entry.option == advice.option);
    let label = entry.and_then(|entry| entry.label.as_deref());
    let reason = match advice.reason.trim() {
        "" => String::new(),
        reason => format!(": {reason}"),
    };
    Some(TonedLine::plain(format!(
        "{} recommends {}{reason}",
        advice.by,
        option_words(&advice.option, label)
    )))
}

pub(super) fn open_major_findings(view: &DecisionView) -> impl Iterator<Item = &FindingView> {
    use yunta_domain::document::FindingSeverity::{Blocking, Major};
    let open = view.findings.iter().filter(|finding| !finding.settled);
    open.filter(|finding| matches!(finding.severity, Major | Blocking))
}

/// How much of what the decision shows deserves a look before the rest.
fn look_first(view: &DecisionView) -> Option<TonedLine> {
    let majors = open_major_findings(view).count();
    let tasks = view.plan.iter().flat_map(|plan| &plan.tasks);
    let unproven = tasks
        .filter(|task| task.unproven.is_some() || task.criteria.is_empty())
        .count();
    let mut look = Vec::new();
    if majors > 0 {
        let noun = counted(majors, "major finding", "major findings");
        look.push(format!("{majors} {noun}"));
    }
    if unproven > 0 {
        let noun = counted(unproven, "task without a proof", "tasks without a proof");
        look.push(format!("{unproven} {noun}"));
    }
    (!look.is_empty()).then(|| TonedLine::caution(format!("Look first: {}.", look.join(" and "))))
}

/// What a failure's options do, what stopped its launch, and what the configuration says that
/// the run does not have.
fn failure_lines(view: &DecisionView, run: &RunView) -> Vec<TonedLine> {
    let offers = |option: &str| (view.menu.iter()).any(|entry| entry.option.as_str() == option);
    let mut lines = Vec::new();
    if offers("retry") {
        lines.push(TonedLine::plain(if run.status == RunStatus::Stopped {
            RETRY_IS_RECORDED
        } else {
            RETRY_REPEATS
        }));
    }
    for issue in &view.launch_issues {
        lines.push(TonedLine::bad(format!("{} {}", issue.message, issue.fix)));
    }
    if offers("rebind") {
        lines.extend(view.config_drift.iter().flat_map(drift_lines));
    }
    lines
}

/// What the configuration says that differs from what the run froze, in the engine's words.
pub(super) fn drift_lines(drift: &ConfigDriftView) -> Vec<TonedLine> {
    let runners = drift.runners.iter().map(runner_change_line);
    std::iter::once(drift.heading.clone())
        .chain(runners)
        .chain(drift.kept.clone())
        .map(TonedLine::plain)
        .collect()
}

/// Whether the tasks that did not start may not fit in what the run has left, by what each one
/// that did start spent so far.
fn budget_risk(view: &DecisionView, run: &RunView) -> Vec<TonedLine> {
    let (Some(plan), Some(left)) = (&view.plan, run.available_tokens()) else {
        return Vec::new();
    };
    let work = run.sessions.iter().filter(|held| held.node == view.node);
    let work = work.filter_map(|held| held.accounting.as_ref());
    let work = work.filter_map(|spent| Some((spent.task.as_ref()?, spent.tokens.weighted_tokens)));
    let (mut started, mut spent) = (BTreeSet::new(), 0_u64);
    for (task, tokens) in work {
        started.insert(task);
        spent = spent.saturating_add(tokens);
    }
    let waiting = plan.tasks.len().saturating_sub(started.len()) as u64;
    if started.is_empty() || waiting == 0 {
        return Vec::new();
    }
    let estimate = spent.saturating_mul(waiting).div_ceil(started.len() as u64);
    if estimate <= left {
        return Vec::new();
    }
    let grouped = yunta_domain::grant::grouped;
    vec![TonedLine::caution(format!(
        "{} weighted tokens left. At the current average, the tasks that did not start may use {}.",
        grouped(left),
        grouped(estimate)
    ))]
}
