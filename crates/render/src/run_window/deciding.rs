//! What an open decision puts in the box above its options, and what the reader has for it: the
//! answers to its questions, the notes on its places and which of them they opened.
//!
//! Every open decision the reader can answer is read when the run moves, not only the one in the
//! box: the card with the questions stands in the thread, and an answer must be ready to sign
//! when a person turns to it.

use yunta_domain::document::{parse_bool_answer, Passage, QuestionItem, QuestionType};
use yunta_protocol::methods::{DecisionGetParams, DecisionResolveParams};
use yunta_protocol::thread::DecisionState;
use yunta_protocol::views::{
    ConfigDriftView, DecisionMenuEntry, DecisionView, FindingView, NoteState, NoteView,
};

use super::confirming::Went;
use super::writing::{
    addressed, inner, key, place_label, AmountField, Button, Press, Quoted, Unsent, READING_OPTIONS,
};
use super::*;
use crate::plan::runner_change_line;

/// What a question says while nothing goes out without its answer.
const REQUIRED: &str = "Required";
/// What it says while its answer is the agent's.
const ASSUMED: &str = "Assumed";
/// What a grant is called while its amount is the one a person wrote and the daemon has not read.
const GRANT_AS_WRITTEN: &str = "Grant this amount";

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
    /// The same answers in one text, each under its question. It is written as they answer,
    /// because the daemon stops listing a decision that closed.
    unsent: Option<Unsent>,
    /// The amount as the person left it. `None` holds what the engine proposes.
    pub(super) amount: Option<String>,
    opened: OpenedPlaces,
    keeping: Vec<Keeping>,
    /// The notes sent to be kept or removed that the daemon did not answer. Each one moves the run.
    notes_sent: Vec<Ticket>,
    /// The last answer that went, while nobody knows what became of it.
    pub(super) went: Option<Went>,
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

    /// `2 of 3 answered`, when it asks anything.
    fn answered(&self) -> Option<String> {
        let questions = self.questions();
        let has_answer = |asked: &&QuestionItem| self.answer(asked) != Answer::Missing;
        let answered = questions.iter().filter(has_answer).count();
        (!questions.is_empty()).then(|| format!("{answered} of {} answered", questions.len()))
    }

    /// How many of its questions are answered, and the texts of the required ones that are not.
    /// Empty for a single question: the box has it as its heading.
    fn answered_lines(&self) -> Vec<TonedLine> {
        if self.questions().len() < 2 {
            return Vec::new();
        }
        let required = self.missing().into_iter();
        let required = required.map(|asked| format!("Required: {}", asked.text));
        let answered = self.answered().map(TonedLine::plain);
        answered
            .into_iter()
            .chain(required.map(TonedLine::caution))
            .collect()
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

    fn answers_of_the_person(&self) -> String {
        let answered = self.questions().iter().filter_map(|asked| {
            let words = self.answers.get(asked.id.as_str())?;
            Some(format!("> {}\n{}", asked.text, shown_answer(asked, words)))
        });
        answered.collect::<Vec<_>>().join("\n")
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
            for step in &plan.steps {
                places.push(place(format!("step:{}", step.id), step.title.clone()));
            }
        }
        for path in view.diff_files.keys() {
            places.push(place(format!("file:{path}"), path.clone()));
        }
        if let Some(plan) = &view.plan {
            for (id, label, held) in [
                ("choices", "Choices made for you", !plan.choices.is_empty()),
                ("left_out", "Left out", !plan.limits.left_out.is_empty()),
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

    /// Whether `answer` has the questions answered as they are now.
    fn answers_went_with(&self, answer: &DecisionResolveParams) -> bool {
        self.answers.iter().all(|(question, words)| {
            let words = words.as_str();
            match answer.answers.get(question) {
                Some(serde_json::Value::Bool(yes)) => parse_bool_answer(words) == Some(*yes),
                Some(went) => went.as_str() == Some(words),
                None => false,
            }
        })
    }

    /// The decision as the daemon has it, unless a later one is here: reads and kept notes are
    /// answered in any order. A note it holds is no longer on its way, whatever happened to the
    /// answer.
    fn shows(&mut self, view: DecisionView) {
        let later = |held: &DecisionView| held.revision > view.revision;
        if self.view.as_ref().is_some_and(later) {
            return;
        }
        self.keeping.retain(|note| {
            let mut held = view.notes.iter().filter(|held| held.mine);
            !held.any(|held| {
                held.part == note.quoted.part
                    && held.passage == note.quoted.passage
                    && held.text == note.text
            })
        });
        self.view = Some(view);
    }

    /// The notes the daemon did not keep.
    pub(super) fn notes_refused(&self) -> usize {
        let refused = |note: &&Keeping| note.refused.is_some();
        self.keeping.iter().filter(refused).count()
    }

    pub(super) fn has_notes_on_their_way(&self) -> bool {
        !self.notes_sent.is_empty()
    }

    /// Nobody knows whether the notes on their way arrived.
    pub(super) fn notes_are_lost(&mut self, why: &str) {
        self.notes_sent.clear();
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

fn place_of(part: &Part) -> String {
    match inner(part) {
        Part::Step { step }
        | Part::Change { step, .. }
        | Part::Proof { step }
        | Part::ProofFile { step, .. } => format!("step:{step}"),
        Part::ChangedFile { path } => format!("file:{path}"),
        Part::Choices | Part::Choice { .. } => "choices".to_string(),
        Part::LeftOut => "left_out".to_string(),
        Part::Risks => "risks".to_string(),
        Part::Findings | Part::Finding { .. } => "findings".to_string(),
        _ => "overview".to_string(),
    }
}

/// A note on its way to the daemon, or one it did not keep.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Keeping {
    pub(super) ticket: Ticket,
    /// The decision it is for, as the line under a message says it: `Answer approve-plan`.
    pub(super) addressed: String,
    pub(super) quoted: Quoted,
    pub(super) text: String,
    pub(super) refused: Option<String>,
}

impl Keeping {
    /// Whether `note` is the row of this one, which the daemon did not keep.
    fn is(&self, note: &KeptNote) -> bool {
        self.refused.is_some() && note.is_on(&self.quoted) && self.text == note.words
    }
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
    fn is_on(&self, quoted: &Quoted) -> bool {
        quoted.is_at(&self.part, self.passage)
    }

    /// What the row adds to its place and words. Empty for the reader's own note that goes.
    #[must_use]
    pub fn says(&self) -> String {
        match &self.standing {
            NoteStanding::Kept { by: None } | NoteStanding::Marked => String::new(),
            NoteStanding::Kept { by: Some(name) } => written_by(name),
            NoteStanding::Keeping => "Keeping it…".to_string(),
            NoteStanding::NotKept { reason } => format!("Not kept. {reason}"),
            NoteStanding::Private => "Only here. It does not go with your answer.".to_string(),
        }
    }

    /// Whether the reader can open it or take it away: a note of somebody else is theirs.
    #[must_use]
    pub const fn editable(&self) -> bool {
        !matches!(
            self.standing,
            NoteStanding::Kept { by: Some(_) } | NoteStanding::Keeping
        )
    }
}

/// Whose a note is, when it is not the reader's own.
pub(super) fn written_by(name: &str) -> String {
    format!("{name} wrote it")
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
    /// Left with a link of a plan's card. It is in this window, and goes with any answer.
    Marked,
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

impl QuestionRow {
    #[must_use]
    pub fn is_missing(&self) -> bool {
        self.says == REQUIRED
    }

    #[must_use]
    pub fn is_assumed(&self) -> bool {
        self.says == ASSUMED
    }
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
        let held = self.desks.keys();
        let closed = held.filter(|id| !open.contains(id) && !self.waits_for_its_end(id));
        for decision in closed.cloned().collect::<Vec<_>>() {
            let to = AddresseeKind::Decision {
                decision: decision.clone(),
            };
            self.the_desk_closes(&decision, None, self.why_nobody_got_it(&to));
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

    /// The decision is over for this window. Its answers and its notes that did not go with
    /// `answer` become messages that did not arrive.
    fn the_desk_closes(
        &mut self,
        decision: &DecisionId,
        answer: Option<&DecisionResolveParams>,
        reason: &str,
    ) {
        let Some(desk) = self.desks.remove(decision) else {
            return;
        };
        let went = answer.is_some_and(|answer| desk.answers_went_with(answer));
        self.notes_outlive(decision.clone(), desk.keeping);
        if let Some(unsent) = desk.unsent.filter(|_| !went) {
            let to = AddresseeKind::Decision {
                decision: decision.clone(),
            };
            self.did_not_go(key(&to), unsent, reason);
        }
    }

    /// The same, with what the box holds for it.
    pub(super) fn the_decision_is_over(
        &mut self,
        decision: &DecisionId,
        answer: Option<&DecisionResolveParams>,
        reason: &str,
    ) {
        let to = key(&AddresseeKind::Decision {
            decision: decision.clone(),
        });
        self.chosen.take_if(|chosen| *chosen == to);
        if let Some(mut draft) = self.drafts.remove(&to) {
            if let Some(answer) = answer {
                draft.let_go_of(answer);
            }
            self.stays_unsent(to, draft, reason);
        }
        self.the_desk_closes(decision, answer, reason);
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
            self.desk(&decision).shows(view);
            return self.withheld_read(&option, now);
        }
        if self.confirmation_waits_for(ticket) {
            self.desk(&decision).shows(view.clone());
            let reads = self.confirmation_read(view, now);
            return reads.and(self.the_box_shows());
        }
        let desk = self.desk(&decision);
        if desk.asked != Some(ticket) {
            return Reaction::default();
        }
        let next = desk.reading.done();
        desk.asked = None;
        desk.unread = None;
        desk.shows(view);
        self.the_offer_may_have_changed(&decision);
        let mut reaction = self.the_box_shows();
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
            self.confirmation_unread(&error);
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

    /// The lines between the question and the options: the daemon's, which every client reads in
    /// the thread, then what only somebody about to answer needs.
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
                caution,
                state,
                ..
            } if at == decision => Some((detail, caution, state)),
            _ => None,
        });
        if let Some((detail, caution, _)) = entry {
            if !detail.is_empty() {
                lines.push(TonedLine::plain(detail));
            }
            lines.extend(caution.as_ref().map(TonedLine::caution));
        }
        let Some(desk) = self.desks.get(decision) else {
            return lines;
        };
        if let Some(view) = &desk.view {
            lines.extend(desk.answered_lines());
            lines.extend(match view.kind {
                DecisionKind::Failure => view.config_drift.iter().flat_map(drift_lines).collect(),
                DecisionKind::Scope | DecisionKind::Contest => budget_risk(view, run),
                _ => Vec::new(),
            });
        } else if let Some(error) = &desk.unread {
            lines.push(TonedLine::bad(unread_says("what it offers", error)));
        } else {
            lines.push(TonedLine::plain(READING_OPTIONS));
        }
        if let Some((
            ..,
            DecisionState::Open {
                deadline: Some(due),
            },
        )) = entry
        {
            lines.push(Self::deadline_says(due, now));
        }
        lines
    }

    /// The menu names first what goes forward, and it stands last.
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
        let options = view.menu.iter().rev().flat_map(|entry| {
            let words = self.name_of(decision, entry);
            let carries = written && entry.to_node.is_some();
            let option = Button {
                press: Press::Option(entry.option.clone()),
                label: if carries {
                    format!("{words} with this note")
                } else {
                    words
                },
                to: leads_to(view, entry).map(ToString::to_string),
                main: main == Some(&entry.option),
                recommended: entry.recommended,
                off: (!entry.offered).then(|| {
                    let reason = entry.not_offered_reason.clone();
                    reason.unwrap_or_else(|| "It is not available.".to_string())
                }),
                model: None,
            };
            if entry.option.as_str() == RETRY {
                self.ways_on(option)
            } else {
                vec![option]
            }
        });
        options.collect()
    }

    /// What `entry` is called. A grant names the amount that the daemon proposes, so it names none
    /// while the field holds another one.
    pub(super) fn name_of(&self, decision: &DecisionId, entry: &DecisionMenuEntry) -> String {
        let field = self
            .amount_field(decision)
            .filter(|_| entry.grant.is_some());
        let written = field.map(|field| field.text.trim().to_string());
        match written.filter(|text| !text.is_empty() && !proposes(entry, text)) {
            Some(_) => GRANT_AS_WRITTEN.to_string(),
            None => entry.label.clone(),
        }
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

    #[must_use]
    pub fn questions(&self, decision: &DecisionId) -> Option<QuestionsCard> {
        let desk = self.desks.get(decision)?;
        let answered = desk.answered()?;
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
                    Answer::Assumed(_) => ASSUMED,
                    Answer::Missing if asked.required => REQUIRED,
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
        let whom = self.addressees().iter().find(
            |to| matches!(&to.to, AddresseeKind::Decision { decision: of } if of == decision),
        );
        let whom = whom.map(addressed);
        if let Some(desk) = self.desks.get_mut(decision) {
            match answer.filter(|words| !words.trim().is_empty()) {
                Some(words) => desk.answers.insert(question, words),
                None => desk.answers.remove(&question),
            };
            let text = desk.answers_of_the_person();
            desk.unsent = whom
                .filter(|_| !text.is_empty())
                .map(|addressed| Unsent { addressed, text });
        }
        Reaction::default()
    }

    // Places.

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
    pub(super) fn opened(&mut self, part: &Part, of: Option<&Digest>) -> Reaction {
        let place = place_of(part);
        let shows_it = |decision: &&DecisionId| self.is_about(decision, of);
        let decisions = self.answerable().into_iter().filter(shows_it);
        let decisions: Vec<DecisionId> = decisions.cloned().collect();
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

    /// The notes on what the decision in the box shows, for the evidence to put each on its place.
    /// Evidence `of` a plan that decision is not about has none.
    #[must_use]
    pub fn notes(&self, of: Option<&Digest>) -> Vec<KeptNote> {
        self.decision_in_the_box()
            .filter(|decision| self.is_about(decision, of))
            .map(|decision| self.kept_notes(decision))
            .unwrap_or_default()
    }

    /// The notes above the text: the kept ones, then those on their way or refused, then what the
    /// links of a plan's card left, then the private ones.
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
        let kept = self.notes_held(decision).map(|note| {
            let by = (!note.mine).then(|| note.author.clone());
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
        let here = |standing: NoteStanding| {
            move |(quoted, text): &(Quoted, String)| {
                row(&quoted.part, quoted.passage, text, standing.clone())
            }
        };
        let marked = self.marked(decision).iter();
        let marked = marked.map(here(NoteStanding::Marked));
        let aside = self.aside(decision).iter();
        let aside = aside.map(here(NoteStanding::Private));
        kept.chain(keeping).chain(marked).chain(aside).collect()
    }

    /// The notes the daemon keeps for the next answer to `decision`.
    pub(super) fn notes_held(&self, decision: &DecisionId) -> impl Iterator<Item = &NoteView> {
        let view = self.desks.get(decision).and_then(|desk| desk.view.as_ref());
        let notes = view.into_iter().flat_map(|view| &view.notes);
        notes.filter(|note| matches!(note.state, NoteState::Pending | NoteState::WaitingForTask))
    }

    /// What the links of a plan's card left for the answer to `decision`.
    fn marked(&self, decision: &DecisionId) -> &[(Quoted, String)] {
        let at = AddresseeKind::Decision {
            decision: decision.clone(),
        };
        self.draft(&at).map_or(&[], |draft| draft.marked.as_slice())
    }

    /// The notes of `decision` only this window has.
    pub(super) fn aside(&self, decision: &DecisionId) -> &[(Quoted, String)] {
        let at = AddresseeKind::Decision {
            decision: decision.clone(),
        };
        self.draft(&at).map_or(&[], |draft| draft.aside.as_slice())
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
        let addressed = draft.addressed.clone();
        let sends = self.send_note(ticket, &decision, &quoted.part, quoted.passage, &text);
        self.desk(&decision).keeping.push(Keeping {
            ticket,
            addressed,
            quoted,
            text,
            refused: None,
        });
        sends.and(Reaction::focus(Focus::Text))
    }

    fn send_note(
        &mut self,
        ticket: Ticket,
        decision: &DecisionId,
        part: &Part,
        passage: Option<Passage>,
        text: &str,
    ) -> Reaction {
        self.desk(decision).notes_sent.push(ticket);
        Reaction::send(Call::KeepNote(
            ticket,
            DecisionNoteParams {
                run_id: self.id.clone(),
                decision_id: decision.clone(),
                part: part.clone(),
                passage,
                text: text.to_string(),
                delegated_actor: None,
            },
        ))
    }

    /// The daemon has the note, or let go of it.
    pub fn note_kept(&mut self, ticket: Ticket, view: DecisionView) -> Reaction {
        self.settle(ticket);
        if let Some(desk) = self.desks.get_mut(&view.id) {
            desk.keeping.retain(|note| note.ticket != ticket);
            desk.shows(view);
        }
        self.note_answered(ticket)
    }

    /// An answer that waited for this note alone is read with it.
    fn note_answered(&mut self, ticket: Ticket) -> Reaction {
        for desk in self.desks.values_mut() {
            desk.notes_sent.retain(|sent| *sent != ticket);
        }
        self.read_once_the_notes_arrive()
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
        self.note_answered(ticket)
    }

    /// The decision in the box, while `note` is one of its rows. Several can stand on one place,
    /// each somebody else's or in another state, so a row acts for itself alone.
    fn decision_of(&self, note: &KeptNote) -> Option<DecisionId> {
        let decision = self.decision_in_the_box()?;
        let stands = self.kept_notes(decision).contains(note);
        stands.then(|| decision.clone())
    }

    /// Puts a note back in the box to be written on. A kept one stays kept until its new words
    /// take its place.
    pub(super) fn open_note(&mut self, note: &KeptNote) -> Reaction {
        let decision = self.decision_of(note).filter(|_| note.editable());
        let Some(decision) = decision else {
            return Reaction::default();
        };
        let (quoted, words) = match &note.standing {
            NoteStanding::Keeping => return Reaction::default(),
            // Quoting its place brings its words back.
            NoteStanding::Private => {
                let mut held = self.aside(&decision).iter();
                let held = held.find(|(quoted, _)| note.is_on(quoted)).cloned();
                return held.map_or_else(Reaction::default, |(quoted, _)| self.quote(quoted));
            }
            NoteStanding::Marked => {
                let mut held = self.marked(&decision).iter();
                let Some(held) = held.find(|(quoted, _)| note.is_on(quoted)).cloned() else {
                    return Reaction::default();
                };
                self.unmark(decision, note);
                held
            }
            NoteStanding::NotKept { .. } => {
                let desk = self.desk(&decision);
                let Some(at) = desk.keeping.iter().position(|held| held.is(note)) else {
                    return Reaction::default();
                };
                let held = desk.keeping.remove(at);
                (held.quoted, held.text)
            }
            NoteStanding::Kept { .. } => {
                let view = self
                    .desks
                    .get(&decision)
                    .and_then(|desk| desk.view.as_ref());
                let mut notes = view.into_iter().flat_map(|view| &view.notes);
                let Some(held) = notes.find(|held| {
                    held.mine
                        && held.part == note.part
                        && held.passage == note.passage
                        && held.text == note.words
                }) else {
                    return Reaction::default();
                };
                let quoted = Quoted {
                    part: held.part.clone(),
                    passage: held.passage,
                    document: None,
                    removed: false,
                    words: (held.quoted_lines.first())
                        .map(|(_, line)| line.clone())
                        .unwrap_or_default(),
                };
                (quoted, held.text.clone())
            }
        };
        let reaction = self.quote(quoted);
        if let Some(draft) = self.draft_in_the_box() {
            draft.append(&words);
        }
        reaction
    }

    pub(super) fn remove_note(&mut self, note: &KeptNote) -> Reaction {
        let decision = self.decision_of(note).filter(|_| note.editable());
        let Some(decision) = decision else {
            return Reaction::default();
        };
        match note.standing {
            NoteStanding::Kept { .. } if self.link == Link::Online => {
                let ticket = self.ticket();
                return self.send_note(ticket, &decision, &note.part, note.passage, "");
            }
            NoteStanding::NotKept { .. } => {
                self.desk(&decision).keeping.retain(|held| !held.is(note));
            }
            NoteStanding::Marked => self.unmark(decision, note),
            NoteStanding::Private => {
                let at = AddresseeKind::Decision { decision };
                if let Some(draft) = self.drafts.get_mut(&writing::key(&at)) {
                    draft.aside.retain(|(quoted, _)| !note.is_on(quoted));
                }
            }
            NoteStanding::Kept { .. } | NoteStanding::Keeping => {}
        }
        Reaction::default()
    }

    fn unmark(&mut self, decision: DecisionId, note: &KeptNote) {
        let at = AddresseeKind::Decision { decision };
        if let Some(draft) = self.drafts.get_mut(&key(&at)) {
            draft.unmark(&note.part, note.passage);
        }
    }
}

pub(super) fn proposes(entry: &DecisionMenuEntry, amount: &str) -> bool {
    (entry.grant.as_ref()).is_some_and(|grant| grant.amount == amount)
}

/// Whether `entry` starts the step the decision is about and no other, which the box says already.
/// A decision about the checks that failed before a step is not about that step.
pub(super) fn repeats_its_step(view: &DecisionView, entry: &DecisionMenuEntry) -> bool {
    let its_own = matches!(entry.next_nodes.as_slice(), [next] if *next == view.node);
    its_own && !view.about_the_checks
}

fn leads_to<'a>(view: &DecisionView, entry: &'a DecisionMenuEntry) -> Option<&'a NodePath> {
    let next = || entry.next_nodes.first();
    let next = next().filter(|_| !repeats_its_step(view, entry));
    entry.to_node.as_ref().or(next)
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

pub(super) fn open_major_findings(view: &DecisionView) -> impl Iterator<Item = &FindingView> {
    use yunta_domain::document::FindingSeverity::{Blocking, Major};
    let open = view.findings.iter().filter(|finding| !finding.settled);
    open.filter(|finding| matches!(finding.severity, Major | Blocking))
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
    let waiting = plan.steps.len().saturating_sub(started.len()) as u64;
    if started.is_empty() || waiting == 0 {
        return Vec::new();
    }
    let estimate = spent.saturating_mul(waiting).div_ceil(started.len() as u64);
    if estimate <= left {
        return Vec::new();
    }
    let grouped = yunta_domain::grant::grouped;
    vec![TonedLine::caution(format!(
        "{} weighted tokens left. At the current average, the steps that did not start may use {}.",
        grouped(left),
        grouped(estimate)
    ))]
}
