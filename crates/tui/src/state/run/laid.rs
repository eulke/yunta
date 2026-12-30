//! A run's window as it was last painted: the rows of each part, and in them everything a key can
//! press, in reading order.
//!
//! The painter makes it and the keys read it. A key acts on what a person sees, so Tab goes by
//! the last frame and not by a second list of what might be there: a thing that is not painted
//! has no key, and one that is painted has one.
//!
//! A part that scrolls is a [`Roll`]: pieces that keep their names while the run moves. The rows
//! of a piece are laid out once and shared by every frame that shows it as it was, so a long
//! thread costs what changed in it. [`Position`] names the piece a person reads and not a row
//! number, which is why nothing that arrives above or below moves what is under their eyes.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

use ratatui::text::Line;
use surco_term::{ColorDepth, GlyphSet};
use yunta_domain::config::AgentProfileIcon;
use yunta_domain::id::{DecisionId, NodePath, RunId, SessionId};
use yunta_domain::outside_plan::Choice;
use yunta_domain::plan::card::PlanTarget;
use yunta_domain::plan::PlanPlace;
use yunta_protocol::thread::ThreadEntry;
use yunta_render::relay::Relay;
use yunta_render::run_window::{Press, TalkLine, Ticket};

use super::plan::CardNow;
use super::Keyboard;

/// A line of an entry where another model comes in. The entry is part of it because a later one
/// can begin with the same line.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RelayAt {
    entry: String,
    session: SessionId,
    nth: usize,
}

impl RelayAt {
    pub(crate) fn of(relay: &Relay, entry: &str) -> Self {
        Self {
            entry: entry.to_string(),
            session: relay.session.clone(),
            nth: relay.nth,
        }
    }

    pub(crate) fn entry(&self) -> &str {
        &self.entry
    }
}

/// Something a key opens, presses or writes in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Stop {
    // The header.
    /// A stop of the rail: the last entry of its step.
    Route(NodePath),
    Checkpoint,

    // The thread. An entry goes by its id.
    /// A run this one follows, or one that follows it.
    OtherRun(RunId),
    /// Words too long to show whole at first.
    Words(String),
    /// A line that opens what it has inside: a step, or checks that show no card.
    Row(String),
    /// What a row says of the visits before it, which opens the rows they left.
    Visits(String),
    FurtherBack(SessionId),
    Relay(RelayAt),
    /// Who takes over from an agent profile, in the open line of one that did.
    TakesOver {
        at: RelayAt,
        agent_profile: String,
    },
    Tools(SessionId, u64),
    Call(SessionId, u64),
    Finding {
        entry: String,
        finding: String,
    },
    SendAgain(Ticket),
    TakeBack(Ticket),
    /// The title of a round of a plan that another one replaced, which opens and folds its card.
    PlanRound(String),
    /// A name of the index of a card.
    PlanPart {
        entry: String,
        block: String,
    },
    /// A place of a card, which a person can write on. The one of a step opens it. The block is
    /// part of it because two of them can be about one place.
    PlanPlace {
        entry: String,
        block: String,
        place: PlanPlace,
        /// Which one it is of those the block says of that place: a step nobody can take back can
        /// also change a test.
        nth: usize,
    },
    /// Words of a card that lead somewhere.
    PlanLink {
        entry: String,
        block: String,
        to: PlanTarget,
        /// Which one it is of those that lead there from the same block.
        nth: usize,
    },
    File {
        entry: String,
        path: String,
    },
    Files(String),
    /// The answer of a question a person writes.
    Question {
        decision: DecisionId,
        question: String,
    },
    /// One of the answers a question offers.
    Value {
        decision: DecisionId,
        question: String,
        value: String,
        /// It is what the person answered, so pressing it takes the answer back. Not the answer
        /// in force, which can be the agent's.
        chosen: bool,
    },
    /// An open decision that is not in the box.
    Answer(DecisionId),
    /// What an open question warns of, by the file whose change its words open.
    Warning(String),
    Receipt,

    // The box.
    /// What the box has no room to show at once.
    ReadOn,
    OtherDecision(DecisionId),
    /// The words that say how far the run goes by itself, which open the ways it can go.
    Leeway,
    /// One of those ways.
    Way(Choice),
    OpenNote(usize),
    RemoveNote(usize),
    Amount,
    DropQuote,
    KeepNote,
    Text,
    Recipient,
    /// The pill with the model a stopped session goes on with, which opens the picker.
    Model,
    Button(Press),

    // A confirmation.
    ReadAgain,
    Cap,
    Node,
    LimitAmount,
    /// A place nobody opened, by its name.
    Place(String),
    Accept,
    Confirm,
    Back,

    // The side chat. An exchange goes by its id.
    /// A place an answer cites.
    Cite {
        exchange: u64,
        cite: usize,
    },
    UseDraft(u64),
    CopyAnswer(u64),
    /// Ends the answer that is being written.
    EndAnswer,
    AskAgain(u64),
    /// One of the questions it proposes, by its place.
    Suggestion(usize),
    DropAbout,
    ChatText,
}

/// Where a [`Stop`] is in its row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Spot {
    pub(crate) stop: Stop,
    pub(crate) column: usize,
    pub(crate) cells: usize,
    /// Its first words are in a row above, which is where a person comes to it.
    pub(crate) goes_on: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Row {
    pub(crate) line: Line<'static>,
    pub(crate) spots: Vec<Spot>,
}

impl Row {
    pub(crate) fn plain(line: impl Into<Line<'static>>) -> Self {
        Self {
            line: line.into(),
            spots: Vec::new(),
        }
    }

    pub(crate) fn is_blank(&self) -> bool {
        self.line
            .spans
            .iter()
            .all(|span| span.content.trim().is_empty())
    }
}

/// The name of a [`Piece`], which it keeps for as long as the run lives.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PieceId {
    /// The first rows of an entry of the thread, or of a row inside one.
    Entry(String),
    /// What an agent said or did, under its step.
    Said {
        entry: String,
        session: SessionId,
        seq: u64,
    },
    Relay(RelayAt),
    /// Another part of an entry, by a name of its own there.
    Part {
        entry: String,
        name: String,
    },
    /// Some rows of a block of a plan's card. The first ones have no name of their own.
    Block {
        entry: String,
        block: String,
        row: String,
    },
    /// Rows that belong to no entry.
    Loose(&'static str),
}

/// The piece with the title of the ways a run can go, and the entry each of them is a part of.
pub(crate) const WAYS: &str = "ways";

impl PieceId {
    pub(crate) fn part(entry: &str, name: impl Into<String>) -> Self {
        Self::Part {
            entry: entry.to_string(),
            name: name.into(),
        }
    }

    pub(crate) fn entry(&self) -> Option<&str> {
        match self {
            Self::Entry(entry)
            | Self::Said { entry, .. }
            | Self::Relay(RelayAt { entry, .. })
            | Self::Part { entry, .. }
            | Self::Block { entry, .. } => Some(entry),
            Self::Loose(_) => None,
        }
    }

    /// The block of a card it has rows of.
    pub(crate) fn block(&self) -> Option<&str> {
        match self {
            Self::Block { block, .. } => Some(block),
            _ => None,
        }
    }
}

/// Rows that stay together.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Piece {
    pub(crate) id: PieceId,
    /// It is something the run said or did, which `N new` counts.
    pub(crate) counts: bool,
    pub(crate) rows: Vec<Row>,
    /// Where the text cursor is in it, by row and cell, while a person writes there.
    pub(crate) cursor: Option<(usize, usize)>,
}

impl Piece {
    pub(crate) const fn new(id: PieceId, rows: Vec<Row>) -> Self {
        Self {
            id,
            counts: false,
            rows,
            cursor: None,
        }
    }

    pub(crate) fn counted(self) -> Self {
        Self {
            counts: true,
            ..self
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Roll {
    pieces: Vec<Arc<Piece>>,
    /// The first row of each piece.
    starts: Vec<usize>,
    total: usize,
}

impl Roll {
    pub(crate) fn push(&mut self, piece: Arc<Piece>) {
        self.starts.push(self.total);
        self.total += piece.rows.len();
        self.pieces.push(piece);
    }

    pub(crate) const fn rows(&self) -> usize {
        self.total
    }

    /// The rows from `top` on, at most `count` of them, each with the piece it is of.
    pub(crate) fn shown(&self, top: usize, count: usize) -> impl Iterator<Item = (&Piece, &Row)> {
        let first = self.piece_at(top);
        let skipped = first.map_or(0, |at| top - self.starts.get(at).copied().unwrap_or(0));
        let pieces = self.pieces.iter().skip(first.unwrap_or(self.pieces.len()));
        pieces
            .flat_map(|piece| piece.rows.iter().map(|row| (&**piece, row)))
            .skip(skipped)
            .take(count)
    }

    fn piece_at(&self, row: usize) -> Option<usize> {
        if row >= self.total {
            return None;
        }
        self.starts
            .partition_point(|start| *start <= row)
            .checked_sub(1)
    }

    /// The first row of `piece` that is not blank.
    pub(crate) fn row_of(&self, id: &PieceId) -> Option<usize> {
        let at = self.pieces.iter().position(|piece| piece.id == *id)?;
        let blank = (self.pieces.get(at)?.rows.iter())
            .take_while(|row| row.is_blank())
            .count();
        Some(self.starts.get(at)? + blank)
    }

    pub(crate) fn cursor(&self) -> Option<(usize, usize)> {
        let pieces = self.pieces.iter().zip(&self.starts);
        let mut written = pieces.filter_map(|(piece, start)| Some((piece.cursor?, start)));
        written
            .next()
            .map(|((row, cell), start)| (start + row, cell))
    }

    /// The piece that `row` is of.
    pub(crate) fn piece_of(&self, row: usize) -> Option<&PieceId> {
        let piece = self.pieces.get(self.piece_at(row)?)?;
        Some(&piece.id)
    }

    /// The rows of `block` of the card of `entry`, from its first words on.
    pub(crate) fn rows_of_block(&self, entry: &str, block: &str) -> Option<Range<usize>> {
        let of_it =
            |id: &PieceId| id.entry() == Some(entry) && id.block().is_some_and(|it| it == block);
        let first = self.pieces.iter().position(|piece| of_it(&piece.id))?;
        let pieces = self.pieces.iter().skip(first);
        let rows = pieces.take_while(|piece| of_it(&piece.id));
        let rows: usize = rows.map(|piece| piece.rows.len()).sum();
        let starts = self.row_of(&self.pieces.get(first)?.id)?;
        Some(starts..self.starts.get(first)? + rows)
    }

    fn spots(&self) -> impl Iterator<Item = (usize, &Spot)> {
        let pieces = self.pieces.iter().zip(&self.starts);
        pieces.flat_map(|(piece, start)| {
            let rows = piece.rows.iter().enumerate();
            rows.flat_map(move |(at, row)| row.spots.iter().map(move |spot| (start + at, spot)))
        })
    }

    /// Every stop with the row it starts in, from top to bottom.
    pub(crate) fn stops(&self) -> impl Iterator<Item = (usize, &Stop)> {
        let starts = self.spots().filter(|(_, spot)| !spot.goes_on);
        starts.map(|(row, spot)| (row, &spot.stop))
    }

    pub(crate) fn row_with(&self, stop: &Stop) -> Option<usize> {
        self.stops()
            .find(|(_, held)| *held == stop)
            .map(|(row, _)| row)
    }

    /// The rows of `stop`, with what a relay or a way of the run says under it.
    pub(crate) fn rows_with(&self, stop: &Stop) -> Option<Range<usize>> {
        let row = self.row_with(stop)?;
        let end = match stop {
            Stop::Relay(_) | Stop::Way(_) => {
                let at = self.piece_at(row)?;
                self.starts.get(at)? + self.pieces.get(at)?.rows.len()
            }
            _ => {
                let held = self.spots().filter(|(_, spot)| spot.stop == *stop);
                held.map(|(row, _)| row + 1).last()?
            }
        };
        Some(row..end)
    }

    /// The rows of all the ways the run can go, with their title.
    pub(crate) fn rows_of_the_ways(&self) -> Option<Range<usize>> {
        let is_way = |stop: &&Stop| matches!(stop, Stop::Way(_));
        let last = self.stops().map(|(_, stop)| stop).filter(is_way).last()?;
        Some(self.row_of(&PieceId::Loose(WAYS))?..self.rows_with(last)?.end)
    }

    /// What counts and starts in the rows from `top` on.
    fn counted_from(&self, top: usize) -> impl Iterator<Item = &PieceId> {
        let pieces = self.pieces.iter().zip(&self.starts);
        let from = pieces.skip_while(move |(_, start)| **start < top);
        from.filter(|(piece, _)| piece.counts)
            .map(|(piece, _)| &piece.id)
    }

    /// The highest row that can be on top while the last one shows.
    pub(crate) const fn last_top(&self, height: usize) -> usize {
        self.total.saturating_sub(height)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) enum Position {
    /// Its end as it grows, or where the run needs them first. `past` is the place they went past
    /// on their way to the end.
    #[default]
    Tail,
    PastTheStart(String),
    /// One row, wherever the rest goes.
    At {
        piece: PieceId,
        /// The row in the piece.
        line: usize,
        /// The row it had in the roll, for when its piece is gone.
        row: usize,
        /// What was there when the person left the end, and what they went by since.
        seen: Arc<BTreeSet<PieceId>>,
    },
}

impl Position {
    /// Whether what arrives moves the rows on screen.
    pub(crate) const fn follows(&self) -> bool {
        matches!(self, Self::Tail | Self::PastTheStart(_))
    }

    /// The row on top of `height` rows of `roll`. `starts_at` is the entry the run asks to be
    /// read from.
    pub(crate) fn top(&self, roll: &Roll, height: usize, starts_at: Option<&str>) -> usize {
        let last = roll.last_top(height);
        let start = |entry: &str| roll.row_of(&PieceId::Entry(entry.to_string()));
        let top = match self {
            Self::Tail => starts_at.and_then(start),
            Self::PastTheStart(past) => {
                (starts_at.filter(|entry| *entry != past.as_str())).and_then(start)
            }
            Self::At {
                piece, line, row, ..
            } => {
                let at = roll.pieces.iter().position(|held| held.id == *piece);
                let found = at.and_then(|at| {
                    let rows = roll.pieces.get(at)?.rows.len();
                    Some(roll.starts.get(at)? + (*line).min(rows.saturating_sub(1)))
                });
                Some(found.unwrap_or(*row))
            }
        };
        top.unwrap_or(last).min(last)
    }

    /// `row` on top of `pane`, for somebody who was at `before` there.
    pub(crate) fn at(pane: &Pane, row: usize, before: &Self) -> Self {
        let roll = &pane.roll;
        let Some(index) = roll.piece_at(row) else {
            return Self::Tail;
        };
        let (Some(piece), Some(start)) = (roll.pieces.get(index), roll.starts.get(index)) else {
            return Self::Tail;
        };
        Self::At {
            piece: piece.id.clone(),
            line: row - start,
            row,
            seen: match before {
                Self::At { seen, .. } => {
                    let shown = roll.shown(pane.top, pane.height);
                    let shown = shown.map(|(piece, _)| piece).filter(|piece| piece.counts);
                    let mut fresh = shown.filter(|piece| !seen.contains(&piece.id)).peekable();
                    if fresh.peek().is_none() {
                        Arc::clone(seen)
                    } else {
                        let fresh = fresh.map(|piece| piece.id.clone());
                        Arc::new(seen.iter().cloned().chain(fresh).collect())
                    }
                }
                Self::Tail | Self::PastTheStart(_) => {
                    Arc::new(roll.counted_from(0).cloned().collect())
                }
            },
        }
    }

    /// `piece` on top of `pane` in the next frame, for somebody who was at `before` there. The last
    /// one may not have painted it, as when its list only now opens.
    pub(crate) fn on(piece: PieceId, pane: &Pane, before: &Self) -> Self {
        if let Some(row) = pane.roll.row_of(&piece) {
            return Self::at(pane, row, before);
        }
        let seen = match Self::at(pane, pane.top, before) {
            Self::At { seen, .. } => seen,
            Self::Tail | Self::PastTheStart(_) => Arc::default(),
        };
        Self::At {
            piece,
            line: 0,
            row: pane.top,
            seen,
        }
    }

    /// The end of the roll, from wherever it is.
    pub(crate) fn end(starts_at: Option<&str>) -> Self {
        starts_at.map_or(Self::Tail, |entry| Self::PastTheStart(entry.to_string()))
    }

    /// How much came under what `pane` shows since the person left the end.
    pub(crate) fn unread(&self, pane: &Pane) -> usize {
        match self {
            Self::At { seen, .. } => {
                let below = pane.roll.counted_from(pane.top + pane.height);
                below.filter(|piece| !seen.contains(piece)).count()
            }
            Self::Tail | Self::PastTheStart(_) => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum PaintedFrom {
    Entry(Box<ThreadEntry>),
    Talk {
        line: Box<TalkLine>,
        /// The cells its rows start at, which change when its step goes inside another row.
        inset: usize,
    },
}

/// What decides how everything in a part of the window is painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Look {
    pub(crate) cells: usize,
    pub(crate) depth: ColorDepth,
    pub(crate) glyphs: GlyphSet,
}

/// The cells of what the steps of a run cost and of how long they took. One column for all of
/// them, so a person compares them going down it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct StepColumns {
    pub(crate) amount: usize,
    pub(crate) time: usize,
}

/// What decides how a piece looks besides what the run says: what is folded in it, and what the
/// window offers there.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum How {
    /// Nothing in it folds.
    Still,
    /// The line of a step that ended. Its session can arrive after its thread.
    Step(StepColumns, Option<AgentProfileIcon>),
    Message(bool, Option<AgentProfileIcon>),
    Whole(bool),
    Relay {
        counts: bool,
        open: bool,
    },
    Card(CardNow),
    /// What an agent said. It counts as something new while the agent is at work: later, whoever
    /// opens the step sees it for the first time and it is old.
    Words {
        counts: bool,
    },
    Tools {
        counts: bool,
        at_work: bool,
        open: bool,
        /// The calls that show what they printed.
        calls: Vec<u64>,
    },
}

/// The pieces of the last frame, each with what it was painted from, so that a frame paints what
/// changed and shares the rest.
#[derive(Debug, Clone, Default)]
pub(crate) struct Memo {
    look: Option<Look>,
    held: BTreeMap<PieceId, Kept>,
}

#[derive(Debug, Clone)]
struct Kept {
    from: PaintedFrom,
    how: How,
    pieces: Vec<Arc<Piece>>,
    shown: bool,
}

impl Memo {
    /// Starts a frame that looks like `look`. A new look paints everything again.
    pub(crate) fn begin(&mut self, look: Look) {
        if self.look != Some(look) {
            self.held.clear();
            self.look = Some(look);
        }
        for kept in self.held.values_mut() {
            kept.shown = false;
        }
    }

    /// Forgets what the frame did not show.
    pub(crate) fn end(&mut self) {
        self.held.retain(|_, kept| kept.shown);
    }

    pub(crate) fn entry(
        &mut self,
        entry: &ThreadEntry,
        how: How,
        paint: impl FnOnce() -> Vec<Piece>,
    ) -> &[Arc<Piece>] {
        let same =
            |from: &PaintedFrom| matches!(from, PaintedFrom::Entry(held) if **held == *entry);
        let from = || PaintedFrom::Entry(Box::new(entry.clone()));
        self.piece(PieceId::Entry(entry.id.clone()), same, from, how, paint)
    }

    pub(crate) fn talk(
        &mut self,
        id: PieceId,
        line: &TalkLine,
        inset: usize,
        how: How,
        paint: impl FnOnce() -> Vec<Piece>,
    ) -> &[Arc<Piece>] {
        let same = |from: &PaintedFrom| matches!(from, PaintedFrom::Talk { line: held, inset: at } if held.as_ref() == line && *at == inset);
        let from = || PaintedFrom::Talk {
            line: Box::new(line.clone()),
            inset,
        };
        self.piece(id, same, from, how, paint)
    }

    fn piece(
        &mut self,
        id: PieceId,
        same: impl Fn(&PaintedFrom) -> bool,
        from: impl FnOnce() -> PaintedFrom,
        how: How,
        paint: impl FnOnce() -> Vec<Piece>,
    ) -> &[Arc<Piece>] {
        let holds = |kept: &Kept| kept.how == how && same(&kept.from);
        if !self.held.get(&id).is_some_and(holds) {
            self.held.insert(
                id.clone(),
                Kept {
                    from: from(),
                    how,
                    pieces: paint().into_iter().map(Arc::new).collect(),
                    shown: true,
                },
            );
        }
        match self.held.get_mut(&id) {
            Some(kept) => {
                kept.shown = true;
                &kept.pieces
            }
            None => &[],
        }
    }
}

/// One scrolling part as the last frame painted it.
#[derive(Debug, Clone, Default)]
pub(crate) struct Pane {
    pub(crate) roll: Roll,
    pub(crate) top: usize,
    pub(crate) height: usize,
}

impl Pane {
    pub(crate) const fn last_top(&self) -> usize {
        self.roll.last_top(self.height)
    }

    /// Whether its last row shows.
    pub(crate) const fn ends(&self) -> bool {
        self.top >= self.last_top()
    }

    pub(crate) const fn above(&self) -> usize {
        self.top
    }

    pub(crate) const fn below(&self) -> usize {
        self.roll.total.saturating_sub(self.top + self.height)
    }

    /// The rows that show.
    pub(crate) const fn shown(&self) -> Range<usize> {
        self.top..self.top + self.height
    }

    /// The row on top after a scroll of `by` rows.
    pub(crate) fn scrolled(&self, by: isize) -> usize {
        self.top.saturating_add_signed(by).min(self.last_top())
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Laid {
    /// The stops of the header, in order.
    pub(crate) header: Vec<Stop>,
    pub(crate) thread: Pane,
    /// The stops beside the question of the box, over what scrolls.
    pub(crate) question: Vec<Stop>,
    /// What the box shows between its question and its text, or the confirmation in their place.
    pub(crate) above_text: Pane,
    /// The stops of the box under what scrolls, in order.
    pub(crate) desk: Vec<Stop>,
    pub(crate) chat: Pane,
    /// The stops around the text of the side chat, in order.
    pub(crate) chat_desk: Vec<Stop>,
    /// The cells a written text wraps at, in the box and in the side chat.
    pub(crate) text_cells: usize,
    pub(crate) chat_cells: usize,
    /// The pane that lies over the thread, for lack of room at its right.
    pub(crate) covers: Option<Keyboard>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Three rows of a thread whose entries have so many rows each.
    fn pane(pieces: &[(&str, usize)]) -> Pane {
        let mut roll = Roll::default();
        for (entry, rows) in pieces {
            let rows = (0..*rows).map(|row| Row::plain(format!("{entry} {row}")));
            let id = PieceId::Entry((*entry).to_string());
            roll.push(Arc::new(Piece::new(id, rows.collect()).counted()));
        }
        Pane {
            roll,
            top: 0,
            height: 3,
        }
    }

    fn painted(mut pane: Pane, position: &Position) -> Pane {
        pane.top = position.top(&pane.roll, pane.height, None);
        pane
    }

    fn on_top(pane: &Pane) -> String {
        let row = pane.roll.shown(pane.top, 1).next();
        row.map(|(_, row)| row.line.to_string()).unwrap_or_default()
    }

    #[test]
    fn a_row_stays_under_the_eyes_while_the_rest_grows_above_and_below_it() {
        let before = pane(&[("a", 2), ("b", 4), ("c", 4)]);
        let reading = Position::at(&before, 3, &Position::Tail);
        let before = painted(before, &reading);
        assert_eq!(
            (on_top(&before).as_str(), reading.unread(&before)),
            ("b 1", 0)
        );

        let after = painted(pane(&[("a", 9), ("b", 4), ("c", 6), ("d", 2)]), &reading);
        assert_eq!(
            (on_top(&after).as_str(), reading.unread(&after)),
            ("b 1", 1)
        );

        let end = painted(after, &Position::Tail);
        assert_eq!(on_top(&end), "c 5");
        let back = Position::at(&end, 3, &reading);
        let back_there = painted(end, &back);
        assert_eq!(back.unread(&back_there), 0, "they went by it");
    }

    #[test]
    fn a_thread_starts_where_the_run_needs_its_reader_until_they_go_past_it() {
        let Pane { roll, .. } = pane(&[("plan", 6), ("tests", 6)]);
        assert_eq!(Position::Tail.top(&roll, 3, Some("plan")), 0);
        let end = Position::end(Some("plan"));
        assert_eq!(end.top(&roll, 3, Some("plan")), 9);
        assert_eq!(end.top(&roll, 3, Some("tests")), 6);
        assert_eq!(Position::Tail.top(&roll, 40, Some("tests")), 0);
    }

    #[test]
    fn a_piece_that_is_gone_leaves_its_row() {
        let before = pane(&[("a", 5), ("b", 9)]);
        let reading = Position::at(&before, 7, &Position::Tail);
        assert_eq!(on_top(&painted(pane(&[("a", 14)]), &reading)), "a 7");
    }
}
