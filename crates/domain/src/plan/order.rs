//! What comes before the work of a step, in the one order every step keeps: the steps it waits
//! for, the time its plan leaves after them, the question, its first day.
//!
//! Two read it. A [`Schedule`](super::schedule::Schedule) draws when the steps of a plan happen,
//! in seconds since the plan starts, and a [`PlanWork`](super::work::PlanWork) says what a run can
//! do now, in the time of its log. Both ask [`Before::next`], so a card never draws an order that
//! the run does not keep.

use jiff::civil::Date;

use super::PlanStep;
use crate::id::{DurationSpec, Timestamp};

/// A point in time, as one of the two that keep the order writes it.
pub(super) trait Moment: Copy + Ord {
    fn after(self, wait: DurationSpec) -> Self;
}

/// Seconds since the plan starts.
impl Moment for u64 {
    fn after(self, wait: DurationSpec) -> Self {
        self.saturating_add(wait.as_secs())
    }
}

impl Moment for Timestamp {
    fn after(self, wait: DurationSpec) -> Self {
        let millis = wait.as_secs().saturating_mul(1_000);
        self.saturating_add_millis(i64::try_from(millis).unwrap_or(i64::MAX))
    }
}

/// What a step has before its work, besides the steps it waits for.
#[derive(Debug, Clone, Copy)]
pub(super) struct Before<T> {
    ask: Option<Ask<T>>,
    not_before: Option<T>,
}

/// The question before a step.
#[derive(Debug, Clone, Copy)]
struct Ask<T> {
    /// How long the plan lets pass before it.
    wait: DurationSpec,
    /// The day it was agreed for.
    on: Option<T>,
}

/// What a step does next, and the soonest it can.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Turn<T> {
    /// Somebody is asked about it. `since` is when what it waits for is done and the time its plan
    /// leaves passed.
    Ask {
        since: T,
        at: T,
    },
    Work {
        at: T,
    },
}

impl<T: Moment> Before<T> {
    /// `day` says when a day of the plan begins.
    pub(super) fn of(step: &PlanStep, day: impl Fn(Date) -> T) -> Self {
        Self {
            ask: step.ask_first.as_ref().map(|ask| Ask {
                wait: ask.wait.unwrap_or(DurationSpec(0)),
                on: ask.on.map(&day),
            }),
            not_before: step.not_before.map(day),
        }
    }

    /// What comes next for a step whose turn came at `ready`, when the last one it waits for was
    /// done. `answered` is when somebody said yes to it.
    pub(super) fn next(&self, ready: T, answered: Option<T>) -> Turn<T> {
        match (&self.ask, answered) {
            (Some(ask), None) => {
                let since = ready.after(ask.wait);
                let at = ask.on.map_or(since, |on| on.max(since));
                Turn::Ask { since, at }
            }
            (_, answered) => {
                let could = answered.unwrap_or(ready);
                let at = self.not_before.map_or(could, |day| day.max(could));
                Turn::Work { at }
            }
        }
    }

    pub(super) fn asks(&self) -> bool {
        self.ask.is_some()
    }

    /// The day somebody agreed to be asked on.
    pub(super) fn asks_on(&self) -> Option<T> {
        self.ask.as_ref()?.on
    }
}
