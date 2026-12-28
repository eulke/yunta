//! A run told from top to bottom, and the plan and the changes that telling names.
//!
//! [`RunThread`] is what `run.thread` returns: the daemon words every line once, so a screen
//! paints entries and never composes a sentence of its own. [`RunView`](crate::views::RunView)
//! holds the run's state; a caller that decides something from the run reads that one.
//!
//! A row that is one visit of a step holds the earlier ones it came back from, so what repeated by
//! itself is one row. The daemon groups them, because only the reason of each visit says whether a
//! row came from the return or from a branch that ran meanwhile.
//!
//! An entry names a plan by its digest and a change by its files. [`RunPlan`] and [`RunChanges`]
//! are what a reader opens from there, each read on its own because a plan with its proofs and a
//! diff with its lines weigh more than the whole thread.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use yunta_domain::document::{PlanChoice, TasksDocument};
use yunta_domain::event::{DecisionKind, RunFollows};
use yunta_domain::id::{DecisionId, Digest, NodePath, RunId, SessionId, TaskId, Timestamp};
use yunta_domain::mark::Mark;
use yunta_domain::visits::ordinal;

pub use yunta_domain::outline::{Outlook, TaskProof};
pub use yunta_domain::visits::{LogPoint, VisitPart, VisitTarget, VisitsSign};

use crate::views::{BaseCriterionView, DeliveryView, FindingView, PullRequestView};

/// A run as a person reads it from top to bottom, worded once so every screen shows the same
/// lines. Not [`RunView`](crate::views::RunView), which holds the run's state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunThread {
    pub run: RunId,
    pub revision: u64,
    pub outlook: Outlook,
    /// Where the run is, in a few words: `Planning`, `The plan is ready for you`, `tests failed`.
    pub moment: String,
    pub entries: Vec<ThreadEntry>,
    /// Everything the run came to, with each time it did.
    pub visits: Vec<Visited>,
    /// Who can take the reader's words now, the first by default. Empty when nobody can.
    pub addressees: Vec<Addressee>,
}

impl RunThread {
    /// Also the rows inside another one, which come before the one that holds them.
    pub fn every_row(&self) -> impl DoubleEndedIterator<Item = &ThreadEntry> + Clone {
        self.entries.iter().flat_map(ThreadEntry::with_inside)
    }

    /// The same for who may not see prices. The engine words every sentence for its reader, so
    /// this takes out what only says a cost.
    #[must_use]
    pub fn without_prices(mut self) -> Self {
        for entry in &mut self.entries {
            entry.hide_prices();
        }
        self
    }
}

/// A step, a task or a check of the run, with every visit to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Visited {
    pub target: VisitTarget,
    /// Absent until the run had to come back to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign: Option<VisitsSign>,
    /// In the order they happened.
    pub visits: Vec<VisitLine>,
}

/// One visit, in the parts that a list of them lines up. Not
/// [`StepVisit`](yunta_domain::visits::StepVisit), which holds the failure itself: what a person may
/// read of it is in the row of the step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VisitLine {
    /// Counted from 1.
    pub number: u32,
    pub mark: Mark,
    /// How it ended, or how it stands while it goes on: `failed`.
    pub went: String,
    /// What else there is to say of it: `exit 1`, `after fix`.
    pub more: Vec<String>,
    pub started: LogPoint,
    /// Absent while it goes on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<LogPoint>,
}

impl VisitLine {
    /// All of it in one line: `3rd · failed · exit 1 · after fix`. It has no sign, because one for
    /// each line would repeat the same drawing down the list.
    #[must_use]
    pub fn line(&self) -> String {
        let mut line = format!("{} · {}", ordinal(self.number), self.went);
        for more in &self.more {
            line.push_str(" · ");
            line.push_str(more);
        }
        line
    }
}

/// One row of the thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ThreadEntry {
    /// Keeps its value while the run moves, so a screen remembers what the person opened.
    pub id: String,
    pub at: Timestamp,
    pub body: ThreadEntryBody,
}

impl ThreadEntry {
    /// What repeated before it and has no row of its own, oldest first. None of these holds others.
    #[must_use]
    pub fn inside(&self) -> &[Self] {
        match &self.body {
            ThreadEntryBody::Step { inside, .. } | ThreadEntryBody::Checks { inside, .. } => inside,
            _ => &[],
        }
    }

    /// The rows inside this one, and then this one.
    pub fn with_inside(&self) -> impl DoubleEndedIterator<Item = &Self> + Clone {
        self.inside().iter().chain(std::iter::once(self))
    }

    /// Whether it tells something of `step` by itself, whatever it has inside.
    #[must_use]
    pub fn is_of(&self, step: &NodePath) -> bool {
        match &self.body {
            ThreadEntryBody::Step { node, .. }
            | ThreadEntryBody::Plan { node, .. }
            | ThreadEntryBody::Decision { node, .. } => node == step,
            ThreadEntryBody::Checks { nodes, .. } => nodes.contains(step),
            _ => false,
        }
    }

    /// Takes out what only says a cost, here and in the rows inside.
    fn hide_prices(&mut self) {
        match &mut self.body {
            ThreadEntryBody::Step { cost, inside, .. } => {
                *cost = None;
                inside.iter_mut().for_each(Self::hide_prices);
            }
            ThreadEntryBody::Checks { inside, .. } => {
                inside.iter_mut().for_each(Self::hide_prices);
            }
            ThreadEntryBody::Outcome { cost, .. } => *cost = None,
            ThreadEntryBody::Request { .. }
            | ThreadEntryBody::Message { .. }
            | ThreadEntryBody::Plan { .. }
            | ThreadEntryBody::Decision { .. }
            | ThreadEntryBody::Changes { .. }
            | ThreadEntryBody::Fact { .. }
            | ThreadEntryBody::FollowedBy { .. } => {}
        }
    }
}

/// What a row of the thread says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ThreadEntryBody {
    /// What the person asked for.
    Request {
        text: String,
        by: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        follows: Option<RunFollows>,
    },
    /// The work of one agent or command in one visit of a step.
    Step {
        node: NodePath,
        visit: u32,
        does: StepDoes,
        /// The step as a person knows it: `plan`, `review · reviewer-alt`, `overflow`,
        /// `repair / plan`.
        label: String,
        /// Who works: `builder · Opus 5.6 · High`, or `builder · Opus 5.6 → Opus 4.8` where another
        /// model came in. Absent for a command.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
        /// Whether another model than the one a person picked answered too. A row that is closed
        /// says what came of it and not who works, so it has a sign of this.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        model_changed: bool,
        state: VisitState,
        /// What came of it, in one line. Empty while it works.
        summary: String,
        /// Why its work is not done, which a row that is open says last: its line says who works in
        /// it then. Absent where the line always says `summary`, and while an open question tells
        /// it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        why: Option<String>,
        /// The task the step builds, when it is one of a plan's.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<TaskId>,
        /// The sessions whose voice opens inside the row.
        sessions: Vec<SessionId>,
        /// What those sessions cost so far: `$2.33`, or `4.10M tokens, no price`. Absent when they
        /// used nothing, and for who may not see prices.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ended_at: Option<Timestamp>,
        /// The end of a failed command's output.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        /// What a reviewer of this step found.
        findings: Vec<FindingView>,
        /// Its visits, once the run had to come back. Only the row of the last one has it, and none
        /// inside another row, so a screen paints whatever it finds here.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sign: Option<VisitsSign>,
        /// What happened since the run was here before, oldest first: its earlier visits, and what
        /// ran because of them. None of it has another row, and none holds rows of its own. Empty
        /// when a person acted in between.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        inside: Vec<ThreadEntry>,
        /// Whether a later visit has a row of its own, because a person acted in between.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        over: bool,
    },
    /// A person's words to an agent.
    Message {
        session: SessionId,
        to: String,
        by: String,
        text: String,
        interrupts: bool,
        /// The key its sender gave it. Only they read it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idempotency_key: Option<String>,
    },
    /// A plan and the state of its tasks.
    Plan {
        /// The step that wrote it, or the one that builds it once it does.
        node: NodePath,
        /// What `run.plan` opens.
        document: Digest,
        round: u32,
        standing: PlanStanding,
        /// The gate that shows it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<DecisionId>,
        /// `3 tasks · 2 choices`, `2 of 3 tasks done, 1 failed`, `round 2 · 1 task changed`. A
        /// screen with signs counts `tasks` instead.
        headline: String,
        summary: String,
        tasks: Vec<ThreadTask>,
        choices: Vec<PlanChoice>,
    },
    /// The run's own checks over one commit: its invariants and the plan's proofs, run again from
    /// a clean copy.
    Checks {
        commit: String,
        /// The ones that are steps of a workflow, whose stops lead here.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        nodes: Vec<NodePath>,
        /// `tests` when the invariants name it, else `Checks`.
        label: String,
        state: ChecksState,
        passed: usize,
        failed: usize,
        visit: u32,
        failures: Vec<CheckFailure>,
        /// As the ones of [`Step`](Self::Step).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sign: Option<VisitsSign>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        inside: Vec<ThreadEntry>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        over: bool,
    },
    /// A decision of the run: what it asks, and what came of it.
    Decision {
        decision: DecisionId,
        decision_kind: DecisionKind,
        node: NodePath,
        question: String,
        /// `3 tasks, and 2 choices it made for you.`
        detail: String,
        /// What deserves a look before an answer: `1 task has no proof.` Absent when nothing does.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        caution: Option<String>,
        state: DecisionState,
    },
    /// What the run changed against its base.
    Changes {
        /// The gate that shows the change. Absent at the end of a run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<DecisionId>,
        base: String,
        head: String,
        files: Vec<ChangedFile>,
    },
    /// Something that happened to the run itself: a stop, a grant, a resume, a lost worker.
    Fact {
        text: String,
        /// Absent when it only tells something, with nothing won or lost.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mark: Option<Mark>,
    },
    /// How the run ended.
    Outcome {
        /// `Delivered`, `Finished without changes`, `Closed`.
        headline: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery: Option<DeliveryView>,
        took_ms: u64,
        /// What the run cost: `$26.45`, and by provider when more than one worked: `$26.45, Claude
        /// Code $16.75 and Antigravity $9.69`. Absent as in a step.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost: Option<String>,
        decisions_by_reader: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pull_request: Option<PullRequestView>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receipt: Option<Digest>,
    },
    /// A later run that follows this one.
    FollowedBy { run: RunId },
}

/// What does the work of a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StepDoes {
    Agent,
    Command,
    PullRequest,
}

/// How the visit of a row goes, or how it ended. Not
/// [`StepStanding`](yunta_domain::outline::StepStanding), which is how the run stands with the step
/// whatever visit is on the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VisitState {
    Running,
    /// A person must answer its agent, or say how to go on after its failure.
    Waiting {
        on: DecisionKind,
    },
    Done,
    /// It failed and nobody is asked.
    Failed,
    /// Something else ended it before its work was done.
    Stopped,
    /// It did its work, and a decision sent it back.
    SentBack,
    /// Its agent has the answer to what it asked, and the next visit goes on with it.
    Asked,
}

/// Where a plan stands in the life of its run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanStanding {
    Proposed,
    Building,
    Built,
    /// A later round took its place before it was built.
    Replaced,
}

/// How the run's own checks over a commit go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChecksState {
    Running,
    Passed,
    /// Some failed, and a person must say how to go on.
    Asking,
    /// Some failed and nobody is asked: the run takes care of them, or it is over.
    Failed,
}

/// One check that failed, with the end of what its command printed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckFailure {
    pub name: String,
    /// Absent when the command never ended by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub output: String,
}

/// How a decision of the run stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DecisionState {
    Open {
        /// The kind of the entry, so its state alone says which sign it has.
        on: DecisionKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deadline: Option<DecisionDeadline>,
    },
    Answered {
        /// The option taken, as a person reads it: `Approve plan`.
        answer: String,
        /// Who answered: `you signed`, `triage recommended it`, `given at the start`.
        by: String,
        /// What the person wrote with the answer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// The notes that went with the answer.
        notes: Vec<ThreadNote>,
    },
    /// The run ended while it was open.
    Closed,
}

/// When an open decision is due.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionDeadline {
    pub at: Timestamp,
    /// The option it takes by itself then: `Stop run`. Absent when it only says when an answer
    /// is due.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub takes: Option<String>,
}

/// A note that went with an answer, shown where the answer is. Not
/// [`NoteView`](crate::views::NoteView), which follows the note to the agent that owes it a reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ThreadNote {
    /// What the note is about: `src/retry.rs:8`, `task cap`, `the plan`.
    pub place: String,
    pub text: String,
}

/// One task of a plan, with how it goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ThreadTask {
    pub id: TaskId,
    pub title: String,
    pub paths: Vec<String>,
    pub state: TaskState,
    pub proof: TaskProof,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// What this round did to it: `changed`, `covers your note`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<String>,
    pub sessions: Vec<SessionId>,
}

/// How one task of a plan goes, in the thread and in [`TaskView`](crate::views::TaskView).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskState {
    /// Nobody builds its plan yet.
    Proposed,
    /// Its step builds the plan, and nobody works on it in this visit.
    Pending,
    Running,
    /// A person must answer its agent, or say how to go on after its failure.
    Waiting {
        on: DecisionKind,
    },
    /// The run stopped halfway through it.
    Stopped,
    Done,
    /// It failed and nobody is asked.
    Failed,
}

/// Who can take the reader's words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Addressee {
    pub to: AddresseeKind,
    /// `To overflow · builder`.
    pub label: String,
    /// What the empty box says: `Message builder…`, `What should change in the plan?`.
    pub prompt: String,
    /// What the person should know before writing: `From this run's branch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// A gate the pull request answers. What is said about a place goes there, so nothing can be
    /// quoted here.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub external: bool,
}

/// Where the reader's words go.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AddresseeKind {
    Decision {
        decision: DecisionId,
    },
    Session {
        session: SessionId,
    },
    /// Nobody is there yet: the words wait in the box until this step's agent starts.
    NextAgent {
        node: NodePath,
    },
    /// The words start another run that follows this one.
    NextRun {
        /// The run whose change it starts from and delivers as well. Absent when it starts from
        /// what the project's base has.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        includes: Option<RunId>,
    },
}

/// A plan a step of the run wrote, with what its proofs said before the work began.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunPlan {
    pub plan: TasksDocument,
    pub base_criteria: Vec<BaseCriterionView>,
    /// The files that prove the plan, by path.
    pub proof_files: BTreeMap<String, String>,
}

/// One file the run changed, with how much. Not [`FileChange`], which also holds its lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChangedFile {
    pub path: String,
    /// The path it had at the base, for a file that moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_path: Option<String>,
    pub added: usize,
    pub removed: usize,
}

/// What a run changed between its base and its head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunChanges {
    pub base: String,
    pub head: String,
    pub files: Vec<FileChange>,
    /// Why the files cannot be read. Absent when they could, also when nothing changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
}

/// One file of [`RunChanges`]. Its counts are of the whole change; its lines are there only for
/// the file the caller asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileChange {
    pub path: String,
    /// The path it had at the base, for a file that moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_path: Option<String>,
    pub added: usize,
    pub removed: usize,
    /// Empty for a file nobody asked for by its path, and for a binary one.
    pub lines: Vec<ChangedLine>,
    /// How many more lines of the file the change has, past the last one in `lines`. Zero for a
    /// file nobody asked for by its path.
    pub cut: usize,
}

/// One line of a change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChangedLine {
    pub kind: ChangedLineKind,
    /// Its number at the base. Absent for a line the run added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old: Option<usize>,
    /// Its number at the head. Absent for a line the run removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new: Option<usize>,
    pub text: String,
}

/// What the run did to a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChangedLineKind {
    Context,
    Added,
    Removed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_without_prices_says_no_cost() {
        let entry = |id: &str, body: serde_json::Value| serde_json::json!({ "id": id, "at": Timestamp::example(), "body": body });
        let step = |visit: u32, inside: serde_json::Value| {
            serde_json::json!({
                "kind": "step", "node": "plan", "visit": visit, "does": "agent", "label": "plan",
                "state": { "kind": "done" }, "summary": "3 tasks", "sessions": [], "cost": "$2.33",
                "findings": [], "inside": inside,
            })
        };
        let earlier = |id: &str| serde_json::json!([entry(id, step(1, serde_json::json!([])))]);
        let thread: RunThread = serde_json::from_value(serde_json::json!({
            "run": RunId::example(), "revision": 1, "outlook": Outlook::from("Nothing for you"),
            "moment": "Delivered", "addressees": [], "visits": [],
            "entries": [
                entry("plan", step(2, earlier("plan-first"))),
                entry("checks", serde_json::json!({
                    "kind": "checks", "commit": "a1b2c3d", "label": "tests", "state": "passed",
                    "passed": 2, "failed": 0, "visit": 1, "failures": [],
                    "inside": earlier("repair"),
                })),
                entry("end", serde_json::json!({
                    "kind": "outcome", "headline": "Delivered", "took_ms": 1,
                    "cost": "$26.45, Claude Code $16.75 and Antigravity $9.69",
                    "decisions_by_reader": 1,
                })),
            ],
        }))
        .unwrap();
        let hidden = thread.clone().without_prices();
        let wire = serde_json::to_string(&hidden).unwrap();
        assert!(!wire.contains("cost") && !wire.contains('$'), "{wire}");
        assert_eq!(hidden.every_row().count(), 5);
        assert_eq!(hidden.every_row().count(), thread.every_row().count());
    }
}
