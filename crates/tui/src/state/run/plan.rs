//! The card of a plan under the keys of its reader: what each place of it says, where its words
//! lead, and which of its parts is in front of them.
//!
//! A place goes by its block and its address, never by what it said when it was painted. The
//! cursor stays on it while agents build the plan, and a press looks up in the card what it needs.
//!
//! [`CardNow`] is what a card is painted from beside the card itself: what the reader and the clock
//! make of it. A frame works it out and compares it, so a card that says the same in the same
//! place is not painted again.

use std::collections::BTreeMap;

use yunta_domain::breakdown::Breakdown;
use yunta_domain::document::Part;
use yunta_domain::id::{Digest, SessionId, TaskId, Timestamp};
use yunta_domain::plan::card::{
    Painted, PlanBlock, PlanBlockBody, PlanCard, PlanEvidence, PlanLink, PlanStanding,
    PlanStepState, PlanTarget, StepRow,
};
use yunta_domain::plan::PlanPlace;
use yunta_protocol::thread::ThreadEntryBody;
use yunta_render::run_window::{due, Action, ChatAct, NoteOn, Quoted, RunWindow};
use yunta_render::views::built_so_far;

use super::evidence::{About, Evidence};
use super::laid::{Pane, PieceId, Position, Stop};
use super::{Fold, Keyboard, Landing, RunCall, RunScreen, Turn};

/// A block counts as read once one row in so many of it was on screen.
const READ_PART: usize = 10;

/// A place shows with the heading of its block while the heading is less than this part of the
/// screen above it.
const HEADING_PART: usize = 3;

/// What the reader and the clock make of a card.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct CardNow {
    /// Another round replaced it, and nobody has it open.
    pub(crate) folded: bool,
    /// How the box stands with the note of each link that leaves one. One that nobody can take is
    /// not here.
    notes: Vec<(PlanTarget, NoteOn)>,
    /// How long is left until each moment somebody waits for.
    left: Vec<(Timestamp, String)>,
    /// How much of it is built, which its title draws in the place of the words the card has.
    pub(crate) built: Option<Breakdown>,
}

impl CardNow {
    pub(crate) fn note(&self, of: &PlanTarget) -> Option<NoteOn> {
        let mut notes = self.notes.iter();
        notes.find(|(held, _)| held == of).map(|(_, on)| *on)
    }

    pub(crate) fn left_until(&self, until: Timestamp) -> Option<&str> {
        let mut left = self.left.iter();
        left.find(|(at, _)| *at == until)
            .map(|(_, says)| says.as_str())
    }
}

/// What was done on a step.
#[derive(Default)]
pub(crate) struct Work {
    pub(crate) sessions: Vec<SessionId>,
    pub(crate) is_working: bool,
}

/// The card of a plan, and what a press on it has to say of whose it is.
#[derive(Clone, Copy)]
pub(crate) struct PlanEntry<'a> {
    pub(crate) id: &'a str,
    pub(crate) document: &'a Digest,
    pub(crate) card: &'a PlanCard,
    /// Who worked on each step.
    pub(crate) sessions: &'a BTreeMap<TaskId, Vec<SessionId>>,
}

impl PlanEntry<'_> {
    fn block(&self, id: &str) -> Option<&PlanBlock> {
        self.card.blocks.iter().find(|block| block.id == id)
    }

    /// `place` of this plan. `words` are what a note there quotes.
    fn quoted(&self, place: &PlanPlace, words: String) -> Quoted {
        Quoted {
            part: place.part.clone(),
            passage: place.passage,
            document: Some(self.document.clone()),
            removed: false,
            words,
        }
    }
}

/// The parts of `card` its index names, with their blocks.
pub(crate) fn indexed(card: &PlanCard) -> impl DoubleEndedIterator<Item = (&str, &str)> {
    let blocks = card.blocks.iter();
    blocks.filter_map(|block| Some((block.id.as_str(), block.index.as_deref()?)))
}

fn rows_of(block: &PlanBlock) -> &[StepRow] {
    match &block.body {
        PlanBlockBody::Steps(view)
        | PlanBlockBody::Picture {
            painted: Painted::Calendar(view),
            ..
        } => &view.rows,
        _ => &[],
    }
}

/// The links of `block` that may leave a note.
fn links_of(block: &PlanBlock) -> Vec<&PlanLink> {
    match &block.body {
        PlanBlockBody::First { rows } => rows.iter().flat_map(|row| &row.links).collect(),
        PlanBlockBody::Differs { rows } => rows.iter().map(|row| &row.link).collect(),
        PlanBlockBody::Choices { rows } => {
            let options = rows.iter().flat_map(|row| &row.options);
            options.filter_map(|option| option.link.as_ref()).collect()
        }
        PlanBlockBody::Limits { groups } => {
            let rows = groups.iter().flat_map(|group| &group.rows);
            rows.filter_map(|row| row.link.as_ref()).collect()
        }
        _ => Vec::new(),
    }
}

/// Where the links of `card` that leave a note put it, each once.
fn notes_of(card: &PlanCard) -> Vec<&PlanTarget> {
    let mut notes: Vec<&PlanTarget> = Vec::new();
    for link in card.blocks.iter().flat_map(links_of) {
        if matches!(link.to, PlanTarget::Note { .. }) && !notes.contains(&&link.to) {
            notes.push(&link.to);
        }
    }
    notes
}

/// What `block` says of a place, the `nth` time it says something of it, which a note there quotes:
/// the words the painter lets a key stop at.
fn words_at<'a>(block: &'a PlanBlock, (place, nth): (&PlanPlace, usize)) -> Option<&'a str> {
    match &block.body {
        PlanBlockBody::Claim { text, .. } | PlanBlockBody::Why { text, .. } => Some(text),
        PlanBlockBody::Steps(_)
        | PlanBlockBody::Picture {
            painted: Painted::Calendar(_),
            ..
        } => {
            let step = rows_of(block).iter().find_map(|row| match row {
                StepRow::Step(line) if line.place == *place => Some(line.title.text.as_str()),
                _ => None,
            });
            step.or(block.heading.as_deref())
        }
        PlanBlockBody::Picture { .. } => block.heading.as_deref(),
        PlanBlockBody::First { rows } => {
            let row = rows.iter().filter(|row| row.place == *place).nth(nth)?;
            Some(&row.what)
        }
        PlanBlockBody::Outcomes { rows, .. } => {
            let row = rows.iter().find(|row| row.place == *place)?;
            Some(&row.what)
        }
        PlanBlockBody::How { text, .. } => text.as_deref().or(block.heading.as_deref()),
        PlanBlockBody::Money(money) => Some(&money.title),
        PlanBlockBody::Choices { rows } => {
            // A note on a choice is about what the plan took.
            let choice = rows.iter().find(|row| row.place == *place)?;
            let picked = choice.options.iter().find(|option| option.picked);
            Some(picked.map_or(&choice.question, |option| &option.name))
        }
        PlanBlockBody::Risks { rows, .. } => {
            let row = rows.iter().find(|row| row.place == *place)?;
            Some(&row.what)
        }
        PlanBlockBody::Limits { groups } => {
            let mut rows = groups.iter().flat_map(|group| &group.rows);
            let row = rows.find(|row| row.place == *place)?;
            Some(row.what.as_deref().unwrap_or(&row.says))
        }
        PlanBlockBody::Since { .. }
        | PlanBlockBody::Differs { .. }
        | PlanBlockBody::Facts { .. }
        | PlanBlockBody::Nothing { .. }
        | PlanBlockBody::Source { .. } => None,
    }
}

/// The place of a decision that somebody who reads `block` has opened.
const fn place_read_in(block: &PlanBlock) -> Option<Part> {
    match &block.body {
        PlanBlockBody::Choices { .. } => Some(Part::Choices),
        PlanBlockBody::Risks { .. } => Some(Part::Risks),
        PlanBlockBody::Limits { .. } => Some(Part::LeftOut),
        _ => None,
    }
}

/// What opens beside the thread for what a card names.
fn about(evidence: PlanEvidence, document: &Digest) -> About {
    let document = document.clone();
    match evidence {
        PlanEvidence::Step { step } => About::Step { document, step },
        PlanEvidence::Proofs => About::Proofs { document },
        PlanEvidence::Touches => About::Touches { document },
        PlanEvidence::Cost => About::Cost { document },
        PlanEvidence::Sources => About::Sources { document },
        PlanEvidence::Change { path } => About::File { path },
    }
}

impl Stop {
    /// The block of a card it is in, with its entry.
    fn in_block(&self) -> Option<(&str, &str)> {
        match self {
            Self::PlanPlace { entry, block, .. } | Self::PlanLink { entry, block, .. } => {
                Some((entry, block))
            }
            _ => None,
        }
    }
}

/// The plans of the thread, the last one first.
fn plans_of(window: &RunWindow) -> impl Iterator<Item = PlanEntry<'_>> {
    let entries = window.thread().map(|thread| thread.entries.iter().rev());
    let entries = entries.into_iter().flatten();
    entries.filter_map(|entry| match &entry.body {
        ThreadEntryBody::Plan {
            document,
            card,
            sessions,
            ..
        } => Some(PlanEntry {
            id: &entry.id,
            document,
            card,
            sessions,
        }),
        _ => None,
    })
}

/// The last card of a plan. Two rounds can have the same one.
fn card_of<'a>(window: &'a RunWindow, document: &Digest) -> Option<&'a PlanCard> {
    let plan = plans_of(window).find(|plan| plan.document == document);
    plan.map(|plan| plan.card)
}

impl RunScreen {
    pub(crate) fn plans(&self) -> impl Iterator<Item = PlanEntry<'_>> {
        plans_of(&self.window)
    }

    fn plan_in(&self, entry: &str) -> Option<PlanEntry<'_>> {
        self.plans().find(|plan| plan.id == entry)
    }

    pub(crate) fn card_of(&self, document: &Digest) -> Option<&PlanCard> {
        card_of(&self.window, document)
    }

    /// Asks for what opens beside the card of a plan, unless it is here as the card tells it.
    pub(super) fn ask_for_the_plan(&mut self, document: &Digest) -> Option<RunCall> {
        let card = card_of(&self.window, document);
        self.reads.ask_plan(&self.id, document, card)
    }

    /// A round that another one replaced is a line, unless somebody opened it or reads there.
    pub(crate) fn is_card_folded(&self, entry: &str, card: &PlanCard) -> bool {
        let held = self.held_open.contains(entry);
        card.standing == PlanStanding::Replaced
            && !self.is_open(&Fold::Round(entry.to_string()), held)
    }

    pub(crate) fn card_now(&self, plan: PlanEntry<'_>) -> CardNow {
        let folded = self.is_card_folded(plan.id, plan.card);
        if folded {
            return CardNow {
                folded,
                ..CardNow::default()
            };
        }
        let notes = notes_of(plan.card).into_iter();
        let notes = notes.filter_map(|to| Some((to.clone(), self.note_of_the_link(plan.id, to)?)));
        let rows = plan.card.blocks.iter().flat_map(rows_of);
        let waits = rows.filter_map(|row| match row {
            StepRow::Person { until, .. } => *until,
            _ => None,
        });
        CardNow {
            folded,
            notes: notes.collect(),
            left: waits.map(|until| (until, due(until, self.now))).collect(),
            built: built_so_far(self.window.run(), plan.card),
        }
    }

    /// The place the cursor is on, as a note on it quotes it.
    pub(super) fn place_under_the_cursor(&self) -> Option<Quoted> {
        let Some(Stop::PlanPlace {
            entry,
            block,
            place,
            nth,
        }) = &self.on
        else {
            return None;
        };
        self.quoted_place(entry, block, (place, *nth))
    }

    /// What a note on a place quotes. The place comes with which one it is of those the block says
    /// of it.
    pub(super) fn quoted_place(
        &self,
        entry: &str,
        block: &str,
        on: (&PlanPlace, usize),
    ) -> Option<Quoted> {
        let plan = self.plan_in(entry)?;
        let words = words_at(plan.block(block)?, on)?;
        Some(plan.quoted(on.0, words.to_string()))
    }

    /// What the last line of a card says it opens.
    pub(super) fn name_of_the_sources(&self, entry: &str, block: &str) -> Option<String> {
        match &self.plan_in(entry)?.block(block)?.body {
            PlanBlockBody::Source { link, .. } => Some(link.label.clone()),
            _ => None,
        }
    }

    /// What the link of `block` that leads to `to` says.
    pub(super) fn label_of_the_link(
        &self,
        entry: &str,
        block: &str,
        to: &PlanTarget,
    ) -> Option<String> {
        let plan = self.plan_in(entry)?;
        let links = links_of(plan.block(block)?);
        let link = links.into_iter().find(|link| link.to == *to)?;
        Some(link.label.clone())
    }

    /// How the box stands with the note a link leaves, or `None` where nobody takes one.
    pub(super) fn note_of_the_link(&self, entry: &str, to: &PlanTarget) -> Option<NoteOn> {
        let PlanTarget::Note { place, text } = to else {
            return None;
        };
        let place = self.plan_in(entry)?.quoted(place, String::new());
        self.window.note_on(&place, text)
    }

    /// Goes where words of the card of `entry` lead.
    pub(super) fn follow_the_link(&mut self, entry: &str, to: PlanTarget) -> Turn {
        let Some(plan) = self.plan_in(entry) else {
            return Turn::default();
        };
        match to {
            PlanTarget::Block { block, place } => {
                self.go_to_block(entry, &block, place.as_ref());
                Turn::default()
            }
            PlanTarget::Evidence { evidence } => {
                let about = about(evidence, plan.document);
                self.open_evidence(Evidence::new(about))
            }
            PlanTarget::Note { place, text } => {
                let place = plan.quoted(&place, String::new());
                // The box grows with the note, over the rows the link may be in.
                self.keeps_in_view = true;
                self.act(Action::Note { place, text })
            }
        }
    }

    /// Puts a block of a card on top, or one place of it, with a mark at its side for a moment.
    pub(super) fn go_to_block(&mut self, entry: &str, block: &str, place: Option<&PlanPlace>) {
        let Some(plan) = self
            .plan_in(entry)
            .filter(|plan| plan.block(block).is_some())
        else {
            return;
        };
        let folded = self.is_card_folded(entry, plan.card);
        // A folded round has no rows yet: its card tells which ones it will have.
        let says = |place: &&PlanPlace| {
            let held = plan.block(block);
            held.is_some_and(|held| words_at(held, (*place, 0)).is_some())
        };
        let place = place.filter(|place| !folded || says(place));
        let row = place.map(ToString::to_string);
        let piece = PieceId::Block {
            entry: entry.to_string(),
            block: block.to_string(),
            row: row.clone().unwrap_or_default(),
        };
        let pane = &self.laid.thread;
        let at = pane.roll.row_of(&piece);
        let mark = row.clone().filter(|_| folded || at.is_some());
        let starts = pane.roll.rows_of_block(entry, block);
        let starts = starts.map(|rows| rows.start).filter(|_| !folded);
        let mut first = None;
        self.position = if let Some(starts) = starts {
            let at = at.unwrap_or(starts);
            // The heading says what the place is of, while there is room for both.
            let near = at.saturating_sub(starts) < pane.height / HEADING_PART;
            let top = if near { starts } else { at };
            let mut stops = pane.roll.stops().skip_while(|(held, _)| *held < at);
            first = stops.next().map(|(_, stop)| stop.clone());
            Position::at(pane, top.min(pane.last_top()), &self.position)
        } else {
            Position::on(piece, pane, &self.position)
        };
        if folded {
            self.fold(Fold::Round(entry.to_string()), true);
        }
        self.mark = Some(Landing::on(
            entry,
            Some((block.to_string(), mark)),
            self.now,
        ));
        if self.laid.covers == Some(Keyboard::Evidence) {
            self.evidence = None;
        }
        // Somebody about to sign goes on where they were.
        if self.confirmation().is_none() {
            self.keyboard = Keyboard::Run;
            self.writes = false;
            self.on = first;
        }
    }

    /// The part of a card that a person reads, by its entry and its block: the one the cursor is
    /// in while it shows, else the one at the top.
    pub(crate) fn part_read(&self, pane: &Pane) -> Option<(&str, &str)> {
        let roll = &pane.roll;
        let on = self.on.as_ref().filter(|on| {
            let row = roll.row_with(on);
            row.is_some_and(|row| pane.shown().contains(&row))
        });
        let cursor = on.and_then(Stop::in_block);
        let open = |entry: &str| {
            let plan = self.plan_in(entry)?;
            (!self.is_card_folded(entry, plan.card)).then_some(plan)
        };
        let top = roll.piece_of(pane.top);
        let top = top.and_then(|id| Some((id.entry()?, id.block().unwrap_or_default())));
        let seen = roll.shown(pane.top, pane.height);
        let below = seen.filter_map(|(piece, _)| Some((piece.id.entry()?, "")));
        let mut parts = cursor.into_iter().chain(top).chain(below);
        let (plan, block) = parts.find_map(|(entry, block)| Some((open(entry)?, block)))?;
        let at = plan.card.blocks.iter().position(|held| held.id == block);
        let before = plan.card.blocks.iter().take(at.map_or(0, |at| at + 1));
        let named = before.rev().find(|held| held.index.is_some());
        let named = named.map(|held| held.id.as_str());
        let part = named.or_else(|| indexed(plan.card).next().map(|(id, _)| id))?;
        Some((plan.id, part))
    }

    /// The part of the same card `by` places away. Back from inside a part is to where it starts.
    pub(super) fn part_beside(&self, by: isize) -> Option<(String, String)> {
        let pane = &self.laid.thread;
        if self.laid.covers.is_some() || self.confirmation().is_some() {
            return None;
        }
        let (entry, part) = self.part_read(pane)?;
        let starts = pane.roll.rows_of_block(entry, part)?.start;
        let to = |part: &str| Some((entry.to_string(), part.to_string()));
        if by < 0 && starts < pane.top {
            return to(part);
        }
        let parts: Vec<&str> = indexed(self.plan_in(entry)?.card)
            .map(|(id, _)| id)
            .collect();
        let at = parts.iter().position(|held| *held == part)?;
        to(parts.get(at.checked_add_signed(by)?)?)
    }

    pub(super) fn go_to_the_part_beside(&mut self, by: isize) {
        if let Some((entry, part)) = self.part_beside(by) {
            self.go_to_block(&entry, &part, None);
        }
    }

    /// Tells the run which places of its decision the reader had in front of them on the card, as
    /// the ones that open beside it do. The card can be read before the decision is.
    pub(super) fn tell_what_was_read(&mut self) -> Turn {
        let pane = &self.laid.thread;
        let shown = pane.shown();
        let mut parts = Vec::new();
        let mut fresh = Vec::new();
        for plan in self
            .plans()
            .filter(|plan| plan.card.standing != PlanStanding::Replaced)
        {
            for block in &plan.card.blocks {
                let Some(part) = place_read_in(block) else {
                    continue;
                };
                let name = (plan.id.to_string(), block.id.clone());
                let rows = pane.roll.rows_of_block(plan.id, &block.id);
                let in_sight = rows.is_some_and(|rows| {
                    let seen = rows
                        .end
                        .min(shown.end)
                        .saturating_sub(rows.start.max(shown.start));
                    seen * READ_PART >= rows.len() && seen > 0
                });
                if in_sight || self.read_on_cards.contains(&name) {
                    parts.push((part, plan.document.clone()));
                    fresh.push(name);
                }
            }
        }
        self.read_on_cards.extend(fresh);
        let mut calls = Vec::new();
        for (part, document) in parts {
            let opened = Action::Opened {
                part,
                document: Some(document),
            };
            calls.extend(self.window.act(opened, self.now).send);
        }
        Turn::calls(calls.into_iter().map(RunCall::from))
    }

    /// The block of the card of `document` where a place of a decision is read, for a list that
    /// names it.
    pub(super) fn block_of_the_place(
        &self,
        document: &Digest,
        name: &str,
    ) -> Option<(Part, String, String)> {
        let sought = Part::parse(name).ok()?;
        let plan = self.plans().find(|plan| plan.document == document)?;
        let mut blocks = plan.card.blocks.iter();
        let block = blocks.find(|block| place_read_in(block).as_ref() == Some(&sought))?;
        let block = block.id.clone();
        Some((sought, plan.id.to_string(), block))
    }

    /// Goes to a choice of the last card of a plan, for words that cite it.
    pub(super) fn go_to_the_choice(&mut self, document: &Digest, choice: &TaskId) {
        let place = PlanPlace {
            part: Part::Choice { id: choice.clone() },
            passage: None,
        };
        let plan = self.plans().find(|plan| plan.document == document);
        let found = plan.and_then(|plan| {
            let of_choices = |block: &&PlanBlock| place_read_in(block) == Some(Part::Choices);
            let mut blocks = plan.card.blocks.iter().filter(of_choices);
            let block = blocks.find(|block| words_at(block, (&place, 0)).is_some())?;
            Some((plan.id.to_string(), block.id.clone()))
        });
        if let Some((entry, block)) = found {
            self.go_to_block(&entry, &block, Some(&place));
        }
    }

    /// Enter on a place: a step opens beside the card, and the words of any other go to the box, or
    /// to the side chat where the box takes none.
    pub(super) fn press_the_place(
        &mut self,
        entry: &str,
        block: &str,
        on: (&PlanPlace, usize),
    ) -> Turn {
        if let Part::Step { step } = &on.0.part {
            let evidence = PlanEvidence::Step { step: step.clone() };
            return self.follow_the_link(entry, PlanTarget::Evidence { evidence });
        }
        let Some(quoted) = self.quoted_place(entry, block, on) else {
            return Turn::default();
        };
        if self.window.quoting().is_some() {
            self.act(Action::Quote(quoted))
        } else {
            self.act(Action::Chat(ChatAct::About(quoted)))
        }
    }

    /// Who worked on a step of the last entry of its plan, and whether somebody does now.
    pub(crate) fn work_on(&self, document: &Digest, step: &TaskId) -> Work {
        let Some(plan) = self.plans().find(|plan| plan.document == document) else {
            return Work::default();
        };
        let line = plan.card.steps().find(|line| line.step.id == *step);
        Work {
            is_working: line.is_some_and(|line| line.state == PlanStepState::Running),
            sessions: plan.sessions.get(step).cloned().unwrap_or_default(),
        }
    }

    /// The steps of a plan, in the order of its card.
    pub(super) fn steps_beside(&self, document: &Digest) -> Vec<TaskId> {
        let card = self.card_of(document);
        let steps = card.into_iter().flat_map(PlanCard::steps);
        steps.map(|line| line.step.id.clone()).collect()
    }
}
