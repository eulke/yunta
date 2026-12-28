//! When the steps of a plan happen, and which of them set the end.
//!
//! Every step starts as soon as it can: when what it waits for is done, the person answered, its
//! day has come and, for one an agent builds, there is an agent free ([`Crew`]). How much later one
//! could finish is found by letting it take longer and looking at what moves
//! ([`Schedule::spare`]). Going back from the end one step at a time says too much where agents
//! are few: two steps that can each end later need the same agent when both do. The ones with no
//! such room set the end.
//!
//! A plan that works towards a date often keeps some days free before the last question its end
//! waits for. Those days belong to the plan and not to the step that happens to come before them,
//! so they are one number of the schedule ([`Schedule::free`]). Counted as room of each step, they
//! would say that a building work with one free week after it sets nothing.
//!
//! All times are seconds since the plan starts. In a plan with dates that is midnight of its
//! first day, a day is always 24 hours, and every hour counts: a step is told by its day, and a
//! night in which nobody worked is still a night. In any other plan that is being built it is when
//! its first step began, and only the time the run works counts. What already happened stays where
//! it happened and the rest goes after it.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;

use jiff::civil::Date;

use super::forecast::Pace;
use super::PlanDocument;
use crate::id::{TaskId, SECS_PER_DAY};

/// How the steps are worked on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crew {
    pub pace: Pace,
    /// How many steps agents build at the same time. `None` when nothing limits it. A step
    /// somebody else does takes no agent.
    pub at_once: Option<NonZeroUsize>,
}

/// When a plan happens.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Schedule {
    /// One for each step that happens, in the plan's order.
    pub steps: Vec<Slot>,
    pub end: u64,
    /// The days kept free before the date the plan works towards.
    pub free: Option<Free>,
}

/// When one step happens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    pub step: TaskId,
    pub from: u64,
    pub to: u64,
    /// When a person decides, for a step that asks first.
    pub asked: Option<Asked>,
    /// The step whose agent it takes over, for one that could begin before and found every agent
    /// busy.
    pub takes_over: Option<TaskId>,
}

/// The question before a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asked {
    /// What the step waits for is done, and the plan lets some time pass.
    pub since: u64,
    pub at: u64,
}

/// A stretch with nothing to do, kept for what may go wrong before `until`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Free {
    pub from: u64,
    pub until: u64,
    /// The step whose date it protects.
    pub before: TaskId,
}

/// What already happened of a plan that is being built.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lived {
    pub now: u64,
    /// The steps that began.
    pub steps: BTreeMap<TaskId, Began>,
    /// The steps nobody does any more: the ones a person left out with all that wait for them, and
    /// the ones a run that ended never began.
    pub undone: BTreeSet<TaskId>,
}

/// When a step was at work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Began {
    /// The times somebody tried it before and it failed, the first one first.
    pub failed: Vec<Stretch>,
    /// When the last try began.
    pub at: u64,
    /// Absent while it goes on.
    pub ended: Option<u64>,
}

/// From one moment to another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stretch {
    pub from: u64,
    pub to: u64,
}

impl Began {
    /// The first try, when nobody tried it before.
    #[must_use]
    pub const fn first(at: u64, ended: Option<u64>) -> Self {
        Self {
            failed: Vec::new(),
            at,
            ended,
        }
    }
}

impl Crew {
    /// As the author of a plan counts it: each step starts when what it waits for is done.
    pub const AS_SAID: Self = Self {
        pace: Pace::AS_SAID,
        at_once: None,
    };
}

impl Schedule {
    /// The plan as its author has it. `None` when the steps wait for each other in a circle, which
    /// no accepted plan does.
    #[must_use]
    pub fn of(plan: &PlanDocument) -> Option<Self> {
        Self::at(plan, Crew::AS_SAID, &Lived::default())
    }

    /// The plan worked on by `crew`, going on from what already happened. The lengths of a plan
    /// with dates are its author's: they were agreed with people.
    #[must_use]
    pub fn at(plan: &PlanDocument, crew: Crew, lived: &Lived) -> Option<Self> {
        let given = Given::of(plan, crew, lived);
        let soonest = given.soonest(None)?;
        let steps = given.steps.iter().zip(&soonest.starts);
        let steps = steps.filter_map(|(step, start)| {
            let start = start.as_ref()?;
            let takes_over = start.takes_over.and_then(|at| given.steps.get(at));
            Some(Slot {
                step: step.id.clone(),
                from: start.from,
                to: start.to,
                asked: start.asked,
                takes_over: takes_over.map(|step| step.id.clone()),
            })
        });
        let mut schedule = Self {
            steps: steps.collect(),
            end: soonest.end(),
            free: None,
        };
        let date = plan.date.as_ref().map(|date| moment(plan, date.on));
        // A date after every step is not the work of these steps: a trip starts weeks after it is
        // paid.
        schedule.free = match date {
            Some(date) if schedule.end >= date => schedule.kept_free(&given),
            _ => None,
        };
        Some(schedule)
    }

    /// How much later `step` can finish and leave the end, every day agreed with a person and the
    /// days kept free where they are. Zero for one that sets the end. `plan` and `crew` are the
    /// ones this schedule comes from, with nothing of it begun.
    #[must_use]
    pub fn spare(&self, plan: &PlanDocument, crew: Crew, step: &TaskId) -> u64 {
        let nothing = Lived::default();
        let given = Given::of(plan, crew, &nothing);
        let at = given.steps.iter().position(|given| given.id == step);
        let (Some(step), Some(slot)) = (at, self.slot(step)) else {
            return 0;
        };
        // Past the end it moves the end itself.
        let (mut fits, mut moves) = (0, self.end.saturating_sub(slot.to).saturating_add(1));
        while moves - fits > 1 {
            let by = fits + (moves - fits) / 2;
            match self.holds(&given, Longer { step, by }) {
                true => fits = by,
                false => moves = by,
            }
        }
        fits
    }

    /// Whether what a person counts on stays where it is with one step taking longer.
    fn holds(&self, given: &Given<'_>, longer: Longer) -> bool {
        let Some(soonest) = given.soonest(Some(longer)) else {
            return false;
        };
        let steps = given.steps.iter().zip(&soonest.starts);
        let mut on_a_day = steps.filter_map(|(step, start)| {
            step.ask.as_ref()?.on?;
            Some((step.id, self.slot(step.id)?.asked?, start.as_ref()?.asked?))
        });
        soonest.end() <= self.end
            && on_a_day.all(|(step, was, is)| {
                let free = self.free.as_ref().filter(|free| free.before == *step);
                is.at == was.at && free.is_none_or(|free| is.since <= free.from)
            })
    }

    /// The days a plan with a date keeps free: the ones before the last question with a day that
    /// its end waits for. A day that something outside the plan sets is a wait, and frees nothing.
    fn kept_free(&self, given: &Given<'_>) -> Option<Free> {
        let kept = given.steps.iter().enumerate().filter_map(|(at, step)| {
            let until = step.ask.as_ref()?.on?;
            let asked = self.slot(step.id)?.asked?;
            // A question asked later than its day is late, and one with room of its own holds
            // nothing.
            let holds = asked.since < until
                && asked.at == until
                && !self.holds(given, Longer { step: at, by: 1 });
            holds.then(|| Free {
                from: asked.since,
                until,
                before: step.id.clone(),
            })
        });
        kept.max_by_key(|free| free.until)
    }

    #[must_use]
    pub fn slot(&self, step: &TaskId) -> Option<&Slot> {
        self.steps.iter().find(|slot| slot.step == *step)
    }
}

/// `date` as seconds since the plan starts. Zero for a plan with no first day, or a day before it.
#[must_use]
pub fn moment(plan: &PlanDocument, date: Date) -> u64 {
    let days = plan.starts.and_then(|starts| {
        let days = starts.until(date).ok()?.get_days();
        u64::try_from(days).ok()
    });
    days.unwrap_or(0).saturating_mul(SECS_PER_DAY)
}

/// What a schedule comes from, read once: the same steps are placed many times over to find how
/// much later each of them can finish.
struct Given<'a> {
    /// In the plan's order. A step is known by its place here.
    steps: Vec<ToPlace<'a>>,
    /// How many agents share them. `None` when nothing limits it.
    agents: Option<NonZeroUsize>,
    now: u64,
}

/// A step, with what decides when it happens.
struct ToPlace<'a> {
    id: &'a TaskId,
    takes: u64,
    /// An agent builds it.
    built: bool,
    /// The steps it waits for.
    after: Vec<usize>,
    ask: Option<Ask>,
    not_before: u64,
    stands: Now<'a>,
}

/// The question before a step.
struct Ask {
    /// How long the plan lets pass before it.
    wait: u64,
    /// The day it was agreed for.
    on: Option<u64>,
}

/// What already happened of a step.
enum Now<'a> {
    Ahead,
    Began(&'a Began),
    /// Nobody does it any more.
    Undone,
}

/// A step that takes longer than it would, to see what it moves.
#[derive(Clone, Copy)]
struct Longer {
    step: usize,
    by: u64,
}

/// The soonest every step can happen.
struct Soonest {
    /// One for each step. `None` for the ones that do not happen, or are not placed yet.
    starts: Vec<Option<Start>>,
    /// Empty when nothing limits how many there are.
    agents: Vec<Agent>,
}

struct Start {
    from: u64,
    to: u64,
    asked: Option<Asked>,
    /// The step whose agent it waits for, when it could begin before.
    takes_over: Option<usize>,
}

#[derive(Clone, Copy)]
struct Agent {
    free: u64,
    /// The last step it had.
    had: Option<usize>,
}

impl<'a> Given<'a> {
    fn of(plan: &'a PlanDocument, crew: Crew, lived: &'a Lived) -> Self {
        let pace = match plan.starts {
            Some(_) => Pace::AS_SAID,
            None => crew.pace,
        };
        let steps = plan.steps.iter().map(|step| {
            let said = step.takes.as_secs();
            let after = plan.waits_for(step).into_iter();
            let after = after.filter_map(|id| plan.steps.iter().position(|step| step.id == *id));
            ToPlace {
                id: &step.id,
                // The pace is the one of the agents: what a person or a company does takes what
                // the plan says.
                takes: match step.is_built() {
                    true => pace.on(said),
                    false => said,
                },
                built: step.is_built(),
                after: after.collect(),
                ask: step.ask_first.as_ref().map(|ask| Ask {
                    wait: ask.wait.map_or(0, |wait| wait.as_secs()),
                    on: ask.on.map(|on| moment(plan, on)),
                }),
                not_before: step.not_before.map_or(0, |day| moment(plan, day)),
                stands: match lived.steps.get(&step.id) {
                    _ if lived.undone.contains(&step.id) => Now::Undone,
                    Some(began) => Now::Began(began),
                    None => Now::Ahead,
                },
            }
        });
        Self {
            steps: steps.collect(),
            agents: crew.at_once,
            now: lived.now,
        }
    }

    /// Where every step goes. `None` when some of them wait for each other in a circle.
    fn soonest(&self, longer: Option<Longer>) -> Option<Soonest> {
        let takes = |at: usize, step: &ToPlace<'_>| {
            let longer = longer.filter(|longer| longer.step == at);
            step.takes.saturating_add(longer.map_or(0, |it| it.by))
        };
        let mut soonest = Soonest::nobody_began(self);
        for (at, step) in self.steps.iter().enumerate() {
            if let Now::Began(began) = step.stands {
                soonest.place(at, step, self.goes_on(step, began, takes(at, step)));
            }
        }
        let ahead = |step: &&ToPlace<'_>| matches!(step.stands, Now::Ahead);
        for _ in self.steps.iter().filter(ahead) {
            // The first that can begin goes first, and the plan's order breaks a tie: who builds
            // the steps picks them the same way.
            let left = self.steps.iter().zip(&soonest.starts).enumerate();
            let left = left.filter(|(_, (step, start))| ahead(step) && start.is_none());
            let next = left.filter_map(|(at, (step, _))| {
                Some((at, step, soonest.next(self.now, step, takes(at, step))?))
            });
            let (at, step, start) = next.min_by_key(|(at, _, start)| (start.from, *at))?;
            soonest.place(at, step, start);
        }
        Some(soonest)
    }

    /// Where a step that already began is.
    fn goes_on(&self, step: &ToPlace<'_>, began: &Began, takes: u64) -> Start {
        let from = began.failed.first().map_or(began.at, |first| first.from);
        // Whoever had to say yes to it did.
        let answered = |_: &Ask| Asked {
            since: from,
            at: from,
        };
        let goes_on = began.at.saturating_add(takes).max(self.now);
        Start {
            from,
            to: began.ended.unwrap_or(goes_on),
            asked: step.ask.as_ref().map(answered),
            takes_over: None,
        }
    }
}

impl Soonest {
    fn nobody_began(given: &Given<'_>) -> Self {
        let idle = Agent { free: 0, had: None };
        // More agents than steps change nothing.
        let agents = given.agents.map_or(0, NonZeroUsize::get);
        Self {
            starts: given.steps.iter().map(|_| None).collect(),
            agents: vec![idle; agents.min(given.steps.len())],
        }
    }

    fn end(&self) -> u64 {
        let ends = self.starts.iter().flatten().map(|start| start.to);
        ends.max().unwrap_or(0)
    }

    /// Where a step goes after the ones already placed. `None` while it waits for one that is not.
    fn next(&self, now: u64, step: &ToPlace<'_>, takes: u64) -> Option<Start> {
        let mut ready = 0;
        for before in &step.after {
            ready = self.starts.get(*before)?.as_ref()?.to.max(ready);
        }
        let asked = step.ask.as_ref().map(|ask| {
            let since = ready.saturating_add(ask.wait);
            Asked {
                since,
                at: since.max(ask.on.unwrap_or(0)).max(now),
            }
        });
        let could = asked.map_or(ready, |asked| asked.at);
        let could = could.max(step.not_before).max(now);
        let agent = self.agents.iter().min_by_key(|agent| agent.free);
        let agent = agent.filter(|agent| step.built && agent.free > could);
        let from = agent.map_or(could, |agent| agent.free);
        Some(Start {
            from,
            to: from.saturating_add(takes),
            asked,
            takes_over: agent.and_then(|agent| agent.had),
        })
    }

    fn place(&mut self, at: usize, step: &ToPlace<'_>, start: Start) {
        // The first agent to be free takes it. Steps that began with more agents than there are
        // leave the ones that end last.
        let agent = self.agents.iter_mut().min_by_key(|agent| agent.free);
        if let Some(agent) = agent.filter(|agent| step.built && agent.free < start.to) {
            *agent = Agent {
                free: start.to,
                had: Some(at),
            };
        }
        if let Some(place) = self.starts.get_mut(at) {
            *place = Some(start);
        }
    }
}
