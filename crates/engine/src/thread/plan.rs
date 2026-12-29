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
use yunta_domain::breakdown::counted;
use yunta_domain::document::{Part, SpecDocument, TaskCriterion};
use yunta_domain::fold::RunState;
use yunta_domain::id::{DecisionId, Digest, NodePath, SessionId, TaskId, Timestamp};
use yunta_domain::mark::Answerer;
use yunta_domain::outline::PlansWritten;
use yunta_domain::plan::existing_tests::ExistingTests;
use yunta_domain::plan::forecast::Forecast;
use yunta_domain::plan::telling::{
    Ahead, Approval, Before, LeftOutBy, Pick, Progress, Stands, StepProgress, Telling,
};
use yunta_domain::plan::{PlanDocument, PlanStep};
use yunta_domain::spend::{Prices, SpendLimit};
use yunta_protocol::thread::{TaskProof, ThreadEntryBody};
use yunta_protocol::usage::sessions_meter;

use super::beside::OfAnEntry;
use super::building::Building;
use super::words::Reads;
use super::Place;
use crate::exec_loop::budget::LiveSpends;
use crate::model_views::Worker;
use crate::tasks_at_work::TaskWork;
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
    /// The tests from before the run that it changes. `None` when nobody can say.
    pub(super) existing_tests: Option<ExistingTests>,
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
    /// What the work did with files the plan does not name.
    pub(super) beside: OfAnEntry,
}

/// Where a plan stands, before anybody reads it.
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
    /// The ones whose use it counts: those of its steps, and every other since it began.
    pub(super) sessions: Vec<SessionId>,
    pub(super) files: Option<usize>,
    pub(super) pull_request: Option<u64>,
}

/// What a card needs besides the plan: who reads it, when, and what the machine lets them see.
pub(super) struct Seen<'a> {
    pub(super) reads: Reads<'a>,
    /// Every name the acts of the reader carry in the log.
    pub(super) names: &'a BTreeSet<String>,
    /// The open decisions they may answer.
    pub(super) answers: &'a BTreeSet<DecisionId>,
    pub(super) now: Moment,
    pub(super) zone: &'a TimeZone,
    pub(super) prices: Prices,
    /// What the turns under way used so far.
    pub(super) live: &'a LiveSpends,
    /// The most the run may use.
    pub(super) limit: SpendLimit,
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
            let now = run.nodes.get(&step).filter(|now| now.work.is_open());
            let started = now.and_then(|now| now.last_started_seq);
            let written = PlansWritten {
                rounds: self.round,
                in_this_visit: started.is_some_and(|started| started < self.seq),
            };
            (step, written)
        })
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
        let worked = building
            .into_iter()
            .flat_map(|building| building.tasks.iter());
        let worked = worked.filter(|(_, work)| !work.sessions.is_empty());
        ThreadEntryBody::Plan {
            node: building
                .map_or(&self.node, |building| &building.node)
                .clone(),
            document: self.digest.clone(),
            round: self.round,
            decision: self.shown.as_ref().map(|(_, _, decision)| decision.clone()),
            sessions: worked
                .map(|(step, work)| (step.clone(), work.sessions.clone()))
                .collect(),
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
                self.progress(building, outcome, &entry.beside, seen)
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
            limit: seen.limit,
            prices: seen.prices,
            approved,
            existing_tests: self.existing_tests.as_ref(),
            ..Telling::alone(&self.document)
        })
    }

    fn progress(
        &self,
        building: &Building,
        outcome: &Outcome,
        beside: &OfAnEntry,
        seen: &Seen<'_>,
    ) -> Progress {
        let began = building.began().unwrap_or(seen.now);
        let clock = Clock::of(&self.document, began, seen.zone);
        let now = (!outcome.over).then_some(seen.now);
        let steps = self.document.steps.iter().map(|step| {
            let asked = building.asked_about(&step.id, seen.run);
            let progress = StepProgress {
                state: building.state(&step.id, seen.run),
                answerer: match asked {
                    None => Answerer::Unknown,
                    Some(open) if seen.answers.contains(&open.decision) => Answerer::Reader,
                    Some(_) => Answerer::Approver,
                },
                worked: building.worked(&step.id, clock, now),
                until: building.held_until(&step.id),
                proof: proof(&self.proofs_of(step), building.tasks.get(&step.id)),
                also: beside.of_step(&step.id, seen.reads),
            };
            (step.id.clone(), progress)
        });
        let left_out = building.left_out.iter().map(|(step, left_out)| {
            let by = LeftOutBy {
                who: seen.reads.opens(&left_out.by),
                words: left_out.words.clone(),
            };
            (step.clone(), by)
        });
        Progress {
            now: clock.second(seen.now),
            steps: steps.collect(),
            left_out: left_out.collect(),
            others: beside.of_others(seen.reads),
            asked: outcome.asked.map(|(at, _)| clock.second(at)),
            answered: outcome.asked.is_some_and(|(_, answered)| answered),
            over: outcome.over,
            spent: sessions_meter(seen.run, &outcome.sessions, seen.live),
            files: outcome.files,
            named: beside.named.clone(),
            delivered: outcome
                .pull_request
                .map(|number| format!("pull request #{number}")),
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

    /// Everybody its entry names.
    pub(super) fn named(&self) -> impl Iterator<Item = &str> {
        let left_out = self.buildings.iter().flat_map(|it| it.left_out.values());
        self.people().chain(left_out.map(|it| it.by.id.as_str()))
    }

    /// Whose words it answers: `your note`, `Ana's notes`, `the notes` when several people wrote.
    fn noted_by(&self, reads: Reads<'_>) -> Option<String> {
        let authors: BTreeSet<&str> = self.people().collect();
        Some(match authors.into_iter().collect::<Vec<_>>().as_slice() {
            [] => return None,
            [one] if self.notes.len() == 1 => format!("{} note", reads.whose(one)),
            // by hand: whose they are, and not how many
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

    /// What the gate that shows it says of it: `3 steps, and 2 choices it made for you.`,
    /// `Round 2. One step changed with your note.`
    pub(super) fn at_the_gate(&self, reads: Reads<'_>) -> String {
        let Some(changed) = &self.changed else {
            let steps = counted(self.document.steps.len(), "step", "steps");
            return match self.document.choices.len() {
                0 => format!("{steps}."),
                n => {
                    let choices = counted(n, "choice", "choices");
                    format!("{steps}, and {choices} it made for you.")
                }
            };
        };
        let what = match changed.len() {
            0 => "No step changed".to_owned(),
            1 => "One step changed".to_owned(),
            n => format!("{} changed", counted(n, "step", "steps")),
        };
        let notes = self.noted_by(reads).filter(|_| !changed.is_empty());
        let with = notes.map_or_else(String::new, |notes| format!(" with {notes}"));
        format!("Round {}. {what}{with}.", self.round)
    }

    /// `1 step has no proof.`, when nothing proves some of its steps.
    pub(super) fn unproven(&self) -> Option<String> {
        match bare(&self.document, self.proofs.as_ref()) {
            0 => None,
            1 => Some("1 step has no proof.".to_owned()),
            n => Some(format!("{} have no proof.", counted(n, "step", "steps"))),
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
/// nobody wrote them a test. A step somebody else does owes none: that person says it is done.
fn bare(plan: &PlanDocument, spec: Option<&SpecDocument>) -> usize {
    let tested = |task: &PlanStep| spec.is_some_and(|spec| spec.tasks.contains_key(&task.id));
    let bare = |task: &&PlanStep| own_proofs(task).is_empty() && !tested(task);
    let built = plan.steps.iter().filter(|task| task.is_built());
    built.filter(bare).count()
}

/// `3 steps, each with a proof`, `3 steps, 1 without a proof`, and `3 steps, 2 with a proof` when
/// somebody else does the other one.
pub(super) fn proofs(plan: &PlanDocument, spec: Option<&SpecDocument>) -> String {
    let steps = counted(plan.steps.len(), "step", "steps");
    let built = plan.steps.iter().filter(|task| task.is_built()).count();
    match (bare(plan, spec), plan.steps.len()) {
        (0, _) if built == 0 => steps,
        (0, all) if built < all => format!("{steps}, {built} with a proof"),
        (0, 1) => format!("{steps}, with a proof"),
        (0, _) => format!("{steps}, each with a proof"),
        (1, 1) => format!("{steps}, without a proof"),
        (bare, _) => format!("{steps}, {bare} without a proof"),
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
    match (work.is_over(), work.passes_all(proofs)) {
        (true, Some(true)) => TaskProof::Passes,
        (true, Some(false)) => TaskProof::Fails,
        (false, _) if work.failed_on_base(proofs) => TaskProof::FailsToday,
        _ => TaskProof::Unjudged,
    }
}
