//! How a plan is told: the order, the words and the numbers of its card, once for every screen.
//!
//! [`Telling`] is what is known of a plan when somebody reads it: the document, what the round
//! before said, how building it goes, what earlier runs took. [`Telling::card`] turns it into the
//! [`PlanCard`] a screen paints and [`Telling::panes`] into what opens beside it. Neither reads
//! anything else, so the same telling always gives the same card, and a test needs no run.
//!
//! The question a reader has changes three times, and the order of the card with it
//! ([`Stands`]). Before the yes it is "do I agree?": what to look at first, and what gets worse.
//! While it is built it is "where is it?", so the steps go first. Once it is built it is "did I get
//! it?", and what differs from the approved plan opens the card.
//!
//! A part with nothing to say has no block. What was considered and came out empty is said in one
//! line at the end, because a person cannot tell an absent risk from a forgotten one.
//!
//! Its texts come from a plan already cleaned of the machine's secrets.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::sync::Arc;

use serde_json::Value;

use self::line::Line;
use super::card::{
    ChoiceView, FirstRow, FollowLine, FollowView, LimitGroup, LimitRow, OptionView, OutcomeRow,
    OutcomeStands, Painted, PlanBlock, PlanBlockBody, PlanCard, PlanEvidence, PlanLink,
    PlanStanding, PlanStepState, PlanTarget, RiskRow, StepRef, TitledParts, Worded,
};
use super::existing_tests::ExistingTests;
use super::figures::{sentence, spelled};
use super::forecast::{Forecast, Pace, Said};
use super::picture::Drawing;
use super::rounds::{Moved, OutcomeMoved, StepMoved};
use super::schedule::{Began, Crew, Lived};
use super::{Checked, PlanDocument, PlanPlace, PlanStep, Undo, Warning};
use crate::breakdown::{counted, Breakdown};
use crate::document::{Part, SpecDocument};
use crate::id::{TaskId, Timestamp};
use crate::mark::Answerer;
use crate::meter::Meter;
use crate::model::capital;
use crate::outline::{enumeration, numbered, TaskProof};
use crate::outside_plan::untold_by_a_step;
use crate::path_pattern::is_one_file;
use crate::run_change::TouchedFile;
use crate::spend::{Prices, SpendLimit};

mod approval;
mod asking;
mod differing;
mod drawing;
mod facts;
mod line;
mod panes;
mod route;
mod since;
mod steps;

pub use asking::{were_left_out, StepQuestion};
pub use differing::{caution, Did, LeftOutBy, Review, Several, TestChange, Unplanned};
pub use panes::Around;

/// What is known of a plan when somebody reads it.
#[derive(Debug, Clone, Copy)]
pub struct Telling<'a> {
    pub plan: &'a PlanDocument,
    /// The tests another agent wrote for its steps.
    pub proofs: Option<&'a SpecDocument>,
    pub round: u32,
    pub before: Option<&'a Before<'a>>,
    pub stands: Stands<'a>,
    /// Absent when this run does not build it.
    pub ahead: Option<&'a Ahead>,
    pub forecast: Option<&'a Forecast>,
    /// The most the run may use.
    pub limit: SpendLimit,
    /// Whether whoever reads it may see what the work costs.
    pub prices: Prices,
    pub approved: Approval,
    /// The tests from before the run that it changes. Absent when nobody can say.
    pub existing_tests: Option<&'a ExistingTests>,
}

/// Who said yes to a plan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Approval {
    /// No question showed it to anybody: the run builds it on its own, or nobody answered yet.
    #[default]
    Nobody,
    /// Whoever reads it.
    Reader,
    /// Somebody else.
    Another,
}

/// The plan of the round before, and the words this one answers.
#[derive(Debug, Clone)]
pub struct Before<'a> {
    pub plan: &'a PlanDocument,
    /// `your note`, `Ana’s notes`, `the notes`. Absent when nobody wrote any.
    pub notes: Option<String>,
    /// The options somebody asked for, by the choice each one settles. A note that asks something
    /// about a choice asks for none.
    pub picks: BTreeMap<TaskId, Pick>,
}

/// An option of a choice somebody asked for in a note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    /// `your`, `Ana’s`.
    pub whose: String,
    /// Its name.
    pub option: String,
}

/// Where a plan stands for whoever reads it.
#[derive(Debug, Clone, Copy)]
pub enum Stands<'a> {
    /// A note can still change it.
    Proposed,
    /// Nothing changes it any more and this run does not build it: somebody said yes to it, or the
    /// run ended.
    Settled,
    Building(&'a Progress),
    /// Its steps are done. What comes after them may go on.
    Built(&'a Progress),
    /// A later round took its place: which one.
    Replaced(u32),
}

/// How building a plan goes.
///
/// Its times are seconds. In a plan with dates they go on from midnight of its first day and none
/// is left out, because its steps are told by their days. In any other they are seconds of work
/// since the first step began: the time the run stood still for a person is not in them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Progress {
    pub now: u64,
    pub steps: BTreeMap<TaskId, StepProgress>,
    /// The steps a person left out. What waits for one of them goes with it.
    pub left_out: BTreeMap<TaskId, LeftOutBy>,
    /// What the workflow did after the plan with files it does not name, each with the step that
    /// did it: `Fix findings`.
    pub others: Vec<(String, Unplanned)>,
    /// When the run stopped for a person with the plan built.
    pub asked: Option<u64>,
    /// They answered.
    pub answered: bool,
    /// The run ended, so nothing of this moves any more: a step that was at work was cut there.
    pub over: bool,
    /// What its agents used so far, in the words of every meter. Absent when none said.
    pub spent: Option<Meter>,
    /// How many files the run changed.
    pub files: Option<usize>,
    /// The ones of them that the plans of the run name. `None` until this plan is built and the
    /// run kept what its steps did.
    pub named: Option<Arc<[TouchedFile]>>,
    /// Where the change went: `pull request #212`.
    pub delivered: Option<String>,
}

/// How one step goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepProgress {
    pub state: PlanStepState,
    /// Who must answer what it waits for.
    pub answerer: Answerer,
    pub worked: Worked,
    /// When the run asks about it, while it waits for that moment.
    pub until: Option<Timestamp>,
    pub proof: TaskProof,
    /// What it did with files the plan does not name.
    pub also: Vec<Unplanned>,
}

/// When a step was at work.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Worked {
    /// It has not begun.
    #[default]
    NotYet,
    /// It began, and nothing says when: an agent that plans for itself does its steps in one go.
    Unseen,
    At(Began),
}

/// What the run does with the plan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ahead {
    /// Who builds its steps: `builder`.
    pub builder: Option<String>,
    /// How many of its steps are built at the same time. One for an agent that plans for itself.
    pub at_once: Option<NonZeroUsize>,
    /// The steps of the workflow that go after it, until it needs a person: `review`.
    pub then: Vec<String>,
    pub asks: Option<Asks>,
}

/// The first time the run needs a person with the plan built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asks {
    /// `You`, `An approver`.
    pub who: String,
    /// Why, as the outline of the run says it: `before opening the pull request`, `to approve the
    /// changes`.
    pub why: String,
    /// Their yes lets the change leave the branch.
    pub ships: bool,
}

impl<'a> Stands<'a> {
    /// Absent while nobody builds the plan.
    const fn progress(self) -> Option<&'a Progress> {
        match self {
            Self::Building(progress) | Self::Built(progress) => Some(progress),
            Self::Proposed | Self::Settled | Self::Replaced(_) => None,
        }
    }
}

impl<'a> Telling<'a> {
    /// A plan nobody answered, with nothing known of the run it is in.
    #[must_use]
    pub const fn alone(plan: &'a PlanDocument) -> Self {
        Self {
            plan,
            proofs: None,
            round: 1,
            before: None,
            stands: Stands::Proposed,
            ahead: None,
            forecast: None,
            limit: SpendLimit::NONE,
            prices: Prices::Shown,
            approved: Approval::Nobody,
            existing_tests: None,
        }
    }

    #[must_use]
    pub fn card(&self) -> PlanCard {
        Teller::of(self).card()
    }

    /// The files that prove a step: the ones its criteria name and the ones written ahead for it.
    fn proof_files(&self, step: &PlanStep) -> BTreeSet<&'a str> {
        let plan = self.plan.step(&step.id);
        let own = plan.into_iter().flat_map(PlanStep::proof_files);
        let ahead = self.proofs.and_then(|proofs| proofs.tasks.get(&step.id));
        let ahead = ahead.into_iter().flat_map(|spec| &spec.files);
        own.chain(ahead.map(|file| file.path.as_str())).collect()
    }

    /// The files a step changes besides its proofs, each once: the ones whose change the plan
    /// tells, and the ones it only lets the step write.
    fn files_of(&self, step: &PlanStep) -> Vec<String> {
        let proofs = self.proof_files(step);
        let told = step.changes.iter().map(|change| change.at.as_str());
        let untold = untold_by_a_step(step).filter(|place| is_one_file(place));
        let mut files: Vec<String> = Vec::new();
        for file in told.chain(untold) {
            if !proofs.contains(file) && !files.iter().any(|known| known == file) {
                files.push(file.to_owned());
            }
        }
        files
    }

    /// How fast the work goes: what earlier runs say, or its author.
    fn pace(&self) -> Pace {
        let forecast = self.forecast.map(|forecast| forecast.pace.middle);
        forecast.unwrap_or(Pace::AS_SAID)
    }

    /// Who works on its steps, at `pace`.
    fn crew(&self, pace: Pace) -> Crew {
        Crew {
            pace,
            at_once: self.at_once(),
        }
    }

    fn at_once(&self) -> Option<NonZeroUsize> {
        self.ahead.and_then(|ahead| ahead.at_once)
    }

    /// What `plan` says about its own length, for who builds this one.
    fn said(&self, plan: &PlanDocument) -> Said {
        Said::by(plan, self.at_once())
    }
}

impl Progress {
    /// The steps nobody does any more: the ones a person left out and all that wait for them.
    fn left_out(&self, plan: &PlanDocument) -> BTreeSet<TaskId> {
        plan.undone_without(self.left_out.keys().cloned().collect(), &self.done())
    }

    /// What stays undone because a person left `step` out.
    fn undone_without(&self, plan: &PlanDocument, step: &TaskId) -> BTreeSet<TaskId> {
        plan.undone_without([step.clone()].into(), &self.done())
    }

    fn done(&self) -> BTreeSet<TaskId> {
        let steps = self.steps.keys().filter(|step| self.is_done(step));
        steps.cloned().collect()
    }

    fn lived(&self, plan: &PlanDocument) -> Lived {
        let began = self.steps.iter().filter_map(|(id, step)| {
            let mut began = match &step.worked {
                Worked::NotYet => return None,
                Worked::At(began) => began.clone(),
                // Nobody knows when, and what is left goes after now all the same.
                Worked::Unseen => {
                    let at_work = step.state == PlanStepState::Running;
                    Began::first(self.now, (!at_work).then_some(self.now))
                }
            };
            if self.over {
                began.ended.get_or_insert(self.now);
            }
            Some((id.clone(), began))
        });
        let mut undone = self.left_out(plan);
        if self.over {
            let never = plan.steps.iter().filter(|step| !self.has_begun(&step.id));
            undone.extend(never.map(|step| step.id.clone()));
        }
        Lived {
            now: self.now,
            steps: began.collect(),
            undone,
        }
    }

    fn has_begun(&self, step: &TaskId) -> bool {
        let step = self.steps.get(step);
        step.is_some_and(|step| step.worked != Worked::NotYet)
    }

    fn is_done(&self, step: &TaskId) -> bool {
        let step = self.steps.get(step);
        step.is_some_and(|step| step.state == PlanStepState::Done)
    }
}

/// A telling with what every part of it needs, worked out once.
struct Teller<'a> {
    of: &'a Telling<'a>,
    line: Line,
    moved: Moved,
    left_out: BTreeSet<TaskId>,
    /// The words that are no name in this plan, once a text needs them.
    common: OnceCell<BTreeSet<String>>,
}

impl<'a> Teller<'a> {
    fn of(of: &'a Telling<'a>) -> Self {
        let moved = of.before.map(|before| Moved::between(before.plan, of.plan));
        let left_out = of
            .stands
            .progress()
            .map(|progress| progress.left_out(of.plan));
        Self {
            of,
            line: Line::of(of),
            moved: moved.unwrap_or_default(),
            left_out: left_out.unwrap_or_default(),
            common: OnceCell::new(),
        }
    }

    /// `text` with its first letter small, for a sentence it goes on in. It keeps the capital when
    /// it may be the name of a person or of a place, which is any word that the plan never writes
    /// small and is not one of [`NEVER_A_NAME`].
    fn inside_a_sentence(&self, text: &str) -> String {
        let text = text.trim();
        let small = small(text);
        let first = words(&small).next().unwrap_or_default();
        let common = self.common.get_or_init(|| written_small(self.of.plan));
        if NEVER_A_NAME.contains(&first) || common.contains(first) {
            small
        } else {
            text.to_owned()
        }
    }

    /// [`Self::inside_a_sentence`] for `text` that ends before the sentence does, or beside a value
    /// that is no sentence.
    fn clause(&self, text: &str) -> String {
        self.inside_a_sentence(text.trim().trim_end_matches('.'))
    }

    fn card(&self) -> PlanCard {
        let steps = || block("steps", Some("Steps"), PlanBlockBody::Steps(self.steps()));
        let calendar = self.has_a_calendar();
        let mut blocks: Vec<PlanBlock> = Vec::new();
        match self.of.stands {
            Stands::Proposed | Stands::Settled | Stands::Replaced(_) => {
                blocks.extend(self.since());
                blocks.extend([self.claim(), self.why()]);
                blocks.extend(self.picture());
                blocks.push(self.facts());
                blocks.extend(self.first());
                blocks.extend(self.outcomes());
                blocks.extend(self.how());
                blocks.extend((!calendar).then(steps));
            }
            Stands::Building(_) => {
                blocks.extend([self.claim(), self.why()]);
                blocks.extend((!calendar).then(steps));
                blocks.extend(self.picture());
                blocks.push(self.facts());
                blocks.extend(self.outcomes());
                blocks.extend(self.how());
            }
            Stands::Built(_) => {
                blocks.extend(self.differs());
                blocks.extend([self.claim(), self.why()]);
                blocks.extend(self.picture());
                blocks.push(self.facts());
                blocks.extend(self.outcomes());
                blocks.extend(self.how());
                blocks.extend((!calendar).then(steps));
            }
        }
        blocks.extend(self.money());
        blocks.extend(self.choices());
        blocks.extend(self.risks());
        blocks.extend(self.limits());
        blocks.extend(self.nothing());
        blocks.push(self.source());
        self.index(&mut blocks);
        let standing = match self.of.stands {
            Stands::Proposed | Stands::Settled => PlanStanding::Proposed,
            Stands::Replaced(_) => PlanStanding::Replaced,
            Stands::Building(Progress { over: true, .. }) => PlanStanding::Stopped,
            Stands::Building(_) => PlanStanding::Building,
            Stands::Built(_) => PlanStanding::Built,
        };
        PlanCard {
            title: match standing {
                PlanStanding::Proposed => "Plan".to_owned(),
                PlanStanding::Replaced => format!("Plan, round {}", self.of.round),
                PlanStanding::Stopped => "Plan stopped".to_owned(),
                PlanStanding::Building => "Plan in progress".to_owned(),
                PlanStanding::Built => "Plan done".to_owned(),
            },
            standing,
            says: self.says(),
            blocks,
        }
    }

    fn says(&self) -> Option<String> {
        match self.of.stands {
            Stands::Proposed | Stands::Settled => {
                (self.of.round > 1).then(|| format!("round {}", self.of.round))
            }
            Stands::Replaced(by) => Some(format!("replaced by round {by}")),
            Stands::Building(_) => {
                let steps = self.of.plan.steps.iter().map(|step| &step.id);
                let steps = steps.filter(|step| !self.left_out.contains(*step));
                let goes = Breakdown::read_by(
                    |_| self.answerer_of_all(),
                    steps.map(|step| self.state_of(step)),
                );
                let done = goes.done_says(Some(("step", "steps")));
                let left_out = self.left_out.len();
                Some(match (goes.total(), left_out) {
                    (0, _) => format!("{} left out", counted(left_out, "step", "steps")),
                    (_, 0) => done,
                    _ => format!("{done}, {left_out} left out"),
                })
            }
            Stands::Built(_) => match self.differs_rows().len() {
                0 => None,
                1 => Some("1 thing differs".to_owned()),
                many => Some(format!("{many} things differ")),
            },
        }
    }

    /// Names the parts in the index, when they are more than a screen shows at once.
    fn index(&self, blocks: &mut [PlanBlock]) {
        /// Four parts are more than a reader sees without moving.
        const FEW: usize = 3;
        let built = matches!(self.of.stands, Stands::Built(_));
        let named = |id: &str| {
            Some(match id {
                "outcomes" if built => "Before and now",
                "outcomes" => "Today and after",
                "how" => "How",
                "steps" => "Steps",
                "money" => "Money",
                "choices" => "Choices",
                "risks" => "Risks",
                "limits" => "Limits",
                _ => return None,
            })
        };
        // Where the steps open the card, they are what the first name stands for.
        let leads = |id: &str| id == "steps" && matches!(self.of.stands, Stands::Building(_));
        let named = |id: &str| named(id).filter(|_| !leads(id));
        if blocks
            .iter()
            .filter(|block| named(&block.id).is_some())
            .count()
            <= FEW
        {
            return;
        }
        for block in blocks {
            block.index = match block.id.as_str() {
                "claim" => Some(match self.of.stands {
                    _ if self.has_a_calendar() => "Dates",
                    Stands::Building(_) => "Steps",
                    _ => "What changes",
                }),
                id => named(id),
            }
            .map(str::to_owned);
        }
    }

    fn claim(&self) -> PlanBlock {
        let was = self.moved.claim.as_ref().filter(|_| self.is_a_proposal());
        let round = self.of.round.saturating_sub(1);
        let body = PlanBlockBody::Claim {
            text: self.of.plan.claim.clone(),
            before: was.map(|was| format!("Round {round} said: {was}")),
            place: PlanPlace::from(Part::Claim),
        };
        block("claim", None, body)
    }

    fn why(&self) -> PlanBlock {
        let why = &self.of.plan.why;
        let body = PlanBlockBody::Why {
            text: why.reason.clone(),
            from: why.from.iter().map(|from| as_code(from)).collect(),
            place: PlanPlace::from(Part::Why),
        };
        block("why", None, body)
    }

    fn picture(&self) -> Option<PlanBlock> {
        let picture = self.of.plan.picture.as_ref()?;
        let painted = self.paint(&picture.draw);
        let body = PlanBlockBody::Picture {
            note: picture.note.clone(),
            numbers: names_steps_by_number(&painted).then(|| "a step of the plan".to_owned()),
            place: PlanPlace::from(Part::Picture),
            painted,
        };
        Some(block("picture", Some(&picture.title), body))
    }

    fn facts(&self) -> PlanBlock {
        let facts = vec![self.time(), self.cost(), self.touches(), self.undo()];
        block("facts", None, PlanBlockBody::Facts { facts })
    }

    /// What the author asks to look at, and before it what they did not name: what nobody can take
    /// back and the tests that were there and change.
    fn first(&self) -> Option<PlanBlock> {
        let plan = self.of.plan;
        let named: BTreeSet<&TaskId> = plan
            .look_first
            .iter()
            .filter_map(|warning| match &warning.about.as_ref()?.part {
                Part::Step { step } => Some(step),
                _ => None,
            })
            .collect();
        let unnamed = plan.steps.iter().filter_map(|step| {
            let Undo::Never(why) = &step.undo else {
                return None;
            };
            (step.ask_first.is_some() && !named.contains(&step.id)).then(|| {
                let place = PlanPlace::from(Part::Step {
                    step: step.id.clone(),
                });
                let number = self.number(&step.id);
                let before = self.of.before.map(|before| before.plan.step(&step.id));
                let said = |was: &PlanStep| was.undo == step.undo && was.title == step.title;
                FirstRow {
                    what: sentence(&format!("Nothing takes back step {number}: {}", step.title)),
                    why: format!("{} You are asked right before it.", sentence(&capital(why))),
                    links: vec![self.link_to(&place)],
                    place,
                    changed: before.is_some_and(|was| !was.is_some_and(said)),
                }
            })
        });
        let mut rows: Vec<FirstRow> = unnamed.collect();
        rows.extend(
            plan.steps
                .iter()
                .filter_map(|step| self.changes_tests(step)),
        );
        rows.extend(plan.look_first.iter().zip(1..).map(|(warning, nth)| {
            let place = PlanPlace::item(Part::LookFirst, nth);
            FirstRow {
                what: sentence(&warning.what),
                why: warning.why.clone(),
                links: self.links_of(warning, &place),
                changed: self.is_new(&place),
                place,
            }
        }));
        let heading = match rows.len() {
            0 => return None,
            1 => "Look at this first",
            _ => "Look at these first",
        };
        Some(block("first", Some(heading), PlanBlockBody::First { rows }))
    }

    fn links_of(&self, warning: &Warning, place: &PlanPlace) -> Vec<PlanLink> {
        let about = warning.about.as_ref().map(|about| self.link_to(about));
        let add = warning.add.as_ref().filter(|_| self.is_open());
        let add = add.map(|add| PlanLink {
            label: "Add it".to_owned(),
            to: PlanTarget::Note {
                place: place.clone(),
                text: format!("Add: {add}"),
            },
        });
        about.into_iter().chain(add).collect()
    }

    /// The way to another part of the card.
    fn link_to(&self, place: &PlanPlace) -> PlanLink {
        let label = match &place.part {
            Part::Step { step } => format!("See step {}", self.number(step)),
            Part::Choice { id } => {
                let choices = self.of.plan.choices.iter();
                match choices
                    .filter(|choice| choice.id == *id)
                    .map(|choice| choice.others.len())
                    .next()
                {
                    Some(1) => "See the other way".to_owned(),
                    Some(others) if others > 1 => {
                        format!("See the other {} ways", spelled(others))
                    }
                    _ => "See more".to_owned(),
                }
            }
            _ => "See more".to_owned(),
        };
        PlanLink {
            label,
            to: PlanTarget::Block {
                block: self.block_of(&place.part).to_owned(),
                place: Some(place.clone()),
            },
        }
    }

    /// The block of the card a part of the plan is in.
    fn block_of(&self, part: &Part) -> &'static str {
        match part {
            Part::Why => "why",
            Part::Picture => "picture",
            Part::LookFirst => "first",
            Part::Outcomes => "outcomes",
            Part::How => "how",
            Part::Money => "money",
            Part::Step { .. }
            | Part::Change { .. }
            | Part::Shape { .. }
            | Part::Proof { .. }
            | Part::ProofFile { .. } => {
                if self.has_a_calendar() {
                    "picture"
                } else {
                    "steps"
                }
            }
            Part::Choices | Part::Choice { .. } => "choices",
            Part::Risks => "risks",
            Part::Same | Part::LeftOut | Part::Unchecked => {
                if self.has_limits() {
                    "limits"
                } else {
                    "nothing"
                }
            }
            Part::Claim
            | Part::Plan
            | Part::Decision
            | Part::Findings
            | Part::Finding { .. }
            | Part::ChangedFile { .. }
            | Part::Shown { .. }
            | Part::QualifiedShown { .. } => "claim",
        }
    }

    fn outcomes(&self) -> Option<PlanBlock> {
        let outcomes = &self.of.plan.outcomes;
        if outcomes.is_empty() {
            return None;
        }
        let rows = outcomes.iter().enumerate().map(|(at, outcome)| {
            let (checked, stands, evidence) = self.checked(&outcome.checked);
            let moved = self
                .moved
                .outcomes
                .get(&at)
                .filter(|_| self.is_a_proposal());
            OutcomeRow {
                what: outcome.what.clone(),
                today: (outcome.today.clone()).unwrap_or_else(|| "nothing like it".to_owned()),
                after: Worded {
                    text: outcome.after.clone(),
                    was: match moved {
                        Some(OutcomeMoved::After(was)) => Some(was.clone()),
                        Some(OutcomeMoved::New | OutcomeMoved::Detail) | None => None,
                    },
                    changed: moved.is_some(),
                },
                worse: outcome.worse && stands != OutcomeStands::Dropped,
                checked,
                stands,
                evidence,
                place: PlanPlace::item(Part::Outcomes, at + 1),
            }
        });
        let nothing_worse = self.is_a_proposal() && !outcomes.iter().any(|outcome| outcome.worse);
        let heading = match self.of.stands {
            Stands::Built(_) => "Before and now",
            _ => "Today and after",
        };
        let body = PlanBlockBody::Outcomes {
            heads: texts(self.outcome_heads()),
            rows: rows.collect(),
            note: nothing_worse
                .then(|| "The planner found nothing here that gets worse.".to_owned()),
        };
        Some(block("outcomes", Some(heading), body))
    }

    /// What stands over the columns that compare today with what the plan leaves.
    const fn outcome_heads(&self) -> [&'static str; 3] {
        match self.of.stands {
            Stands::Built(_) => ["What changes", "Before", "Now"],
            _ => ["What changes", "Today", "After"],
        }
    }

    /// How an outcome is checked, whether it holds, and where that is shown.
    fn checked(&self, checked: &Checked) -> (String, OutcomeStands, Option<PlanEvidence>) {
        let (step, how) = match checked {
            Checked::Said(says) => return (says.clone(), OutcomeStands::Open, None),
            Checked::By { step, how } => (step, how),
        };
        let number = self.number(step);
        let proof = self.progress_of(step).map(|step| step.proof);
        let gone = match proof {
            _ if self.left_out.contains(step) => Some("left out"),
            // A proof that fails says more than that the step did not end.
            Some(TaskProof::Fails) if how.is_none() => None,
            _ if self.ended_before(step) => Some("not finished"),
            _ => None,
        };
        if let Some(gone) = gone {
            let says = format!("Step {number} was {gone}");
            return (says, OutcomeStands::Dropped, None);
        }
        if let Some(how) = how {
            return (how.clone(), OutcomeStands::Open, None);
        }
        if !self.is_proven(step) {
            return (format!("Step {number} shows it"), OutcomeStands::Open, None);
        }
        let (says, stands) = match proof {
            Some(TaskProof::Passes) => ("Its proof passes".to_owned(), OutcomeStands::Holds),
            Some(TaskProof::Fails) => ("Its proof fails".to_owned(), OutcomeStands::Fails),
            Some(TaskProof::Missing) => ("Nothing proves it".to_owned(), OutcomeStands::Open),
            Some(TaskProof::Unjudged | TaskProof::FailsToday) | None => {
                // by hand: a verb
                (format!("Step {number} checks it"), OutcomeStands::Open)
            }
        };
        (says, stands, Some(PlanEvidence::Proofs))
    }

    fn how(&self) -> Option<PlanBlock> {
        let how = self.of.plan.how.as_ref()?;
        let body = PlanBlockBody::How {
            text: how.text.clone(),
            parts: how.parts.as_ref().map(|parts| TitledParts {
                title: parts.title.clone(),
                parts: self.pieces(&parts.parts),
            }),
            follow: how.follow.as_ref().map(|follow| FollowView {
                title: follow.title.clone(),
                rows: (follow.rows.iter())
                    .map(|row| FollowLine {
                        at: row.at.clone(),
                        what: row.what.clone(),
                        steps: self.refs(&row.steps),
                    })
                    .collect(),
            }),
            changed: self.moved.how && self.is_a_proposal(),
            place: PlanPlace::from(Part::How),
        };
        Some(block("how", Some("How it works"), body))
    }

    fn choices(&self) -> Option<PlanBlock> {
        let choices = &self.of.plan.choices;
        if choices.is_empty() {
            return None;
        }
        let rows = choices.iter().map(|choice| {
            let place = PlanPlace::from(Part::Choice {
                id: choice.id.clone(),
            });
            let taken = std::iter::once((&choice.picked, true));
            let options = taken.chain(choice.others.iter().map(|other| (other, false)));
            ChoiceView {
                question: choice.question.clone(),
                steps: self.refs(&choice.steps),
                changed: self.is_a_proposal() && self.moved.choices.contains(&choice.id),
                compared_on: choice.compared_on.clone(),
                options: options
                    .map(|(option, picked)| OptionView {
                        name: option.name.clone(),
                        says: option.says.clone(),
                        values: option.values.clone(),
                        picked,
                        link: (!picked && self.is_open()).then(|| PlanLink {
                            label: "Prefer this".to_owned(),
                            to: PlanTarget::Note {
                                place: place.clone(),
                                text: format!("Prefer: {}", option.name),
                            },
                        }),
                    })
                    .collect(),
                place,
            }
        });
        let body = PlanBlockBody::Choices {
            rows: rows.collect(),
        };
        Some(block("choices", Some("Choices made for you"), body))
    }

    fn risks(&self) -> Option<PlanBlock> {
        let risks = &self.of.plan.risks;
        if risks.is_empty() {
            return None;
        }
        let rows = risks.iter().enumerate().map(|(at, risk)| {
            let place = PlanPlace::item(Part::Risks, at + 1);
            RiskRow {
                what: risk.what.clone(),
                shows: risk.shows.clone(),
                then: risk.then.clone(),
                steps: self.refs(&risk.steps),
                changed: self.is_new(&place),
                place,
            }
        });
        let body = PlanBlockBody::Risks {
            heads: texts(["What happens", "How it shows", "What is done then"]),
            rows: rows.collect(),
        };
        Some(block("risks", Some("What could go wrong"), body))
    }

    fn limits(&self) -> Option<PlanBlock> {
        if !self.has_limits() {
            return None;
        }
        let limits = &self.of.plan.limits;
        let ask = |label: &str, place: &PlanPlace, text: String| {
            self.is_open().then(|| PlanLink {
                label: label.to_owned(),
                to: PlanTarget::Note {
                    place: place.clone(),
                    text,
                },
            })
        };
        let same = limits.same.iter().enumerate().map(|(at, same)| {
            let place = PlanPlace::item(Part::Same, at + 1);
            LimitRow {
                what: None,
                says: same.clone(),
                unprotected: false,
                step: None,
                link: None,
                changed: self.is_new(&place),
                place,
            }
        });
        let left_out = limits.left_out.iter().enumerate().map(|(at, left)| {
            let place = PlanPlace::item(Part::LeftOut, at + 1);
            LimitRow {
                what: Some(sentence(&left.what)),
                says: left.why.clone(),
                unprotected: left.unprotected,
                step: None,
                link: ask("Add it", &place, format!("Add: {}", left.what)),
                changed: self.is_new(&place),
                place,
            }
        });
        let unchecked = limits.unchecked.iter().enumerate().map(|(at, unchecked)| {
            let place = PlanPlace::item(Part::Unchecked, at + 1);
            let step = (unchecked.step.as_ref()).and_then(|step| self.step_ref(step));
            let text = format!("Check first: {}", unchecked.what);
            LimitRow {
                what: Some(sentence(&unchecked.what)),
                says: unchecked.why.clone(),
                unprotected: false,
                link: ask("Check it first", &place, text).filter(|_| step.is_none()),
                step,
                changed: self.is_new(&place),
                place,
            }
        });
        let groups: [(&str, Vec<LimitRow>); 3] = [
            ("Stays the same", same.collect()),
            ("Left out", left_out.collect()),
            ("Not checked", unchecked.collect()),
        ];
        let groups = groups.into_iter().filter(|(_, rows)| !rows.is_empty());
        let body = PlanBlockBody::Limits {
            groups: groups
                .map(|(name, rows)| LimitGroup {
                    name: name.to_owned(),
                    rows,
                })
                .collect(),
        };
        Some(block("limits", Some("Limits"), body))
    }

    fn nothing(&self) -> Option<PlanBlock> {
        let plan = self.of.plan;
        let limits = &plan.limits;
        let mut says = Vec::new();
        if !self.has_limits() && !limits.same.is_empty() {
            let same = limits.same.iter();
            let same = same.map(|same| self.clause(same));
            let same: Vec<String> = same.collect();
            says.push(format!("Stays the same: {}.", same.join("; ")));
        }
        if plan.choices.is_empty() {
            says.push("No choices were made for you.".to_owned());
        }
        if plan.risks.is_empty() {
            says.push("No risks found.".to_owned());
        }
        let text = says.join(" ");
        (!text.is_empty()).then(|| block("nothing", None, PlanBlockBody::Nothing { text }))
    }

    fn source(&self) -> PlanBlock {
        let sources = &self.of.plan.sources;
        let missed = sources.missed.split_first().map(|(first, rest)| {
            let first = first
                .split_once(':')
                .map_or(first.as_str(), |(what, _)| what);
            let first = self.inside_a_sentence(first);
            match rest.len() {
                0 => format!("Could not read {first}"),
                more => format!("Could not read {first} and {more} more"),
            }
        });
        let body = PlanBlockBody::Source {
            says: match sources.read.len() {
                0 => "Its author named no sources".to_owned(),
                read => format!("Read {}", counted(read, "source", "sources")),
            },
            missed,
            link: PlanLink {
                label: "Where this comes from".to_owned(),
                to: PlanTarget::Evidence {
                    evidence: PlanEvidence::Sources,
                },
            },
        };
        block("source", None, body)
    }

    /// A note can still change it.
    const fn is_open(&self) -> bool {
        matches!(self.of.stands, Stands::Proposed)
    }

    /// Nobody builds it, or not yet.
    const fn is_a_proposal(&self) -> bool {
        self.progress().is_none()
    }

    /// Whether something is left out or unchecked. What stays the same is one line without them.
    const fn has_limits(&self) -> bool {
        let limits = &self.of.plan.limits;
        !limits.left_out.is_empty() || !limits.unchecked.is_empty()
    }

    /// Whether this round added or changed an item of a list.
    fn is_new(&self, place: &PlanPlace) -> bool {
        self.is_a_proposal() && self.moved.items.contains(place)
    }

    /// No step of it is still to be done: it is built, or its run ended.
    const fn is_over(&self) -> bool {
        matches!(self.of.stands, Stands::Built(_)) || self.stopped()
    }

    /// The run ended with steps left to do.
    const fn stopped(&self) -> bool {
        matches!(self.of.stands, Stands::Building(progress) if progress.over)
    }

    /// The run ended before `step` did.
    fn ended_before(&self, step: &TaskId) -> bool {
        let progress = self.progress().filter(|_| self.stopped());
        progress.is_some_and(|progress| !progress.is_done(step))
    }

    fn has_a_calendar(&self) -> bool {
        let picture = self.of.plan.picture.as_ref();
        picture.is_some_and(|picture| matches!(picture.draw, Drawing::Calendar(_)))
    }

    const fn progress(&self) -> Option<&'a Progress> {
        self.of.stands.progress()
    }

    fn progress_of(&self, step: &TaskId) -> Option<&'a StepProgress> {
        self.progress()?.steps.get(step)
    }

    /// Who must answer what its steps wait for. Nobody knows who when they wait for different
    /// people.
    fn answerer_of_all(&self) -> Answerer {
        let steps = self.progress().into_iter().flat_map(|it| it.steps.values());
        let asked = steps.filter(|step| matches!(step.state, PlanStepState::Waiting { .. }));
        let all = asked.map(|step| step.answerer).reduce(|all, one| {
            if all == one {
                all
            } else {
                Answerer::Unknown
            }
        });
        all.unwrap_or(Answerer::Unknown)
    }

    fn number(&self, step: &TaskId) -> usize {
        self.of.plan.number(step).unwrap_or_default()
    }

    fn step_ref(&self, step: &TaskId) -> Option<StepRef> {
        let number = self.of.plan.number(step)?;
        Some(StepRef {
            id: step.clone(),
            number: u32::try_from(number).ok()?,
        })
    }

    /// The steps as their numbers go, each of them once: a plan can name one twice.
    fn refs(&self, steps: &[TaskId]) -> Vec<StepRef> {
        let mut named = BTreeSet::new();
        let once = steps.iter().filter(|step| named.insert(*step));
        once.filter_map(|step| self.step_ref(step)).collect()
    }

    /// `after 1`, `after 2 and 3`, `when an agent is free`. Empty for a step that waits for
    /// nothing.
    fn after(&self, step: &PlanStep) -> Vec<String> {
        let plan = self.of.plan;
        let slot = self.line.schedule.slot(&step.id);
        let takes_over = slot.and_then(|slot| slot.takes_over.as_ref());
        // One agent does the steps in their order, so the one before is as certain as a step that
        // is waited for. With several, whichever ends first leaves its agent.
        let one_agent = self.of.at_once() == Some(NonZeroUsize::MIN);
        let before = plan.waits_for(step).into_iter();
        let before = before.chain(takes_over.filter(|_| one_agent));
        let before: BTreeSet<usize> = before.filter_map(|id| plan.number(id)).collect();
        let before: Vec<String> = before.iter().map(ToString::to_string).collect();
        let after = (!before.is_empty()).then(|| format!("after {}", enumeration(&before, "and")));
        let when_free = takes_over.filter(|_| !one_agent);
        after
            .into_iter()
            .chain(when_free.map(|_| "when an agent is free".to_owned()))
            .collect()
    }

    /// Whether something fails before `step` and passes after it: a criterion of its own or a test
    /// written ahead for it.
    fn is_proven(&self, step: &TaskId) -> bool {
        let own = self.of.plan.step(step).is_some_and(PlanStep::proves_itself);
        let ahead = self.of.proofs.and_then(|proofs| proofs.tasks.get(step));
        own || ahead.is_some_and(|spec| !spec.tests.is_empty())
    }
}

fn block(id: &str, heading: Option<&str>, body: PlanBlockBody) -> PlanBlock {
    PlanBlock {
        id: id.to_owned(),
        index: None,
        heading: heading.map(str::to_owned),
        body,
    }
}

/// Whether a drawing has numbers that stand alone, which a reader cannot guess are steps.
fn names_steps_by_number(painted: &Painted) -> bool {
    match painted {
        Painted::Stages { stages, .. } => stages.iter().any(|stage| !stage.steps.is_empty()),
        Painted::Screens { today, after, .. } => {
            let after = after.iter().map(|case| &case.screen);
            let mut items = today.iter().chain(after).flat_map(|screen| &screen.items);
            items.any(|item| item.step.is_some())
        }
        _ => false,
    }
}

/// What the round did to the title of a step.
fn retitled(step: &PlanStep, moved: Option<&StepMoved>) -> Worded {
    Worded {
        text: step.title.clone(),
        was: match moved {
            Some(StepMoved::Changed { title }) => title.clone(),
            Some(StepMoved::New) | None => None,
        },
        changed: moved.is_some(),
    }
}

fn texts<const N: usize>(texts: [&str; N]) -> Vec<String> {
    texts.map(str::to_owned).to_vec()
}

/// A path, a function or a work item between backticks. Anything else is somebody's words.
fn as_code(source: &str) -> String {
    let one_word = !source.contains(char::is_whitespace);
    let inside = |mark: char| {
        let at = source.trim_matches(mark).find(mark);
        at.is_some() && !source.contains("://")
    };
    let work_item = source.split_once('-').is_some_and(|(project, number)| {
        !project.is_empty()
            && project
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            && !number.is_empty()
            && number.chars().all(|c| c.is_ascii_digit())
    });
    if one_word && (inside('/') || inside('.') || inside('_') || work_item) {
        format!("`{source}`")
    } else {
        source.to_owned()
    }
}

/// `text` with its first letter small, for a sentence it goes on in. A word written in capitals
/// stays as it is.
fn small(text: &str) -> String {
    let mut letters = text.chars();
    let first = letters.next();
    match (first, letters.clone().next()) {
        (Some(first), Some(second)) if second.is_lowercase() || second.is_whitespace() => {
            first.to_lowercase().chain(letters).collect()
        }
        _ => text.to_owned(),
    }
}

/// Words that start a sentence and never a name. A short plan may write one nowhere else, so
/// nothing in it would say that the word is no name.
const NEVER_A_NAME: [&str; 43] = [
    "the",
    "a",
    "an",
    "this",
    "that",
    "these",
    "those",
    "its",
    "their",
    "your",
    "our",
    "my",
    "his",
    "her",
    "it",
    "they",
    "we",
    "you",
    "all",
    "any",
    "each",
    "every",
    "some",
    "no",
    "both",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "what",
    "how",
    "where",
    "when",
    "who",
    "which",
    "whether",
    "everything",
];

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|letter: char| !letter.is_alphanumeric())
}

/// Every word that `plan` writes with a small letter in what a person reads of it. The name of who
/// does a step is none of them, though it can be a word as well: Grace, Mark, Will.
fn written_small(plan: &PlanDocument) -> BTreeSet<String> {
    let mut common = BTreeSet::new();
    let mut parts = vec![serde_json::to_value(plan).unwrap_or_default()];
    while let Some(part) = parts.pop() {
        match part {
            // One with no space is the name of a file, of a step or of a command.
            Value::String(text) if text.contains(char::is_whitespace) => {
                let small = words(&text).filter(|word| word.starts_with(char::is_lowercase));
                common.extend(small.map(str::to_owned));
            }
            Value::Array(items) => parts.extend(items),
            Value::Object(fields) => parts.extend(fields.into_iter().map(|(_, field)| field)),
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
    }
    let who = plan.steps.iter().filter_map(|step| step.who.as_deref());
    for name in who.flat_map(words) {
        if name.starts_with(char::is_uppercase) {
            common.remove(&small(name));
        }
    }
    common
}
