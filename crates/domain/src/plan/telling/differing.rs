//! What came out other than the approved plan said: files it does not name, and steps that nobody
//! built.
//!
//! A step that needs a file the plan does not name goes on and says so, so this is where a person
//! learns of it: on the row of the step while it works, and first in the card once the plan is
//! built. A test that was there before the run goes before any other file, because it is what tells
//! them whether the rest still works, and one that is gone before one that changed.
//!
//! A file is one row however many steps changed it: a person opens its change once. Whatever
//! matters most of what happened to it leads the row, and the other steps are named in it.
//!
//! This module only words. Which files those are, who changed each one and why is
//! [`difference`](crate::plan::difference)'s to say.

use std::collections::BTreeMap;

use super::super::card::{
    DiffersRow, FirstRow, NotInThePlan, PlanBlock, PlanBlockBody, PlanEvidence, PlanLink,
    PlanStepState, PlanTarget, StepRef, TouchRow, UnplannedView,
};
use super::super::figures::{sentence, spelled};
use super::super::{PlanPlace, PlanStep, Touch};
use super::asking::numbers;
use super::{block, enumeration, numbered, were_left_out, Approval, Teller};
use crate::breakdown::counted;
use crate::document::Part;
use crate::id::TaskId;
use crate::outside_plan::is_in_the_scope_of;

/// What the work did with a file the approved plan does not name, or with several told together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unplanned {
    /// The file, or the directory of the ones told together, `./` for the whole project.
    pub path: String,
    /// The name it had before, for one that moved.
    pub was: Option<String>,
    /// Set when it stands for more files than a person reads one by one.
    pub several: Option<Several>,
    pub did: Did,
    /// Who was asked about it and answered: `you`, `Ana`. Absent when the setting decided.
    pub answered_by: Option<String>,
    /// Why the work needed it, in its own words.
    pub why: Option<String>,
}

/// Files that share a directory, who changed them, what happened to them and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Several {
    pub files: usize,
    /// The one a person opens.
    pub first: String,
}

/// What happened to a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Did {
    Added,
    /// Holds what it did to a test, for one that was there before the run.
    Changed(Option<TestChange>),
    Removed(Option<TestChange>),
    /// The work asked for it and went on without it.
    Without,
}

/// What a test that was there before the run checked, and what it checks now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestChange {
    /// `the tenth try after 512 seconds`.
    pub expected: Option<String>,
    /// `30`. Absent when nobody said, and for a test that is gone.
    pub expects: Option<String>,
    pub review: Review,
}

/// What the review said of a test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Review {
    /// The workflow has none, or the one it has was left out or failed.
    Nobody,
    /// One is to come, or at work.
    NotYet,
    Agrees(String),
    Disagrees(String),
    /// The test changed again after the review looked at it.
    Before,
}

/// Who left a step out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftOutBy {
    /// `You`, `Ana`.
    pub who: String,
    pub words: Option<String>,
}

/// One time somebody changed a file the plan does not name.
struct Touched<'a> {
    by: By<'a>,
    file: &'a Unplanned,
}

/// Who changed it.
enum By<'a> {
    Step(StepRef),
    /// A step the workflow runs after the plan: `Fix findings`.
    After(&'a str),
}

impl LeftOutBy {
    /// `You left step 7 out.`, `You left step 7 out: “Keep it until June.”`
    fn says(&self, step: &str) -> String {
        let says = format!("{} left {step} out", self.who);
        match &self.words {
            Some(words) => format!("{says}: “{}”", words.trim()),
            None => format!("{says}."),
        }
    }
}

impl By<'_> {
    /// `Step 1`, `Fix findings`.
    fn name(&self) -> String {
        match self {
            Self::Step(step) => format!("Step {}", step.number),
            Self::After(name) => (*name).to_owned(),
        }
    }
}

impl Did {
    /// How it is told. `None` for a file nobody touched.
    const fn verb(&self, over: bool) -> Option<&'static str> {
        Some(match (self, over) {
            (Self::Added, true) => "added",
            (Self::Added, false) => "adds",
            (Self::Changed(_), true) => "changed",
            (Self::Changed(_), false) => "changes",
            (Self::Removed(_), true) => "removed",
            (Self::Removed(_), false) => "removes",
            (Self::Without, _) => return None,
        })
    }

    const fn test(&self) -> Option<&TestChange> {
        match self {
            Self::Changed(test) | Self::Removed(test) => test.as_ref(),
            Self::Added | Self::Without => None,
        }
    }

    /// Where it goes among what differs.
    const fn rank(&self) -> u8 {
        match self {
            Self::Removed(Some(_)) => 0,
            Self::Changed(Some(_)) => 1,
            Self::Added | Self::Changed(None) | Self::Removed(None) => 2,
            Self::Without => 3,
        }
    }
}

impl TestChange {
    /// What all that happened to one test comes to: what it checked before the first change, and
    /// what it checks and what the review thinks after the last one.
    fn over<'a>(changes: impl Iterator<Item = &'a Self>) -> Option<Self> {
        changes.cloned().reduce(|first, last| Self {
            expected: first.expected.or(last.expected),
            ..last
        })
    }

    /// `It expected the tenth try after 512 seconds. Now it expects 30.`, where `it` is how the
    /// test is called. `None` when nobody said what it checks.
    fn says(&self, it: &str, teller: &Teller<'_>) -> Option<String> {
        let end = |text: &str| teller.clause(text);
        Some(match (&self.expected, &self.expects) {
            (Some(was), Some(now)) => {
                let (was, now) = (end(was), end(now));
                format!("{it} expected {was}. Now it expects {now}.")
            }
            (Some(was), None) => format!("{it} expected {}.", end(was)),
            (None, Some(now)) => format!("{it} now expects {}.", end(now)),
            (None, None) => return None,
        })
    }
}

impl Review {
    fn says(&self) -> String {
        match self {
            Self::Nobody => "No review looked at it.".to_owned(),
            Self::NotYet => "The review has not looked at it yet.".to_owned(),
            Self::Agrees(why) => format!("The review agrees: {why}"),
            Self::Disagrees(why) => format!("The review does not agree: {why}"),
            Self::Before => "It changed again after the review.".to_owned(),
        }
    }
}

/// What to say of `files` before they leave the branch. `None` when the plan names all that
/// changed.
#[must_use]
pub fn caution<'a>(files: impl IntoIterator<Item = &'a Unplanned>) -> Option<NotInThePlan> {
    let files = one_by_one(files.into_iter().map(|file| (file, file)));
    let leads: Vec<&Unplanned> = files.iter().map(|(lead, _)| *lead).collect();
    let count: usize = leads.iter().map(|file| file.files()).sum();
    let tests = leads
        .iter()
        .filter(|file| file.did.test().is_some())
        .count();
    let says = match count {
        0 => return None,
        1 => "One file was not in the plan.".to_owned(),
        _ => {
            let many = super::capital(&spelled(count));
            // by hand: the number is a word
            format!("{many} files were not in the plan.")
        }
    };
    let of_them = match (tests, tests == count) {
        (0, _) => None,
        (1, true) => Some("It is an existing test.".to_owned()),
        (1, false) => Some("One is an existing test.".to_owned()),
        (2, true) => Some("Both are existing tests.".to_owned()),
        (_, true) => Some("All of them are existing tests.".to_owned()),
        (many, false) => {
            let many = super::capital(&spelled(many));
            Some(format!("{many} are existing tests."))
        }
    };
    Some(NotInThePlan {
        says: match of_them {
            Some(of_them) => format!("{says} {of_them}"),
            None => says,
        },
        opens: leads.first()?.opens().to_owned(),
    })
}

/// Each file with what matters most of what happened to it, and all that did in its order. The
/// files go as a person reads them: a lost test, a changed one and then the others as they come.
/// One the work went on without did not change.
fn one_by_one<'a, T: Copy>(all: impl Iterator<Item = (&'a Unplanned, T)>) -> Vec<(T, Vec<T>)> {
    let mut places: BTreeMap<&str, usize> = BTreeMap::new();
    let mut files: Vec<Vec<(u8, T)>> = Vec::new();
    for (file, it) in all.filter(|(file, _)| file.did != Did::Without) {
        let place = *places.entry(&file.path).or_insert(files.len());
        let it = (file.did.rank(), it);
        match files.get_mut(place) {
            Some(known) => known.push(it),
            None => files.push(vec![it]),
        }
    }
    let files = files.into_iter().filter_map(|all| {
        let (rank, lead) = *all.iter().min_by_key(|(rank, _)| *rank)?;
        Some((rank, lead, all))
    });
    let mut files: Vec<_> = files.collect();
    files.sort_by_key(|(rank, ..)| *rank);
    let files = files.into_iter();
    files
        .map(|(_, lead, all)| (lead, all.into_iter().map(|(_, it)| it).collect()))
        .collect()
}

impl Unplanned {
    fn files(&self) -> usize {
        self.several.as_ref().map_or(1, |several| several.files)
    }

    /// The file whose change opens from it.
    fn opens(&self) -> &str {
        let several = self.several.as_ref();
        several.map_or(&self.path, |several| &several.first)
    }

    /// `` `docs/limits.md` ``, `` `src/new.rs` (was `src/old.rs`) ``, `` 5,000 files in
    /// `generated/` ``.
    fn named(&self) -> String {
        let path = &self.path;
        match (&self.several, &self.was) {
            (Some(several), _) => {
                let files = counted(several.files, "file", "files");
                match path.as_str() {
                    "./" => files,
                    _ => format!("{files} in `{path}`"),
                }
            }
            (None, Some(was)) => format!("`{path}` (was `{was}`)"),
            (None, None) => format!("`{path}`"),
        }
    }

    /// `Also changes `docs/limits.md`, not in the plan`, `Did without `docs/limits.md`, as you
    /// said`: the line under the step that did it.
    fn line(&self, over: bool) -> String {
        let named = self.named();
        let Some(verb) = self.did.verb(over) else {
            return match &self.answered_by {
                Some(who) => format!("Did without {named}, as {who} said"),
                None => format!("Did without {named}, not in the plan"),
            };
        };
        let what = match (self.did.test(), &self.answered_by) {
            (Some(_), None) => "an existing test".to_owned(),
            (Some(_), Some(who)) => format!("an existing test, which {who} allowed"),
            (None, None) => "not in the plan".to_owned(),
            (None, Some(who)) => format!("which {who} allowed"),
        };
        format!("Also {verb} {named}, {what}")
    }

    /// What its path does not say: `` It was `src/old.rs`. ``, `12 files.`
    fn besides_its_path(&self) -> Option<String> {
        let files = |it: &Several| format!("{}.", counted(it.files, "file", "files"));
        let was = self.was.as_ref().map(|was| format!("It was `{was}`."));
        self.several.as_ref().map(files).or(was)
    }

    /// The same for who opens the step.
    pub(super) fn view(&self, teller: &Teller<'_>) -> UnplannedView {
        let heading = match (self.did.verb(true), self.did.test(), &self.answered_by) {
            (None, _, Some(who)) => format!("Did without it, as {who} said"),
            (None, _, None) => "Did without it: it is not in the plan".to_owned(),
            (Some(verb), Some(_), None) => format!("An existing test it also {verb}"),
            (Some(verb), Some(_), Some(who)) => {
                format!("An existing test it also {verb}, which {who} allowed")
            }
            (Some(verb), None, Some(who)) => format!("Also {verb}, which {who} allowed"),
            (Some(verb), None, None) => format!("Also {verb}, not in the plan"),
        };
        let says = self.did.test().and_then(|test| test.says("It", teller));
        let why = [self.besides_its_path(), says, self.why.clone()];
        let why = why.into_iter().flatten();
        let why: Vec<String> = why.collect();
        UnplannedView {
            heading,
            path: self.path.clone(),
            // A directory has no change of its own to open.
            changed: self.did != Did::Without && self.several.is_none(),
            why: (!why.is_empty()).then(|| why.join(" ")),
            review: self.did.test().map(|test| test.review.says()),
        }
    }
}

impl Touched<'_> {
    /// `Fix findings also changed it: the total was off.`
    fn also(&self, teller: &Teller<'_>) -> Option<String> {
        let verb = self.file.did.verb(true)?;
        let allowed = self.file.answered_by.as_ref();
        let allowed = allowed.map_or_else(String::new, |who| format!(", which {who} allowed"));
        let says = format!("{} also {verb} it{allowed}", self.by.name());
        Some(match &self.file.why {
            Some(why) => format!("{says}: {}", teller.inside_a_sentence(why)),
            None => format!("{says}."),
        })
    }
}

impl Teller<'_> {
    pub(super) fn differs(&self) -> Option<PlanBlock> {
        let rows = self.differs_rows();
        if rows.is_empty() {
            return None;
        }
        let heading = match self.of.approved {
            Approval::Reader => "What differs from the plan you approved",
            Approval::Another => "What differs from the approved plan",
            Approval::Nobody => "What differs from the plan",
        };
        let body = PlanBlockBody::Differs { rows };
        Some(block("differs", Some(heading), body))
    }

    /// Every file the plan does not name, and then the steps somebody left out.
    pub(super) fn differs_rows(&self) -> Vec<DiffersRow> {
        let touched = self.touched();
        let files = one_by_one(touched.iter().map(|it| (it.file, it)));
        let rows = files
            .iter()
            .filter_map(|(lead, all)| self.row_of(lead, all));
        rows.chain(self.left_out_rows()).collect()
    }

    /// The one row of a file: `lead` is what matters most of what happened to it, and `all` is
    /// everything that did.
    fn row_of(&self, lead: &Touched<'_>, all: &[&Touched<'_>]) -> Option<DiffersRow> {
        let (named, who) = (lead.file.named(), lead.by.name());
        let verb = lead.file.did.verb(true)?;
        let test = TestChange::over(all.iter().filter_map(|it| it.file.did.test()));
        let (what, mut says) = match &test {
            Some(test) => {
                let checks = test.says(&named, self);
                let gone = matches!(lead.file.did, Did::Removed(_));
                // What a gone test checked is checked by nothing, so why it went counts more. The
                // reason of one that changed is in its step, where nobody has to look for it.
                let why = lead.file.why.clone().filter(|_| gone || checks.is_none());
                let checks = checks.or_else(|| why.is_none().then(|| format!("{named}.")));
                let says: Vec<String> = checks.into_iter().chain(why).collect();
                (format!("{who} {verb} an existing test"), says)
            }
            None => {
                let why = lead.file.why.clone();
                let why = why.unwrap_or_else(|| "It did not say why.".to_owned());
                (format!("{who} also {verb} {named}"), vec![why])
            }
        };
        let allowed = lead.file.answered_by.as_ref();
        says.extend(allowed.map(|who| format!("{} allowed it.", super::capital(who))));
        says.extend(
            all.iter()
                .filter(|other| !std::ptr::eq(**other, lead))
                .filter_map(|other| other.also(self)),
        );
        says.extend(test.map(|test| test.review.says()));
        Some(DiffersRow {
            what,
            why: says.join(" "),
            step: match &lead.by {
                By::Step(step) => Some(step.clone()),
                By::After(_) => None,
            },
            link: PlanLink {
                label: match lead.file.several {
                    Some(_) => "See the first one".to_owned(),
                    None => "See the change".to_owned(),
                },
                to: PlanTarget::Evidence {
                    evidence: PlanEvidence::Change {
                        path: lead.file.opens().to_owned(),
                    },
                },
            },
        })
    }

    /// Every time a file the plan does not name changed, in the order of the plan and then in the
    /// one of the workflow. One the work went on without did not change.
    fn touched(&self) -> Vec<Touched<'_>> {
        let Some(progress) = self.progress() else {
            return Vec::new();
        };
        let steps = self.of.plan.steps.iter().filter_map(|step| {
            let also = &progress.steps.get(&step.id)?.also;
            Some((self.step_ref(&step.id)?, also))
        });
        let steps = steps.flat_map(|(step, also)| {
            also.iter().map(move |file| Touched {
                by: By::Step(step.clone()),
                file,
            })
        });
        let after = progress.others.iter().map(|(name, file)| Touched {
            by: By::After(name),
            file,
        });
        let all = steps.chain(after);
        all.filter(|it| it.file.did != Did::Without).collect()
    }

    /// How many files changed that the plan does not name.
    pub(super) fn files_not_in_the_plan(&self) -> usize {
        let touched = self.touched();
        let files = touched.iter().map(|it| (it.file.path.as_str(), it.file));
        let files: BTreeMap<&str, &Unplanned> = files.collect();
        files.values().map(|file| file.files()).sum()
    }

    /// The same files among the ones the plan touches, once each.
    pub(super) fn rows_not_in_the_plan(&self) -> Vec<TouchRow> {
        let mut rows: Vec<TouchRow> = Vec::new();
        for it in self.touched() {
            let Some(verb) = it.file.did.verb(true) else {
                continue;
            };
            let why = it.file.why.as_deref().map(str::trim);
            let (step, note) = match (&it.by, why) {
                (By::Step(step), why) => (Some(step.clone()), why.map(str::to_owned)),
                (By::After(name), Some(why)) => {
                    let why = self.inside_a_sentence(why);
                    (None, Some(format!("{name} {verb} it: {why}")))
                }
                (By::After(name), None) => (None, Some(format!("{name} {verb} it."))),
            };
            let note = it.file.besides_its_path().into_iter().chain(note);
            let note = note.reduce(|says, more| format!("{says} {more}"));
            let says = format!("{verb}, not in the plan");
            let known = rows.iter_mut().find(|row| row.what == it.file.path);
            let Some(row) = known else {
                rows.push(TouchRow {
                    says,
                    touch: match it.file.did {
                        Did::Added => Touch::New,
                        Did::Changed(_) | Did::Removed(_) | Did::Without => Touch::Changes,
                    },
                    what: it.file.path.clone(),
                    note,
                    steps: step.into_iter().collect(),
                });
                continue;
            };
            let both: Vec<String> = [row.note.take(), note].into_iter().flatten().collect();
            row.note = (!both.is_empty()).then(|| both.join(" "));
            let new = step.filter(|step| !row.steps.contains(step));
            row.steps.extend(new);
            // One that somebody added is new however often it changed later.
            if matches!(it.file.did, Did::Removed(_)) {
                row.says = says;
                row.touch = Touch::Changes;
            }
        }
        rows
    }

    /// One row for each step a person left out, with the ones that went with it.
    fn left_out_rows(&self) -> Vec<DiffersRow> {
        let (plan, progress) = (self.of.plan, self.progress());
        let chosen = progress.into_iter().flat_map(|progress| {
            let left_out = progress.left_out.iter();
            left_out.map(|(step, by)| (step, by, progress.undone_without(plan, step)))
        });
        let mut chosen: Vec<_> = chosen.collect();
        chosen.sort_by_key(|(step, ..)| self.number(step));
        let rows = chosen.into_iter().map(|(step, by, undone)| {
            let number = self.number(step);
            let mut after = numbers(plan, &undone);
            after.retain(|other| *other != number);
            let mut why = by.says(&format!("step {number}"));
            if !after.is_empty() {
                let waits = if after.len() == 1 { "waits" } else { "wait" };
                why.push_str(&format!(" {} {waits} for it.", numbered(&after, true)));
            }
            DiffersRow {
                what: were_left_out(plan, &undone),
                why,
                step: self.step_ref(step),
                link: self.link_to(&PlanPlace::from(Part::Step { step: step.clone() })),
            }
        });
        rows.collect()
    }

    /// Under a step nobody builds: `left out`, `left out with 7`.
    pub(super) fn left_out_says(&self, step: &TaskId) -> Option<String> {
        let by = self.left_out_with(step)?;
        Some(match by.is_empty() {
            true => "left out".to_owned(),
            false => format!("left out with {}", numbered(&by, false)),
        })
    }

    /// Why nobody builds a step, for who opens it.
    pub(super) fn left_out_why(&self, step: &TaskId) -> Option<String> {
        let by = self.left_out_with(step)?;
        let progress = self.progress()?;
        Some(match progress.left_out.get(step) {
            Some(by) => by.says("it"),
            None => {
                let were = if by.len() == 1 { "was" } else { "were" };
                let steps = numbered(&by, true).to_lowercase();
                format!("It waits for {steps}, which {were} left out.")
            }
        })
    }

    /// The steps a person left out that took `step` with them. Empty for one they left out itself,
    /// `None` for one that goes on.
    fn left_out_with(&self, step: &TaskId) -> Option<Vec<usize>> {
        self.left_out.contains(step).then_some(())?;
        let progress = self.progress()?;
        let chosen = &progress.left_out;
        if chosen.contains_key(step) {
            return Some(Vec::new());
        }
        let took = chosen
            .keys()
            .filter(|one| progress.undone_without(self.of.plan, one).contains(step));
        let mut took: Vec<usize> = took.map(|one| self.number(one)).collect();
        took.sort_unstable();
        Some(took)
    }

    /// What a step does to tests from before the run.
    pub(super) fn changes_tests(&self, step: &PlanStep) -> Option<FirstRow> {
        /// What each one expects is what counts. With more of them their names say how far it
        /// goes, and the step says the rest.
        const TOLD_APART: usize = 2;
        let tests = self.of.existing_tests?.of(&step.id);
        let proofs = self.of.proof_files(step);
        let before = self.of.before.map(|before| before.plan.step(&step.id));
        let mut changed = false;
        let mut told = Vec::new();
        for path in tests {
            let changes = step.changes.iter().filter(|change| change.at == *path);
            let changes: Vec<_> = changes.collect();
            let said = |was: &PlanStep| match changes.as_slice() {
                [] => is_in_the_scope_of(was, path),
                changes => changes.iter().all(|change| was.changes.contains(change)),
            };
            changed |= before.is_some_and(|was| !was.is_some_and(said));
            let how: Vec<String> = match changes.as_slice() {
                [] if proofs.contains(path.as_str()) => {
                    vec!["its proof shows what it expects now.".to_owned()]
                }
                [] => vec!["the plan does not say how.".to_owned()],
                changes => changes
                    .iter()
                    .map(|change| sentence(&change.what))
                    .collect(),
            };
            told.push(format!("`{path}`: {}", how.join(" ")));
        }
        let what = match tests.len() {
            0 => return None,
            1 => "an existing test".to_owned(),
            many => counted(many, "existing test", "existing tests"),
        };
        let why = if tests.len() > TOLD_APART {
            let paths: Vec<String> = tests.iter().map(|path| format!("`{path}`")).collect();
            format!("{}.", enumeration(&paths, "and"))
        } else {
            told.join(" ")
        };
        let place = PlanPlace::from(Part::Step {
            step: step.id.clone(),
        });
        let number = self.number(&step.id);
        Some(FirstRow {
            // by hand: a verb
            what: format!("Step {number} changes {what}."),
            why,
            links: vec![self.link_to(&place)],
            place,
            changed,
        })
    }

    /// What a step did beside the plan, one line each.
    pub(super) fn also_lines(&self, step: &TaskId, state: PlanStepState) -> Vec<String> {
        let progress = self.progress_of(step);
        let also = progress.into_iter().flat_map(|step| &step.also);
        also.map(|file| file.line(!state.is_under_way())).collect()
    }
}
