//! How building a plan goes: each step with the times somebody tried it, and when it was built.
//!
//! A step has one try until something it did fails. A session that stops, a machine that loses its
//! network or a run somebody stops and resumes cut the try, and whoever comes next goes on with it.
//! A person who reads `second try` learns that the first one did not work, and never that a laptop
//! was closed.
//!
//! How each step goes, whom it asks and who left it out is not worked out here. [`TasksAtWork`] says
//! it, for the view of the run too, and the times follow the work it tells.

use std::collections::{BTreeMap, BTreeSet};

use yunta_domain::event::{Actor, Event, EventBody, Failure};
use yunta_domain::fold::{OpenDecision, RunState};
use yunta_domain::id::{DecisionId, NodePath, Seq, SessionId, TaskId, Timestamp};
use yunta_domain::plan::card::PlanStepState;
use yunta_domain::plan::schedule::{Began, Stretch};
use yunta_domain::plan::telling::Worked;
use yunta_domain::plan::work::{PlanStepsNow, PlanWork, Standing};
use yunta_domain::plan::PlanDocument;

use super::Place;
use crate::tasks_at_work::{Stage, TasksAtWork};
use crate::working_time::{Clock, Moment};

/// One step of the workflow at work on a plan.
pub(super) struct Building {
    pub(super) node: NodePath,
    pub(super) visit: u32,
    pub(super) place: Place,
    pub(super) at: Timestamp,
    /// The event it began with, whatever visit it is in now.
    pub(super) since: u64,
    pub(super) tasks: TasksAtWork,
    tries: BTreeMap<TaskId, Tries>,
    pub(super) built: Option<Built>,
    /// The agent that wrote the plan builds it, all in one go.
    pub(super) by_its_author: bool,
    /// Where each step stands. Empty until the whole log is read, and for a plan its author
    /// builds: its agent says nothing of one step.
    steps: BTreeMap<TaskId, Standing>,
    /// The steps somebody left out themselves, and not the ones that went with them.
    pub(super) left_out: BTreeMap<TaskId, LeftOut>,
}

/// Who left a step out.
pub(super) struct LeftOut {
    pub(super) by: Actor,
    pub(super) words: Option<String>,
}

/// When a building ended with every step done.
#[derive(Clone, Copy)]
pub(super) struct Built {
    pub(super) seq: u64,
    pub(super) at: Moment,
}

impl Building {
    /// Of `node`, which starts to build the plan with the event at `since`.
    pub(super) fn new(node: &NodePath, since: u64, at: Timestamp, by_its_author: bool) -> Self {
        Self {
            node: node.clone(),
            visit: 1,
            place: Place::at(since),
            at,
            since,
            tasks: TasksAtWork::default(),
            tries: BTreeMap::new(),
            built: None,
            by_its_author,
            steps: BTreeMap::new(),
            left_out: BTreeMap::new(),
        }
    }

    /// Its node starts `visit` with the event at `seq`, which happened at `now`.
    pub(super) fn starts(&mut self, visit: u32, seq: u64, at: Timestamp, now: Moment) {
        (self.visit, self.place, self.at) = (visit, Place::at(seq), at);
        self.tasks.step_starts();
        self.follow(false, now);
    }

    /// The agent of `sessions`, which wrote the plan, goes on to build `steps`.
    pub(super) fn author_builds(
        &mut self,
        steps: impl IntoIterator<Item = TaskId>,
        sessions: &[SessionId],
        now: Moment,
    ) {
        self.tasks.author_builds(steps, sessions);
        self.follow(false, now);
    }

    /// One of the events that [`step_of`](crate::tasks_at_work::step_of) gives its node for.
    pub(super) fn hear(&mut self, body: &EventBody, now: Moment) {
        self.tasks.hear(body);
        let cut = matches!(body, EventBody::NodeFailed { failure, .. } if is_a_cut(failure));
        self.follow(cut, now);
    }

    /// The run asks whether `step` is done once somebody could begin it, so it lasts from then to
    /// the answer.
    pub(super) fn somebody_else_starts(&mut self, step: &TaskId, now: Moment) {
        self.tries.entry(step.clone()).or_default().goes_on(now);
    }

    fn follow(&mut self, cut: bool, now: Moment) {
        for (step, work) in self.tasks.iter() {
            let tries = self.tries.entry(step.clone()).or_default();
            tries.follow(work.stage(), cut, now);
        }
    }

    /// Reads where its steps stand in `events`, the whole log. `answer` is who gave the answer to a
    /// decision, and with what words.
    pub(super) fn stands_as_logged(
        &mut self,
        plan: &PlanDocument,
        accepted: Seq,
        events: &[Event],
        answer: impl Fn(&DecisionId) -> Option<LeftOut>,
    ) -> PlanStepsNow {
        let Some(last) = events.last().filter(|_| !self.by_its_author) else {
            return PlanStepsNow::default();
        };
        let work = PlanWork::logged(plan, &self.node, accepted, events);
        let steps = plan.steps.iter().map(|step| &step.id);
        self.steps = steps
            .filter_map(|step| Some((step.clone(), work.standing(step, last.at)?)))
            .collect();
        let left_out = self.steps.iter().filter_map(|(step, stands)| match stands {
            Standing::LeftOut { by, with: None } => Some((step.clone(), answer(by)?)),
            _ => None,
        });
        self.left_out = left_out.collect();
        work.steps_now()
    }

    pub(super) fn state(&self, step: &TaskId, run: &RunState) -> PlanStepState {
        let stands = self.steps.get(step);
        self.tasks.state(step, &self.node, run, stands)
    }

    /// The decision that `step` waits for.
    pub(super) fn asked_about<'r>(
        &self,
        step: &TaskId,
        run: &'r RunState,
    ) -> Option<&'r OpenDecision> {
        let stands = self.steps.get(step);
        self.tasks.asked_about(step, &self.node, run, stands)
    }

    /// The time `step` waits for, while it does.
    pub(super) fn held_until(&self, step: &TaskId) -> Option<Timestamp> {
        match self.steps.get(step)? {
            Standing::HeldUntil(until) => Some(*until),
            _ => None,
        }
    }

    /// When `step` was at work. `now` is absent for a run that is over. An agent that builds the
    /// whole plan leaves no trace of when it goes from one step to the next.
    pub(super) fn worked(&self, step: &TaskId, clock: Clock, now: Option<Moment>) -> Worked {
        let tries = self.tries.get(step);
        match tries.and_then(|tries| tries.began(clock, now)) {
            None => Worked::NotYet,
            Some(_) if self.by_its_author => Worked::Unseen,
            Some(began) => Worked::At(began),
        }
    }

    /// When its first step began.
    pub(super) fn began(&self) -> Option<Moment> {
        self.stretches(None).map(|(from, _)| from).min()
    }

    /// When its last step ended.
    pub(super) fn ended(&self) -> Option<Moment> {
        let built = self.built?;
        self.stretches(Some(built.at)).map(|(_, to)| to).max()
    }

    /// The seconds in which some step was at work, once it is built.
    pub(super) fn at_work(&self) -> Option<u64> {
        let built = self.built?;
        let mut tries: Vec<(Moment, Moment)> = self.stretches(Some(built.at)).collect();
        tries.sort_unstable();
        let mut seconds = 0;
        let mut until: Option<Moment> = None;
        for (from, to) in tries {
            let from = until.map_or(from, |until| until.max(from));
            seconds += to.work_since(from);
            until = until.max(Some(to));
        }
        Some(seconds)
    }

    /// Every try of every step, from its start to its end. One that goes on ends `now`.
    fn stretches(&self, now: Option<Moment>) -> impl Iterator<Item = (Moment, Moment)> + '_ {
        self.tries.values().flat_map(move |tries| tries.all(now))
    }

    /// The sessions of its steps.
    pub(super) fn sessions(&self) -> BTreeSet<&SessionId> {
        let steps = self.tasks.iter();
        steps.flat_map(|(_, work)| &work.sessions).collect()
    }
}

/// The times somebody tried a step.
#[derive(Default)]
struct Tries {
    /// How far the work was when these times were written.
    stage: Stage,
    failed: Vec<(Moment, Moment)>,
    /// The one after them, with when it ended. Absent until somebody tries again.
    last: Option<(Moment, Option<Moment>)>,
}

impl Tries {
    /// Goes on with the work, which got to `stage` at `now`. `cut` tells a failure that says nothing
    /// against it.
    fn follow(&mut self, stage: Stage, cut: bool, now: Moment) {
        if std::mem::replace(&mut self.stage, stage) == stage {
            return;
        }
        match stage {
            Stage::Running => self.goes_on(now),
            // A try that was cut has work left.
            Stage::Pending | Stage::Again => {
                if let Some((_, ended)) = &mut self.last {
                    *ended = None;
                }
            }
            Stage::Failed if !cut => {
                let failed = self.last.take();
                self.failed
                    .extend(failed.map(|(from, ended)| (from, ended.unwrap_or(now))));
            }
            Stage::Done | Stage::Failed => {
                if let Some((_, ended)) = &mut self.last {
                    ended.get_or_insert(now);
                }
            }
        }
    }

    fn goes_on(&mut self, now: Moment) {
        let (_, ended) = self.last.get_or_insert((now, None));
        *ended = None;
    }

    /// Every try from its start to its end. One that goes on ends `now`.
    fn all(&self, now: Option<Moment>) -> impl Iterator<Item = (Moment, Moment)> + '_ {
        let last = self
            .last
            .map(|(from, to)| (from, to.or(now).unwrap_or(from)));
        self.failed.iter().copied().chain(last)
    }

    /// `None` for a step that nobody tried.
    fn began(&self, clock: Clock, now: Option<Moment>) -> Option<Began> {
        let stretch = |(from, to): &(Moment, Moment)| Stretch {
            from: clock.second(*from),
            to: clock.second(*to),
        };
        let mut failed: Vec<Stretch> = self.failed.iter().map(stretch).collect();
        let next = now.filter(|_| self.stage == Stage::Again && !failed.is_empty());
        let (at, ended) = match (self.last, next) {
            (Some((from, to)), _) => (clock.second(from), to.map(|to| clock.second(to))),
            (None, Some(now)) => (clock.second(now), None),
            (None, None) => {
                let last = failed.pop()?;
                (last.from, Some(last.to))
            }
        };
        Some(Began { failed, at, ended })
    }
}

/// Whether what ended a step says nothing against its work: whoever comes next goes on with it.
const fn is_a_cut(failure: &Failure) -> bool {
    match failure {
        Failure::Session { .. }
        | Failure::Cap { .. }
        | Failure::Checkout { .. }
        | Failure::Interrupted { .. }
        | Failure::Infra { .. }
        | Failure::LaunchRefused { .. } => true,
        Failure::Criteria { .. }
        | Failure::Guards { .. }
        | Failure::Scope { .. }
        | Failure::Protected { .. }
        | Failure::Silenced { .. }
        | Failure::Document { .. }
        | Failure::Findings { .. }
        | Failure::Notes { .. }
        | Failure::TestsOwed { .. }
        | Failure::Command { .. }
        | Failure::Merge { .. }
        | Failure::Forge { .. }
        | Failure::Independence { .. }
        | Failure::Contested { .. } => false,
    }
}
