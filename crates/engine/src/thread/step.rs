//! A row of the thread for the work of one agent or command in one visit of a step.
//!
//! A step with several reviewers has a row for each. A step that builds a plan has one for each
//! task, which the thread shows only while the task still says something its plan does not:
//! somebody works on it, waits, or could not finish it.

use std::collections::BTreeSet;

use yunta_domain::breakdown::counted;
use yunta_domain::document::{DocumentKind, RecommendationDocument};
use yunta_domain::event::{DecisionKind, Failure, RunStatus, SessionFailureCause};
use yunta_domain::fold::RunState;
use yunta_domain::id::{Digest, FindingId, NodePath, RunnerName, SessionId, TaskId, Timestamp};
use yunta_domain::outline::step_name;
use yunta_domain::plan::PlanDocument;
use yunta_domain::visits::{StepOutcome, StepVisit, VisitTarget, VisitsSign};
use yunta_protocol::thread::{StepDoes, ThreadEntryBody, VisitState};
use yunta_protocol::views::FindingView;

use super::plan::Followed;
use super::repeats::VisitTold;
use super::words::{self, Reads};
use super::{Place, Sources};
use crate::model_views::Worker;
use crate::outside;

/// Which part of the step the row is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Share {
    Whole,
    /// One of several reviewers of the same change.
    Reviewer(RunnerName),
    Task(TaskId),
}

impl Share {
    /// What the run visits when `node` does this part of its work. Reviewers share the visit of
    /// their step.
    pub(super) fn target(&self, node: &NodePath) -> VisitTarget {
        let node = node.clone();
        match self {
            Self::Whole | Self::Reviewer(_) => VisitTarget::Step { node },
            Self::Task(task) => VisitTarget::Task {
                node,
                task: task.clone(),
            },
        }
    }
}

/// The open question about the visit that a row is part of.
#[derive(Clone, Copy)]
pub(super) struct Question {
    pub(super) kind: DecisionKind,
    /// Whether it tells why the work of this row failed, and not of another one of its step.
    pub(super) tells_why: bool,
}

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
    /// The visit of its step.
    pub(super) visit: u32,
    pub(super) target: VisitTarget,
    /// Which visit to `target` it is.
    pub(super) nth: usize,
    pub(super) does: StepDoes,
    pub(super) share: Share,
    pub(super) by: Option<Worker>,
    pub(super) sessions: Vec<SessionId>,
    pub(super) documents: Vec<(DocumentKind, Digest)>,
    pub(super) findings: Vec<FindingId>,
    /// Who wrote the notes its agent answered, one for each.
    pub(super) answered: Vec<String>,
    /// The notes among those it says it followed.
    pub(super) followed: Vec<Followed>,
    pub(super) pull_request: Option<u64>,
    pub(super) end: Option<(Timestamp, End)>,
    pub(super) asked: Option<String>,
    /// When its last session closed.
    pub(super) closed: Option<Timestamp>,
    /// What its last session was turned down for, when that ended it.
    pub(super) lost: Option<SessionFailureCause>,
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

    /// The plan says how a task that needs nobody goes.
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
            let how = match (self.asked.take(), self.lost.take()) {
                (Some(asked), _) => End::Asked(asked),
                (None, Some(cause)) => End::Failed(Failure::Session { cause }),
                (None, None) => End::Cut,
            };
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

    /// Who asks something, in the middle of a sentence.
    pub(super) fn asks_as(&self) -> String {
        let step = outside::named(&step_name(&self.node));
        match &self.share {
            Share::Whole => step,
            Share::Reviewer(role) => format!("{role} of {step}"),
            Share::Task(task) => outside::named(task.as_str()),
        }
    }

    /// Whom a person writes to: `overflow · builder`.
    pub(super) fn addressee(&self) -> String {
        let label = self.label();
        match &self.by {
            Some(Worker { role, .. }) if !label.ends_with(role.as_str()) => {
                format!("{label} · {role}")
            }
            _ => label,
        }
    }

    /// What the thread groups it by.
    pub(super) fn told(&self, run: &RunState) -> VisitTold {
        let visit = self.visits(run).last();
        VisitTold {
            target: self.target.clone(),
            reviewer: match &self.share {
                Share::Reviewer(role) => Some(role.clone()),
                Share::Whole | Share::Task(_) => None,
            },
            reason: visit.and_then(|visit| visit.reason.clone()),
        }
    }

    /// Whether its task had a later visit, which has no row of its own when it passes.
    pub(super) fn gave_way(&self, run: &RunState) -> bool {
        matches!(self.share, Share::Task(_)) && run.visits.of(&self.target).len() > self.nth
    }

    /// Those up to the one it tells.
    fn visits<'a>(&self, run: &'a RunState) -> &'a [StepVisit] {
        let visits = run.visits.of(&self.target);
        visits.get(..self.nth).unwrap_or(visits)
    }

    fn state(&self, run: &RunState, question: Option<Question>) -> VisitState {
        match &self.end {
            Some((_, End::Done)) if self.was_sent_back(run) => VisitState::SentBack,
            Some((_, End::Done)) => VisitState::Done,
            Some((_, End::Asked(_))) => VisitState::Asked,
            Some((_, End::Cut)) => VisitState::Stopped,
            Some((_, End::Failed(_) | End::NotPassed)) => match question {
                Some(Question { kind: on, .. }) => VisitState::Waiting { on },
                None => VisitState::Failed,
            },
            None if run.status.is_final() => VisitState::Stopped,
            None => match self.asks(run) {
                Some(on) => VisitState::Waiting { on },
                None if run.status == RunStatus::Stopped => VisitState::Stopped,
                None if self.asked.is_some() => VisitState::Asked,
                None if self.waits_for_the_answer_to_another(run) => VisitState::Stopped,
                None => VisitState::Running,
            },
        }
    }

    fn was_sent_back(&self, run: &RunState) -> bool {
        let end = self.visits(run).last().and_then(|visit| visit.end.as_ref());
        end.is_some_and(|end| end.how == StepOutcome::SentBack)
    }

    /// What its agent waits for.
    fn asks(&self, run: &RunState) -> Option<DecisionKind> {
        let mut sessions = self.sessions.iter();
        let decision = sessions.find_map(|session| run.parked_sessions.get(session))?;
        Some(run.open_decisions.get(decision)?.kind)
    }

    /// Its agent stopped before its review was done, while another reviewer of its step asks
    /// somebody. The step makes both reviews with the answer.
    fn waits_for_the_answer_to_another(&self, run: &RunState) -> bool {
        let stopped = self.closed.is_some() && self.asked.is_none();
        run.status == RunStatus::Waiting && matches!(self.share, Share::Reviewer(_)) && stopped
    }

    pub(super) fn entry(
        &self,
        run: &RunState,
        findings: &[FindingView],
        question: Option<Question>,
        from: &Sources<'_>,
        reads: Reads<'_>,
    ) -> ThreadEntryBody {
        let state = self.state(run, question);
        let found: Vec<FindingView> = findings
            .iter()
            .filter(|finding| self.findings.iter().any(|id| id.as_str() == finding.id))
            .cloned()
            .collect();
        let summary = self.summary(run, state, &found, from, reads);
        let is_unfinished = !matches!(self.end, Some((_, End::Done | End::Asked(_) | End::Cut)));
        let says_who = self.by.is_some() && !summary.is_empty();
        let is_told = question.is_some_and(|question| question.tells_why);
        let why = (is_unfinished && says_who && !is_told).then(|| summary.clone());
        ThreadEntryBody::Step {
            node: self.node.clone(),
            visit: self.visit,
            does: self.does,
            label: self.label(),
            by: self.by.as_ref().map(Worker::to_string),
            model_changed: (self.by.as_ref()).is_some_and(|worker| worker.figure.is_relayed()),
            state,
            summary,
            why,
            task: match &self.share {
                Share::Task(task) => Some(task.clone()),
                _ => None,
            },
            sessions: self.sessions.clone(),
            cost: None,
            ended_at: self.end.as_ref().map(|(at, _)| *at),
            output: self.output(from),
            findings: found,
            sign: VisitsSign::of(&self.target, self.visits(run)),
            inside: Vec::new(),
            over: false,
        }
    }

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

    fn summary(
        &self,
        run: &RunState,
        state: VisitState,
        found: &[FindingView],
        from: &Sources<'_>,
        reads: Reads<'_>,
    ) -> String {
        match (&self.end, state) {
            (Some((_, End::Failed(failure))), _) => self.why_it_failed(failure, from),
            (Some((_, End::NotPassed)), _) => "Its checks do not pass".to_owned(),
            (Some((_, End::Done)), _) => self.outcome(found, from, reads),
            (Some((_, End::Asked(asked))), _) => from.clean(asked),
            // The step starts again with the answer once its other agents stop.
            (None, VisitState::Asked) => {
                "It has its answer and goes on with the rest of its step".to_owned()
            }
            (None, VisitState::Stopped) if self.waits_for_the_answer_to_another(run) => {
                match &self.lost {
                    Some(cause) => format!(
                        "{} · it starts again with the answer",
                        from.clean(&words::session_failure(cause, from.remote))
                    ),
                    None => "It starts again with the answer".to_owned(),
                }
            }
            (Some((_, End::Cut)) | None, _) => String::new(),
        }
    }

    fn why_it_failed(&self, failure: &Failure, from: &Sources<'_>) -> String {
        from.clean(&words::failure(failure, from.remote, from.prices))
    }

    fn outcome(&self, found: &[FindingView], from: &Sources<'_>, reads: Reads<'_>) -> String {
        if let Some(number) = self.pull_request {
            return format!("Opened pull request #{number}");
        }
        if self.does == StepDoes::Command {
            return "exit 0".to_owned();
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
            _ => return format!("Answered {}", counted(self.answered.len(), "note", "notes")),
        };
        match self.answered.len() {
            1 => format!("Answered {whose} note"),
            n => format!("Answered {whose} {}", counted(n, "note", "notes")),
        }
    }
}

fn document(kind: DocumentKind, digest: &Digest, from: &Sources<'_>) -> Option<String> {
    match kind {
        DocumentKind::Tasks => {
            let plan: PlanDocument = from.document(digest)?;
            Some(super::plan::proofs(&plan, None))
        }
        DocumentKind::Spec => {
            let spec: yunta_domain::document::SpecDocument = from.document(digest)?;
            Some(format!(
                "Proofs for {}",
                counted(spec.tasks.len(), "step", "steps")
            ))
        }
        DocumentKind::Questions => {
            let asked: yunta_domain::document::QuestionsDocument = from.document(digest)?;
            Some(format!(
                "Asked {}",
                counted(asked.questions.len(), "question", "questions")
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
