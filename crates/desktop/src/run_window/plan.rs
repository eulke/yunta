//! The plans of a thread, and what a person can go to in one.
//!
//! A plan stands in the thread as its [`PlanCard`]. What it says in its card is a [`CardPart`] a
//! person goes to; what it says of one step, or of all of them, is [`Evidence`] that opens beside.

use yunta_domain::document::Part;
use yunta_domain::id::{Digest, SessionId, TaskId};
use yunta_domain::plan::card::{PlanBlock, PlanBlockBody, PlanCard, PlanStepState};
use yunta_domain::plan::PlanPlace;
use yunta_protocol::thread::{ThreadEntry, ThreadEntryBody};
use yunta_render::run_window::evidence::steps_of;

use super::Evidence;

/// A plan of the thread, with the entry that shows it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PlanInThread<'a> {
    pub(crate) entry: &'a str,
    pub(crate) document: &'a Digest,
    pub(crate) card: &'a PlanCard,
}

/// A part of the card of a plan: a block, or a place of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardPart {
    pub entry: String,
    pub block: String,
    pub place: Option<PlanPlace>,
}

impl CardPart {
    /// The block it is in.
    pub(crate) fn whole(&self) -> Self {
        Self {
            place: None,
            ..self.clone()
        }
    }
}

pub(crate) fn plans(entries: &[ThreadEntry]) -> impl DoubleEndedIterator<Item = PlanInThread<'_>> {
    entries.iter().filter_map(|entry| match &entry.body {
        ThreadEntryBody::Plan { document, card, .. } => Some(PlanInThread {
            entry: &entry.id,
            document,
            card,
        }),
        _ => None,
    })
}

/// The place of a decision that `block` says, for the kinds a person has read once they are in
/// front of them.
pub(crate) const fn read_where_it_stands(block: &PlanBlock) -> Option<&'static str> {
    match &block.body {
        PlanBlockBody::Choices { .. } => Some("choices"),
        PlanBlockBody::Limits { .. } => Some("left_out"),
        PlanBlockBody::Risks { .. } => Some("risks"),
        _ => None,
    }
}

/// Where the card of the plan `of` a decision says a `place` of it. `None` for what it does not
/// say.
pub(crate) fn card_part_of(
    entries: &[ThreadEntry],
    of: Option<&Digest>,
    place: &str,
) -> Option<CardPart> {
    let plan = plans(entries).rfind(|plan| Some(plan.document) == of)?;
    let mut blocks = plan.card.blocks.iter();
    let block = blocks.find(|block| read_where_it_stands(block) == Some(place))?;
    Some(CardPart {
        entry: plan.entry.to_string(),
        block: block.id.clone(),
        place: None,
    })
}

/// Where the card of `document` says a choice.
pub(crate) fn choice_part_in(
    entries: &[ThreadEntry],
    document: &Digest,
    choice: &TaskId,
) -> Option<CardPart> {
    let part = Part::Choice { id: choice.clone() };
    let plan = plans(entries).rfind(|plan| plan.document == document)?;
    let says = |block: &&PlanBlock| matches!(block.body, PlanBlockBody::Choices { .. });
    let block = plan.card.blocks.iter().find(says)?;
    Some(CardPart {
        entry: plan.entry.to_string(),
        block: block.id.clone(),
        place: Some(PlanPlace {
            part,
            passage: None,
        }),
    })
}

/// Who worked in a step of a plan, and whether somebody does now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Work {
    pub(crate) sessions: Vec<SessionId>,
    pub(crate) goes_on: bool,
}

/// The work on `step` that the plan of `entry` tells.
pub(crate) fn work_on(entries: &[ThreadEntry], entry: &str, step: &TaskId) -> Work {
    let told = entries.iter().find(|held| held.id == entry);
    let Some(ThreadEntryBody::Plan { sessions, card, .. }) = told.map(|held| &held.body) else {
        return Work::default();
    };
    let line = steps_of(card).find(|line| line.step.id == *step);
    Work {
        sessions: sessions.get(step).cloned().unwrap_or_default(),
        goes_on: line.is_some_and(|line| line.state == PlanStepState::Working),
    }
}

impl Evidence {
    /// The plan it is of, by the entry that shows it.
    pub(crate) fn plan_in<'a>(&self, entries: &'a [ThreadEntry]) -> Option<PlanInThread<'a>> {
        let document = self.document()?;
        let step = match self {
            Self::Step { step, .. } => Some(step),
            _ => None,
        };
        plans(entries).rfind(|plan| {
            let has = |step: &TaskId| steps_of(plan.card).any(|line| line.step.id == *step);
            plan.document == document && step.is_none_or(has)
        })
    }
}
