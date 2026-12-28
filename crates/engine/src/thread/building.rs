//! How building a plan goes: each step with the times somebody tried it, and when it was built.
//!
//! A step has one try until something it did fails. A session that stops, a machine that loses its
//! network or a run somebody stops and resumes cut the try, and whoever comes next goes on with it.
//! A person who reads `second try` learns that the first one did not work, and never that a laptop
//! was closed.

use std::collections::{BTreeMap, BTreeSet};

use yunta_domain::event::{
    CriterionJudgment, CriterionPhase, CriterionVerdict, Failure, RunStatus,
};
use yunta_domain::fold::RunState;
use yunta_domain::id::{NodePath, SessionId, TaskId, Timestamp};
use yunta_domain::plan::card::PlanStepState;
use yunta_domain::plan::schedule::{Began, Stretch};
use yunta_domain::plan::telling::Worked;
use yunta_protocol::thread::{TaskProof, ThreadTaskState};

use super::Place;
use crate::model_views::Worker;
use crate::working_time::{Clock, Moment};

/// One step of the workflow at work on a plan.
pub(super) struct Building {
    pub(super) node: NodePath,
    pub(super) visit: u32,
    pub(super) place: Place,
    pub(super) at: Timestamp,
    /// The event it began with, whatever visit it is in now.
    pub(super) since: u64,
    pub(super) tasks: BTreeMap<TaskId, TaskWork>,
    pub(super) built: Option<Built>,
    /// The agent that wrote the plan builds it, all in one go.
    pub(super) by_its_author: bool,
}

/// When a building ended with every step done.
#[derive(Clone, Copy)]
pub(super) struct Built {
    pub(super) seq: u64,
    pub(super) at: Moment,
}

impl Building {
    /// When its first step began.
    pub(super) fn began(&self) -> Option<Moment> {
        let tries = self.tasks.values().flat_map(|work| work.tries.all(None));
        tries.map(|(from, _)| from).min()
    }

    /// When its last step ended.
    pub(super) fn ended(&self) -> Option<Moment> {
        let built = self.built?;
        let tries = self
            .tasks
            .values()
            .flat_map(|work| work.tries.all(Some(built.at)));
        tries.map(|(_, to)| to).max()
    }

    /// The seconds in which some step was at work, once it is built.
    pub(super) fn at_work(&self) -> Option<u64> {
        let built = self.built?;
        let tries = self
            .tasks
            .values()
            .flat_map(|work| work.tries.all(Some(built.at)));
        let mut tries: Vec<(Moment, Moment)> = tries.collect();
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

    /// The sessions of its steps.
    pub(super) fn sessions(&self) -> BTreeSet<&SessionId> {
        self.tasks
            .values()
            .flat_map(|work| &work.sessions)
            .collect()
    }
}

#[derive(Default)]
pub(super) struct TaskWork {
    pub(super) stage: Stage,
    pub(super) commit: Option<String>,
    pub(super) by: Option<Worker>,
    pub(super) sessions: Vec<SessionId>,
    tries: Tries,
    /// The checks that failed on the commit the work starts from.
    red_on_base: BTreeSet<String>,
    /// What each of its checks said of the finished work.
    judged: BTreeMap<String, bool>,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
    #[default]
    Waiting,
    Working,
    Done,
    Failed,
}

/// The times somebody tried a step.
#[derive(Default)]
struct Tries {
    failed: Vec<(Moment, Moment)>,
    /// The one after them, with when it ended. Absent until somebody tries again.
    last: Option<(Moment, Option<Moment>)>,
}

impl Tries {
    fn goes_on(&mut self, at: Moment) {
        let (_, ended) = self.last.get_or_insert((at, None));
        *ended = None;
    }

    fn waits(&mut self) {
        if let Some((_, ended)) = &mut self.last {
            *ended = None;
        }
    }

    fn ends(&mut self, at: Moment) {
        if let Some((_, ended @ None)) = &mut self.last {
            *ended = Some(at);
        }
    }

    fn fails(&mut self, at: Moment) {
        if let Some((from, ended)) = self.last.take() {
            self.failed.push((from, ended.unwrap_or(at)));
        }
    }

    /// Nobody tried again since it failed.
    fn has_failed(&self) -> bool {
        self.last.is_none() && !self.failed.is_empty()
    }

    /// Every try from its start to its end. One that goes on ends `now`.
    fn all(&self, now: Option<Moment>) -> impl Iterator<Item = (Moment, Moment)> + '_ {
        let last = self
            .last
            .map(|(from, to)| (from, to.or(now).unwrap_or(from)));
        self.failed.iter().copied().chain(last)
    }

    fn began(&self, clock: Clock) -> Option<Began> {
        let stretch = |(from, to): &(Moment, Moment)| Stretch {
            from: clock.second(*from),
            to: clock.second(*to),
        };
        let mut failed: Vec<Stretch> = self.failed.iter().map(stretch).collect();
        let (at, ended) = match self.last {
            Some((from, to)) => (clock.second(from), to.map(|to| clock.second(to))),
            None => {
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
        | Failure::Command { .. }
        | Failure::Merge { .. }
        | Failure::Forge { .. }
        | Failure::Independence { .. }
        | Failure::Contested { .. } => false,
    }
}

impl TaskWork {
    pub(super) fn starts(&mut self, at: Moment) {
        self.stage = Stage::Working;
        self.judged.clear();
        self.tries.goes_on(at);
    }

    /// The agent that builds the whole plan is at work again, in a later visit.
    pub(super) fn goes_on(&mut self, session: &SessionId, at: Moment) {
        if self.stage != Stage::Done {
            self.sessions.push(session.clone());
            self.tries.goes_on(at);
        }
    }

    /// Its step of the workflow starts once more. A try that was cut has work left.
    pub(super) fn waits(&mut self) {
        if self.stage != Stage::Done {
            self.stage = Stage::Waiting;
            self.tries.waits();
        }
    }

    pub(super) fn closes(&mut self, passed: bool, commit: Option<String>, at: Moment) {
        self.commit = commit;
        if passed {
            self.stage = Stage::Done;
            self.tries.ends(at);
        } else {
            self.stage = Stage::Failed;
            self.tries.fails(at);
        }
    }

    /// Its step of the workflow failed because of this one.
    pub(super) fn fails(&mut self, failure: &Failure, at: Moment) {
        self.stage = Stage::Failed;
        if is_a_cut(failure) {
            self.tries.ends(at);
        } else {
            self.tries.fails(at);
        }
    }

    pub(super) fn passes(&self) -> bool {
        !self.judged.is_empty() && self.judged.values().all(|green| *green)
    }

    pub(super) fn hear<'a>(&mut self, results: impl IntoIterator<Item = &'a CriterionJudgment>) {
        for result in results {
            match result.phase {
                CriterionPhase::Base | CriterionPhase::Proof => {
                    if matches!(result.verdict, CriterionVerdict::Red { .. }) {
                        self.red_on_base.insert(result.name.clone());
                    }
                }
                CriterionPhase::Head => {
                    let green = matches!(result.verdict, CriterionVerdict::Green);
                    self.judged.insert(result.name.clone(), green);
                }
                CriterionPhase::Delivered => {}
            }
        }
    }

    /// When it was at work. An agent that builds the whole plan leaves no trace of when it goes from
    /// one step to the next.
    pub(super) fn worked(&self, by_its_author: bool, clock: Clock) -> Worked {
        match self.tries.began(clock) {
            None => Worked::NotYet,
            Some(_) if by_its_author => Worked::Unseen,
            Some(began) => Worked::At(began),
        }
    }

    pub(super) fn state(&self, run: &RunState) -> ThreadTaskState {
        match self.stage {
            Stage::Done => ThreadTaskState::Done,
            Stage::Failed => ThreadTaskState::Failed,
            Stage::Waiting => ThreadTaskState::Waiting,
            Stage::Working if self.is_at_work(run) => ThreadTaskState::Working,
            Stage::Working => ThreadTaskState::Waiting,
        }
    }

    /// How the card has it. Unlike [`Self::state`] it says whom the step waits for, that nobody
    /// tried again since it failed, and that a run which ended left it halfway.
    pub(super) fn stands(&self, run: &RunState) -> PlanStepState {
        let asks = |session: &SessionId| run.parked_sessions.contains_key(session);
        match self.stage {
            Stage::Done => PlanStepState::Done,
            _ if self.tries.last.is_none() => match self.tries.has_failed() {
                true => PlanStepState::Failed,
                false => PlanStepState::Waiting,
            },
            Stage::Failed => PlanStepState::Failed,
            // The telling knows that the run is over, and says that nobody finished it.
            _ if run.status.is_final() => PlanStepState::Working,
            _ if self.sessions.iter().any(asks) => PlanStepState::NeedsYou,
            Stage::Working if self.is_at_work(run) => PlanStepState::Working,
            Stage::Waiting if self.has_an_agent(run) => PlanStepState::Working,
            Stage::Working | Stage::Waiting => PlanStepState::Waiting,
        }
    }

    fn is_at_work(&self, run: &RunState) -> bool {
        run.status == RunStatus::Running || self.has_an_agent(run)
    }

    fn has_an_agent(&self, run: &RunState) -> bool {
        self.sessions.iter().any(|session| {
            run.active_sessions.contains_key(session) && !run.parked_sessions.contains_key(session)
        })
    }

    /// What is known of `proofs`, the checks that prove it. Nobody runs them before an agent ends
    /// the work.
    pub(super) fn proof(&self, proofs: &BTreeSet<String>) -> TaskProof {
        let mut judged = self
            .judged
            .iter()
            .filter(|(name, _)| proofs.contains(*name))
            .peekable();
        match self.stage {
            Stage::Done | Stage::Failed if judged.peek().is_some() => {
                if judged.all(|(_, green)| *green) {
                    TaskProof::Passes
                } else {
                    TaskProof::Fails
                }
            }
            Stage::Waiting | Stage::Working if !self.red_on_base.is_disjoint(proofs) => {
                TaskProof::FailsToday
            }
            _ => TaskProof::Unjudged,
        }
    }
}
