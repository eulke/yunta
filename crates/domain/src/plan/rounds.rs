//! What moved between two rounds of a plan.
//!
//! A person asks for a change and gets the plan again. They want to see what their words moved
//! and nothing else, so the card marks it from here. The engine asks something else of the same two
//! plans: which steps to build again ([`PlanDocument::impacted_steps`]).

use std::collections::{BTreeMap, BTreeSet};

use super::{PlanDocument, PlanPlace, PlanStep};
use crate::document::Part;
use crate::id::TaskId;

/// How a plan differs from the one of the round before.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Moved {
    /// What the claim said.
    pub claim: Option<String>,
    pub how: bool,
    /// The choices that take another option now, or that were not there.
    pub choices: Vec<TaskId>,
    pub steps: BTreeMap<TaskId, StepMoved>,
    /// The steps that are no longer there.
    pub dropped: Vec<PlanStep>,
    /// The outcomes that say something else, by their place now.
    pub outcomes: BTreeMap<usize, OutcomeMoved>,
    /// What is new, or says something else, in the lists with no names of their own: what to look
    /// at first, the risks and the limits.
    pub items: BTreeSet<PlanPlace>,
}

/// How a step differs from what it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepMoved {
    New,
    Changed {
        /// What its title said, when it says something else now.
        title: Option<String>,
    },
}

/// How an outcome differs from what it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutcomeMoved {
    New,
    /// What it said would be true after.
    After(String),
    /// It leaves the same, and what it says of today or of how it is checked is not the same.
    Detail,
}

impl PlanDocument {
    /// The steps that are not in `before` as they are here. Not [`Self::impacted_steps`], which
    /// adds the ones that stayed as they were and depend on them.
    #[must_use]
    pub fn changed_steps(&self, before: &Self) -> BTreeSet<TaskId> {
        let changed = self
            .steps
            .iter()
            .filter(|step| !before.steps.contains(step));
        changed.map(|step| step.id.clone()).collect()
    }

    /// The steps to build and judge again after an edit of the plan. What every builder reads, or
    /// another order of the steps, touches them all. A change inside one step reaches the ones
    /// that wait for it. The rest of a plan is for the person who answers it and touches none.
    #[must_use]
    pub fn impacted_steps(&self, before: &Self) -> BTreeSet<TaskId> {
        let ids = self.steps.iter().map(|step| &step.id);
        let every_builder_reads_the_same = self.how == before.how
            && self.choices == before.choices
            && self.shapes == before.shapes
            && self.limits == before.limits
            && ids.clone().eq(before.steps.iter().map(|step| &step.id));
        if !every_builder_reads_the_same {
            return ids.cloned().collect();
        }
        self.with_dependents(self.changed_steps(before))
    }
}

impl Moved {
    #[must_use]
    pub fn between(before: &PlanDocument, now: &PlanDocument) -> Self {
        Self {
            claim: (before.claim != now.claim).then(|| before.claim.clone()),
            how: before.how != now.how,
            choices: choices(before, now),
            steps: steps(before, now),
            dropped: dropped(before, now),
            outcomes: outcomes(before, now),
            items: items(before, now),
        }
    }
}

fn items(before: &PlanDocument, now: &PlanDocument) -> BTreeSet<PlanPlace> {
    let (was, limits) = (&before.limits, &now.limits);
    let first = other(&before.look_first, &now.look_first, Part::LookFirst);
    let risks = other(&before.risks, &now.risks, Part::Risks);
    let same = other(&was.same, &limits.same, Part::Same);
    let left_out = other(&was.left_out, &limits.left_out, Part::LeftOut);
    let unchecked = other(&was.unchecked, &limits.unchecked, Part::Unchecked);
    let items = first.chain(risks).chain(same).chain(left_out);
    items.chain(unchecked).collect()
}

/// The items of a list that were not in it as they are now.
fn other<'a, T: PartialEq>(
    before: &'a [T],
    now: &'a [T],
    part: Part,
) -> impl Iterator<Item = PlanPlace> + 'a {
    let numbered = now.iter().zip(1..);
    let other = numbered.filter(|(item, _)| !before.contains(item));
    other.map(move |(_, nth)| PlanPlace::item(part.clone(), nth))
}

fn choices(before: &PlanDocument, now: &PlanDocument) -> Vec<TaskId> {
    let moved = now.choices.iter().filter(|choice| {
        let was = before.choices.iter().find(|was| was.id == choice.id);
        was.is_none_or(|was| was.picked.name != choice.picked.name)
    });
    moved.map(|choice| choice.id.clone()).collect()
}

fn steps(before: &PlanDocument, now: &PlanDocument) -> BTreeMap<TaskId, StepMoved> {
    let moved = now.steps.iter().filter_map(|step| {
        let moved = match before.step(&step.id) {
            None => StepMoved::New,
            Some(was) if was == step => return None,
            Some(was) => StepMoved::Changed {
                title: (was.title != step.title).then(|| was.title.clone()),
            },
        };
        Some((step.id.clone(), moved))
    });
    moved.collect()
}

fn dropped(before: &PlanDocument, now: &PlanDocument) -> Vec<PlanStep> {
    let dropped = before
        .steps
        .iter()
        .filter(|step| now.step(&step.id).is_none());
    dropped.cloned().collect()
}

/// An outcome is the same one when it speaks of the same thing: it has no other name.
fn outcomes(before: &PlanDocument, now: &PlanDocument) -> BTreeMap<usize, OutcomeMoved> {
    let moved = now.outcomes.iter().enumerate().filter_map(|(at, outcome)| {
        let was = before.outcomes.iter().find(|was| was.what == outcome.what);
        let moved = match was {
            None => OutcomeMoved::New,
            Some(was) if was == outcome => return None,
            Some(was) if was.after == outcome.after => OutcomeMoved::Detail,
            Some(was) => OutcomeMoved::After(was.after.clone()),
        };
        Some((at, moved))
    });
    moved.collect()
}
