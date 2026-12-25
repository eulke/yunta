//! What the rows of the window are made of: the thread, the evidence and the side chat say
//! different things with the same few pieces, so a link, a line of code or a stretch of talk
//! looks and answers the same wherever it stands.
//!
//! A [`Piece`] holds the words it paints and nothing that changes with the clock: a row that is
//! equal to the one before keeps its height. What reads the clock (how long a step has worked,
//! when its agent was last heard) is read when it is painted.

use std::rc::Rc;

use gpui::SharedString;
use yunta_domain::config::KnownCli;
use yunta_domain::document::{Part, Passage, PlanChoice};
use yunta_domain::id::{DecisionId, Digest, RunId, SessionId, Timestamp};
use yunta_protocol::thread::{ChangedFile, FactTone, StepState, ThreadTask};
use yunta_protocol::views::FindingView;
use yunta_render::run_window::{
    Action, ChatAct, KeptNote, LineTone, NoteStanding, QuestionRow, Quoted, ToolRow,
};

use super::evidence::code::CodeLine;
use super::record::Narrowed;
use super::roll::{Frame, Row};
use super::text::{Spot, Words};
use crate::run_window::{Evidence, Pointed, RecordSection, RunScreen};

/// Between two parts of a page of evidence: enough to tell where one ends.
pub(super) const SECTION: f32 = 18.;

/// Under the words of a card, before the line that parts them from what follows.
const BEFORE_A_RULE: f32 = 12.;

/// Enough letters of a commit to tell it from the others of a run, as `git` prints it.
const SHORT_COMMIT: usize = 7;

/// A commit as a person says it.
pub(super) fn short_commit(commit: &str) -> String {
    commit.chars().take(SHORT_COMMIT).collect()
}

/// What a press on a control does.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Does {
    Act(Action),
    /// Opens or closes a row.
    Turn {
        row: SharedString,
        open: bool,
    },
    /// The same, for a row that is all there is to read of a place of the plan: opening it marks
    /// the place as opened.
    Unfold {
        row: SharedString,
        open: bool,
        part: Part,
    },
    Show(Evidence, Option<Pointed>),
    /// Shows another section of the record from its tab, which keeps the focus.
    Section(RecordSection),
    /// Points at a place of the evidence that is open, or lets it go.
    Point(Option<Pointed>),
    /// Brings an entry of the thread, and marks it for a moment.
    GoTo(SharedString),
    OpenRun(RunId),
    Browse(String),
    Copy(String),
    /// Reads again what could not be read.
    ReadAgain,
    EarlierEvents,
    VerifyReceipt,
    SaveReceipt(String),
    OpenInEditor(String),
    OpenWorkflow,
    CompareInHealth,
    /// Narrows the events of the record.
    Narrow(Narrowed),
}

/// A stretch of the quiet line under a person's words.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Aside {
    Words(SharedString),
    Press { label: SharedString, does: Does },
}

/// How a text reads.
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
    pub(super) state: StepState,
    pub(super) began: Timestamp,
    pub(super) ended: Option<Timestamp>,
    pub(super) open: bool,
}

/// The top of a card.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Title {
    pub(super) title: SharedString,
    pub(super) beside: SharedString,
    /// What the words beside the title open.
    pub(super) opens: Option<Does>,
    /// The link at the far end.
    pub(super) link: Option<(SharedString, Does)>,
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

/// What one row paints.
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
    /// A model at work, after the mark of the agent that runs it.
    Model {
        cli: Option<KnownCli>,
        words: SharedString,
    },
    Values(Vec<NamedValue>),
    /// Small buttons, one beside the other.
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

    // The rows of a card.
    Title(Title),
    Task {
        document: Digest,
        task: Box<ThreadTask>,
        number: usize,
    },
    Choice {
        choice: Box<PlanChoice>,
        open: bool,
    },
    /// The quiet last row of a plan.
    Rest {
        document: Digest,
        says: SharedString,
    },
    File(ChangedFile),
    Finding(FindingView),
    Asks {
        decision: DecisionId,
        question: SharedString,
        detail: SharedString,
        /// What deserves a look before an answer.
        caution: Option<SharedString>,
    },
    Question {
        decision: DecisionId,
        row: Box<QuestionRow>,
    },

    // The evidence.
    Code(CodeLine),
    /// Lines of code that rest folded.
    Folded(SharedString),
    /// A line of a change side by side: as the base has it, and as the run left it.
    Split(Box<(Option<CodeLine>, Option<CodeLine>)>),
    /// How many lines a file gained and lost.
    Counts {
        added: usize,
        removed: usize,
        beside: SharedString,
    },
    /// One of several things a person can point at, which is a button for each.
    Pointable {
        words: SharedString,
        chosen: bool,
        does: Does,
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
    /// What the answer reads meanwhile.
    Reading(SharedString),
    /// What an answer is about, each one a way to it.
    Cites(Vec<(SharedString, Option<Does>)>),
}

impl Piece {
    /// Whether it is a line of code, which a person points at with the arrows.
    pub(super) fn has_lines(&self) -> bool {
        !self.lines().is_empty()
    }

    /// The lines of code it paints: both sides of a split one.
    pub(super) fn lines(&self) -> Vec<&CodeLine> {
        match self {
            Self::Code(line) => vec![line],
            Self::Split(sides) => [&sides.0, &sides.1].into_iter().flatten().collect(),
            _ => Vec::new(),
        }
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
                | Self::Task { .. }
                | Self::Choice { .. }
                | Self::Rest { .. }
                | Self::File(_)
                | Self::Finding(_)
                | Self::Asks { .. }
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

/// What the box does with something a person points at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Quoting {
    /// `Quote in note`. `None` where nobody writes.
    pub(super) label: Option<&'static str>,
    /// The place it holds.
    pub(super) held: Option<String>,
}

/// Writes the rows of one column, from top to bottom.
pub(super) struct Telling<'a> {
    pub(super) screen: &'a RunScreen,
    quoting: &'a Quoting,
    notes: Vec<KeptNote>,
    of: SharedString,
    inset: f32,
    rows: Vec<Row<Piece>>,
}

impl<'a> Telling<'a> {
    pub(super) fn new(screen: &'a RunScreen, quoting: &'a Quoting) -> Self {
        Self {
            screen,
            quoting,
            notes: screen.window.notes(),
            of: SharedString::default(),
            inset: 0.,
            rows: Vec::new(),
        }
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

    /// Buttons beside one another.
    pub(super) fn buttons(&mut self, name: &str, above: f32, buttons: Vec<(SharedString, Does)>) {
        let count = buttons.len();
        let mut row = self.row(name, above, Piece::Buttons(buttons));
        for at in 0..count {
            let id = format!("{}/{at}", row.key);
            row = row.control(id);
        }
        self.add(row);
    }

    /// Names with their values, one under the other.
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
        if let Some(label) = self.quoting.label {
            let held = self.quoting.held.as_deref() == Some(place.place().as_str());
            let label = if held {
                label.replacen("Quote", "Quoted", 1)
            } else {
                label.to_string()
            };
            buttons.push((label.into(), Does::Act(Action::Quote(place.clone()))));
        }
        let ask = Does::Act(Action::Chat(ChatAct::About(place)));
        buttons.push(("Ask about this".into(), ask));
        self.buttons(name, above, buttons);
    }

    pub(super) fn has_notes_on(&self, part: &Part) -> bool {
        self.notes.iter().any(|note| note.part == *part)
    }

    /// Whether a note is on a line of `part` up to this one.
    pub(super) fn is_noted(&self, part: &Part, line: u32) -> bool {
        let mut of_part = self.notes.iter().filter(|note| note.part == *part);
        of_part.any(|note| note.passage.is_some_and(|at| at.end == line))
    }

    /// The notes on `part`, or on one passage of it.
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
        let spot = Spot::whole(self.key(name));
        let words = Words::coded(&words.into());
        self.put(name, above, Piece::Say { spot, words, voice });
    }

    pub(super) fn heading(&mut self, name: &str, above: f32, words: impl Into<SharedString>) {
        self.put(name, above, Piece::Heading(words.into()));
    }

    /// One thing under the other, each with a mark of its own.
    pub(super) fn items(
        &mut self,
        name: &str,
        title: &str,
        items: impl IntoIterator<Item = SharedString>,
        mono: bool,
    ) {
        for (at, item) in items.into_iter().enumerate() {
            if at == 0 {
                self.heading(name, SECTION, title.to_string());
            }
            let piece = Piece::Item { words: item, mono };
            self.put(&format!("{name}/{at}"), 4., piece);
        }
    }

    /// Writes what `inside` does this much further in.
    pub(super) fn inside(&mut self, inset: f32, inside: impl FnOnce(&mut Self)) {
        let before = std::mem::replace(&mut self.inset, inset);
        inside(self);
        self.inset = before;
    }

    /// Frames what `rows` writes as one card.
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
