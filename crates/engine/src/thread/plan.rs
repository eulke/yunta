//! The entry of a plan: what an agent proposed, and how building it goes.
//!
//! A plan is one entry that moves. It sits before the gate that shows it while somebody may
//! still change it, and at the step that builds it from there on, with the same id. A step that
//! builds a plan another one already built has an entry of its own.
//!
//! The domain words the card of an entry. What it words is split by how long it holds:
//! [`PlanEntry`] is the same for every reader until the log grows, so the thread keeps it, and
//! [`Written::entry`] adds who reads and what time it is. The document comes in with every text
//! already clean, so nothing here cleans one again.

use std::collections::{BTreeMap, BTreeSet};

use jiff::tz::TimeZone;
use yunta_domain::document::{Part, SpecDocument, TaskCriterion};
use yunta_domain::fold::RunState;
use yunta_domain::id::{DecisionId, Digest, NodePath, SessionId, TaskId, Timestamp};
use yunta_domain::metrics::cents_of;
use yunta_domain::outline::PlansWritten;
use yunta_domain::plan::forecast::Forecast;
use yunta_domain::plan::telling::{
    Ahead, Approval, Before, Pick, Progress, Stands, StepProgress, Telling,
};
use yunta_domain::plan::{Amount, PlanDocument, PlanStep};
use yunta_protocol::thread::{
    PlanStanding, TaskProof, ThreadEntryBody, ThreadTask, ThreadTaskState,
};

use super::building::{Building, Stage, TaskWork};
use super::words::{self, Reads};
use super::Place;
use crate::model_views::Worker;
use crate::notes::task_of_part;
use crate::working_time::{Clock, Moment};

/// What a note says when it asks for an option of a choice: the text the card offers for it.
const PREFERS: &str = "Prefer: ";

/// A plan an agent wrote.
pub(super) struct Written {
    pub(super) node: NodePath,
    pub(super) visit: u32,
    /// The event that accepted it.
    pub(super) seq: u64,
    pub(super) round: u32,
    pub(super) digest: Digest,
    pub(super) document: PlanDocument,
    /// Who wrote it, and the seconds of work it took them.
    pub(super) by: Option<(Worker, u64)>,
    pub(super) proofs: Option<SpecDocument>,
    /// The agents that wrote them, when others than the ones that build it did.
    pub(super) proven_by: BTreeSet<SessionId>,
    /// Where the gate that shows it opened, and which decision that is.
    pub(super) shown: Option<(Place, Timestamp, DecisionId)>,
    pub(super) buildings: Vec<Building>,
    pub(super) replaced_by: Option<u32>,
    /// The round before, among the plans of the run.
    pub(super) before: Option<usize>,
    /// The tasks that are not as the round before left them. Absent in the first round.
    pub(super) changed: Option<BTreeSet<TaskId>>,
    /// What people wrote about the round before that its author followed.
    pub(super) notes: Vec<Followed>,
}

/// A note an agent says it followed.
#[derive(Clone)]
pub(super) struct Followed {
    pub(super) author: String,
    pub(super) part: Part,
    pub(super) text: String,
}

/// An entry of a plan with what the run knows of it.
pub(super) struct PlanEntry {
    /// Among the plans of the run.
    pub(super) plan: usize,
    /// Among the buildings of that plan. Absent while nobody builds it.
    pub(super) building: Option<usize>,
    pub(super) stands: Standing,
    /// Absent when this run does not build it.
    pub(super) ahead: Option<Ahead>,
    /// Who said yes to it.
    pub(super) approved_by: Option<String>,
}

/// Where a plan stands, before anybody reads it. Not [`PlanStanding`], which has no word for a plan
/// that nothing changes any more and nobody builds.
pub(super) enum Standing {
    Proposed,
    Settled,
    Replaced(u32),
    Building(Outcome),
    Built(Outcome),
}

/// What came of building a plan, besides its steps.
pub(super) struct Outcome {
    /// When the run asked a person about it once built, and whether it has the answer.
    pub(super) asked: Option<(Moment, bool)>,
    /// The run ended before every step was done.
    pub(super) over: bool,
    /// The weighted tokens it took. Absent when no provider said any.
    pub(super) spent: Option<u64>,
    pub(super) files: Option<usize>,
    pub(super) pull_request: Option<u64>,
}

/// What a card needs besides the plan: who reads it, when, and what the machine lets them see.
pub(super) struct Seen<'a> {
    pub(super) reads: Reads<'a>,
    /// Every name the acts of the reader carry in the log.
    pub(super) names: &'a BTreeSet<String>,
    pub(super) now: Moment,
    pub(super) zone: &'a TimeZone,
    pub(super) prices: bool,
    pub(super) forecast: Option<&'a Forecast>,
    pub(super) run: &'a RunState,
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
            Some(building) if building.built.is_some() => PlanStanding::Built,
            _ if self.replaced_by.is_some() => PlanStanding::Replaced,
            Some(_) => PlanStanding::Building,
            None => PlanStanding::Proposed,
        }
    }

    /// Where the plan shows, with the id of each place: before its gate, or at each step that
    /// builds it. Nowhere while neither happened.
    pub(super) fn places(&self) -> Vec<(String, Place, Timestamp, Option<usize>)> {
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
                (id, building.place, building.at, Some(nth))
            })
            .collect()
    }

    /// The entry as one person reads it. `before` is the plan of the round before.
    pub(super) fn entry(
        &self,
        entry: &PlanEntry,
        before: Option<&Self>,
        seen: &Seen<'_>,
    ) -> ThreadEntryBody {
        let building = self.building(entry);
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
            summary: self.document.claim.clone(),
            tasks: self
                .document
                .steps
                .iter()
                .map(|task| self.task(task, building, seen.run, seen.reads))
                .collect(),
            choices: self.document.choices.clone(),
            card: self.told(entry, before, seen, |telling| telling.card()),
        }
    }

    fn building(&self, entry: &PlanEntry) -> Option<&Building> {
        self.buildings.get(entry.building?)
    }

    /// What `tell` makes of the plan as one person sees it.
    pub(super) fn told<T>(
        &self,
        entry: &PlanEntry,
        before: Option<&Self>,
        seen: &Seen<'_>,
        tell: impl FnOnce(&Telling<'_>) -> T,
    ) -> T {
        let before = before.map(|before| Before {
            plan: &before.document,
            notes: self.noted_by(seen.reads),
            picks: self.picks(&before.document, seen.reads),
        });
        let progress = match (&entry.stands, self.building(entry)) {
            (Standing::Building(outcome) | Standing::Built(outcome), Some(building)) => {
                self.progress(building, outcome, seen)
            }
            _ => Progress::default(),
        };
        let approved = match &entry.approved_by {
            None => Approval::Nobody,
            Some(by) if seen.names.contains(by) => Approval::Reader,
            Some(_) => Approval::Another,
        };
        tell(&Telling {
            proofs: self.proofs.as_ref(),
            round: self.round,
            before: before.as_ref(),
            stands: match &entry.stands {
                Standing::Proposed => Stands::Proposed,
                Standing::Settled => Stands::Settled,
                Standing::Replaced(by) => Stands::Replaced(*by),
                Standing::Building(_) => Stands::Building(&progress),
                Standing::Built(_) => Stands::Built(&progress),
            },
            ahead: entry.ahead.as_ref(),
            forecast: seen.forecast,
            prices: seen.prices,
            approved,
            ..Telling::alone(&self.document)
        })
    }

    fn progress(&self, building: &Building, outcome: &Outcome, seen: &Seen<'_>) -> Progress {
        let began = building.began().unwrap_or(seen.now);
        let clock = Clock::of(&self.document, began, seen.zone);
        let steps = self.document.steps.iter().filter_map(|step| {
            let work = building.tasks.get(&step.id)?;
            let progress = StepProgress {
                state: work.stands(seen.run),
                worked: work.worked(building.by_its_author, clock),
                until: None,
                proof: proof(&self.proofs_of(step), Some(work)),
                also: Vec::new(),
            };
            Some((step.id.clone(), progress))
        });
        Progress {
            now: clock.second(seen.now),
            steps: steps.collect(),
            asked: outcome.asked.map(|(at, _)| clock.second(at)),
            answered: outcome.asked.is_some_and(|(_, answered)| answered),
            over: outcome.over,
            spent: outcome.spent.map(price),
            files: outcome.files,
            delivered: outcome
                .pull_request
                .map(|number| format!("pull request #{number}")),
            ..Progress::default()
        }
    }

    /// `planner · Opus 5.6, 3 min`.
    pub(super) fn planned_by(&self) -> Option<String> {
        let (by, took) = self.by.as_ref()?;
        Some(format!(
            "{by}, {}",
            yunta_domain::plan::figures::length(*took)
        ))
    }

    /// Everybody whose words it answers.
    pub(super) fn people(&self) -> impl Iterator<Item = &str> {
        self.notes.iter().map(|note| note.author.as_str())
    }

    /// Whose words it answers: `your note`, `Ana's notes`, `the notes` when several people wrote.
    fn noted_by(&self, reads: Reads<'_>) -> Option<String> {
        let authors: BTreeSet<&str> = self.people().collect();
        Some(match authors.into_iter().collect::<Vec<_>>().as_slice() {
            [] => return None,
            [one] if self.notes.len() == 1 => format!("{} note", reads.whose(one)),
            [one] => format!("{} notes", reads.whose(one)),
            _ => "the notes".to_owned(),
        })
    }

    /// The options people asked for in `before`, by the choice each one settles. Of several for one
    /// choice, the one this round took stands, and else the last.
    fn picks(&self, before: &PlanDocument, reads: Reads<'_>) -> BTreeMap<TaskId, Pick> {
        let mut asked: BTreeMap<&TaskId, Vec<(&str, &str)>> = BTreeMap::new();
        for note in &self.notes {
            let Part::Choice { id } = &note.part else {
                continue;
            };
            let choice = before.choices.iter().find(|choice| choice.id == *id);
            let option = note.text.trim().strip_prefix(PREFERS).map(str::trim);
            let (Some(choice), Some(option)) = (choice, option) else {
                continue;
            };
            let mut options = std::iter::once(&choice.picked).chain(&choice.others);
            if options.any(|known| known.name == option) {
                asked.entry(id).or_default().push((option, &note.author));
            }
        }
        let picks = asked.into_iter().filter_map(|(id, asked)| {
            let taken = self.document.choices.iter().find(|choice| choice.id == *id);
            let is_taken = |option: &str| taken.is_some_and(|it| it.picked.name == option);
            let of_this_round = asked.iter().find(|(option, _)| is_taken(option));
            let (option, _) = *of_this_round.or(asked.last())?;
            let authors = asked.iter().filter(|(other, _)| *other == option);
            let authors: BTreeSet<&str> = authors.map(|(_, author)| *author).collect();
            let whose = match authors.into_iter().collect::<Vec<_>>().as_slice() {
                [one] => reads.whose(one),
                _ => "the".to_owned(),
            };
            let option = option.to_owned();
            Some((id.clone(), Pick { whose, option }))
        });
        picks.collect()
    }

    fn headline(&self, standing: PlanStanding, building: Option<&Building>) -> String {
        let total = self.document.steps.len();
        match (standing, building, &self.changed) {
            (PlanStanding::Replaced, _, _) => {
                let by = self.replaced_by.unwrap_or(self.round);
                format!("replaced by round {by}")
            }
            (_, Some(building), _) => {
                let of = |stage| {
                    let at = self.document.steps.iter().filter(|task| {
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
            let tasks = words::count(self.document.steps.len(), "task");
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
        let notes = self.noted_by(reads).filter(|_| !changed.is_empty());
        let with = notes.map_or_else(String::new, |notes| format!(" with {notes}"));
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
        task: &PlanStep,
        building: Option<&Building>,
        run: &RunState,
        reads: Reads<'_>,
    ) -> ThreadTask {
        let work = building.and_then(|building| building.tasks.get(&task.id));
        let changes = task.files();
        ThreadTask {
            id: task.id.clone(),
            title: task.title.clone(),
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
            proof: proof(&self.proofs_of(task), work),
            commit: work.and_then(|work| work.commit.clone()),
            by: work.and_then(|work| work.by.as_ref().map(Worker::to_string)),
            change: self.change(&task.id, reads),
            sessions: work.map_or_else(Vec::new, |work| work.sessions.clone()),
        }
    }

    /// The names of the checks that prove a task.
    fn proofs_of(&self, task: &PlanStep) -> BTreeSet<String> {
        let spec = self.proofs.as_ref();
        let tests = spec.and_then(|spec| spec.tasks.get(&task.id));
        let mut proofs = own_proofs(task);
        proofs.extend(tests.into_iter().flat_map(|spec| {
            crate::exec_loop::closing::proof_checks(&task.id, spec).map(|check| check.id)
        }));
        proofs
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
            .filter(|note| {
                task_of_part(&note.part, Some(&self.document)).is_none_or(|on| on == *task)
            })
            .map(|note| note.author.as_str())
            .collect();
        Some(match covered.into_iter().collect::<Vec<_>>().as_slice() {
            [] => "changed".to_owned(),
            [one] => format!("covers {} note", reads.whose(one)),
            _ => "covers the notes".to_owned(),
        })
    }
}

/// What `tokens` cost, as a plan writes an amount.
pub(super) fn price(tokens: u64) -> Amount {
    Amount::from_hundredths(i64::try_from(cents_of(tokens)).unwrap_or(i64::MAX))
}

/// The names of the checks of a task that fail until its work is done. A guard passes before
/// and after, so it proves nothing of the task.
fn own_proofs(task: &PlanStep) -> BTreeSet<String> {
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
fn bare(plan: &PlanDocument, spec: Option<&SpecDocument>) -> usize {
    let tested = |task: &PlanStep| spec.is_some_and(|spec| spec.tasks.contains_key(&task.id));
    let bare = |task: &&PlanStep| own_proofs(task).is_empty() && !tested(task);
    plan.steps.iter().filter(bare).count()
}

/// `3 tasks, each with a proof`, `3 tasks, 1 without a proof`.
pub(super) fn proofs(plan: &PlanDocument, spec: Option<&SpecDocument>) -> String {
    let tasks = words::count(plan.steps.len(), "task");
    match (bare(plan, spec), plan.steps.len()) {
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
    work.map_or(TaskProof::Unjudged, |work| work.proof(proofs))
}
