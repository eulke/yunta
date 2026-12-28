//! What the rows of the window are made of: the thread, the evidence and the side chat say
//! different things with the same few pieces, so a link, a line of code or a stretch of talk
//! looks and answers the same wherever it stands.
//!
//! A [`Piece`] holds the words it paints and nothing that changes with the clock: a row that is
//! equal to the one before keeps its height. What reads the clock (how long a step has worked,
//! when its agent was last heard) is read when it is painted.

use std::rc::Rc;

use gpui::SharedString;
use yunta_domain::document::{Part, Passage};
use yunta_domain::id::{DecisionId, RunId, SessionId, Timestamp};
use yunta_domain::plan::PlanPlace;
use yunta_domain::relay::Figure;
use yunta_protocol::thread::{ChangedFile, FactTone, StepState};
use yunta_protocol::views::FindingView;
use yunta_render::relay::Relay;
use yunta_render::run_window::{
    Action, ChatAct, KeptNote, LineTone, NoteStanding, QuestionRow, Quoted, Quoting, ToolRow,
    WaitingDecision,
};

use super::evidence::code::{reaching, CodeLine};
use super::plan::{AtPlace, OnPlan, PlanRow};
use super::record::Narrowed;
use super::roll::{Frame, Goes, Line, Row};
use super::text::{Spot, Words};
use crate::run_window::{CardPart, Evidence, Pointed, RecordSection, RunScreen};

/// Between two parts of a page of evidence: enough to tell where one ends.
pub(super) const SECTION: f32 = 18.;

/// Under the words of a card, before the line that parts them from what follows.
const BEFORE_A_RULE: f32 = 12.;

/// What a person can do with any place, also where nobody writes to the run.
pub(super) const ASKS: &str = "Ask about this";

/// What a press on a control does.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Does {
    Act(Action),
    /// Opens or closes a row.
    Turn {
        row: SharedString,
        open: bool,
    },
    Show(Evidence, Option<Pointed>),
    /// Shows another section of the record from its tab, which keeps the focus.
    Section(RecordSection),
    /// Points at a place of the evidence that is open, or lets it go.
    Point(Option<Pointed>),
    /// Brings an entry of the thread, and marks it for a moment.
    GoTo(SharedString),
    /// The same for a part of a plan's card.
    GoToPart(CardPart),
    /// Takes a part of a plan's card to the box, or to the side chat when it `asks`, with the
    /// words a person selected in the row `of`.
    Place {
        of: SharedString,
        place: Quoted,
        asks: bool,
    },
    /// Shows a screen of a plan in another case.
    ShowCase {
        entry: SharedString,
        block: SharedString,
        case: SharedString,
    },
    OpenRun(RunId),
    Browse(String),
    Copy(String),
    ReadAgain,
    EarlierEvents,
    VerifyReceipt,
    SaveReceipt(String),
    OpenInEditor(String),
    OpenWorkflow,
    CompareInHealth,
    Narrow(Narrowed),
    /// Goes to the list of who takes over from `runner`, in Settings, by the link `from`.
    ChooseWhoTakesOver {
        runner: String,
        from: SharedString,
    },
}

/// A stretch of the quiet line under a person's words.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Aside {
    Words(SharedString),
    Press { label: SharedString, does: Does },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Voice {
    /// What an agent says.
    Talk,
    /// The same, while it goes on.
    Writes,
    /// What a document says.
    Body,
    Strong,
    Soft,
    Caution,
    Bad,
}

/// How a row of a step stands, for its mark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mark {
    Working,
    Waiting,
    Done,
    Failed,
    Stopped,
    Quiet,
}

impl From<StepState> for Mark {
    fn from(state: StepState) -> Self {
        match state {
            StepState::Working => Self::Working,
            StepState::Waiting => Self::Waiting,
            StepState::Done => Self::Done,
            StepState::Failed => Self::Failed,
            StepState::Stopped => Self::Stopped,
        }
    }
}

impl From<LineTone> for Voice {
    fn from(tone: LineTone) -> Self {
        match tone {
            LineTone::Plain | LineTone::Good => Self::Body,
            LineTone::Caution => Self::Caution,
            LineTone::Bad => Self::Bad,
        }
    }
}

impl From<FactTone> for Mark {
    fn from(tone: FactTone) -> Self {
        match tone {
            FactTone::Neutral => Self::Quiet,
            FactTone::Good => Self::Done,
            FactTone::Bad => Self::Failed,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct StepLine {
    pub(super) label: SharedString,
    /// How it went, or who does it.
    pub(super) says: SharedString,
    pub(super) says_who: bool,
    /// Who worked in it, as somebody hears it, where another model came in and `says` leaves
    /// that out.
    pub(super) changed: Option<SharedString>,
    pub(super) state: StepState,
    pub(super) began: Timestamp,
    pub(super) ended: Option<Timestamp>,
    pub(super) open: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Title {
    pub(super) title: SharedString,
    pub(super) beside: SharedString,
    /// What the words beside the title open.
    pub(super) opens: Option<Does>,
    /// The link at the far end.
    pub(super) link: Option<(SharedString, Does)>,
}

/// The models of a figure, each with its mark, in a line that says more.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Who {
    pub(super) before: SharedString,
    /// What stands before is the title of what follows.
    pub(super) titles: bool,
    pub(super) figure: Figure,
    pub(super) after: SharedString,
    /// The whole of it, as somebody hears it.
    pub(super) heard: SharedString,
}

/// A name with its value, and what a press on the value does.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct NamedValue {
    pub(super) name: SharedString,
    pub(super) value: SharedString,
    pub(super) mono: bool,
    pub(super) opens: Option<Does>,
}

impl NamedValue {
    pub(super) fn new(name: impl Into<SharedString>, value: impl Into<SharedString>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
            mono: false,
            opens: None,
        }
    }

    pub(super) const fn mono(mut self) -> Self {
        self.mono = true;
        self
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Piece {
    // Words.
    /// A person's own words.
    Bubble {
        spot: Spot,
        /// The place they are about.
        place: Option<SharedString>,
        words: Words,
        /// Only the start shows.
        cut: bool,
        /// Of the side chat, which is quieter.
        quiet: bool,
    },
    /// The line under them.
    Under {
        tone: LineTone,
        says: Vec<Aside>,
    },
    Say {
        spot: Spot,
        words: Words,
        voice: Voice,
        /// The model that wrote them, after their end, when it is not the one a person picked.
        by: Option<SharedString>,
    },
    /// A stretch of what a command printed.
    Printed {
        spot: Spot,
        words: Words,
        first: bool,
        last: bool,
    },
    Heading(SharedString),
    /// One of several things listed under a heading.
    Item {
        words: SharedString,
        mono: bool,
    },
    Link {
        label: SharedString,
        does: Does,
    },
    /// Who answers, between what stands before and after it.
    Who(Box<Who>),
    Values(Vec<NamedValue>),
    Buttons(Vec<(SharedString, Does)>),
    /// Something that opens in place, by its own words.
    Fold {
        label: SharedString,
        open: bool,
    },
    /// The heading of a part of a card, with what stands beside it.
    Rule {
        heading: SharedString,
        beside: SharedString,
    },
    /// What somebody wrote about the place above it.
    Noted {
        words: SharedString,
        says: SharedString,
        tone: LineTone,
    },
    /// Air at the end of a column.
    End(f32),

    // The thread.
    Step(StepLine),
    Fact {
        mark: Mark,
        /// The start of `text` that names what it is about.
        name: SharedString,
        text: SharedString,
    },
    /// The checks while they run.
    Checking {
        name: SharedString,
        text: SharedString,
        since: Timestamp,
    },
    /// What a session is at, and when it was last heard.
    Live(SessionId),
    Call {
        call: Box<ToolRow>,
        open: bool,
    },
    /// Another model comes in here.
    Relay {
        relay: Rc<Relay>,
        open: bool,
    },

    // The rows of a card.
    Title(Box<Title>),
    /// A line of the card of a plan, or of what stands beside it.
    Plan(Box<PlanRow>),
    File(ChangedFile),
    Finding(FindingView),
    Waits(Box<WaitingDecision>),
    Question {
        decision: DecisionId,
        row: Box<QuestionRow>,
    },

    // The evidence.
    Code(CodeLine),
    /// The words of a change with no code, which a person points at as at one line of it.
    Told(Vec<CodeLine>),
    /// Lines of code that rest folded.
    Folded(SharedString),
    /// A line of a change side by side: as the base has it, and as the run left it.
    Split(Box<(Option<CodeLine>, Option<CodeLine>)>),
    Counts {
        added: usize,
        removed: usize,
        beside: SharedString,
    },
    Event {
        line: Rc<EventLine>,
        open: bool,
    },
    /// Whether a receipt holds. One nobody verified has no sign.
    Verdict {
        mark: Option<Mark>,
        words: SharedString,
    },
    Severity {
        severity: SharedString,
        bad: bool,
        beside: SharedString,
    },

    // The side chat.
    /// A line between two exchanges: where the run was from there on.
    Moment(SharedString),
    /// The model that answered where the one of the chat does not.
    By(SharedString),
    /// What the answer reads meanwhile.
    Reading(SharedString),
    /// What an answer is about, each one a way to it.
    Cites(Vec<(SharedString, Option<Does>)>),
}

impl Piece {
    /// Whether it has lines, which a person points at with the arrows.
    pub(super) fn has_lines(&self) -> bool {
        !self.lines().is_empty()
    }

    /// The lines a person can point at in it: both sides of a split one.
    pub(super) fn lines(&self) -> Vec<&CodeLine> {
        match self {
            Self::Code(line) => vec![line],
            Self::Split(sides) => [&sides.0, &sides.1].into_iter().flatten().collect(),
            Self::Told(lines) => lines.iter().collect(),
            _ => Vec::new(),
        }
    }

    /// What pointing at it names: its line, each side of a split one that is another line, and
    /// all of what it tells at once.
    pub(super) fn places(&self) -> Vec<Pointed> {
        let lines = self.lines().into_iter().filter_map(CodeLine::place);
        if matches!(self, Self::Told(_)) {
            let whole = lines.reduce(|first, last| reaching(&first, &last));
            return whole.into_iter().collect();
        }
        let mut places: Vec<Pointed> = Vec::new();
        for place in lines {
            if !places.contains(&place) {
                places.push(place);
            }
        }
        places
    }

    /// Whether it is the end of what `pointed` points at.
    pub(super) fn is_at(&self, pointed: &Pointed) -> bool {
        self.lines().iter().any(|line| line.ends(pointed))
    }

    /// Whether it has a line over it inside a card, and air of its own.
    const fn has_a_rule(&self) -> bool {
        matches!(
            self,
            Self::Title(_)
                | Self::Rule { .. }
                | Self::Printed { .. }
                | Self::Plan(_)
                | Self::File(_)
                | Self::Finding(_)
                | Self::Waits(_)
                | Self::Question { .. }
        )
    }
}

/// A line of the record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EventLine {
    pub(super) seq: u64,
    pub(super) kind: SharedString,
    /// Its kind, with what tells it from another one of the same.
    pub(super) title: SharedString,
    pub(super) step: Option<SharedString>,
    /// Who did it, and when.
    pub(super) by: SharedString,
}

/// Writes the rows of one column, from top to bottom.
pub(super) struct Telling<'a> {
    pub(super) screen: &'a RunScreen,
    /// `None` where nobody writes.
    quoting: Option<&'a Quoting>,
    /// What stands on the places of the column.
    notes: Vec<KeptNote>,
    of: SharedString,
    inset: f32,
    rows: Vec<Row<Piece>>,
}

impl<'a> Telling<'a> {
    pub(super) fn new(screen: &'a RunScreen, quoting: Option<&'a Quoting>) -> Self {
        Self {
            screen,
            quoting,
            notes: Vec::new(),
            of: SharedString::default(),
            inset: 0.,
            rows: Vec::new(),
        }
    }

    /// Puts each of `notes` on its place.
    pub(super) fn with(mut self, notes: Vec<KeptNote>) -> Self {
        self.notes = notes;
        self
    }

    /// What follows is a part of `of`.
    pub(super) fn part(&mut self, of: impl Into<SharedString>) {
        self.of = of.into();
        self.inset = 0.;
    }

    /// The name of something of this part, that no other part has.
    pub(super) fn key(&self, name: &str) -> SharedString {
        if name.is_empty() {
            self.of.clone()
        } else {
            format!("{}/{name}", self.of).into()
        }
    }

    pub(super) fn is_open(&self, key: &str, rests: bool) -> bool {
        self.screen.is_row_open(key, rests)
    }

    /// A row of this part, `above` the air over it.
    pub(super) fn row(&self, name: &str, above: f32, piece: Piece) -> Row<Piece> {
        let mut row = Row::new(self.key(name), &self.of, piece).above(above);
        row.inset = self.inset;
        row
    }

    pub(super) fn add(&mut self, row: Row<Piece>) {
        self.rows.push(row);
    }

    pub(super) fn put(&mut self, name: &str, above: f32, piece: Piece) {
        self.add(self.row(name, above, piece));
    }

    /// The same, for a piece a person presses as a whole.
    pub(super) fn press(&mut self, name: &str, above: f32, piece: Piece) {
        let row = self.row(name, above, piece);
        let id = row.key.clone();
        self.add(row.control(id));
    }

    pub(super) fn buttons(&mut self, name: &str, above: f32, buttons: Vec<(SharedString, Does)>) {
        let count = buttons.len();
        let mut row = self.row(name, above, Piece::Buttons(buttons));
        for at in 0..count {
            let id = format!("{}/{at}", row.key);
            row = row.control(id);
        }
        self.add(row);
    }

    pub(super) fn values(&mut self, name: &str, above: f32, values: Vec<NamedValue>) {
        let opens: Vec<bool> = values.iter().map(|value| value.opens.is_some()).collect();
        let mut row = self.row(name, above, Piece::Values(values));
        for (at, _) in opens.iter().enumerate().filter(|(_, opens)| **opens) {
            let id = format!("{}/{at}", row.key);
            row = row.control(id);
        }
        self.add(row);
    }

    /// What a person does with `place`: takes it to the box, or asks about it.
    pub(super) fn acts(&mut self, name: &str, above: f32, place: Quoted) {
        let mut buttons = Vec::new();
        if let Some(quoting) = self.quoting {
            let label = quoting.words(&place).into();
            buttons.push((label, Does::Act(Action::Quote(place.clone()))));
        }
        let ask = Does::Act(Action::Chat(ChatAct::About(place)));
        buttons.push((ASKS.into(), ask));
        self.buttons(name, above, buttons);
    }

    /// Where a person writes about `place` of a plan, which says `words`. They quote what they
    /// read, which has no marks around its code.
    pub(super) fn at_place(&self, on: &OnPlan, place: &PlanPlace, words: &str) -> AtPlace {
        let place = on.quoted(place, &Words::coded(words).plain);
        AtPlace {
            quotes: self.quoting.map(|quoting| quoting.words(&place).into()),
            place,
        }
    }

    /// A row of a plan, with its controls in the order they are read.
    pub(super) fn plan_row(&self, name: &str, plan: PlanRow) -> Row<Piece> {
        let controls = plan.controls(&self.key(name));
        let row = self.row(name, 0., Piece::Plan(Box::new(plan)));
        controls.into_iter().fold(row, Row::control)
    }

    pub(super) fn has_notes_on(&self, part: &Part) -> bool {
        self.has_notes_where(|held| held == part)
    }

    pub(super) fn has_notes_where(&self, is_it: impl Fn(&Part) -> bool) -> bool {
        self.notes.iter().any(|note| is_it(&note.part))
    }

    /// Whether a note is on a line of `part` up to this one.
    pub(super) fn is_noted(&self, part: &Part, line: u32) -> bool {
        let mut of_part = self.notes.iter().filter(|note| note.part == *part);
        of_part.any(|note| note.passage.is_some_and(|at| at.end == line))
    }

    pub(super) fn notes_on(
        &mut self,
        name: &str,
        above: f32,
        part: &Part,
        passage: Option<Passage>,
    ) {
        let ends = |at: Option<Passage>| at.map(|at| at.end);
        let here: Vec<KeptNote> = (self.notes.iter())
            .filter(|note| note.part == *part && ends(note.passage) == ends(passage))
            .cloned()
            .collect();
        for (at, note) in here.into_iter().enumerate() {
            let tone = match note.standing {
                NoteStanding::NotKept { .. } => LineTone::Bad,
                _ => LineTone::Plain,
            };
            let piece = Piece::Noted {
                says: note.says().into(),
                words: note.words.into(),
                tone,
            };
            self.put(&format!("{name}/note:{at}"), above, piece);
        }
    }

    pub(super) fn say(
        &mut self,
        name: &str,
        above: f32,
        voice: Voice,
        words: impl Into<SharedString>,
    ) {
        self.says(name, above, voice, Words::coded(&words.into()));
    }

    /// The same for what is code from end to end: a path, a command.
    pub(super) fn code(
        &mut self,
        name: &str,
        above: f32,
        voice: Voice,
        code: impl Into<SharedString>,
    ) {
        self.says(name, above, voice, Words::code(code));
    }

    fn says(&mut self, name: &str, above: f32, voice: Voice, words: Words) {
        let piece = Piece::Say {
            spot: Spot::whole(self.key(name)),
            words,
            voice,
            by: None,
        };
        self.put(name, above, piece);
    }

    pub(super) fn heading(&mut self, name: &str, above: f32, words: impl Into<SharedString>) {
        self.put(name, above, Piece::Heading(words.into()));
    }

    /// One thing under the other, each with a mark of its own.
    pub(super) fn items(
        &mut self,
        name: &str,
        title: &str,
        items: impl IntoIterator<Item = impl Into<String>>,
        mono: bool,
    ) {
        for (at, item) in items.into_iter().enumerate() {
            if at == 0 {
                self.heading(name, SECTION, title.to_string());
            }
            let words: String = item.into();
            let words = words.into();
            self.put(&format!("{name}/{at}"), 4., Piece::Item { words, mono });
        }
    }

    pub(super) fn inside(&mut self, inset: f32, inside: impl FnOnce(&mut Self)) {
        let before = std::mem::replace(&mut self.inset, inset);
        inside(self);
        self.inset = before;
    }

    pub(super) fn card(&mut self, above: f32, rows: impl FnOnce(&mut Self)) {
        let from = self.rows.len();
        rows(self);
        let of_card = self.rows.get_mut(from..).unwrap_or_default();
        let last = of_card.len().saturating_sub(1);
        let ruled: Vec<bool> = of_card.iter().map(|row| row.piece.has_a_rule()).collect();
        for (at, row) in of_card.iter_mut().enumerate() {
            row.frame = Frame::Card {
                first: at == 0,
                last: at == last,
            };
            if at == 0 {
                row.above = above;
            }
            // A row with a rule over it has air of its own. The words before one need it.
            let is_ruled = |at: usize| ruled.get(at).copied().unwrap_or(true);
            if !is_ruled(at) && is_ruled(at + 1) {
                row.below = BEFORE_A_RULE;
            }
        }
    }

    /// Puts what `rows` writes in the color of the line a person chose, over it.
    pub(super) fn chosen(&mut self, rows: impl FnOnce(&mut Self)) {
        let from = self.rows.len();
        rows(self);
        for row in self.rows.get_mut(from..).unwrap_or_default() {
            row.frame = Frame::Chosen;
        }
    }

    /// Puts beside what `rows` writes the line along what another model did, which `goes` that far
    /// beside the last row.
    pub(super) fn along(&mut self, goes: Goes, rows: impl FnOnce(&mut Self)) {
        let from = self.rows.len();
        rows(self);
        if goes == Goes::Nowhere {
            return;
        }
        let beside = self.rows.get_mut(from..).unwrap_or_default();
        for row in beside.iter_mut() {
            row.line = Line {
                comes: true,
                goes: Goes::Down,
            };
        }
        if let Some(last) = beside.last_mut() {
            last.line.goes = goes;
        }
    }

    /// Puts `above` over the first row of what `rows` writes.
    pub(super) fn spaced(&mut self, above: f32, rows: impl FnOnce(&mut Self)) {
        let from = self.rows.len();
        rows(self);
        if let Some(first) = self.rows.get_mut(from) {
            first.above = above;
        }
    }

    pub(super) fn end(mut self, air: f32) -> Vec<Row<Piece>> {
        self.part("end");
        self.put("", 0., Piece::End(air));
        self.rows
    }

    /// Marks the last part written as something that came.
    pub(super) fn begins(&mut self) {
        let of = self.of.clone();
        if let Some(first) = self.rows.iter_mut().find(|row| row.of == of) {
            first.begins = true;
        }
    }
}
