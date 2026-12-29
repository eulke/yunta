//! What a run changed that its plan does not name: which files, who changed each one, why, and
//! what the review thinks of the tests among them ([`Differences`]).
//!
//! The log says who and why, and git says what happened. A step tells why it goes outside its plan
//! when it asks (`outside_asked`), and no step closes with a file it did not tell of, so the log
//! holds both for every file an agent changed. Asking is not changing: which of them a step did
//! change is what the engine found when it closed it (`tree_audited`). The commits are never read
//! for it: they go with the branch, and one commit holds the files of several reasons.
//!
//! While a step is at work nothing else is known, so each file is told by what the step asked for.
//! Once they are done the change the run kept ([`RunChange`]) rules: a file somebody put back is
//! not in it, and one that nobody asked for is.
//!
//! A test that was there before the run counts as named only by its exact path, as when a step
//! asks for it ([`StepScope`]). What only a step that a person left out names is outside the plan,
//! because nobody approved it any more.

use std::collections::{BTreeMap, BTreeSet};

use super::figures::sentence;
use super::telling::{Did, Review, Several, TestChange, Unplanned};
use super::work::PlanWork;
use super::{PlanDocument, PlanStep};
use crate::document::SpecDocument;
use crate::event::{Event, EventBody};
use crate::id::{DecisionId, NodePath, RunnerName, Seq, SessionId, TaskId};
use crate::model::capital;
use crate::outline::step_name;
use crate::outside_plan::{
    named_by_a_plan, named_by_a_step, names_that_open, AnsweredBy, AskedUnder, Asker,
    OutsideRecord, Requested, StepScope, TestWords,
};
use crate::run_change::{FileFate, RunChange, TestContent, TouchedFile};

/// The files with the same author, fate and reason a person still reads one by one. Past it they
/// are a generated tree or a change of every caller, and one row says that better than hundreds.
pub(super) const MOST_APART: usize = 12;

/// What a run knows of its own work.
pub struct RunSoFar<'a> {
    pub events: &'a [Event],
    pub plans: &'a [PlanOfRun<'a>],
    /// The last change the run kept, with the event that says so.
    pub change: Option<(Seq, &'a RunChange)>,
    /// Whether the run found a file at this path.
    pub was_there: &'a dyn Fn(&str) -> bool,
    /// Whether a review of the last plan is to come, or at work.
    pub is_to_be_reviewed: bool,
}

/// One plan of the run at the step of the workflow that builds it.
pub struct PlanOfRun<'a> {
    pub plan: &'a PlanDocument,
    pub proofs: Option<&'a SpecDocument>,
    /// The `document_accepted` it came in.
    pub accepted: Seq,
    pub round: u32,
    pub builder: &'a NodePath,
    pub stands: PlanStands,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanStands {
    Building,
    /// Its last step was done at this event.
    Built(Seq),
    /// A later round took its place.
    Replaced,
}

/// Every file no plan of the run names, and what the run changed of the others.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Differences {
    /// What each step did, by the place of its plan in [`RunSoFar::plans`].
    pub steps: BTreeMap<(usize, TaskId), Vec<Difference>>,
    /// What anybody else did, each with their name: `Fix findings`, `The integration`.
    pub others: Vec<(String, Difference)>,
    /// The files of the change the run kept that a plan names, by path. Of one that moved from or
    /// to where no plan names it, only the half they name.
    pub named: Vec<TouchedFile>,
}

/// One file, or several told together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Difference {
    /// With nobody in [`Unplanned::answered_by`]: how a person is called depends on who reads.
    pub file: Unplanned,
    /// Where a person was asked about it.
    pub answered_in: Option<DecisionId>,
}

/// A test that was there before the run and is not as the run found it, in the plan or not: what a
/// review answers for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedTest {
    pub path: String,
    /// The name the run found it with, for one that moved.
    pub was: Option<String>,
    /// What it holds now.
    pub holds: TestContent,
    /// Everybody who changed it, in order: `Step 2`, `Fix findings`.
    pub by: Vec<String>,
    /// What it checked, in the words of who changed it first.
    pub expected: Option<String>,
    /// What it checks now, in the words of who changed it last.
    pub expects: Option<String>,
    pub why: Option<String>,
}

/// Who changed a file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Author {
    /// A step of a plan, by the place of the plan.
    Step(usize, TaskId),
    /// A step of the workflow.
    Node(NodePath),
    /// A step of a plan that a later round replaced: its number and its round.
    Before(usize, u32),
    /// What put the work of the steps together.
    Integration,
    /// Somebody who edited the tree of the run.
    Person,
}

/// One author with what they asked for outside their plan.
struct Asked {
    author: Author,
    record: OutsideRecord,
    /// When their work entered the branch. `None` while they are at it.
    done: Option<Seq>,
    /// The files their work changed. `None` while they are at it, and in a log that does not say
    /// whose work an audit looked at.
    changed: Option<BTreeSet<String>>,
}

/// One thing somebody did with one file.
struct Told {
    author: Author,
    difference: Difference,
}

impl Asked {
    /// Whether they changed a file for which `is_it` holds, or may have.
    fn changed(&self, is_it: impl Fn(&str) -> bool) -> bool {
        let changed = self.changed.as_ref();
        changed.is_none_or(|changed| changed.iter().any(|file| is_it(file)))
    }
}

impl ChangedTest {
    /// Whether `name` is the one it has or the one the run found it with.
    #[must_use]
    pub fn goes_by(&self, name: &str) -> bool {
        self.path == name || self.was.as_deref() == Some(name)
    }
}

impl Differences {
    #[must_use]
    pub fn of(run: &RunSoFar<'_>) -> Self {
        let facts = Facts::of(run);
        let change = run.built_change();
        let mut differences = Self::default();
        let mut told = Vec::new();
        for asked in run.asked(None) {
            told.extend(facts.did_without(&asked));
            // Of a plan with steps to do, the run kept only what was there before them.
            let is_kept = match (&asked.author, change) {
                (_, None) => false,
                (Author::Step(plan, _), Some((kept, _))) => {
                    let plan = run.plans.get(*plan);
                    plan.is_some_and(|plan| plan.is_built_before(kept))
                }
                (_, Some(_)) => true,
            };
            let is_told = matches!(asked.author, Author::Step(..)) || asked.done.is_some();
            if !is_kept && is_told {
                told.extend(facts.as_asked(&asked));
            }
        }
        if let Some((kept, change)) = change {
            let done = run.done_by(kept);
            let unasked = Unasked::of(run, kept);
            for file in &change.files {
                if file.names().all(|name| facts.is_named(name)) {
                    differences.named.push(file.clone());
                    continue;
                }
                let named = file.names().filter(|name| facts.is_named(name));
                differences
                    .named
                    .extend(named.map(|name| file.seen_at(name)));
                told.extend(facts.as_kept(file, &done, &unasked));
            }
        }
        for Told { author, difference } in together(told) {
            match author {
                Author::Step(plan, step) => {
                    let of_step = differences.steps.entry((plan, step)).or_default();
                    of_step.push(difference);
                }
                other => differences.others.push((other.name(), difference)),
            }
        }
        differences
    }

    /// Every file in the order of a card: by the steps of `plans`, and then the rest.
    pub fn files<'a>(&'a self, plans: &'a [PlanOfRun<'a>]) -> impl Iterator<Item = &'a Unplanned> {
        let steps = plans.iter().enumerate().flat_map(move |(at, plan)| {
            let steps = plan.plan.steps.iter();
            steps.filter_map(move |step| self.steps.get(&(at, step.id.clone())))
        });
        let others = self.others.iter().map(|(_, difference)| difference);
        let all = steps.flatten().chain(others);
        all.map(|difference| &difference.file)
    }
}

impl PlanOfRun<'_> {
    /// Whether a change the run kept at `at` holds what all its steps did.
    #[must_use]
    pub fn is_built_before(&self, at: Seq) -> bool {
        matches!(self.stands, PlanStands::Built(built) if built < at)
    }
}

impl Author {
    fn name(&self) -> String {
        match self {
            // A card says it by its number, on its own row.
            Self::Step(_, step) => step.to_string(),
            Self::Node(node) => capital(&step_name(node).replace(['-', '_'], " ")),
            Self::Before(number, round) => format!("Step {number} of round {round}"),
            Self::Integration => "The integration".to_owned(),
            Self::Person => "A person".to_owned(),
        }
    }
}

impl RunSoFar<'_> {
    /// The tests a review answers for, by the last change the run kept. None while no plan of the
    /// run is built.
    #[must_use]
    pub fn changed_tests(&self) -> Vec<ChangedTest> {
        let Some((kept, change)) = self.built_change() else {
            return Vec::new();
        };
        let facts = Facts::of(self);
        let done = self.done_by(kept);
        let unasked = Unasked::of(self, kept);
        let tests = change.existing_tests().map(|(file, holds)| {
            let test = ChangedTest {
                path: file.path.clone(),
                was: file.was.clone(),
                holds: holds.clone(),
                by: Vec::new(),
                expected: None,
                expects: None,
                why: None,
            };
            if let Some((by, why)) = facts.planned(file) {
                return ChangedTest { by, why, ..test };
            }
            let told = facts.as_kept(file, &done, &unasked);
            let words = told
                .iter()
                .filter_map(|told| match &told.difference.file.did {
                    Did::Changed(words) | Did::Removed(words) => words.as_ref(),
                    Did::Added | Did::Without => None,
                });
            let words: Vec<&TestChange> = words.collect();
            let mut whys = told.iter().rev();
            ChangedTest {
                by: told.iter().map(|told| self.called(&told.author)).collect(),
                expected: words.iter().find_map(|words| words.expected.clone()),
                expects: words.last().and_then(|words| words.expects.clone()),
                why: whys.find_map(|told| told.difference.file.why.clone()),
                ..test
            }
        });
        tests.collect()
    }

    /// The last change the run kept, once a plan of it is built.
    fn built_change(&self) -> Option<(Seq, &RunChange)> {
        let is_built = |kept| self.plans.iter().any(|plan| plan.is_built_before(kept));
        self.change.filter(|(kept, _)| is_built(*kept))
    }

    /// Everybody whose work is in the change kept at `kept`, in the order they ended.
    fn done_by(&self, kept: Seq) -> Vec<Asked> {
        let mut done = self.asked(Some(kept));
        done.retain(|asked| asked.done.is_some());
        done.sort_by_key(|asked| asked.done);
        done
    }

    /// [`Author::name`] for whoever has no card in front of them: `Step 2`.
    fn called(&self, author: &Author) -> String {
        let number = match author {
            Author::Step(at, step) => self.plans.get(*at).and_then(|plan| plan.plan.number(step)),
            _ => None,
        };
        number.map_or_else(|| author.name(), |number| format!("Step {number}"))
    }

    /// Everybody who asked for a file, in the order of the log up to `until`.
    fn asked(&self, until: Option<Seq>) -> Vec<Asked> {
        let end = until.map_or(self.events.len(), |until| {
            self.events.partition_point(|event| event.seq < until)
        });
        let events = self.events.get(..end).unwrap_or(self.events);
        let mut askers: Vec<Asker> = Vec::new();
        for event in events {
            if let EventBody::OutsideAsked {
                node, task, plan, ..
            } = &event.body
            {
                let asker = Asker {
                    node: node.clone(),
                    task: task.clone(),
                    plan: AskedUnder::Accepted(*plan),
                };
                if !askers.contains(&asker) {
                    askers.push(asker);
                }
            }
        }
        let asked = askers.into_iter().map(|asker| {
            let (done, changed) = work_of(events, &asker);
            Asked {
                author: self.author(&asker),
                record: OutsideRecord::of(events, &asker),
                done,
                changed,
            }
        });
        asked.collect()
    }

    fn author(&self, asker: &Asker) -> Author {
        let (Some(task), AskedUnder::Accepted(Some(under))) = (&asker.task, &asker.plan) else {
            return Author::Node(asker.node.clone());
        };
        // Two steps can build one plan, and one step can build it twice: the last one has the rows.
        let mut plans = self.plans.iter().enumerate().rev();
        let of_a_step = plans.find_map(|(at, plan)| {
            if plan.accepted != *under || *plan.builder != asker.node {
                return None;
            }
            let number = plan.plan.number(task)?;
            Some(match plan.stands {
                PlanStands::Replaced => Author::Before(number, plan.round),
                PlanStands::Building | PlanStands::Built(_) => Author::Step(at, task.clone()),
            })
        });
        of_a_step.unwrap_or_else(|| Author::Node(asker.node.clone()))
    }
}

/// The plans of the run that no other took the place of, each with the steps of `left_out` that are
/// its own.
fn in_force<'r>(
    run: &'r RunSoFar<'r>,
    left_out: &'r [BTreeSet<TaskId>],
) -> impl DoubleEndedIterator<Item = (&'r PlanOfRun<'r>, &'r BTreeSet<TaskId>)> {
    let plans = run.plans.iter().zip(left_out);
    plans.filter(|(plan, _)| plan.stands != PlanStands::Replaced)
}

/// When the last work of `asker` ended well, and the files all of it changed.
fn work_of(events: &[Event], asker: &Asker) -> (Option<Seq>, Option<BTreeSet<String>>) {
    let (mut done, mut changed) = (None, None);
    let mut audited = None;
    for event in events {
        let is_done = match &event.body {
            EventBody::TreeAudited {
                node,
                task,
                changed_paths,
                ..
            } => {
                if *node == asker.node && *task == asker.task {
                    audited = Some(changed_paths);
                }
                false
            }
            // The step with its name in the plan of another round is another one.
            EventBody::TaskClosed {
                node,
                task,
                passed,
                plan_origin,
                ..
            } => {
                let plan = plan_origin.and_then(|origin| Seq::new(origin).ok());
                let is_it = *node == asker.node && Some(task) == asker.task.as_ref();
                *passed && is_it && plan == asker.plan.plan()
            }
            EventBody::NodeFinished { node, .. } => asker.task.is_none() && *node == asker.node,
            _ => false,
        };
        if is_done {
            done = Some(event.seq);
            if let Some(audited) = audited.take() {
                let changed: &mut BTreeSet<String> = changed.get_or_insert_default();
                changed.extend(audited.iter().cloned());
            }
        }
    }
    (done, changed)
}

/// What the log says of any file, read once for all of them.
struct Facts<'a> {
    run: &'a RunSoFar<'a>,
    /// The steps of each plan that nobody does any more. It no longer names their files.
    left_out: Vec<BTreeSet<TaskId>>,
    named: StepScope,
    /// The files each question put before a person.
    asked_by_name: BTreeSet<(&'a DecisionId, &'a str)>,
    /// What each reviewer said last of each test.
    reviews: BTreeMap<&'a str, Vec<Answer<'a>>>,
}

/// What one reviewer thinks of a test.
struct Answer<'a> {
    by: (&'a NodePath, Option<&'a RunnerName>),
    content: Option<&'a str>,
    agrees: bool,
    says: &'a str,
}

impl<'a> Facts<'a> {
    fn of(run: &'a RunSoFar<'a>) -> Self {
        let left_out = run.plans.iter().map(|plan| {
            let work = PlanWork::logged(plan.plan, plan.builder, plan.accepted, run.events);
            work.left_undone()
        });
        let left_out: Vec<BTreeSet<TaskId>> = left_out.collect();
        let named = in_force(run, &left_out)
            .flat_map(|(plan, left_out)| named_by_a_plan(plan.plan, plan.proofs, left_out));
        let named = StepScope::of_a_plan(named.collect());
        let mut tests: BTreeSet<String> = BTreeSet::new();
        if let Some((_, change)) = run.change {
            let found = change.existing_tests();
            tests.extend(found.map(|(file, _)| file.was.as_ref().unwrap_or(&file.path).clone()));
        }
        let mut asked_by_name = BTreeSet::new();
        let mut roles: BTreeMap<&SessionId, Option<&RunnerName>> = BTreeMap::new();
        let mut reviews: BTreeMap<&str, Vec<Answer<'a>>> = BTreeMap::new();
        for event in run.events {
            match &event.body {
                EventBody::OutsideAsked {
                    decision, files, ..
                } => {
                    let of_tests = files.iter().filter(|file| file.test.is_some());
                    tests.extend(of_tests.map(|file| file.path.clone()));
                    let named = files.iter().map(|file| file.path.as_str());
                    let decision = decision.iter();
                    asked_by_name.extend(
                        decision.flat_map(|decision| named.clone().map(move |it| (decision, it))),
                    );
                }
                EventBody::SessionOpened {
                    session,
                    review_role,
                    ..
                } => {
                    roles.insert(session, review_role.as_ref());
                }
                EventBody::TestAnswered {
                    node,
                    session,
                    path,
                    content,
                    agrees,
                    says,
                    ..
                } => {
                    let by = (node, roles.get(session).copied().flatten());
                    let of_test = reviews.entry(path).or_default();
                    of_test.retain(|answer| answer.by != by);
                    of_test.push(Answer {
                        by,
                        content: content.as_deref(),
                        agrees: *agrees,
                        says,
                    });
                }
                _ => {}
            }
        }
        Self {
            run,
            left_out,
            named: named.with_tests(tests),
            asked_by_name,
            reviews,
        }
    }

    fn is_named(&self, path: &str) -> bool {
        !self.named.owes_a_reason_for(path)
    }

    /// The steps for which the last plan that names `file` itself names it, with all that plan says
    /// of it. No step asks for a file its plan names, so the log has no words of it.
    fn planned(&self, file: &TouchedFile) -> Option<(Vec<String>, Option<String>)> {
        let is_it = |path: &str| file.names().any(|name| name == path);
        let mut in_force = in_force(self.run, &self.left_out).rev();
        in_force.find_map(|(plan, left_out)| {
            let names_it = |step: &&PlanStep| {
                let named = named_by_a_step(step, plan.proofs);
                !left_out.contains(&step.id) && named.iter().any(|named| is_it(named))
            };
            let steps: Vec<&PlanStep> = plan.plan.steps.iter().filter(names_it).collect();
            let by = steps.iter().filter_map(|step| {
                let number = plan.plan.number(&step.id)?;
                Some(format!("Step {number}"))
            });
            let by: Vec<String> = by.collect();
            let changes = steps.iter().flat_map(|step| &step.changes);
            let changes = changes.filter(|change| is_it(&change.at));
            let says: Vec<String> = changes.map(|change| sentence(&change.what)).collect();
            (!by.is_empty()).then(|| (by, (!says.is_empty()).then(|| says.join(" "))))
        })
    }

    /// What the review thinks of a test. `now` is what the test holds, where the run kept it.
    fn review_of(&self, names: &[&str], now: Option<&TestContent>) -> Review {
        let answers = names.iter().filter_map(|name| self.reviews.get(name));
        let answers: Vec<&Answer<'_>> = answers.flatten().collect();
        if answers.is_empty() {
            return match self.run.is_to_be_reviewed {
                true => Review::NotYet,
                false => Review::Nobody,
            };
        }
        let of_now = answers.iter().filter(|answer| {
            let content = now.map(TestContent::name);
            content.is_none_or(|content| content == answer.content)
        });
        // One who does not agree is who a person has to hear.
        match of_now.min_by_key(|answer| answer.agrees) {
            Some(answer) if answer.agrees => Review::Agrees(answer.says.to_owned()),
            Some(answer) => Review::Disagrees(answer.says.to_owned()),
            None => Review::Before,
        }
    }

    /// The question where a person read the name of `path` and answered `said`.
    fn answered_in(&self, path: &str, said: &Requested) -> Option<DecisionId> {
        match &said.answer {
            Some((_, AnsweredBy::Person { decision })) => {
                let by_name = self.asked_by_name.contains(&(decision, path));
                by_name.then(|| decision.clone())
            }
            _ => None,
        }
    }

    /// What a step asked for and was told to do without. It is told on its own row, whatever
    /// became of the file.
    fn did_without(&self, asked: &Asked) -> Vec<Told> {
        let is_a_step = matches!(asked.author, Author::Step(..));
        let files = asked
            .record
            .asked()
            .filter(|(path, _)| is_a_step && asked.record.is_refused(path));
        let told = files.map(|(path, said)| {
            let did = Did::Without;
            self.told(&asked.author, path, said, did)
        });
        told.collect()
    }

    /// What a step takes, by what it asked for: all there is until the run keeps its change.
    fn as_asked(&self, asked: &Asked) -> Vec<Told> {
        let files = asked.record.asked();
        let files = files.filter(|(path, said)| said.is_let_in() && !self.is_named(path));
        let files = files.filter(|(path, _)| {
            asked.changed(|file| names_that_open(file).any(|name| name == *path))
        });
        let told = files.map(|(path, said)| {
            let did = match &said.test {
                Some(words) => {
                    let test = TestChange {
                        expected: Some(words.expected.clone()),
                        expects: words.expects.clone(),
                        review: self.review_of(&[path], None),
                    };
                    match test.expects {
                        Some(_) => Did::Changed(Some(test)),
                        None => Did::Removed(Some(test)),
                    }
                }
                None if path.ends_with('/') || (self.run.was_there)(path) => Did::Changed(None),
                None => Did::Added,
            };
            self.told(&asked.author, path, said, did)
        });
        told.collect()
    }

    fn told(&self, author: &Author, path: &str, said: &Requested, did: Did) -> Told {
        Told {
            author: author.clone(),
            difference: Difference {
                file: Unplanned {
                    path: path.to_owned(),
                    was: None,
                    several: None,
                    did,
                    answered_by: None,
                    why: Some(said.why.clone()),
                },
                answered_in: self.answered_in(path, said),
            },
        }
    }

    /// What everybody did with a file of the change. `done` are the ones whose work is in it, in
    /// the order they ended.
    fn as_kept(&self, file: &TouchedFile, done: &[Asked], unasked: &Unasked<'_>) -> Vec<Told> {
        let names: Vec<&str> = file.names().collect();
        let done = done.iter();
        let done = done.filter(|asked| asked.changed(|changed| names.contains(&changed)));
        // Who names a file knows more of it than who asked for the directory it is in.
        let by_name = |asked: &'_ Asked| {
            let said = names.iter().filter_map(|name| asked.record.said_of(name));
            let said: Vec<Requested> = said.filter(|said| said.is_let_in()).cloned().collect();
            let of_the_test = said.iter().find(|said| said.test.is_some());
            of_the_test.or(said.first()).cloned()
        };
        let by_place = |asked: &'_ Asked| {
            let mut said = names.iter().filter_map(|name| asked.record.let_into(name));
            said.next().cloned()
        };
        let said_by = |said: &dyn Fn(&Asked) -> Option<Requested>| {
            let done = done.clone();
            let said = done.filter_map(|asked| Some((&asked.author, said(asked)?)));
            said.collect::<Vec<(&Author, Requested)>>()
        };
        let mut authors = said_by(&by_name);
        if authors.is_empty() {
            authors = said_by(&by_place);
        }
        let test = |words: Option<&TestWords>| {
            file.test.as_ref().map(|now| TestChange {
                expected: words.map(|words| words.expected.clone()),
                expects: words.and_then(|words| words.expects.clone()),
                review: self.review_of(&names, Some(now)),
            })
        };
        // Git tells the first state and the last: whoever came first added it, and whoever came
        // last removed it.
        let did = |is_first: bool, is_last: bool, words: Option<&TestWords>| match file.fate {
            FileFate::Added if is_first => Did::Added,
            FileFate::Removed if is_last => Did::Removed(test(words)),
            _ => Did::Changed(test(words)),
        };
        let last = authors.len().saturating_sub(1);
        let told = authors.iter().enumerate().map(|(nth, (author, said))| {
            let did = did(nth == 0, nth == last, said.test.as_ref());
            let mut told = self.told(author, &file.path, said, did);
            told.difference.file.was.clone_from(&file.was);
            let asked = names.iter().find_map(|name| self.answered_in(name, said));
            told.difference.answered_in = asked;
            told
        });
        let told: Vec<Told> = told.collect();
        if !told.is_empty() {
            return told;
        }
        let (author, why) = unasked.who(&names);
        let file = Unplanned {
            path: file.path.clone(),
            was: file.was.clone(),
            several: None,
            did: did(true, true, None),
            answered_by: None,
            why,
        };
        vec![Told {
            author,
            difference: Difference {
                file,
                answered_in: None,
            },
        }]
    }
}

/// Who changed the files that nobody asked for.
struct Unasked<'a> {
    /// The steps done under a plan that a later round replaced: the number of each, its round and
    /// what it named.
    before: Vec<(usize, u32, StepScope)>,
    /// Every step of the workflow that left a file changed, the last one of each file.
    left_by: BTreeMap<&'a str, &'a NodePath>,
    builders: BTreeSet<&'a NodePath>,
}

impl<'a> Unasked<'a> {
    fn of(run: &'a RunSoFar<'a>, until: Seq) -> Self {
        let end = run.events.partition_point(|event| event.seq < until);
        let events = run.events.get(..end).unwrap_or(run.events);
        let mut before = Vec::new();
        let replaced = run.plans.iter();
        for plan in replaced.filter(|plan| plan.stands == PlanStands::Replaced) {
            let closed = events.iter().filter_map(|event| match &event.body {
                EventBody::TaskClosed {
                    node,
                    task,
                    passed: true,
                    plan_origin,
                    ..
                } if node == plan.builder && *plan_origin == Some(plan.accepted.get()) => {
                    Some(task)
                }
                _ => None,
            });
            before.extend(closed.filter_map(|task| {
                let named = named_by_a_step(plan.plan.step(task)?, plan.proofs);
                let number = plan.plan.number(task)?;
                Some((number, plan.round, StepScope::of_a_plan(named)))
            }));
        }
        let mut left_by = BTreeMap::new();
        for event in events {
            if let EventBody::TreeAudited {
                node,
                changed_paths,
                ..
            } = &event.body
            {
                left_by.extend(changed_paths.iter().map(|path| (path.as_str(), node)));
            }
        }
        Self {
            before,
            left_by,
            builders: run.plans.iter().map(|plan| plan.builder).collect(),
        }
    }

    /// Who changed the file with these names, and why where the log says it.
    fn who(&self, names: &[&str]) -> (Author, Option<String>) {
        let mut before = self.before.iter().rev();
        let before = before.find(|(.., named)| names.iter().any(|it| !named.owes_a_reason_for(it)));
        if let Some((number, round, _)) = before {
            let why = format!("The plan of round {round} named it.");
            return (Author::Before(*number, *round), Some(why));
        }
        let left_by = names.iter().find_map(|name| self.left_by.get(name));
        let author = match left_by {
            Some(node) if self.builders.contains(node) => Author::Integration,
            Some(node) => Author::Node((*node).clone()),
            None => Author::Person,
        };
        (author, None)
    }
}

/// What makes several files one thing to tell.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Alike {
    author: Author,
    fate: u8,
    why: Option<String>,
    answered_in: Option<DecisionId>,
}

impl Alike {
    /// `None` for a file told by itself: a test, or one the work did without.
    fn of(told: &Told) -> Option<Self> {
        let fate = match &told.difference.file.did {
            Did::Added => 0,
            Did::Changed(None) => 1,
            Did::Removed(None) => 2,
            Did::Changed(Some(_)) | Did::Removed(Some(_)) | Did::Without => return None,
        };
        Some(Self {
            author: told.author.clone(),
            fate,
            why: told.difference.file.why.clone(),
            answered_in: told.difference.answered_in.clone(),
        })
    }
}

/// Puts in one the files that share an author, a fate and a reason, when they are more than
/// somebody reads one by one. A file that several people changed stays by itself: its row names
/// all of them.
fn together(told: Vec<Told>) -> Vec<Told> {
    let mut touches: BTreeMap<String, usize> = BTreeMap::new();
    for told in &told {
        *touches
            .entry(told.difference.file.path.clone())
            .or_default() += 1;
    }
    let is_alone = |told: &Told| touches.get(&told.difference.file.path) == Some(&1);
    let mut alike: BTreeMap<Alike, Vec<usize>> = BTreeMap::new();
    for (at, it) in told.iter().enumerate().filter(|(_, it)| is_alone(it)) {
        if let Some(as_what) = Alike::of(it) {
            alike.entry(as_what).or_default().push(at);
        }
    }
    let mut leads: BTreeMap<usize, (String, Several)> = BTreeMap::new();
    let mut gone: BTreeSet<usize> = BTreeSet::new();
    for places in alike
        .into_values()
        .filter(|places| places.len() > MOST_APART)
    {
        let paths = places.iter().filter_map(|at| told.get(*at));
        let paths: Vec<&str> = paths.map(|it| it.difference.file.path.as_str()).collect();
        if let (Some(lead), Some(first)) = (places.first(), paths.first()) {
            let several = Several {
                files: paths.len(),
                first: (*first).to_owned(),
            };
            leads.insert(*lead, (directory_of(&paths), several));
            gone.extend(places.iter().skip(1));
        }
    }
    let told = told.into_iter().enumerate();
    let told = told.filter(|(at, _)| !gone.contains(at));
    told.map(|(at, mut it)| {
        if let Some((directory, several)) = leads.remove(&at) {
            let file = &mut it.difference.file;
            file.path = directory;
            file.was = None;
            file.several = Some(several);
        }
        it
    })
    .collect()
}

/// The directory that holds all of `paths`: `generated/api/`, or `./` for the whole project.
fn directory_of(paths: &[&str]) -> String {
    let directories = |path: &str| {
        let parts = path.split('/').map(str::to_owned);
        let mut parts: Vec<String> = parts.collect();
        parts.pop();
        parts
    };
    let shared = paths.iter().map(|path| directories(path)).reduce(|a, b| {
        let same = a.into_iter().zip(b).take_while(|(a, b)| a == b);
        same.map(|(a, _)| a).collect()
    });
    match shared.unwrap_or_default().join("/") {
        root if root.is_empty() => "./".to_owned(),
        shared => format!("{shared}/"),
    }
}

#[cfg(test)]
mod tests;
