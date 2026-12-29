//! What the work did beside the plans of the run, for everything that tells it: the card of each
//! plan, the question that ships the change, the pull request, and the review, which answers for
//! the tests.
//!
//! The domain says which files those are, who changed each one and why ([`Differences`]). Here goes
//! what only the thread knows: which entry of a plan shows each one, and who answered about it.

use std::collections::BTreeMap;
use std::sync::Arc;

use yunta_domain::event::Actor;
use yunta_domain::id::{NodePath, Seq, TaskId};
use yunta_domain::plan::card::NotInThePlan;
use yunta_domain::plan::difference::{
    ChangedTest, Difference, Differences, PlanOfRun, PlanStands, RunSoFar,
};
use yunta_domain::plan::existing_tests::ExistingTests;
use yunta_domain::plan::telling::{self, Did, Review, TestChange, Unplanned};
use yunta_domain::run_change::TouchedFile;

use super::plan::Written;
use super::words::Reads;
use super::Teller;
use crate::changes::kept_change;

/// All of it.
#[derive(Default)]
pub(super) struct Beside {
    /// By the plan and the building of it that shows it.
    entries: BTreeMap<(usize, usize), OfAnEntry>,
    /// The review answers for these.
    pub(super) tests: Vec<ChangedTest>,
    /// The files the last change the run kept holds.
    pub(super) files_kept: Option<usize>,
    /// Every file, in the order of a card. None while no plan is built: what a step at work asked
    /// for may still go back as it was.
    files: Vec<Unplanned>,
}

/// What one entry of a plan shows.
#[derive(Clone, Default)]
pub(super) struct OfAnEntry {
    steps: BTreeMap<TaskId, Vec<FileOf>>,
    others: Vec<(String, FileOf)>,
    /// What the change holds of the files the plans name. `None` until it holds this one's steps.
    pub(super) named: Option<Arc<[TouchedFile]>>,
}

/// One file, or several told together.
#[derive(Clone)]
struct FileOf {
    file: Unplanned,
    /// Who said yes to it, having read its name.
    answered_by: Option<Actor>,
}

impl FileOf {
    fn read_by(&self, reads: Reads<'_>) -> Unplanned {
        Unplanned {
            answered_by: self.answered_by.as_ref().map(|actor| reads.name(actor)),
            ..self.file.clone()
        }
    }
}

impl OfAnEntry {
    pub(super) fn of_step(&self, step: &TaskId, reads: Reads<'_>) -> Vec<Unplanned> {
        let files = self.steps.get(step).into_iter().flatten();
        files.map(|file| file.read_by(reads)).collect()
    }

    pub(super) fn of_others(&self, reads: Reads<'_>) -> Vec<(String, Unplanned)> {
        let others = self.others.iter();
        let others = others.map(|(who, file)| (who.clone(), file.read_by(reads)));
        others.collect()
    }

    /// Everybody it names.
    pub(super) fn people(&self) -> impl Iterator<Item = &str> {
        let steps = self.steps.values().flatten();
        let all = steps.chain(self.others.iter().map(|(_, file)| file));
        all.filter_map(|file| Some(file.answered_by.as_ref()?.id.as_str()))
    }
}

impl Beside {
    pub(super) fn of_entry(&self, plan: usize, building: Option<usize>) -> OfAnEntry {
        let entry = building.and_then(|building| self.entries.get(&(plan, building)));
        entry.cloned().unwrap_or_default()
    }

    /// What to look at before the change leaves the branch. `None` when nothing differs.
    pub(super) fn caution(&self) -> Option<NotInThePlan> {
        telling::caution(&self.files)
    }
}

impl Teller<'_> {
    pub(super) fn beside(&self, is_to_be_reviewed: impl Fn(&NodePath) -> bool) -> Beside {
        let buildings = self.plans.iter().enumerate().flat_map(|(at, plan)| {
            let buildings = plan.buildings.iter().enumerate();
            buildings.map(move |(nth, building)| (at, nth, plan, building))
        });
        let mut places = Vec::new();
        let mut plans = Vec::new();
        for (at, nth, plan, building) in buildings {
            let Ok(accepted) = Seq::new(plan.seq) else {
                continue;
            };
            let stands = match building.built {
                _ if self.is_left_behind(at) => PlanStands::Replaced,
                None if plan.replaced_by.is_some() => PlanStands::Replaced,
                None => PlanStands::Building,
                Some(built) => Seq::new(built.seq).map_or(PlanStands::Building, PlanStands::Built),
            };
            places.push((at, nth));
            plans.push(PlanOfRun {
                plan: &plan.document,
                proofs: plan.proofs.as_ref(),
                accepted,
                round: plan.round,
                builder: &building.node,
                stands,
            });
        }
        let Some(last) = plans.last() else {
            return Beside::default();
        };
        let kept = kept_change(self.from.events, &self.state, self.from.read);
        let found = std::cell::OnceCell::new();
        let was_there = |path: &str| {
            let found = found.get_or_init(|| (self.from.found)(&self.state));
            found
                .as_ref()
                .is_some_and(|found| found.files.contains(path))
        };
        let run = RunSoFar {
            events: self.from.events,
            plans: &plans,
            change: kept.as_ref().map(|(seq, change)| (*seq, change)),
            was_there: &was_there,
            is_to_be_reviewed: is_to_be_reviewed(last.builder),
        };
        let differences = Differences::of(&run);
        let mut entries: BTreeMap<(usize, usize), OfAnEntry> = BTreeMap::new();
        let place = |at: usize| places.get(at).copied();
        for ((at, step), files) in &differences.steps {
            if let Some(place) = place(*at) {
                let entry = entries.entry(place).or_default();
                let files = files.iter().map(|file| self.file_of(file));
                entry.steps.insert(step.clone(), files.collect());
            }
        }
        // What came after the plans is told by the last one that is built.
        let is_built = |plan: &PlanOfRun<'_>| matches!(plan.stands, PlanStands::Built(_));
        let last_built = plans.iter().rposition(is_built);
        if let Some(place) = place(last_built.unwrap_or(plans.len() - 1)) {
            let others = differences.others.iter();
            let others = others.map(|(who, file)| (who.clone(), self.file_of(file)));
            entries.entry(place).or_default().others = others.collect();
        }
        if let Some((kept, _)) = &kept {
            let named: Arc<[TouchedFile]> = differences.named.as_slice().into();
            for (place, plan) in places.iter().zip(&plans) {
                if plan.is_built_before(*kept) {
                    let entry = entries.entry(*place).or_default();
                    entry.named = Some(Arc::clone(&named));
                }
            }
        }
        Beside {
            entries,
            tests: self.clean_tests(run.changed_tests()),
            files_kept: kept.as_ref().map(|(_, change)| change.files.len()),
            files: match last_built {
                Some(_) => differences.files(&plans).cloned().collect(),
                None => Vec::new(),
            },
        }
    }

    /// Whether a later round of the plan at `at` is what the run works by.
    fn is_left_behind(&self, at: usize) -> bool {
        let next = self.plans.iter().rposition(|plan| plan.before == Some(at));
        next.is_some_and(|next| {
            let is_built = |plan: &Written| !plan.buildings.is_empty();
            self.plans.get(next).is_some_and(is_built) || self.is_left_behind(next)
        })
    }

    /// With the words of the agents clean, and who answered.
    fn file_of(&self, difference: &Difference) -> FileOf {
        let answered_by = difference.answered_in.as_ref().and_then(|decision| {
            let mut asked = self.asked.iter();
            let asked = asked.find(|asked| asked.decision == *decision)?;
            let answer = asked
                .answer
                .as_ref()
                .filter(|answer| answer.is_a_persons())?;
            Some(answer.actor.clone())
        });
        let file = &difference.file;
        FileOf {
            file: Unplanned {
                did: match &file.did {
                    Did::Changed(test) => Did::Changed(test.as_ref().map(|it| self.clean_test(it))),
                    Did::Removed(test) => Did::Removed(test.as_ref().map(|it| self.clean_test(it))),
                    did @ (Did::Added | Did::Without) => did.clone(),
                },
                why: self.from.clean_some(file.why.clone()),
                ..file.clone()
            },
            answered_by,
        }
    }

    fn clean_test(&self, test: &TestChange) -> TestChange {
        TestChange {
            expected: self.from.clean_some(test.expected.clone()),
            expects: self.from.clean_some(test.expects.clone()),
            review: match &test.review {
                Review::Agrees(says) => Review::Agrees(self.from.clean(says)),
                Review::Disagrees(says) => Review::Disagrees(self.from.clean(says)),
                review @ (Review::Nobody | Review::NotYet | Review::Before) => review.clone(),
            },
        }
    }

    fn clean_tests(&self, tests: Vec<ChangedTest>) -> Vec<ChangedTest> {
        let tests = tests.into_iter().map(|test| ChangedTest {
            expected: self.from.clean_some(test.expected),
            expects: self.from.clean_some(test.expects),
            why: self.from.clean_some(test.why),
            ..test
        });
        tests.collect()
    }

    /// The tests from before the run that each plan changes.
    pub(super) fn reads_the_tests(&mut self) {
        if self.plans.is_empty() {
            return;
        }
        let Some(found) = (self.from.found)(&self.state) else {
            return;
        };
        let (from, state) = (self.from, &self.state);
        let is_there = |path: &str| found.tests.contains(path);
        // As clean as the proof it is compared with: a secret is out of both.
        let said = |path: &str| Some(from.clean(&(from.text_found)(state, path)?));
        for plan in &mut self.plans {
            let ahead = plan.proofs.as_ref();
            let tests = ExistingTests::changed_by(&plan.document, ahead, is_there, said);
            plan.existing_tests = Some(tests);
        }
    }
}
