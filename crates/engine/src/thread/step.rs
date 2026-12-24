//! A row of the thread for the work of one agent or command in one visit of a step.
//!
//! A step with several reviewers has a row for each. A step that builds a plan has one for each
//! task, which the thread shows only while the task still says something its plan does not:
//! somebody works on it, waits, or could not finish it.

use std::collections::BTreeSet;

use yunta_domain::document::{DocumentKind, Part, RecommendationDocument, TasksDocument};
use yunta_domain::event::{Failure, RunStatus};
use yunta_domain::fold::RunState;
use yunta_domain::id::{Digest, FindingId, NodePath, RunnerName, SessionId, TaskId, Timestamp};
use yunta_domain::outline::step_name;
use yunta_protocol::thread::{StepDoes, StepState, ThreadEntryBody};
use yunta_protocol::views::FindingView;

use super::words::{self, Reads};
use super::{Place, Sources};

/// Which part of the step the row is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Share {
    Whole,
    /// One of several reviewers of the same change.
    Reviewer(RunnerName),
    Task(TaskId),
}

/// How the work ended.
pub(super) enum End {
    Done,
    Failed(Failure),
    /// A task of a plan that did not pass, before anybody says why.
    NotPassed,
    /// It asked somebody, and another visit goes on with the answer.
    Asked(String),
    /// Something else ended it before its work was done: a stop, or another task that failed.
    Cut,
}

pub(super) struct Work {
    pub(super) place: Place,
    pub(super) at: Timestamp,
    pub(super) node: NodePath,
    pub(super) visit: u32,
    /// Which try this is since the step last did its work.
    pub(super) attempt: u32,
    pub(super) does: StepDoes,
    pub(super) share: Share,
    /// Who does it, and the model it runs on: `builder`, `opus`.
    pub(super) by: Option<(String, String)>,
    pub(super) sessions: Vec<SessionId>,
    pub(super) documents: Vec<(DocumentKind, Digest)>,
    pub(super) findings: Vec<FindingId>,
    /// Who wrote the notes its agent answered, one for each.
    pub(super) answered: Vec<String>,
    /// The notes among those it says it followed, with who wrote each and what it is about.
    pub(super) followed: Vec<(String, Part)>,
    /// The pull request it opened.
    pub(super) pull_request: Option<u64>,
    pub(super) end: Option<(Timestamp, End)>,
    /// What it asked last, in a few words.
    pub(super) asked: Option<String>,
    /// When its last session closed.
    pub(super) closed: Option<Timestamp>,
    /// It failed and tries again by itself.
    pub(super) tries_again: bool,
}

impl Work {
    pub(super) fn id(&self) -> String {
        let (node, visit) = (&self.node, self.visit);
        match &self.share {
            Share::Whole => format!("step:{node}:{visit}"),
            Share::Reviewer(role) => format!("step:{node}:{visit}:{role}"),
            Share::Task(task) => format!("step:{node}:{visit}:{task}"),
        }
    }

    /// Whether the thread shows it. The plan says how a task that needs nobody goes.
    pub(super) fn shows(&self) -> bool {
        !matches!(
            (&self.share, &self.end),
            (
                Share::Task(_),
                Some((_, End::Done | End::Asked(_) | End::Cut))
            )
        )
    }

    /// The step starts again, so this visit is over whether or not it did its work.
    pub(super) fn gives_way(&mut self, at: Timestamp) {
        if self.end.is_none() {
            let how = self.asked.take().map_or(End::Cut, End::Asked);
            self.end = Some((self.closed.unwrap_or(at), how));
        }
    }

    pub(super) fn label(&self) -> String {
        match &self.share {
            Share::Whole => step_name(&self.node),
            Share::Reviewer(role) => format!("{} · {role}", step_name(&self.node)),
            Share::Task(task) => task.to_string(),
        }
    }

    /// Whom a person writes to: `overflow · builder`.
    pub(super) fn addressee(&self) -> String {
        let label = self.label();
        match &self.by {
            Some((runner, _)) if !label.ends_with(runner.as_str()) => format!("{label} · {runner}"),
            _ => label,
        }
    }

    pub(super) fn by(&self) -> Option<String> {
        self.by
            .as_ref()
            .map(|(runner, model)| format!("{runner} · {model}"))
    }

    pub(super) fn state(&self, run: &RunState) -> StepState {
        match &self.end {
            Some((_, End::Done | End::Asked(_))) => StepState::Done,
            Some((_, End::Cut)) => StepState::Stopped,
            Some(_) if self.tries_again && !run.status.is_final() => StepState::Waiting,
            Some(_) => StepState::Failed,
            None if run.status.is_final() => StepState::Stopped,
            None if self.waits_for_its_answer(run) => StepState::Waiting,
            None if run.status == RunStatus::Stopped => StepState::Stopped,
            None if self.has_its_answer(run) => StepState::Waiting,
            None => StepState::Working,
        }
    }

    fn waits_for_its_answer(&self, run: &RunState) -> bool {
        let mut sessions = self.sessions.iter();
        sessions.any(|session| run.parked_sessions.contains_key(session))
    }

    /// Somebody answered it, and the step has not started again with the answer: that comes when
    /// its other agents stop.
    fn has_its_answer(&self, run: &RunState) -> bool {
        self.end.is_none() && self.asked.is_some() && !self.waits_for_its_answer(run)
    }

    pub(super) fn entry(
        &self,
        run: &RunState,
        findings: &[FindingView],
        from: &Sources<'_>,
        reads: Reads<'_>,
    ) -> ThreadEntryBody {
        let state = self.state(run);
        let found: Vec<FindingView> = findings
            .iter()
            .filter(|finding| self.findings.iter().any(|id| id.as_str() == finding.id))
            .cloned()
            .collect();
        ThreadEntryBody::Step {
            node: self.node.clone(),
            visit: self.visit,
            does: self.does,
            label: self.label(),
            by: self.by(),
            state,
            summary: if state == StepState::Waiting && self.has_its_answer(run) {
                "It has its answer and goes on with the rest of its step".to_owned()
            } else {
                self.summary(state, &found, from, reads)
            },
            task: match &self.share {
                Share::Task(task) => Some(task.clone()),
                _ => None,
            },
            sessions: self.sessions.clone(),
            ended_at: self.end.as_ref().map(|(at, _)| *at),
            output: self.output(from),
            findings: found,
        }
    }

    /// The people a sentence of the row names.
    pub(super) fn people(&self) -> impl Iterator<Item = &str> {
        self.answered.iter().map(String::as_str)
    }

    fn output(&self, from: &Sources<'_>) -> Option<String> {
        match &self.end {
            Some((
                _,
                End::Failed(Failure::Command {
                    output: Some(digest),
                    ..
                }),
            )) => from.output(digest),
            _ => None,
        }
    }

    /// What came of it, from facts before words.
    fn summary(
        &self,
        state: StepState,
        found: &[FindingView],
        from: &Sources<'_>,
        reads: Reads<'_>,
    ) -> String {
        match (&self.end, state) {
            (Some((_, End::Failed(failure))), StepState::Waiting) => {
                format!(
                    "{} · it tries again by itself",
                    from.clean(&words::failure(failure, self.attempt, from.remote))
                )
            }
            (Some((_, End::Failed(failure))), _) => {
                from.clean(&words::failure(failure, self.attempt, from.remote))
            }
            (Some((_, End::NotPassed)), _) => "Its checks do not pass".to_owned(),
            (Some((_, End::Done)), _) => self.outcome(found, from, reads),
            (Some((_, End::Asked(asked))), _) => from.clean(asked),
            (Some((_, End::Cut)) | None, _) => String::new(),
        }
    }

    fn outcome(&self, found: &[FindingView], from: &Sources<'_>, reads: Reads<'_>) -> String {
        if let Some(number) = self.pull_request {
            return format!("Opened pull request #{number}");
        }
        if self.does == StepDoes::Command {
            return match self.attempt {
                1 => "exit 0".to_owned(),
                attempt => format!("exit 0 · attempt {attempt}"),
            };
        }
        if !self.answered.is_empty() {
            return self.notes_answered(reads);
        }
        let reviews = matches!(self.share, Share::Reviewer(_))
            || !found.is_empty()
            || self.wrote(DocumentKind::Findings).is_some();
        if reviews {
            return words::findings(found.iter().map(|finding| finding.severity));
        }
        self.documents
            .iter()
            .rev()
            .find_map(|(kind, digest)| from.clean_some(document(*kind, digest, from)))
            .or_else(|| {
                let said = (from.last_words)(self.sessions.last()?)?;
                Some(from.clean(&words::first_sentence(&said)))
            })
            .unwrap_or_default()
    }

    fn wrote(&self, kind: DocumentKind) -> Option<&Digest> {
        self.documents
            .iter()
            .rev()
            .find_map(|(wrote, digest)| (*wrote == kind).then_some(digest))
    }

    fn notes_answered(&self, reads: Reads<'_>) -> String {
        let authors: BTreeSet<&str> = self.people().collect();
        let whose = match authors.iter().collect::<Vec<_>>().as_slice() {
            [one] => reads.whose(one),
            _ => return format!("Answered {}", words::count(self.answered.len(), "note")),
        };
        match self.answered.len() {
            1 => format!("Answered {whose} note"),
            n => format!("Answered {whose} {n} notes"),
        }
    }
}

/// What a document an agent delivered says, when it says it in fewer words than the agent.
fn document(kind: DocumentKind, digest: &Digest, from: &Sources<'_>) -> Option<String> {
    match kind {
        DocumentKind::Tasks => {
            let plan: TasksDocument = from.document(digest)?;
            Some(super::plan::proofs(&plan, None))
        }
        DocumentKind::Spec => {
            let spec: yunta_domain::document::SpecDocument = from.document(digest)?;
            Some(format!(
                "Proofs for {}",
                words::count(spec.tasks.len(), "task")
            ))
        }
        DocumentKind::Questions => {
            let asked: yunta_domain::document::QuestionsDocument = from.document(digest)?;
            Some(format!(
                "Asked {}",
                words::count(asked.questions.len(), "question")
            ))
        }
        DocumentKind::Recommendation => {
            let recommended: RecommendationDocument = from.document(digest)?;
            let options: Vec<&str> = recommended
                .gates
                .values()
                .map(|gate| gate.option.as_str())
                .collect();
            let why = recommended.gates.values().next_back()?;
            Some(format!(
                "Recommends {}: {}",
                options.join(" and "),
                words::first_sentence(&why.why)
            ))
        }
        DocumentKind::Findings | DocumentKind::Text => None,
    }
}
