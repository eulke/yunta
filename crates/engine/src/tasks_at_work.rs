//! How the tasks of a plan go while a step builds it, for the thread of a run and for its view.
//!
//! The log says when a task starts and when it passes, and nothing more. What becomes of the others
//! when their step fails, starts again or goes on to another plan is worked out here, once. The
//! rejected alternative, a rule in each reader, made the same task read as working on one screen and
//! as waiting on another.
//!
//! One [`TasksAtWork`] is one plan at the hands of one step. Whoever reads the log keeps it, tells it
//! each event of that step ([`step_of`]), and asks it how a task goes as the run stands then.
//!
//! Which task waits for another, for a day or for a person, and which one a person left out, is in
//! the plan and not in its step. The [`PlanWork`](yunta_domain::plan::work::PlanWork) that the loop
//! builds by says it to whoever has the document. Nothing says it of a plan that nobody can read any
//! more, nor of one its author builds in one go: the sessions of the run say then who is at work.
//!
//! Not [`Visits`](yunta_domain::visits::Visits), which counts each time somebody started a task. An
//! agent that plans for itself works on all its tasks at once and starts none, and which tasks a plan
//! has is in its document, which the domain does not read.

use std::collections::{BTreeMap, BTreeSet};

use yunta_domain::event::{
    CriterionJudgment, CriterionPhase, CriterionVerdict, EventBody, Failure, RunStatus,
};
use yunta_domain::fold::{OpenDecision, RunState};
use yunta_domain::id::{NodePath, SessionId, TaskId};
use yunta_domain::plan::card::PlanStepState;
use yunta_domain::plan::work::Standing;
use yunta_domain::plan::PlanDocument;
use yunta_domain::visits::{fails_with_its_step, task_of_check};

#[derive(Default)]
pub(crate) struct TasksAtWork {
    tasks: BTreeMap<TaskId, TaskWork>,
    builds: Builds,
}

/// Whether the step builds the plan.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Builds {
    NotYet,
    #[default]
    Now,
    /// It went on to another plan.
    NoLonger,
}

#[derive(Default)]
pub(crate) struct TaskWork {
    stage: Stage,
    pub(crate) commit: Option<String>,
    pub(crate) sessions: Vec<SessionId>,
    /// The checks that failed on the commit the work starts from.
    red_on_base: BTreeSet<String>,
    /// What each of its checks said of the finished work.
    judged: BTreeMap<String, bool>,
}

/// How far the work of a task is, whoever is asked about it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    #[default]
    Pending,
    Running,
    Done,
    Failed,
    /// It failed, and waits for its turn again.
    Again,
}

/// The step whose tasks an event says something of.
pub(crate) fn step_of(body: &EventBody) -> Option<&NodePath> {
    match body {
        EventBody::TaskStarted { node, .. }
        | EventBody::SessionOpened { node, .. }
        | EventBody::CriteriaJudged { node, .. }
        | EventBody::TaskClosed { node, .. }
        | EventBody::NodeFailed { node, .. } => Some(node),
        _ => None,
    }
}

/// Whether one agent builds the whole of `plan`: the one of `author` that wrote it for its own step,
/// when nothing in the middle stops it.
pub(crate) fn is_built_in_one_go(plan: &PlanDocument, author: &NodePath, step: &NodePath) -> bool {
    author == step && !plan.has_a_stop()
}

impl TasksAtWork {
    /// The tasks of a plan that is ready for its step, which did not start since.
    pub(crate) fn expected(tasks: impl IntoIterator<Item = TaskId>) -> Self {
        let tasks = tasks.into_iter().map(|task| (task, TaskWork::default()));
        Self {
            tasks: tasks.collect(),
            builds: Builds::NotYet,
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&TaskId, &TaskWork)> {
        self.tasks.iter()
    }

    pub(crate) fn get(&self, task: &TaskId) -> Option<&TaskWork> {
        self.tasks.get(task)
    }

    /// The step starts a visit, where whatever is not done waits for its turn again.
    pub(crate) fn step_starts(&mut self) {
        self.builds = Builds::Now;
        for work in self.tasks.values_mut() {
            work.stage = match work.stage {
                Stage::Pending | Stage::Running => Stage::Pending,
                Stage::Failed | Stage::Again => Stage::Again,
                Stage::Done => Stage::Done,
            };
        }
    }

    pub(crate) fn gives_way(&mut self) {
        self.builds = Builds::NoLonger;
    }

    /// The agent of `sessions` planned for itself and goes on to build every task.
    pub(crate) fn author_builds(
        &mut self,
        tasks: impl IntoIterator<Item = TaskId>,
        sessions: &[SessionId],
    ) {
        for task in tasks {
            let work = self.work(&task);
            work.starts();
            work.sessions = sessions.to_vec();
        }
    }

    /// One of the events that [`step_of`] gives a step for. The one that starts it is not among them,
    /// because whoever keeps the plans says which of them it builds from there.
    pub(crate) fn hear(&mut self, body: &EventBody) {
        match body {
            EventBody::TaskStarted { task, .. } => self.work(task).starts(),
            EventBody::SessionOpened {
                task: Some(task),
                session,
                ..
            } => {
                let work = self.work(task);
                if !work.sessions.contains(session) {
                    work.sessions.push(session.clone());
                }
            }
            EventBody::SessionOpened {
                task: None,
                session,
                goes_on_from: Some(before),
                ..
            } => self.goes_on_from(before, session),
            EventBody::CriteriaJudged {
                task: Some(task),
                results,
                ..
            } => {
                let work = self.work(task);
                for result in results {
                    work.judged(result);
                }
            }
            // The agent that plans for itself is judged on every task at once.
            EventBody::CriteriaJudged {
                task: None,
                results,
                ..
            } => {
                for result in results {
                    let of = task_of_check(&result.name);
                    if let Some(work) = of.and_then(|task| self.tasks.get_mut(&task)) {
                        work.judged(result);
                    }
                }
            }
            EventBody::TaskClosed {
                task,
                passed,
                commit,
                ..
            } => {
                let work = self.work(task);
                work.stage = if *passed { Stage::Done } else { Stage::Failed };
                work.commit.clone_from(commit);
            }
            EventBody::NodeFailed { failure, .. } => self.step_fails(failure),
            _ => {}
        }
    }

    fn work(&mut self, task: &TaskId) -> &mut TaskWork {
        self.tasks.entry(task.clone()).or_default()
    }

    /// `session` goes on with what `before`, which planned for itself, left half done.
    fn goes_on_from(&mut self, before: &SessionId, session: &SessionId) {
        for work in self.tasks.values_mut() {
            if work.sessions.contains(before) && work.stage != Stage::Done {
                work.starts();
                work.sessions.push(session.clone());
            }
        }
    }

    /// It fails for some of its tasks. The others ended their work or were in the middle of it, and
    /// nothing of it stays: they wait for the next visit.
    fn step_fails(&mut self, failure: &Failure) {
        for (task, work) in &mut self.tasks {
            if work.stage == Stage::Running {
                work.stage = match fails_with_its_step(task, work.passes(), failure) {
                    true => Stage::Failed,
                    false => Stage::Pending,
                };
            }
        }
    }

    /// How a task of `step` goes as `run` stands. `stands` is where the plan has it, as
    /// [`PlanWork::logged`](yunta_domain::plan::work::PlanWork::logged) says it.
    pub(crate) fn state(
        &self,
        task: &TaskId,
        step: &NodePath,
        run: &RunState,
        stands: Option<&Standing>,
    ) -> PlanStepState {
        if self.builds == Builds::NotYet {
            return PlanStepState::Proposed;
        }
        match stands {
            Some(Standing::Closed(_)) => return PlanStepState::Done,
            Some(Standing::LeftOut { .. }) => return PlanStepState::LeftOut,
            _ => {}
        }
        if let Some(open) = self.asked_about(task, step, run, stands) {
            return PlanStepState::Waiting { on: open.kind };
        }
        let work = self.tasks.get(task);
        match work.map_or(Stage::Pending, |work| work.stage) {
            // Nobody tried it again before the run ended.
            Stage::Again if run.status.is_final() => PlanStepState::Failed,
            Stage::Pending | Stage::Again => PlanStepState::Pending,
            // It passed against proofs that somebody wrote again since, and is judged once more.
            Stage::Done if stands.is_some() => PlanStepState::Pending,
            Stage::Done => PlanStepState::Done,
            Stage::Failed => PlanStepState::Failed,
            Stage::Running if self.builds == Builds::NoLonger || !run.status.is_live() => {
                PlanStepState::Stopped
            }
            // An answer or a stop ended its visit, and it starts again with its step.
            Stage::Running if run.visits.left_the_task(step, task) => PlanStepState::Pending,
            Stage::Running => match stands {
                Some(Standing::AtWork) => PlanStepState::Running,
                Some(_) => PlanStepState::Pending,
                None if work.is_some_and(|work| work.goes_on(run)) => PlanStepState::Running,
                None => PlanStepState::Stopped,
            },
        }
    }

    /// The decision that `task` waits for, for as long as `step` builds this plan. It is about the
    /// task itself, about what its agent asks for, or about how to go on after it failed.
    pub(crate) fn asked_about<'r>(
        &self,
        task: &TaskId,
        step: &NodePath,
        run: &'r RunState,
        stands: Option<&Standing>,
    ) -> Option<&'r OpenDecision> {
        if self.builds != Builds::Now {
            return None;
        }
        if let Some(Standing::Asked(decision)) = stands {
            return run.open_decisions.get(decision);
        }
        let work = self.tasks.get(task)?;
        match work.stage {
            Stage::Running => work.asks(run),
            Stage::Failed => asked_about_the_failure(step, run),
            Stage::Pending | Stage::Done | Stage::Again => None,
        }
    }
}

impl TaskWork {
    fn starts(&mut self) {
        self.stage = Stage::Running;
        self.judged.clear();
    }

    pub(crate) fn stage(&self) -> Stage {
        self.stage
    }

    pub(crate) fn is_over(&self) -> bool {
        matches!(self.stage, Stage::Done | Stage::Failed)
    }

    pub(crate) fn failed_on_base(&self, checks: &BTreeSet<String>) -> bool {
        !self.red_on_base.is_disjoint(checks)
    }

    /// Whether the finished work passes `checks`, by those of them that ran. `None` when none did.
    pub(crate) fn passes_all(&self, checks: &BTreeSet<String>) -> Option<bool> {
        let judged = self.judged.iter();
        let of_these = judged.filter(|(name, _)| checks.contains(*name));
        of_these
            .map(|(_, passed)| *passed)
            .reduce(|all, passed| all && passed)
    }

    fn passes(&self) -> bool {
        !self.judged.is_empty() && self.judged.values().all(|passed| *passed)
    }

    fn judged(&mut self, result: &CriterionJudgment) {
        match result.phase {
            CriterionPhase::Base | CriterionPhase::Proof => {
                if matches!(result.verdict, CriterionVerdict::Red { .. }) {
                    self.red_on_base.insert(result.name.clone());
                }
            }
            CriterionPhase::Head => {
                let passed = matches!(result.verdict, CriterionVerdict::Green);
                self.judged.insert(result.name.clone(), passed);
            }
            CriterionPhase::Delivered => {}
        }
    }

    /// What its agent waits for.
    fn asks<'r>(&self, run: &'r RunState) -> Option<&'r OpenDecision> {
        let sessions = self.sessions.iter();
        let mut asked = sessions.filter_map(|session| run.parked_sessions.get(session));
        asked.find_map(|decision| run.open_decisions.get(decision))
    }

    /// Its agent has no session while it opens and while its work is judged, so a run that goes on
    /// says enough. While another task asks something, the ones that still have theirs go on.
    fn goes_on(&self, run: &RunState) -> bool {
        let is_live = |session: &SessionId| run.active_sessions.contains_key(session);
        match run.status {
            RunStatus::Running => true,
            RunStatus::Waiting | RunStatus::Held => self.sessions.iter().any(is_live),
            RunStatus::Stopped | RunStatus::Finished | RunStatus::Closed => false,
        }
    }
}

/// The decision that asks how to go on after `step` failed.
fn asked_about_the_failure<'r>(step: &NodePath, run: &'r RunState) -> Option<&'r OpenDecision> {
    let mut open = run.open_decisions.values();
    open.find(|open| open.node == *step && run.asks_about_the_last_visit(open))
}
