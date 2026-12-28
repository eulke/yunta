//! What a piece of evidence says, from what the daemon sent to words and data: how a proof
//! stands, what each criterion gave before the work, what the reviewers found, and what became of
//! the round before.
//!
//! No layout and no color beyond a [`LineTone`](super::LineTone): each screen keeps how it draws
//! and what is pressed. How the code in it folds is in `yunta_domain::code_folds`, which the browser
//! reads too.
//!
//! The web says the same from `web/src/features/runs/evidenceWords.ts`. What both say of every
//! recorded run is in `crates/testkit/data/run_words.json`.

use std::collections::{BTreeMap, BTreeSet};

use yunta_domain::code_folds::{self, Fold, LineKind};
use yunta_domain::document::{Part, Passage, TaskCriterion};
use yunta_domain::event::FailureKind;
use yunta_domain::id::NodePath;
use yunta_domain::outline::BaseStatus;
use yunta_domain::plan::card::{
    Painted, PlanBlockBody, PlanCard, PlanEvidence, PlanFact, StepLine, StepRow,
};
use yunta_domain::plan::{PlanDocument, PlanStep};
use yunta_protocol::thread::{
    ChangedLine, ChangedLineKind, DecisionState, RunPlan, StepDoes, StepState, ThreadEntry,
    ThreadEntryBody,
};
use yunta_protocol::views::{
    BaseCriterionView, DecisionView, FindingView, NodeFailureView, NoteState, NoteView,
    PartDiffState, RunView,
};

use super::writing::place_label;
use super::{DecisionKind, TonedLine};
use crate::words::counted;

/// Where the round before would be, on the first round of a plan.
pub const NOTHING_BEFORE_THIS_ROUND: &str = "Nothing came before this round.";
pub const NO_FINDINGS: &str = "No reviewer found anything.";
/// Where a step would be, in a plan another one took the place of.
pub const NO_STEP: &str = "This plan does not have the step.";
/// Where a step would be that no plan of the thread names.
pub const NO_PLAN: &str = "No plan of this run has it.";
pub const NO_CHANGE: &str = "This run does not change the file.";
/// Where the lines of a changed file would be, when it has none to show.
pub const NO_LINES: &str = "It has no lines to show: only its name, its mode or its bytes changed.";
/// Over the lines of a change.
pub const CHOOSE_A_LINE: &str = "Choose a line to quote it or to ask about it.";
/// Where the output of a command that ended would be.
pub const PRINTED_NOTHING: &str = "It printed nothing.";

/// What stands over each thing a plan opens beside its card, and over each part of a step.
///
/// Every screen and every text takes these, so a person who goes from one to another finds what
/// they look for under the same name.
pub mod heading {
    pub const PROOFS: &str = "How each change is checked";
    pub const TOUCHES: &str = "What it touches";
    pub const SOURCES: &str = "Where this plan comes from";
    pub const FINDINGS: &str = "Findings";
    pub const ROUND: &str = "The round before";

    // One step.
    pub const CHANGES: &str = "What it changes";
    pub const LEAVES: &str = "What it leaves";
    pub const RISKS: &str = "What could go wrong here";
    pub const CHOICES: &str = "Decided for this step";
    pub const PROOF: &str = "Its proof";
    pub const INVARIANTS: &str = "What it keeps true";
    pub const SCOPE: &str = "Where it may write";
    pub const USES: &str = "What it is built on";
    pub const SHAPES: &str = "Shapes";
    pub const NOTES: &str = "For its agent";
    pub const TALK: &str = "What its agent said";

    /// Over what a plan touches that is no file of the project.
    pub const OUTSIDE: &str = "Outside";

    // What the planner read, and who it was.
    pub const READ: &str = "Read";
    pub const MISSED: &str = "Could not read";
    pub const PLANNED_BY: &str = "Planned by";
}

/// The letters of a commit a person tells it by.
const SHORT_COMMIT: usize = 7;

#[must_use]
pub fn short_commit(commit: &str) -> String {
    commit.chars().take(SHORT_COMMIT).collect()
}

// A step of a plan.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proves {
    pub proves: String,
    /// The command that tells, as code.
    pub how: String,
    /// What it gave before the work. `None` when nobody lists it.
    pub before: Option<String>,
}

#[must_use]
pub fn proves_of(task: &PlanStep, read: &RunPlan) -> Vec<Proves> {
    let criteria = task.criteria.iter().enumerate();
    let proves = criteria.map(|(at, criterion)| {
        // The engine numbers the criteria of a task from one, after the plan and the task.
        let id = format!(":c{}", at + 1);
        let mut judged = judged_of(task, &read.base_criteria);
        let judged = judged.find(|one| one.criterion_id.ends_with(&id));
        let (proves, how) = match criterion {
            TaskCriterion::Cmd { cmd, proves, .. } => (proves, cmd.clone()),
            TaskCriterion::Run { run, proves, .. } => (proves, run.to_string()),
            TaskCriterion::Gone {
                gone,
                in_glob,
                proves,
            } => (proves, format!("no {gone} in {in_glob}")),
        };
        Proves {
            proves: proves.clone(),
            how,
            before: judged.map(base_says),
        }
    });
    proves.collect()
}

fn judged_of<'a>(
    task: &'a PlanStep,
    judged: &'a [BaseCriterionView],
) -> impl Iterator<Item = &'a BaseCriterionView> {
    let judged = judged.iter();
    judged.filter(|one| one.task_id == task.id.as_str())
}

/// What a check gave before the work.
#[must_use]
pub fn base_says(judged: &BaseCriterionView) -> String {
    let says = match judged.base_status {
        BaseStatus::Pending => "Nobody has judged it yet",
        BaseStatus::Red => "Fails before the work",
        BaseStatus::Green => "Passes before the work",
        BaseStatus::Skipped => "Skipped before the work",
        BaseStatus::NoResult => "Gave no result before the work",
    };
    if judged.is_guard {
        format!("{says}, and it has to keep passing")
    } else {
        says.to_string()
    }
}

/// The files that show the proof of `task`, path and text, once each: the ones its criteria name
/// and then the ones that were judged. The ones no step names can prove any step an agent builds
/// that names none.
#[must_use]
pub fn proof_files_of<'a>(task: &PlanStep, read: &'a RunPlan) -> Vec<(&'a str, &'a str)> {
    files_that_prove(task, &read.plan, &read.base_criteria, &read.proof_files)
}

/// The same, for who has the parts of a plan apart.
pub(crate) fn files_that_prove<'a>(
    task: &PlanStep,
    plan: &PlanDocument,
    judged: &[BaseCriterionView],
    files: &'a BTreeMap<String, String>,
) -> Vec<(&'a str, &'a str)> {
    let mut paths: Vec<&String> = proofs_named_by(task, judged).collect();
    if paths.is_empty() && task.is_built() {
        let steps = plan.steps.iter();
        let named = steps.flat_map(|step| proofs_named_by(step, judged));
        let named: BTreeSet<&String> = named.collect();
        paths.extend(files.keys().filter(|path| !named.contains(path)));
    }
    let mut met = BTreeSet::new();
    paths.retain(|path| met.insert(*path));
    let files = paths.into_iter().filter_map(|it| files.get_key_value(it));
    files.map(|(path, text)| (&**path, &**text)).collect()
}

fn proofs_named_by<'a>(
    task: &'a PlanStep,
    judged: &'a [BaseCriterionView],
) -> impl Iterator<Item = &'a String> {
    let named = task.criteria.iter().flat_map(|criterion| match criterion {
        TaskCriterion::Cmd { proof, .. } | TaskCriterion::Run { proof, .. } => proof.as_slice(),
        TaskCriterion::Gone { .. } => &[],
    });
    named.chain(judged_of(task, judged).flat_map(|one| &one.proof_files))
}

// What the reviewers found.

/// Every finding of the run as its last review left it: the open ones first, each kind in the
/// order it was found.
#[must_use]
pub fn findings_of(entries: &[ThreadEntry]) -> Vec<&FindingView> {
    let mut findings: Vec<&FindingView> = Vec::new();
    for entry in entries {
        let ThreadEntryBody::Step { findings: of, .. } = &entry.body else {
            continue;
        };
        for finding in of {
            match findings.iter_mut().find(|held| held.id == finding.id) {
                Some(held) => *held = finding,
                None => findings.push(finding),
            }
        }
    }
    findings.sort_by_key(|finding| finding.settled);
    findings
}

/// Whether `finding` is about `task`: it names the task, or a file the task changes or may write.
/// One that names another task is never about this one, whatever file it is in.
#[must_use]
pub fn finding_is_about(finding: &FindingView, task: &PlanStep) -> bool {
    let Some(at) = finding.location.as_deref().map(str::trim) else {
        return false;
    };
    let id = task.id.as_str();
    let is_it = |named: &str| {
        let rest = named.strip_prefix(id);
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '/']))
    };
    let kinds = ["step:", "proof:", "proof_file:", "change:"];
    if let Some(named) = kinds.iter().find_map(|kind| at.strip_prefix(kind)) {
        return is_it(named);
    }
    let (path, _) = lines_at(at);
    at == id
        || task.changes.iter().any(|change| change.at == path)
        || task.scope.iter().any(|allowed| allowed == path)
}

/// `src/retry.rs:4-9` as its file and its lines.
fn lines_at(location: &str) -> (&str, Option<Passage>) {
    let lines = |named: &str| {
        let (first, last) = named.split_once('-').unwrap_or((named, named));
        let (first, last): (u32, u32) = (first.parse().ok()?, last.parse().ok()?);
        Some(Passage {
            start: first.min(last),
            end: first.max(last),
        })
    };
    let read = location
        .rsplit_once(':')
        .and_then(|(path, named)| Some((path, lines(named)?)));
    match read {
        Some((path, lines)) => (path, Some(lines)),
        None => (location, None),
    }
}

/// The file `finding` is in and its lines, when the run changed that file.
#[must_use]
pub fn place_in_a_change<'a>(
    entries: &[ThreadEntry],
    finding: &'a FindingView,
) -> Option<(&'a str, Option<Passage>)> {
    let (path, lines) = lines_at(finding.location.as_deref()?.trim());
    let is_changed = entries.iter().any(|entry| match &entry.body {
        ThreadEntryBody::Changes { files, .. } => files.iter().any(|file| file.path == path),
        _ => false,
    });
    is_changed.then_some((path, lines))
}

/// What stands beside the severity of a finding: its id, and whether it is settled.
#[must_use]
pub fn beside_a_finding(finding: &FindingView) -> String {
    let settled = if finding.settled { " · settled" } else { "" };
    format!("{}{settled}", finding.id)
}

/// What a finding adds under what it says: the check it asks for and the answer it got.
#[must_use]
pub fn finding_adds(finding: &FindingView) -> Vec<String> {
    let check = finding.proposed_criterion.as_ref();
    let check = check.map(|check| format!("It proposes to check: {check}"));
    let answer = finding.answer.as_ref();
    let answer = answer.map(|answer| format!("Answered: {answer}"));
    check.into_iter().chain(answer).collect()
}

// The round before.

/// What was answered the last time a plan came to be read, and what came of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundBefore {
    /// The name of the option that was chosen. `None` when this decision no longer offers it.
    pub took: Option<String>,
    pub text: Option<String>,
    pub notes: Vec<NoteBefore>,
    /// What moved since, a line for each, and how much stands.
    pub moved: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteBefore {
    /// The place it is on, with what came of that place: `src/retry.rs:4-9 · changed`.
    pub place: String,
    pub words: String,
    pub by: String,
    /// What each agent that read it did, or that none read it.
    pub says: Vec<TonedLine>,
}

/// The round before the one `view` asks about, with the titles that the plans of `entries` give.
/// `None` on the first round.
#[must_use]
pub fn round_before(view: &DecisionView, entries: &[ThreadEntry]) -> Option<RoundBefore> {
    let before = view.previous_round.as_ref()?;
    let mut menu = view.menu.iter();
    let took = menu.find(|entry| entry.option == before.option_taken);
    let parts = before.part_changes.iter();
    let (stand, moved): (Vec<_>, Vec<_>) =
        parts.partition(|(_, state)| **state == PartDiffState::Stands);
    let moved = moved.into_iter().map(|(part, state)| {
        let name = name_of_a_part(part, entries);
        format!("{name} · {}", came_of_it(*state))
    });
    let stand = (!stand.is_empty()).then(|| {
        counted(
            stand.len(),
            "more stands as it was",
            "more stand as they were",
        )
    });
    Some(RoundBefore {
        took: took.map(|entry| entry.label.clone()),
        text: before.answer_text.clone(),
        notes: before.notes.iter().map(note_before).collect(),
        moved: moved.chain(stand).collect(),
    })
}

fn note_before(note: &NoteView) -> NoteBefore {
    let place = place_label(&note.part, note.passage);
    // A note on the whole decision is on no passage that changes: what it got is said under it.
    let status = note.passage_status.filter(|_| note.part != Part::Decision);
    let status = status.map(|status| format!(" · {}", came_of_it(status)));
    let unread = (note.state == NoteState::ReachedNoSession)
        .then(|| TonedLine::caution("No agent read it."));
    let answers = note.answers.iter().map(|answer| {
        let commit = answer.commit.as_deref().map(short_commit);
        let commit = commit.map(|commit| format!(" in {commit}"));
        let says = format!(
            "{}{}: {}{}",
            if answer.followed {
                "Followed"
            } else {
                "Not followed"
            },
            commit.unwrap_or_default(),
            answer.text,
            if answer.work_not_kept {
                " Its work was not kept."
            } else {
                ""
            },
        );
        if answer.followed {
            TonedLine::plain(says)
        } else {
            TonedLine::caution(says)
        }
    });
    NoteBefore {
        place: format!("{place}{}", status.unwrap_or_default()),
        words: note.text.clone(),
        by: note.author.clone(),
        says: unread.into_iter().chain(answers).collect(),
    }
}

const fn came_of_it(state: PartDiffState) -> &'static str {
    match state {
        PartDiffState::New => "new",
        PartDiffState::Changed => "changed",
        PartDiffState::Gone => "gone",
        PartDiffState::Stands => "stands as it was",
    }
}

/// What `card` calls the cost of its plan, for the pane of it until the plan is read.
#[must_use]
pub fn name_of_the_cost(card: &PlanCard) -> Option<String> {
    let facts = card.blocks.iter().filter_map(|block| match &block.body {
        PlanBlockBody::Facts { facts } => Some(facts),
        _ => None,
    });
    let of_the_cost = |fact: &&PlanFact| fact.evidence == Some(PlanEvidence::Cost);
    let cost = facts.flatten().find(of_the_cost)?;
    Some(cost.name.clone())
}

/// The steps of `card`, in its order.
pub fn steps_of(card: &PlanCard) -> impl Iterator<Item = &StepLine> {
    let views = card.blocks.iter().filter_map(|block| match &block.body {
        PlanBlockBody::Steps(view)
        | PlanBlockBody::Picture {
            painted: Painted::Calendar(view),
            ..
        } => Some(view),
        _ => None,
    });
    let rows = views.flat_map(|view| &view.rows);
    rows.filter_map(|row| match row {
        StepRow::Step(line) => Some(line),
        _ => None,
    })
}

/// `step:cap` by the title its card gives it, which the last plan that has it says.
fn name_of_a_part(part: &str, entries: &[ThreadEntry]) -> String {
    let task = part.strip_prefix("step:");
    let plans = entries.iter().rev().filter_map(|entry| match &entry.body {
        ThreadEntryBody::Plan { card, .. } => Some(card),
        _ => None,
    });
    let named = plans
        .flat_map(steps_of)
        .find(|line| Some(line.step.id.as_str()) == task)
        .map(|line| line.title.text.clone());
    named.unwrap_or_else(|| {
        let said = task.map_or_else(|| part.replacen(':', " ", 1), |task| format!("step {task}"));
        said.replace('_', " ")
    })
}

// What a step and a file say.

/// The attempts of a visit to `node` that failed before the one its row tells: `Attempt 1 failed ·
/// exit 101`. A limit stops a step before another attempt starts, so it is none.
#[must_use]
pub fn earlier_attempts(
    run: &RunView,
    node: &NodePath,
    visit: u32,
    state: StepState,
) -> Vec<String> {
    let failures = run.failures.iter();
    let attempts = failures.filter(|failure| failure.kind != FailureKind::Cap);
    let mut attempts: Vec<&NodeFailureView> = attempts
        .filter(|failure| failure.node == *node && failure.visit == visit)
        .collect();
    if state == StepState::Failed {
        // The last one is the step as its row tells it.
        attempts.pop();
    }
    let says = attempts.iter().enumerate().map(|(at, failure)| {
        let exit = failure.exit_code.map(|code| format!(" · exit {code}"));
        format!("Attempt {} failed{}", at + 1, exit.unwrap_or_default())
    });
    says.collect()
}

/// What stands in a step that has nothing inside.
#[must_use]
pub const fn empty_says(does: StepDoes, state: StepState) -> &'static str {
    match (does, state) {
        (StepDoes::Agent, StepState::Working) => "Its agent is starting.",
        (StepDoes::Agent, _) => "Its agent said nothing.",
        (_, StepState::Working) => "Nothing printed yet.",
        _ => PRINTED_NOTHING,
    }
}

/// What rests folded of a change to a file. `in_sight` counts `lines` from one.
#[must_use]
pub fn folds_of_a_change(lines: &[ChangedLine], in_sight: &[usize]) -> Vec<Fold> {
    let kinds = lines.iter().map(|line| match line.kind {
        ChangedLineKind::Context => LineKind::Context,
        ChangedLineKind::Added => LineKind::Added,
        ChangedLineKind::Removed => LineKind::Removed,
    });
    code_folds::of_change(&kinds.collect::<Vec<_>>(), in_sight)
}

/// How much of a change is not in sight.
#[must_use]
pub fn cut_says(cut: usize) -> String {
    let cut = counted(cut, "more line is", "more lines are");
    format!("{cut} left out. Read the whole file in the run’s branch.")
}

/// How to go on after a failure that waits to be answered, and where to try it for free. Nothing
/// for any other decision.
#[must_use]
pub fn recovery_says(entry: &ThreadEntryBody) -> &'static [&'static str] {
    match entry {
        ThreadEntryBody::Decision {
            decision_kind: DecisionKind::Failure,
            state: DecisionState::Open { .. },
            ..
        } => &[
            "To change the code, answer with what should change, or stop the run and start over.",
            "`yunta practice --failure` practices it in a project of its own, with no provider.",
        ],
        _ => &[],
    }
}

// The recorded runs build on Unix alone.
#[cfg(unix)]
#[cfg(test)]
mod tests {
    use yunta_testkit::run_thread::RecordedRun;

    use super::*;

    #[test]
    fn a_finding_adds_the_check_it_proposes_and_its_answer() {
        let recorded = RecordedRun::in_state("ship").unwrap();
        let mut finding = findings_of(&recorded.thread.entries)[0].clone();
        finding.proposed_criterion = None;
        finding.answer = None;
        assert_eq!(finding_adds(&finding), [""; 0]);
        finding.proposed_criterion = Some("the wait has a limit".to_string());
        finding.answer = Some("It has one.".to_string());
        assert_eq!(
            finding_adds(&finding),
            [
                "It proposes to check: the wait has a limit",
                "Answered: It has one."
            ]
        );
    }

    #[test]
    fn the_attempts_before_the_one_a_step_tells_are_counted_apart() {
        let mut run = RecordedRun::in_state("cap").unwrap().run;
        let failure = NodeFailureView {
            kind: FailureKind::Command,
            exit_code: Some(3),
            ..run.failures[0].clone()
        };
        let timed_out = NodeFailureView {
            exit_code: None,
            ..failure.clone()
        };
        let over_the_limit = NodeFailureView {
            kind: FailureKind::Cap,
            ..failure.clone()
        };
        let of_another_visit = NodeFailureView {
            visit: failure.visit + 1,
            ..failure.clone()
        };
        let (node, visit) = (failure.node.clone(), failure.visit);
        run.failures = vec![of_another_visit, failure, timed_out, over_the_limit];
        let says = |state| earlier_attempts(&run, &node, visit, state);
        assert_eq!(says(StepState::Failed), ["Attempt 1 failed · exit 3"]);
        assert_eq!(
            says(StepState::Working),
            ["Attempt 1 failed · exit 3", "Attempt 2 failed"]
        );
    }

    #[test]
    fn a_step_with_nothing_inside_says_why() {
        let of_an_agent = |state| empty_says(StepDoes::Agent, state);
        let of_a_command = |state| empty_says(StepDoes::Command, state);
        assert_eq!(of_an_agent(StepState::Working), "Its agent is starting.");
        assert_eq!(of_an_agent(StepState::Done), "Its agent said nothing.");
        assert_eq!(of_a_command(StepState::Working), "Nothing printed yet.");
        assert_eq!(of_a_command(StepState::Failed), PRINTED_NOTHING);
    }

    #[test]
    fn what_is_cut_of_a_change_is_counted_by_thousands() {
        let says = cut_says(12_345);
        assert!(
            says.starts_with("12,345 more lines are left out."),
            "{says}"
        );
    }

    #[test]
    fn only_a_failure_that_waits_says_how_to_go_on() {
        let says = |state: &str| {
            let recorded = RecordedRun::in_state(state).unwrap();
            let entries = recorded.thread.entries.iter();
            let says = entries.map(|entry| recovery_says(&entry.body).len());
            says.sum::<usize>()
        };
        assert_eq!(says("checks_failed"), 2);
        assert_eq!(says("plan_gate"), 0);
    }
}
