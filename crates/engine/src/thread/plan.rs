//! The entry of a plan: what an agent proposed, and how building it goes.
//!
//! A plan is one entry that moves. It sits before the gate that shows it while somebody may
//! still change it, and at the step that builds it from there on, with the same id. A step that
//! builds a plan another one already built has an entry of its own.

use std::collections::{BTreeMap, BTreeSet};

use yunta_domain::document::{
    Part, PlanChoice, SpecDocument, TaskCriterion, TaskItem, TasksDocument,
};
use yunta_domain::event::{CriterionJudgment, CriterionPhase, CriterionVerdict};
use yunta_domain::fold::RunState;
use yunta_domain::id::{DecisionId, Digest, NodePath, SessionId, TaskId, Timestamp};
use yunta_domain::outline::PlansWritten;
use yunta_protocol::thread::{
    PlanStanding, TaskProof, ThreadEntryBody, ThreadTask, ThreadTaskState,
};

use super::words::{self, Reads};
use super::{Place, Sources};
use crate::model_views::Worker;
use crate::notes::task_of_part;

/// A plan an agent wrote.
pub(super) struct Written {
    pub(super) node: NodePath,
    pub(super) visit: u32,
    /// The event that accepted it.
    pub(super) seq: u64,
    pub(super) round: u32,
    pub(super) digest: Digest,
    pub(super) document: TasksDocument,
    pub(super) proofs: Option<SpecDocument>,
    /// Where the gate that shows it opened, and which decision that is.
    pub(super) shown: Option<(Place, Timestamp, DecisionId)>,
    pub(super) buildings: Vec<Building>,
    pub(super) replaced_by: Option<u32>,
    /// The tasks that are not as the round before left them. Absent in the first round.
    pub(super) changed: Option<BTreeSet<TaskId>>,
    /// What people wrote about the round before that its author followed, and who wrote it.
    pub(super) notes: Vec<(String, Part)>,
}

/// One step at work on a plan.
pub(super) struct Building {
    pub(super) node: NodePath,
    pub(super) visit: u32,
    pub(super) place: Place,
    pub(super) at: Timestamp,
    pub(super) tasks: BTreeMap<TaskId, TaskWork>,
    pub(super) built: bool,
}

#[derive(Default)]
pub(super) struct TaskWork {
    pub(super) stage: Stage,
    pub(super) commit: Option<String>,
    pub(super) by: Option<Worker>,
    pub(super) sessions: Vec<SessionId>,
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

impl TaskWork {
    pub(super) fn starts(&mut self) {
        self.stage = Stage::Working;
        self.judged.clear();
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
}

impl Written {
    /// What the outline needs to say which round a person waits for, by the step that wrote it
    /// and by each call that step is in: a gate beside a call shows the plan the call hands out.
    pub(super) fn written<'a>(
        &'a self,
        run: &'a RunState,
    ) -> impl Iterator<Item = (NodePath, PlansWritten)> + 'a {
        std::iter::successors(Some(self.node.clone()), NodePath::parent).map(move |step| {
            let now = run.nodes.get(&step).filter(|now| now.in_flight);
            let started = now.and_then(|now| now.last_started_seq);
            let written = PlansWritten {
                rounds: self.round,
                in_this_visit: started.is_some_and(|started| started < self.seq),
            };
            (step, written)
        })
    }

    fn standing(&self, building: Option<&Building>) -> PlanStanding {
        match building {
            Some(building) if building.built => PlanStanding::Built,
            _ if self.replaced_by.is_some() => PlanStanding::Replaced,
            Some(_) => PlanStanding::Building,
            None => PlanStanding::Proposed,
        }
    }

    /// Where the plan shows, with the id of each place: before its gate, or at each step that
    /// builds it. Nowhere while neither happened.
    pub(super) fn places(&self) -> Vec<(String, Place, Timestamp, Option<&Building>)> {
        let id = format!("plan:{}:{}", self.node, self.round);
        if self.buildings.is_empty() {
            return self
                .shown
                .iter()
                .map(|(place, at, _)| (id.clone(), *place, *at, None))
                .collect();
        }
        self.buildings
            .iter()
            .enumerate()
            .map(|(nth, building)| {
                let id = match nth {
                    0 => id.clone(),
                    _ => format!("{id}:{}:{}", building.node, building.visit),
                };
                (id, building.place, building.at, Some(building))
            })
            .collect()
    }

    pub(super) fn entry(
        &self,
        building: Option<&Building>,
        run: &RunState,
        from: &Sources<'_>,
        reads: Reads<'_>,
    ) -> ThreadEntryBody {
        let standing = self.standing(building);
        ThreadEntryBody::Plan {
            node: building
                .map_or(&self.node, |building| &building.node)
                .clone(),
            document: self.digest.clone(),
            round: self.round,
            standing,
            decision: self.shown.as_ref().map(|(_, _, decision)| decision.clone()),
            headline: self.headline(standing, building),
            summary: from.clean(&self.document.summary),
            tasks: self
                .document
                .tasks
                .iter()
                .map(|task| self.task(task, building, run, from, reads))
                .collect(),
            choices: self
                .document
                .choices
                .iter()
                .map(|choice| clean_choice(choice, from))
                .collect(),
        }
    }

    pub(super) fn people(&self) -> impl Iterator<Item = &str> {
        self.notes.iter().map(|(author, _)| author.as_str())
    }

    fn headline(&self, standing: PlanStanding, building: Option<&Building>) -> String {
        let total = self.document.tasks.len();
        match (standing, building, &self.changed) {
            (PlanStanding::Replaced, _, _) => {
                let by = self.replaced_by.unwrap_or(self.round);
                format!("replaced by round {by}")
            }
            (_, Some(building), _) => {
                let of = |stage| {
                    let at = self.document.tasks.iter().filter(|task| {
                        building
                            .tasks
                            .get(&task.id)
                            .is_some_and(|w| w.stage == stage)
                    });
                    at.count()
                };
                let done = format!("{} of {total} done", of(Stage::Done));
                match of(Stage::Failed) {
                    0 => done,
                    failed => format!("{done} · {failed} failed"),
                }
            }
            (_, None, Some(changed)) => format!(
                "round {} · {}",
                self.round,
                match changed.len() {
                    0 => "no task changed".to_owned(),
                    n => format!("{} changed", words::count(n, "task")),
                }
            ),
            (_, None, None) => match self.document.choices.len() {
                0 => words::count(total, "task"),
                n => format!(
                    "{} · {}",
                    words::count(total, "task"),
                    words::count(n, "choice")
                ),
            },
        }
    }

    /// What the gate that shows it says of it: `3 tasks, and 2 choices it made for you.`,
    /// `Round 2. One task changed with your note.`
    pub(super) fn at_the_gate(&self, reads: Reads<'_>) -> String {
        let Some(changed) = &self.changed else {
            let tasks = words::count(self.document.tasks.len(), "task");
            return match self.document.choices.len() {
                0 => format!("{tasks}."),
                n => format!(
                    "{tasks}, and {} it made for you.",
                    words::count(n, "choice")
                ),
            };
        };
        let what = match changed.len() {
            0 => "No task changed".to_owned(),
            1 => "One task changed".to_owned(),
            n => format!("{n} tasks changed"),
        };
        let authors: BTreeSet<&str> = self.people().collect();
        let with = match authors.into_iter().collect::<Vec<_>>().as_slice() {
            _ if changed.is_empty() => String::new(),
            [] => String::new(),
            [one] if self.notes.len() == 1 => format!(" with {} note", reads.whose(one)),
            [one] => format!(" with {} notes", reads.whose(one)),
            _ => " with the notes".to_owned(),
        };
        format!("Round {}. {what}{with}.", self.round)
    }

    /// `1 task has no proof.`, when nothing proves some of its tasks.
    pub(super) fn unproven(&self) -> Option<String> {
        match bare(&self.document, self.proofs.as_ref()) {
            0 => None,
            1 => Some("1 task has no proof.".to_owned()),
            n => Some(format!("{n} tasks have no proof.")),
        }
    }

    fn task(
        &self,
        task: &TaskItem,
        building: Option<&Building>,
        run: &RunState,
        from: &Sources<'_>,
        reads: Reads<'_>,
    ) -> ThreadTask {
        let work = building.and_then(|building| building.tasks.get(&task.id));
        let tests = self
            .proofs
            .as_ref()
            .and_then(|spec| spec.tasks.get(&task.id));
        let mut proofs = own_proofs(task);
        proofs.extend(tests.into_iter().flat_map(|spec| {
            crate::exec_loop::closing::proof_checks(&task.id, spec).map(|check| check.id)
        }));
        let changes = task.files();
        ThreadTask {
            id: task.id.clone(),
            title: from.clean(&task.title),
            paths: if changes.is_empty() {
                task.scope.clone()
            } else {
                changes
            },
            state: match (building, work) {
                (None, _) => ThreadTaskState::Proposed,
                (Some(_), None) => ThreadTaskState::Waiting,
                (Some(_), Some(work)) => work.state(run),
            },
            proof: proof(&proofs, work),
            commit: work.and_then(|work| work.commit.clone()),
            by: work.and_then(|work| work.by.as_ref().map(Worker::to_string)),
            change: self.change(&task.id, reads),
            sessions: work.map_or_else(Vec::new, |work| work.sessions.clone()),
        }
    }

    /// What this round did to a task: `changed`, or `covers your note` when the note was on it,
    /// or on the whole plan.
    fn change(&self, task: &TaskId, reads: Reads<'_>) -> Option<String> {
        if !self.changed.as_ref()?.contains(task) {
            return None;
        }
        let covered: BTreeSet<&str> = self
            .notes
            .iter()
            .filter(|(_, part)| {
                task_of_part(part, Some(&self.document)).is_none_or(|on| on == *task)
            })
            .map(|(author, _)| author.as_str())
            .collect();
        Some(match covered.into_iter().collect::<Vec<_>>().as_slice() {
            [] => "changed".to_owned(),
            [one] => format!("covers {} note", reads.whose(one)),
            _ => "covers the notes".to_owned(),
        })
    }
}

impl TaskWork {
    fn state(&self, run: &RunState) -> ThreadTaskState {
        let live = |session: &SessionId| {
            run.active_sessions.contains_key(session) && !run.parked_sessions.contains_key(session)
        };
        match self.stage {
            Stage::Done => ThreadTaskState::Done,
            Stage::Failed => ThreadTaskState::Failed,
            Stage::Waiting => ThreadTaskState::Waiting,
            Stage::Working
                if run.status == yunta_domain::event::RunStatus::Running
                    || self.sessions.iter().any(live) =>
            {
                ThreadTaskState::Working
            }
            Stage::Working => ThreadTaskState::Waiting,
        }
    }
}

/// The names of the checks of a task that fail until its work is done. A guard passes before
/// and after, so it proves nothing of the task.
fn own_proofs(task: &TaskItem) -> BTreeSet<String> {
    task.criteria
        .iter()
        .enumerate()
        .filter(|(_, criterion)| match criterion {
            TaskCriterion::Cmd { guard, .. } | TaskCriterion::Run { guard, .. } => !guard,
            TaskCriterion::Gone { .. } => true,
        })
        .map(|(index, _)| format!("task:{}:c{}", task.id, index + 1))
        .collect()
}

/// How many tasks nothing proves: no check of their own fails until their work is done, and
/// nobody wrote them a test.
fn bare(plan: &TasksDocument, spec: Option<&SpecDocument>) -> usize {
    let tested = |task: &TaskItem| spec.is_some_and(|spec| spec.tasks.contains_key(&task.id));
    let bare = |task: &&TaskItem| own_proofs(task).is_empty() && !tested(task);
    plan.tasks.iter().filter(bare).count()
}

/// `3 tasks, each with a proof`, `3 tasks, 1 without a proof`.
pub(super) fn proofs(plan: &TasksDocument, spec: Option<&SpecDocument>) -> String {
    let tasks = words::count(plan.tasks.len(), "task");
    match (bare(plan, spec), plan.tasks.len()) {
        (0, 1) => format!("{tasks}, with a proof"),
        (0, _) => format!("{tasks}, each with a proof"),
        (1, 1) => format!("{tasks}, without a proof"),
        (bare, _) => format!("{tasks}, {bare} without a proof"),
    }
}

/// What is known of a task's proof. Nobody runs it before an agent ends the work, so a plan at
/// its gate says that there is one and nothing else.
fn proof(proofs: &BTreeSet<String>, work: Option<&TaskWork>) -> TaskProof {
    if proofs.is_empty() {
        return TaskProof::Missing;
    }
    let Some(work) = work else {
        return TaskProof::Unjudged;
    };
    let mut judged = work
        .judged
        .iter()
        .filter(|(name, _)| proofs.contains(*name))
        .peekable();
    match work.stage {
        Stage::Done | Stage::Failed if judged.peek().is_some() => {
            if judged.all(|(_, green)| *green) {
                TaskProof::Passes
            } else {
                TaskProof::Fails
            }
        }
        Stage::Waiting | Stage::Working if !work.red_on_base.is_disjoint(proofs) => {
            TaskProof::FailsToday
        }
        _ => TaskProof::Unjudged,
    }
}

fn clean_choice(choice: &PlanChoice, from: &Sources<'_>) -> PlanChoice {
    let clean = |texts: &[String]| texts.iter().map(|text| from.clean(text)).collect();
    PlanChoice {
        id: choice.id.clone(),
        question: from.clean(&choice.question),
        choice: from.clean(&choice.choice),
        alternatives: clean(&choice.alternatives),
        why: from.clean(&choice.why),
        answers: clean(&choice.answers),
    }
}
