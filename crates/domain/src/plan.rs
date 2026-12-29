//! A plan: what an agent proposes to do, as data a person judges before saying yes.
//!
//! An agent writes a [`PlanDocument`], whatever the plan is about: one word on a button, a
//! database that moves, a trip for nine people. It says what changes and why, what gets
//! worse, how far there is a way back, and what nobody checked. It holds no layout: a picture is
//! its numbers ([`picture`]), and what one part says of another names it by its address
//! ([`Part`]).
//!
//! What follows from a plan is computed here and an agent never writes it: when each step happens
//! and which ones set the end ([`schedule`]), what building it takes by what earlier runs took
//! ([`forecast`]), what is wrong with it ([`check`]), what moved between two rounds ([`rounds`]) and
//! which tests from before the run it changes ([`existing_tests`]). The daemon words all of it once
//! for every screen ([`telling`]): the result is a [`card`] and, where somebody says yes to it, an
//! [`approval`]. Where each step stands while a run builds the plan, and what can happen next, is
//! read from the log ([`work`]), and so is what the run changed besides ([`difference`]).
//!
//! A step is a piece of a plan. A task is the work of the engine on one step, so the events of a
//! run name the step they build with a [`TaskId`].
//!
//! To add something a plan says: its field here, its rule in [`check`] when it can be wrong, its
//! place in [`Part`] when a person can write about it, and its block in the card.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use jiff::civil::Date;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::document::{Part, PartError, Passage, TaskCriterion};
use crate::id::{DurationSpec, TaskId};

pub mod approval;
pub mod card;
#[cfg(feature = "full")]
pub mod check;
#[cfg(feature = "full")]
pub mod difference;
mod example;
#[cfg(feature = "full")]
pub mod existing_tests;
#[cfg(feature = "full")]
pub mod figures;
mod files;
pub mod forecast;
mod order;
pub mod picture;
pub mod rounds;
pub mod schedule;
#[cfg(feature = "full")]
pub mod svg;
#[cfg(feature = "full")]
pub mod telling;
pub mod work;
pub(crate) mod written;

pub use files::{PlannedFile, PlannedPiece};
pub use picture::Picture;
pub use written::Amount;

/// What an agent proposes to do. Not the plan as a person reads it, which the daemon words from
/// this one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanDocument {
    /// What is true when it is done, in one sentence somebody can check later.
    pub claim: String,
    pub why: Why,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<Picture>,
    /// What deserves a look before the yes, three at most: what has no way back, what stays
    /// unprotected, what only the person can know.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub look_first: Vec<Warning>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outcomes: Vec<Outcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub how: Option<How>,
    pub steps: Vec<PlanStep>,
    /// The day the first step can start. Only a plan that happens on dates has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<written::Day>")]
    pub starts: Option<Date>,
    /// The date the plan is about: an opening, a trip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<KeyDate>,
    /// What is paid besides the work of the agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub money: Option<Budget>,
    /// What the agents' work may cost, as its author guesses it. Earlier runs say it better, and
    /// then nobody reads this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_cost: Option<Amount>,
    /// How all of it goes back while it still can: `one revert`, `one switch, in a minute`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub way_back: Option<String>,
    /// What stays true from the yes until the next question: `The old database keeps serving
    /// everyone.`, `Nothing is signed or paid yet.`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meanwhile: Option<String>,
    /// What it touches that is not a file of the repository: people, companies, services.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outside: Vec<Outside>,
    /// The types and signatures one step leaves to others.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shapes: Vec<PlanShape>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<PlanChoice>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub risks: Vec<Risk>,
    pub limits: Limits,
    pub sources: PlanSources,
}

/// Why it is worth doing now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Why {
    pub reason: String,
    /// Where the reason comes from: a file with its line, a work item, a message.
    pub from: Vec<String>,
}

/// Something to look at before saying yes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Warning {
    pub what: String,
    /// What the person has to weigh, or what the plan did about it.
    pub why: String,
    /// The part of the plan that says more: `choice:dead-address`, `step:switch`, `2@risks`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "written::place"
    )]
    #[schemars(with = "Option<written::Address>")]
    pub about: Option<PlanPlace>,
    /// What the person can add to the plan with one press: `Keep a copy for 90 days`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add: Option<String>,
}

/// Something of a plan somebody can point at: a part of it, or some of the items of a part that is
/// a list.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct PlanPlace {
    pub part: Part,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passage: Option<Passage>,
}

/// One thing as it is today and as the plan leaves it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    pub what: String,
    /// Absent when there is nothing like it today.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub today: Option<String>,
    pub after: String,
    pub checked: Checked,
    /// It gets worse than it is, and the plan accepts that.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub worse: bool,
}

/// How somebody can tell that an outcome came true.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub enum Checked {
    /// A step brings it. Its criteria prove it, unless `how` says how it is known once the step is
    /// over: `Measured the first night after step 8`.
    By {
        step: TaskId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        how: Option<String>,
    },
    /// No step brings it on its own and nothing the engine runs proves it, so it says how to know:
    /// `Worked out, not tested`, `You look at it`.
    Said(String),
}

/// How it works, for somebody who does not know the subject.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct How {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parts: Option<HowParts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow: Option<Follow>,
}

/// The parts it is made of, in the order the thing goes through them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HowParts {
    pub title: String,
    pub parts: Vec<picture::Piece>,
}

/// One real case, followed from end to end: an invoice, a download, a person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Follow {
    pub title: String,
    pub rows: Vec<FollowRow>,
}

/// One moment of the case that is followed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FollowRow {
    /// `10:02:11`, `30 s`, `If not`.
    pub at: String,
    pub what: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<TaskId>,
}

/// One piece of a plan: what somebody does, how it is proven and how far it can go back. Not a
/// step of the workflow, which writes, approves or builds the whole plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanStep {
    pub id: TaskId,
    pub title: String,
    /// What it does, in one or two sentences anybody understands.
    pub does: String,
    /// How long it takes by its author's guess: `9m`, `2h`, `5d`.
    #[serde(with = "written::duration")]
    #[schemars(with = "written::Length")]
    pub takes: DurationSpec,
    /// Where an agent may write to build it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub criteria: Vec<TaskCriterion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<PlannedChange>,
    /// The shapes of other steps it is built on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uses: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<TaskId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invariants: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// Why nothing of its own fails before the work, when that is so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unproven: Option<String>,
    /// The first day it can start, when something outside the plan sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<written::Day>")]
    pub not_before: Option<Date>,
    /// Who does it, when no agent builds it from this plan: a person, a company, an agent of
    /// another step of the workflow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub who: Option<String>,
    /// What it leaves in somebody's hands: `The permit, on the wall`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaves: Option<String>,
    /// What it sends or what somebody signs. A yes to the step is a yes to this text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wording: Option<Wording>,
    /// The stretch of the plan it belongs to: `Prepare`, `Switch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// What a person decides right before it starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_first: Option<AskFirst>,
    #[serde(default, skip_serializing_if = "Undo::is_free")]
    pub undo: Undo,
}

/// A text that goes out word for word: an email, the terms of a contract. One paragraph a line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Wording {
    /// What it is: `The email`, `What you sign`.
    pub title: String,
    pub text: String,
}

/// What a person decides before a step starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AskFirst {
    /// What whoever answers the run does, as an order that reads after `You`: `Let go of the old
    /// table`. It asks nothing and names nobody.
    pub what: String,
    /// What has to be so for it to be asked, as the end of a sentence: `after 4 days with no
    /// difference`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    /// How long passes between the steps before it and the question.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "written::duration_or_none"
    )]
    #[schemars(with = "Option<written::Length>")]
    pub wait: Option<DurationSpec>,
    /// The day it is asked. What it waits for is done by then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<written::Day>")]
    pub on: Option<Date>,
}

/// How a step goes back.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Undo {
    /// It goes back at no cost.
    #[default]
    Free,
    /// Going back costs something. A sentence says who loses what: `the hotel keeps $558`.
    Costs(String),
    /// Nothing takes it back, and it says why: `the old table misses the newest invoices`.
    Never(String),
}

/// An edit planned inside a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlannedChange {
    /// The file.
    pub at: String,
    pub what: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// The date a plan is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct KeyDate {
    /// What happens then, in one word: `Opens`, `When`.
    pub name: String,
    #[schemars(with = "written::Day")]
    pub on: Date,
    /// The last day, when it lasts more than one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<written::Day>")]
    pub until: Option<Date>,
}

/// What a plan pays for, besides the work of the agents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    /// `Where the $48,300 goes`.
    pub title: String,
    /// The sign of the currency: `$`, `€`.
    pub currency: String,
    pub rows: Vec<BudgetRow>,
    /// What the rows add up to.
    pub total: Amount,
    /// The most it may cost, for everybody.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_most: Option<Amount>,
    /// How many people share it, when it is told for each one. The rows and the total are then for
    /// one of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub people: Option<u32>,
    /// What it goes on costing after the plan is done: `$64 more a month`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

/// One thing a plan pays for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BudgetRow {
    pub what: String,
    pub amount: Amount,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<TaskId>,
}

/// Something a plan touches that is not a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Outside {
    /// `The owner of 812 Defensa`, `The production database`.
    pub what: String,
    /// What happens with it: `a lease for 3 years`.
    pub note: String,
    pub touch: Touch,
    /// How many there are of `unit`.
    #[serde(default = "Outside::one", skip_serializing_if = "Outside::is_one")]
    pub count: u32,
    /// What it is counted as, one of them: `person`, `contract`. Absent for what is not counted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<TaskId>,
}

/// What a plan does with something it touches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Touch {
    New,
    Changes,
    Reads,
}

/// A type or a signature one step owns and others are built on, through their `uses`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanShape {
    pub name: String,
    pub owner: TaskId,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// What an agent decided for the person, with what it passed over. Not an engine `Decision`, which
/// somebody answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanChoice {
    pub id: TaskId,
    pub question: String,
    pub picked: PlanOption,
    pub others: Vec<PlanOption>,
    /// What the options are compared on: `Rent a month`, `Way back`. Each option then gives one
    /// value for each, in this order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compared_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<TaskId>,
    /// The questions somebody asked that it answers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<String>,
}

/// One way to settle a choice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanOption {
    pub name: String,
    /// Why it was taken, or what it would cost to take it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub says: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<String>,
}

/// Something that can go wrong. All three are written: a risk nobody would notice, or that nobody
/// knows how to answer, is not yet thought through.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Risk {
    pub what: String,
    /// How somebody would notice.
    pub shows: String,
    /// What is done then.
    pub then: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<TaskId>,
}

/// Where a plan ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// What stays as it is, near what changes.
    pub same: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<LeftOut>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unchecked: Vec<Unchecked>,
}

/// Something somebody could expect from the plan and does not get.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LeftOut {
    pub what: String,
    /// Why it is out, and what adding it would cost.
    pub why: String,
    /// Leaving it out leaves something without protection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unprotected: bool,
}

/// Something the plan takes for true and nobody checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Unchecked {
    /// `That the building has power for the oven`.
    pub what: String,
    pub why: String,
    /// The step that finds out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<TaskId>,
}

/// What its author read to write it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanSources {
    pub read: Vec<String>,
    /// What it could not read, and why: `The dashboard: it asks for a sign-in`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missed: Vec<String>,
}

impl PlanDocument {
    #[must_use]
    pub fn step(&self, id: &TaskId) -> Option<&PlanStep> {
        self.steps.iter().find(|step| step.id == *id)
    }

    /// The number a person knows a step by: its place in the plan, from one.
    #[must_use]
    pub fn number(&self, id: &TaskId) -> Option<usize> {
        let at = self.steps.iter().position(|step| step.id == *id)?;
        Some(at + 1)
    }

    /// What `step` waits for: the steps it names and the owners of the shapes it is built on.
    #[must_use]
    pub fn waits_for<'a>(&'a self, step: &'a PlanStep) -> BTreeSet<&'a TaskId> {
        let owners = step.uses.iter().filter_map(|used| {
            let shape = self.shapes.iter().find(|shape| shape.name == *used)?;
            Some(&shape.owner)
        });
        let named = step.depends_on.iter().chain(owners);
        named.filter(|id| **id != step.id).collect()
    }

    /// Whether something in the middle of it stops whoever builds it: a person who decides, a step
    /// somebody else does, or a day that has to come.
    #[must_use]
    pub fn has_a_stop(&self) -> bool {
        !self.stops().is_empty()
    }

    /// Each of those, by its pointer: `/steps/2/ask_first`.
    #[must_use]
    pub fn stops(&self) -> Vec<String> {
        let of_a_step = |(nth, step): (usize, &PlanStep)| {
            let fields = [
                ("who", step.who.is_some()),
                ("ask_first", step.ask_first.is_some()),
                ("not_before", step.not_before.is_some()),
            ];
            let there = fields.into_iter().filter(|(_, is_there)| *is_there);
            there.map(move |(field, _)| format!("/steps/{nth}/{field}"))
        };
        let first_day = self.starts.map(|_| "/starts".to_owned());
        let steps = self.steps.iter().enumerate().flat_map(of_a_step);
        first_day.into_iter().chain(steps).collect()
    }

    /// Everything `step` waits for, straight or through others, by the number of each.
    #[must_use]
    pub fn all_before(&self, step: &TaskId) -> BTreeMap<&TaskId, usize> {
        let numbered = self.steps.iter().zip(1..);
        let before = numbered.filter(|(other, _)| {
            other.id != *step
                && self
                    .with_dependents([other.id.clone()].into())
                    .contains(step)
        });
        before.map(|(other, number)| (&other.id, number)).collect()
    }

    /// `steps` and every one that waits for them, straight or through others.
    #[must_use]
    pub fn with_dependents(&self, steps: BTreeSet<TaskId>) -> BTreeSet<TaskId> {
        self.undone_without(steps, &BTreeSet::new())
    }

    /// What stays undone when nobody does `steps`: them and every one that waits for them, straight
    /// or through others. One of `done` is done, and holds back none of those that wait for it.
    #[must_use]
    pub fn undone_without(
        &self,
        steps: BTreeSet<TaskId>,
        done: &BTreeSet<TaskId>,
    ) -> BTreeSet<TaskId> {
        let mut undone = steps;
        undone.retain(|step| !done.contains(step));
        loop {
            let reached = undone.len();
            for step in self.steps.iter().filter(|step| !done.contains(&step.id)) {
                if self.waits_for(step).iter().any(|id| undone.contains(*id)) {
                    undone.insert(step.id.clone());
                }
            }
            if undone.len() == reached {
                return undone;
            }
        }
    }
}

impl PlanPlace {
    /// Reads an address: `risks`, `2@risks`, `choice:dead-address`.
    pub fn parse(raw: &str) -> Result<Self, PartError> {
        let (passage, part) = Passage::parse_address(raw)?;
        Ok(Self { part, passage })
    }

    /// The `nth` item of a part that is a list, from one.
    #[must_use]
    pub fn item(part: Part, nth: usize) -> Self {
        let nth = u32::try_from(nth).unwrap_or(u32::MAX);
        Self {
            part,
            passage: Passage::new(nth, nth).ok(),
        }
    }
}

impl From<Part> for PlanPlace {
    fn from(part: Part) -> Self {
        Self {
            part,
            passage: None,
        }
    }
}

impl fmt::Display for PlanPlace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.passage {
            Some(passage) => write!(f, "{passage}@{}", self.part),
            None => self.part.fmt(f),
        }
    }
}

impl PlanStep {
    /// The files its changes name, exposed to expressions as `task.files`.
    #[must_use]
    pub fn files(&self) -> Vec<String> {
        self.changes
            .iter()
            .map(|change| change.at.clone())
            .collect()
    }

    /// The files its criteria name as the proof of the step.
    pub fn proof_files(&self) -> impl Iterator<Item = &str> {
        let proofs = self.criteria.iter().flat_map(|criterion| match criterion {
            TaskCriterion::Cmd { proof, .. } | TaskCriterion::Run { proof, .. } => proof.as_slice(),
            TaskCriterion::Gone { .. } => &[],
        });
        proofs.map(String::as_str)
    }

    /// Whether something of its own fails today and passes once it is done. A guard only holds
    /// what already holds.
    #[must_use]
    pub fn proves_itself(&self) -> bool {
        self.criteria.iter().any(|criterion| match criterion {
            TaskCriterion::Cmd { guard, .. } | TaskCriterion::Run { guard, .. } => !guard,
            TaskCriterion::Gone { .. } => true,
        })
    }

    /// Whether an agent builds it from the plan. Somebody else does the others.
    #[must_use]
    pub const fn is_built(&self) -> bool {
        self.who.is_none()
    }
}

impl Undo {
    #[must_use]
    pub const fn is_free(&self) -> bool {
        matches!(self, Self::Free)
    }
}

impl Outside {
    const fn one() -> u32 {
        1
    }

    #[allow(clippy::trivially_copy_pass_by_ref)] // The signature serde calls.
    const fn is_one(count: &u32) -> bool {
        *count == 1
    }
}

impl fmt::Display for Touch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::New => "new",
            Self::Changes => "changes",
            Self::Reads => "reads",
        })
    }
}
