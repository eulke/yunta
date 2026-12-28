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
//! Not [`Visits`](yunta_domain::visits::Visits), which counts each time somebody started a task. An
//! agent that plans for itself works on all its tasks at once and starts none, and which tasks a plan
//! has is in its document, which the domain does not read.

use std::collections::{BTreeMap, BTreeSet};

use yunta_domain::event::{
    CriterionJudgment, CriterionPhase, CriterionVerdict, DecisionKind, EventBody, Failure,
    RunStatus,
};
use yunta_domain::fold::RunState;
use yunta_domain::id::{NodePath, SessionId, TaskId};
use yunta_domain::visits::{fails_with_its_step, task_of_check};
use yunta_protocol::thread::TaskState;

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
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Stage {
    #[default]
    Pending,
    Running,
    Done,
    Failed,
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
            if work.stage != Stage::Done {
                work.stage = Stage::Pending;
            }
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

    /// How a task of `step` goes as `run` stands.
    pub(crate) fn state(&self, task: &TaskId, step: &NodePath, run: &RunState) -> TaskState {
        if self.builds == Builds::NotYet {
            return TaskState::Proposed;
        }
        let Some(work) = self.tasks.get(task) else {
            return TaskState::Pending;
        };
        let now = self.builds == Builds::Now;
        match work.stage {
            Stage::Pending => TaskState::Pending,
            Stage::Done => TaskState::Done,
            Stage::Failed => match asked_about_the_failure(step, run).filter(|_| now) {
                Some(on) => TaskState::Waiting { on },
                None => TaskState::Failed,
            },
            Stage::Running => match work.asks(run).filter(|_| now) {
                Some(on) => TaskState::Waiting { on },
                // An answer or a stop ended its visit, and it starts again with its step.
                None if now && goes_on(run) && run.visits.left_the_task(step, task) => {
                    TaskState::Pending
                }
                None if now && work.goes_on(run) => TaskState::Running,
                None => TaskState::Stopped,
            },
        }
    }
}

impl TaskWork {
    fn starts(&mut self) {
        self.stage = Stage::Running;
        self.judged.clear();
    }

    pub(crate) fn has_failed(&self) -> bool {
        self.stage == Stage::Failed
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
    fn asks(&self, run: &RunState) -> Option<DecisionKind> {
        let sessions = self.sessions.iter();
        let mut asked = sessions.filter_map(|session| run.parked_sessions.get(session));
        asked.find_map(|decision| Some(run.open_decisions.get(decision)?.kind))
    }

    /// Its agent has no session while it opens and while its work is judged, so a run that goes on
    /// says enough. While another task asks something, the ones that still have theirs go on.
    fn goes_on(&self, run: &RunState) -> bool {
        let is_live = |session: &SessionId| run.active_sessions.contains_key(session);
        match run.status {
            RunStatus::Running => true,
            RunStatus::Waiting => self.sessions.iter().any(is_live),
            RunStatus::Stopped | RunStatus::Finished | RunStatus::Closed => false,
        }
    }
}

fn goes_on(run: &RunState) -> bool {
    matches!(run.status, RunStatus::Running | RunStatus::Waiting)
}

/// The decision that asks how to go on after `step` failed.
fn asked_about_the_failure(step: &NodePath, run: &RunState) -> Option<DecisionKind> {
    let mut open = run.open_decisions.values();
    let asked = open.find(|open| open.node == *step && run.asks_about_the_last_visit(open))?;
    Some(asked.kind)
}
