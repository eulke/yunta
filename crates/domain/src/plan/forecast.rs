//! What building a plan takes, by what earlier runs of the same workflow took.
//!
//! An author guesses how long each step takes. How far those guesses were from what happened is
//! known for every plan that was built: that is its [`Pace`]. A forecast puts the pace of the
//! earlier plans on the new one, so a planner that always says half as much is read as saying
//! double. Only the work is stretched. A wait and a date stay where the plan has them, which is why
//! this gives a pace to [`Schedule::at`] and not a number to print beside the plan's own: the
//! lanes, the minutes of each step and the time on top then come from the same place.
//!
//! It takes the middle half of the earlier runs, which one that went badly does not move, and works
//! from [`ENOUGH`] runs on. Before that a person reads the author's guess, marked as one.

use std::num::NonZeroUsize;

use super::schedule::{Crew, Lived, Schedule};
use super::{Amount, PlanDocument};
use crate::id::{DurationSpec, SECS_PER_HOUR};

/// The fewest runs that say something: with two, one odd run is half of what is known.
pub const ENOUGH: usize = 3;

/// The most runs worth reading: the newest twenty tell how the workflow works now.
pub const MOST: usize = 20;

/// What an earlier run's plan said, and what building it took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Built {
    pub said: Said,
    /// Seconds in which some step was at work.
    pub took: u64,
    /// Seconds the workflow went on working after the last step: its review, its fixes.
    pub after: u64,
    pub cost: Option<WorkCost>,
}

/// What a plan says about its own length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Said {
    /// Seconds from its start to its end with the agents its run had. It leaves out the waits, the
    /// dates and what somebody else does: the pace is the one of the agents.
    pub length: u64,
    /// Seconds of all the steps agents build, one after the other. The cost follows this one: two
    /// steps at the same time cost as much as one after the other.
    pub work: u64,
}

/// What the work of the agents costs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkCost {
    pub steps: Amount,
    /// What the workflow does with the plan built.
    pub after: Amount,
}

/// How the plans of one workflow go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Forecast {
    /// How many earlier runs it comes from.
    pub runs: usize,
    pub pace: Between<Pace>,
    /// Seconds the workflow works after the steps.
    pub after: Between<u64>,
    cost: Option<Rate>,
}

/// What the work of a workflow costs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rate {
    /// How many earlier runs know it. The others have no price.
    runs: usize,
    /// For an hour of steps, as their authors count the hours.
    an_hour: Amount,
    after: Amount,
}

/// The middle half of what happened: a quarter of the runs is under `low` and another over `high`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Between<T> {
    pub low: T,
    pub middle: T,
    pub high: T,
}

/// How long the work takes against what its author said, in thousandths: 2000 is twice as long.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pace(u64);

impl Pace {
    /// A pace is a count of thousandths.
    const WHOLE: u64 = 1_000;
    pub const AS_SAID: Self = Self(Self::WHOLE);

    #[must_use]
    pub fn on(self, seconds: u64) -> u64 {
        scaled(seconds, self.0, Self::WHOLE)
    }
}

impl Said {
    /// What `plan` says when `at_once` of its steps can be built at the same time.
    #[must_use]
    pub fn by(plan: &PlanDocument, at_once: Option<NonZeroUsize>) -> Self {
        let built = plan.steps.iter().filter(|step| step.is_built());
        let work = built.map(|step| step.takes.as_secs());
        let mut without_waits = plan.clone();
        for step in &mut without_waits.steps {
            step.ask_first = None;
            step.not_before = None;
            if !step.is_built() {
                step.takes = DurationSpec(0);
            }
        }
        let crew = Crew {
            at_once,
            ..Crew::AS_SAID
        };
        let schedule = Schedule::at(&without_waits, crew, &Lived::default());
        Self {
            length: schedule.map_or(0, |schedule| schedule.end),
            work: work.fold(0, u64::saturating_add),
        }
    }
}

impl WorkCost {
    #[must_use]
    pub const fn whole(&self) -> Amount {
        let (steps, after) = (self.steps.hundredths(), self.after.hundredths());
        Amount::from_hundredths(steps.saturating_add(after))
    }
}

impl Forecast {
    /// From the runs of the workflow whose plan was built, the newest first. `None` while there are
    /// too few to say anything.
    #[must_use]
    pub fn of(earlier: &[Built]) -> Option<Self> {
        let useful = earlier.iter().filter(|run| run.said.length > 0);
        let useful: Vec<&Built> = useful.take(MOST).collect();
        if useful.len() < ENOUGH {
            return None;
        }
        let pace = |run: &&Built| scaled(run.took, Pace::WHOLE, run.said.length);
        let costs = useful.iter().filter_map(|run| {
            let cost = run.cost?;
            let steps = u64::try_from(cost.steps.hundredths()).ok()?;
            let after = u64::try_from(cost.after.hundredths()).ok()?;
            Some((scaled(steps, SECS_PER_HOUR, run.said.work), after))
        });
        let (steps, after): (Vec<u64>, Vec<u64>) = costs.unzip();
        Some(Self {
            runs: useful.len(),
            pace: Between::of(useful.iter().map(pace).collect()).map(Pace),
            after: Between::of(useful.iter().map(|run| run.after).collect()),
            cost: (steps.len() >= ENOUGH).then(|| Rate {
                runs: steps.len(),
                an_hour: cents(Between::of(steps).middle),
                after: cents(Between::of(after).middle),
            }),
        })
    }

    /// How many earlier runs say what the work costs. Not [`Self::runs`], which also has the ones
    /// with no price.
    #[must_use]
    pub fn priced(&self) -> usize {
        self.cost.map_or(0, |rate| rate.runs)
    }

    /// What building a plan that says `said` costs. `None` when too few runs know their cost.
    #[must_use]
    pub fn cost(&self, said: Said) -> Option<WorkCost> {
        let rate = self.cost?;
        let an_hour = u64::try_from(rate.an_hour.hundredths()).ok()?;
        Some(WorkCost {
            steps: cents(scaled(an_hour, said.work, SECS_PER_HOUR)),
            after: rate.after,
        })
    }
}

impl Between<u64> {
    fn of(mut values: Vec<u64>) -> Self {
        values.sort_unstable();
        Self {
            low: at_quarter(&values, 1),
            middle: at_quarter(&values, 2),
            high: at_quarter(&values, 3),
        }
    }
}

impl<T> Between<T> {
    pub fn map<U>(self, to: impl Fn(T) -> U) -> Between<U> {
        Between {
            low: to(self.low),
            middle: to(self.middle),
            high: to(self.high),
        }
    }
}

fn cents(count: u64) -> Amount {
    Amount::from_hundredths(i64::try_from(count).unwrap_or(i64::MAX))
}

/// The value `quarters` of the way along `sorted`, between two of them when it falls there.
fn at_quarter(sorted: &[u64], quarters: usize) -> u64 {
    let steps = sorted.len().saturating_sub(1) * quarters;
    let (at, rest) = (steps / 4, steps % 4);
    let low = sorted.get(at).copied().unwrap_or(0);
    let high = sorted.get(at + 1).copied().unwrap_or(low);
    low + scaled(high - low, u64::try_from(rest).unwrap_or(0), 4)
}

/// `value` × `by` ÷ `of`, with `of` above zero.
fn scaled(value: u64, by: u64, of: u64) -> u64 {
    let scaled = u128::from(value) * u128::from(by) / u128::from(of.max(1));
    u64::try_from(scaled).unwrap_or(u64::MAX)
}
