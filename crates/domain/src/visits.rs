//! The visits of a run: each time it entered a step, a task of a plan or a delivery check, what
//! brought it there and how it ended.
//!
//! [`Visits`] is part of the state of the run and `fold` moves it, so whoever shows, counts or
//! limits visits reads the same ones. A screen never folds the log to count them.
//!
//! A screen paints them only once the run had to come back: [`Visits::sign`] is `None` until a
//! visit is a return, which means that the one before it failed or that a decision sent the work
//! back. A step that runs again because an earlier one did, one that goes on with the answer to its
//! question and one that a stop cut add to the number and show no sign by themselves. So one loop of
//! two steps shows one sign, at the step that made the run come back.
//!
//! The number is the total of the log, the one the visits limit counts, and what came of the visits
//! is inside it. The rejected alternative, a second number for the failures in a row, made the same
//! step read `attempt 4` on one screen and `visit 6` on another.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_with::serde_as;

use crate::event::{
    ActorKind, CriterionJudgment, CriterionPhase, CriterionVerdict, DecisionResolutionHow, Event,
    EventBody, Failure,
};
use crate::grant::grouped;
use crate::id::{DecisionId, NodePath, OptionId, Seq, SessionId, TaskId, Timestamp};
use crate::mark::{Answerer, Mark, Marked};
use crate::outline::{enumeration, step_name};

/// The steps [`Visits::by_step`] names, the others counting as one, so that it stays in one line.
const STEPS_NAMED: usize = 4;

/// What the run visits.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VisitTarget {
    Step {
        node: NodePath,
    },
    /// A task of the plan that `node` builds.
    Task {
        node: NodePath,
        task: TaskId,
    },
    /// A check the workflow declares for every delivery, which the route has as a stop.
    Check {
        node: NodePath,
    },
    /// All the checks of a delivery at once, which the thread has as a row. `at` is the step the
    /// delivery is judged for, or [`NodePath::delivery`] at the end of the run.
    Checks {
        at: NodePath,
    },
}

impl VisitTarget {
    fn step(node: &NodePath) -> Self {
        Self::Step { node: node.clone() }
    }

    fn task(node: &NodePath, task: &TaskId) -> Self {
        Self::Task {
            node: node.clone(),
            task: task.clone(),
        }
    }

    /// All the checks of the delivery judged at `delivery_point`.
    #[must_use]
    pub fn checks_at(delivery_point: &str) -> Self {
        Self::Checks {
            at: path_of_point(delivery_point),
        }
    }

    /// The step it is, or the one it is part of.
    #[must_use]
    pub fn node(&self) -> &NodePath {
        match self {
            Self::Step { node } | Self::Task { node, .. } | Self::Check { node } => node,
            Self::Checks { at } => at,
        }
    }

    /// What a visit to it says once it went well.
    const fn done(&self) -> &'static str {
        match self {
            Self::Step { .. } | Self::Task { .. } => "done",
            Self::Check { .. } | Self::Checks { .. } => "passed",
        }
    }
}

/// One time the run entered a step. Not one of the tries that `attempts:` allows inside a visit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StepVisit {
    /// Counted from 1.
    pub number: u32,
    /// What brought the run here. Absent when it was the step's turn in the workflow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<VisitReason>,
    pub started: LogPoint,
    /// Absent while the step works or waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<VisitEnd>,
}

/// An event of the log and its time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LogPoint {
    pub seq: Seq,
    pub at: Timestamp,
}

impl LogPoint {
    #[must_use]
    pub const fn of(event: &Event) -> Self {
        Self {
            seq: event.seq,
            at: event.at,
        }
    }
}

/// What brought the run to a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VisitReason {
    /// A decision at `from` sent the work back.
    SentBack { from: NodePath, option: OptionId },
    /// `from` failed, and its route leads here.
    Routed { from: NodePath },
    /// The visit before failed and the step runs again.
    TriedAgain { by: Retrier },
    /// A person answered what the step asked.
    Answered,
    /// The run had stopped halfway through the step.
    Resumed,
    /// `step` ran since the visit before, and this one follows it.
    After { step: NodePath },
}

/// Who had a step that failed run again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Retrier {
    Engine,
    Person,
}

impl From<ActorKind> for Retrier {
    fn from(kind: ActorKind) -> Self {
        match kind {
            ActorKind::Person | ActorKind::Bridge => Self::Person,
            ActorKind::Agent | ActorKind::Schedule | ActorKind::Engine | ActorKind::System => {
                Self::Engine
            }
        }
    }
}

impl From<DecisionResolutionHow> for Retrier {
    fn from(how: DecisionResolutionHow) -> Self {
        match how {
            DecisionResolutionHow::Person => Self::Person,
            DecisionResolutionHow::Recommendation
            | DecisionResolutionHow::Fit
            | DecisionResolutionHow::Start
            | DecisionResolutionHow::Forge
            | DecisionResolutionHow::Rule
            | DecisionResolutionHow::Expiry => Self::Engine,
        }
    }
}

impl VisitReason {
    /// `after check failed`, `sent back from approve-plan`.
    #[must_use]
    pub fn said(&self) -> String {
        match self {
            Self::SentBack { from, .. } => format!("sent back from {}", step_name(from)),
            Self::Routed { from } => format!("after {} failed", step_name(from)),
            Self::TriedAgain {
                by: Retrier::Engine,
            } => "tried again".to_owned(),
            Self::TriedAgain {
                by: Retrier::Person,
            } => "tried again by a person".to_owned(),
            Self::Answered => "with an answer".to_owned(),
            Self::Resumed => "the run resumed".to_owned(),
            Self::After { step } => format!("after {}", step_name(step)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VisitEnd {
    pub how: StepOutcome,
    pub at: LogPoint,
}

/// How a visit ended. Not how the step stands, which goes on after it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepOutcome {
    Done,
    Failed {
        failure: Failure,
    },
    /// It did its work, and a decision sent it back.
    SentBack,
    /// Its agent asked a person, and the next visit has the answer.
    Asked,
    /// Something else ended it before its work was done: a stop, or another task that failed.
    Stopped,
}

impl StepOutcome {
    /// What it failed with, if it did.
    const fn failure(&self) -> Option<&Failure> {
        match self {
            Self::Failed { failure } => Some(failure),
            Self::Done | Self::SentBack | Self::Asked | Self::Stopped => None,
        }
    }
}

impl StepVisit {
    /// What it failed with, if it ended like that.
    pub(crate) fn failure(&self) -> Option<&Failure> {
        self.end.as_ref().and_then(|end| end.how.failure())
    }

    fn failed(&self) -> bool {
        self.failure().is_some()
    }

    /// How the visit to `target` ended, in a word: `failed`. `now` is how the step stands, for the
    /// visit that goes on. Everybody reads the same word, so one that waits does not say who must
    /// answer.
    #[must_use]
    pub fn went(&self, target: &VisitTarget, now: Mark) -> &'static str {
        let ended = self.end.as_ref();
        let goes_on = Answerer::Unknown.word(now);
        ended.map_or(goes_on, |end| word(end.how.mark(), target))
    }

    /// What else there is to say of it, each in a few words: `exit 1`, `after fix`.
    #[must_use]
    pub fn more(&self) -> Vec<String> {
        let exit = match self.failure() {
            Some(Failure::Command {
                exit_code: Some(code),
                ..
            }) => Some(format!("exit {code}")),
            _ => None,
        };
        let why = self.reason.as_ref().map(VisitReason::said);
        exit.into_iter().chain(why).collect()
    }
}

/// What a visit to `target` that ended like this says.
const fn word(mark: Mark, target: &VisitTarget) -> &'static str {
    match mark {
        Mark::Done => target.done(),
        _ => mark.word(),
    }
}

/// `1st`, `2nd`, `11th`, `22nd`.
#[must_use]
pub fn ordinal(n: u32) -> String {
    let ending = match (n % 10, n % 100) {
        (1..=3, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{ending}")
}

/// `2nd visit`, said after the name of what is visited again. Absent the first time, when it says
/// nothing.
#[must_use]
pub fn visited_again(visit: u32) -> Option<String> {
    (visit > 1).then(|| format!("{} visit", ordinal(visit)))
}

/// `Visited 4 times`, or `Visit 4` while the last one goes on.
#[must_use]
pub fn visited(total: u32, goes_on: bool) -> String {
    match (goes_on, total) {
        (true, _) => format!("Visit {total}"),
        (false, 1) => "Visited once".to_owned(),
        (false, _) => format!("Visited {total} times"),
    }
}

/// `once`, `twice`, `3 times`.
fn times(n: u32) -> String {
    match n {
        1 => "once".to_owned(),
        2 => "twice".to_owned(),
        _ => format!("{n} times"),
    }
}

/// What a screen paints beside the name of what the run had to come back to. Where it is absent the
/// run did not have to, so no screen decides it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VisitsSign {
    /// All the visits, also those that are no return.
    pub total: u32,
    /// As [`visited`] says it.
    pub title: String,
    /// One for each way the visits ended, in the order in which each first happened.
    pub parts: Vec<VisitPart>,
}

/// The visits that ended the same way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VisitPart {
    pub mark: Mark,
    pub count: u32,
    /// `failed 3 times`, `then done`.
    pub said: String,
}

impl VisitsSign {
    /// The sign of the first `visits` to `target`, `None` while none of them is a return.
    #[must_use]
    pub fn of(target: &VisitTarget, visits: &[StepVisit]) -> Option<Self> {
        returns(visits).next()?;
        let total = u32::try_from(visits.len()).unwrap_or(u32::MAX);
        let ended = visits.iter().map_while(|visit| visit.end.as_ref());
        let ended: Vec<Mark> = ended.map(|end| end.how.mark()).collect();
        let goes_on = visits.last().is_some_and(|last| last.end.is_none());
        let mut ways: Vec<(Mark, u32)> = Vec::new();
        for mark in &ended {
            match ways.iter_mut().find(|(way, _)| way == mark) {
                Some((_, count)) => *count = count.saturating_add(1),
                None => ways.push((*mark, 1)),
            }
        }
        let last = ways.len().saturating_sub(1);
        // `then` is for the way that came after all the others, however many visits it took.
        let comes_last = ways.last().is_some_and(|(way, count)| {
            let since = ended.iter().rev().take_while(|mark| *mark == way).count();
            u32::try_from(since) == Ok(*count)
        });
        let parts = ways.iter().enumerate().map(|(nth, (mark, count))| {
            let word = word(*mark, target);
            let said = match (nth == last, goes_on, ways.len()) {
                (false, _, _) => format!("{word} {}", times(*count)),
                (true, true, _) => format!("{word} {} before", times(*count)),
                (true, false, 1) if *count == 2 => format!("{word} both times"),
                (true, false, 1) => format!("{word} every time"),
                (true, false, _) if comes_last && *count == 1 => format!("then {word}"),
                (true, false, _) if comes_last => format!("then {word} {}", times(*count)),
                (true, false, _) => format!("{word} {}", times(*count)),
            };
            VisitPart {
                mark: *mark,
                count: *count,
                said,
            }
        });
        Some(Self {
            total,
            title: visited(total, goes_on),
            parts: parts.collect(),
        })
    }

    /// `Visited 4 times: failed 3 times, then done`.
    #[must_use]
    pub fn sentence(&self) -> String {
        let parts: Vec<&str> = self.parts.iter().map(|part| part.said.as_str()).collect();
        format!("{}: {}", self.title, parts.join(", "))
    }

    /// The sentence behind other words of the same line: `done · visited 4 times: failed 3 times,
    /// then done`.
    #[must_use]
    pub fn clause(&self) -> String {
        let mut clause = self.sentence();
        if let Some(first) = clause.get_mut(..1) {
            first.make_ascii_lowercase();
        }
        clause
    }

    /// `It has failed 4 times.`, said where somebody decides about its last failure. `None` for the
    /// first one, which a count says nothing of.
    #[must_use]
    pub fn failed_again(&self) -> Option<String> {
        let failed = self.parts.iter().find(|part| part.mark == Mark::Failed)?;
        (failed.count > 1).then(|| format!("It has failed {}.", times(failed.count)))
    }
}

/// Why the run had to come back.
enum Return {
    AfterFailure,
    SentBack,
}

/// The visits that are a return, each with the one before it and what makes it a return.
fn returns(visits: &[StepVisit]) -> impl Iterator<Item = (&StepVisit, &StepVisit, Return)> {
    let again = visits.iter().zip(visits.iter().skip(1));
    again.filter_map(|(before, visit)| {
        let how = match &visit.reason {
            _ if before.failed() => Return::AfterFailure,
            Some(VisitReason::SentBack { .. }) => Return::SentBack,
            _ => return None,
        };
        Some((before, visit, how))
    })
}

/// How many times a run had to come back to a step or to a delivery check. Not in it are the tasks
/// of a plan, because the step that builds them already counts, and the steps that came again with
/// the workflow they are part of, because the call does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RepeatVisits {
    pub after_failure: u32,
    pub sent_back: u32,
}

impl RepeatVisits {
    #[must_use]
    pub const fn total(self) -> u32 {
        self.after_failure.saturating_add(self.sent_back)
    }

    /// `30: 25 after a failure, 5 sent back`. One part alone is the total: `3 after a failure`.
    #[must_use]
    pub fn said(self) -> String {
        let after_failure = format!("{} after a failure", grouped(self.after_failure.into()));
        let sent_back = format!("{} sent back", grouped(self.sent_back.into()));
        match (self.after_failure, self.sent_back) {
            (0, 0) => "0".to_owned(),
            (_, 0) => after_failure,
            (0, _) => sent_back,
            _ => format!(
                "{}: {after_failure}, {sent_back}",
                grouped(self.total().into())
            ),
        }
    }

    /// Whether `event` can raise them. A return is known as soon as its visit starts, so whoever
    /// keeps the count of a run has nothing to do for any other event.
    #[must_use]
    pub const fn may_rise_with(event: &EventBody) -> bool {
        matches!(
            event,
            EventBody::NodeStarted { .. } | EventBody::DeliveryJudged { .. }
        )
    }
}

/// Every visit of a run so far, by what it visited.
#[serde_as]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Visits {
    #[serde_as(as = "Vec<(_, _)>")]
    made: BTreeMap<VisitTarget, Vec<StepVisit>>,
    /// What brings the run to each of these the next time, once something settles it.
    #[serde_as(as = "Vec<(_, _)>")]
    coming: BTreeMap<VisitTarget, VisitReason>,
    /// What each agent works on, while its step is under way.
    agents: BTreeMap<SessionId, VisitTarget>,
    /// Whose agent waits for the answer to each of these decisions.
    askers: BTreeMap<DecisionId, Asker>,
    /// What each check of a task said of its work, in the visit its step is in.
    #[serde_as(as = "Vec<(_, _)>")]
    task_checks: BTreeMap<VisitTarget, BTreeMap<String, bool>>,
    /// Where each delivery check was judged last.
    judged: BTreeMap<NodePath, Judged>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Asker {
    works_on: VisitTarget,
    /// Whether its step starts again with the answer. Not for a question about one task of a plan,
    /// while which the others go on: its own agent goes on with the answer in the same visit.
    holds_the_step: bool,
}

impl Asker {
    /// Whether `step` waits with it.
    fn holds(&self, step: &NodePath) -> bool {
        self.holds_the_step && self.works_on.node() == step
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Judged {
    commit: String,
    at: NodePath,
}

/// What a screen, an agent and Health read.
impl Visits {
    #[must_use]
    pub fn of(&self, target: &VisitTarget) -> &[StepVisit] {
        self.made.get(target).map_or(&[], Vec::as_slice)
    }

    /// The visits of a step, or of the delivery check that `node` is.
    #[must_use]
    pub fn of_node(&self, node: &NodePath) -> (VisitTarget, &[StepVisit]) {
        let check = VisitTarget::Check { node: node.clone() };
        match self.of(&check) {
            [] => {
                let step = VisitTarget::step(node);
                let visits = self.of(&step);
                (step, visits)
            }
            visits => (check, visits),
        }
    }

    #[must_use]
    pub fn sign(&self, target: &VisitTarget) -> Option<VisitsSign> {
        VisitsSign::of(target, self.of(target))
    }

    /// The sign of a step, or of the delivery check that `node` is.
    #[must_use]
    pub fn sign_of_node(&self, node: &NodePath) -> Option<VisitsSign> {
        let (target, visits) = self.of_node(node);
        VisitsSign::of(&target, visits)
    }

    /// The visit to `node` that `event` ended. `None` when no visit was under way, as for the
    /// failure of a limit that the run reaches before a step starts.
    #[must_use]
    pub fn ended_by(&self, node: &NodePath, event: &Event) -> Option<&StepVisit> {
        let (_, visits) = self.of_node(node);
        let ended = |visit: &&StepVisit| {
            visit
                .end
                .as_ref()
                .is_some_and(|end| end.at.seq == event.seq)
        };
        visits.iter().rfind(ended)
    }

    /// The decision whose answer the agent at work on `target` waits for.
    #[must_use]
    pub fn waits_for(&self, target: &VisitTarget) -> Option<&DecisionId> {
        let mut askers = self.askers.iter();
        askers.find_map(|(decision, asker)| (asker.works_on == *target).then_some(decision))
    }

    /// What the agent that asked `decision` works on, which is not always where the decision is.
    #[must_use]
    pub fn asker(&self, decision: &DecisionId) -> Option<&VisitTarget> {
        self.askers.get(decision).map(|asker| &asker.works_on)
    }

    /// Whether nobody works on a task that somebody started: its own visit is over, or the one of
    /// its step when an agent builds the whole plan by itself and the task has none there.
    #[must_use]
    pub fn left_the_task(&self, node: &NodePath, task: &TaskId) -> bool {
        let task = VisitTarget::task(node, task);
        let works_on = match self.is_in_the_visit_of_its_step(&task) {
            true => task,
            false => VisitTarget::step(node),
        };
        let last = self.of(&works_on).last();
        last.is_some_and(|visit| visit.end.is_some())
    }

    /// Whether the last judgment of a check was of `commit`, and it passed.
    pub(crate) fn passed_on(&self, commit: &str, check: &NodePath) -> bool {
        let judged = self.judged.get(check);
        let (_, visits) = self.of_node(check);
        judged.is_some_and(|judged| judged.commit == commit)
            && !visits.last().is_some_and(StepVisit::failed)
    }

    /// The visits with the judgment of `commit` that is under way, which the log tells once it ends.
    /// Each of the `checks` it runs has the number and the reason that the log will give its visit.
    pub(crate) fn while_judging<'a>(
        &self,
        commit: &str,
        delivery_point: &str,
        checks: impl IntoIterator<Item = &'a NodePath>,
        at: LogPoint,
    ) -> Self {
        let point = path_of_point(delivery_point);
        let mut visits = self.clone();
        for node in checks {
            // The same commit gives the same result, which is the same visit.
            if !self.was_judged_elsewhere(node, commit, &point) {
                visits.starts(VisitTarget::Check { node: node.clone() }, at);
            }
        }
        visits.starts(VisitTarget::Checks { at: point }, at);
        visits
    }

    /// Whether the last judgment of a check was of the same commit for another step.
    fn was_judged_elsewhere(&self, check: &NodePath, commit: &str, point: &NodePath) -> bool {
        let last = self.judged.get(check);
        last.is_some_and(|judged| judged.commit == commit && judged.at != *point)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&VisitTarget, &[StepVisit])> {
        self.made
            .iter()
            .map(|(target, visits)| (target, visits.as_slice()))
    }

    /// The steps the visits went to, in the order the run came to each: `1 to fetch, 1 to clean and
    /// 2 to report`. With too many to name, those with the most and what went to the others. `None`
    /// before the first visit.
    #[must_use]
    pub fn by_step(&self) -> Option<String> {
        let steps = self
            .made
            .iter()
            .filter_map(|(target, visits)| match target {
                VisitTarget::Step { node } => {
                    Some((node, visits.first()?.started.seq, visits.len()))
                }
                _ => None,
            });
        let mut steps: Vec<_> = steps.collect();
        steps.sort_by_key(|(_, first, _)| *first);
        let mut others = 0;
        if steps.len() > STEPS_NAMED {
            steps.sort_by_key(|(_, _, visits)| std::cmp::Reverse(*visits));
            let rest = steps.split_off(STEPS_NAMED - 1);
            others = rest.iter().map(|(_, _, visits)| visits).sum();
        }
        let named = steps.iter();
        let mut parts: Vec<String> = named
            .map(|(node, _, visits)| format!("{visits} to {}", step_name(node)))
            .collect();
        if others > 0 {
            parts.push(format!("{others} to other steps"));
        }
        (!parts.is_empty()).then(|| enumeration(&parts, "and"))
    }

    #[must_use]
    pub fn repeats(&self) -> RepeatVisits {
        let mut repeats = RepeatVisits::default();
        for (target, visits) in self.iter() {
            if !matches!(target, VisitTarget::Step { .. } | VisitTarget::Check { .. }) {
                continue;
            }
            for (before, visit, how) in returns(visits) {
                if self.came_with_its_workflow(target, before, visit) {
                    continue;
                }
                let count = match how {
                    Return::AfterFailure => &mut repeats.after_failure,
                    Return::SentBack => &mut repeats.sent_back,
                };
                *count = count.saturating_add(1);
            }
        }
        repeats
    }

    /// Whether the run came back to the workflow `target` is a step of, and to `target` with it.
    fn came_with_its_workflow(
        &self,
        target: &VisitTarget,
        before: &StepVisit,
        visit: &StepVisit,
    ) -> bool {
        let between = before.started.seq..visit.started.seq;
        let mut calls = self.around(target).iter();
        calls.any(|call| between.contains(&call.started.seq))
    }
}

/// What `fold` does with them, one method for each thing that can happen to a visit.
impl Visits {
    pub(crate) fn step_starts(&mut self, node: &NodePath, at: LogPoint) {
        self.forget_the_agents_of(node);
        for task in self.tasks_under_way(node) {
            self.ends(&task, StepOutcome::Stopped, at);
        }
        self.starts(VisitTarget::step(node), at);
    }

    pub(crate) fn step_finishes(&mut self, node: &NodePath, at: LogPoint) {
        self.ends(&VisitTarget::step(node), StepOutcome::Done, at);
        self.forget_the_agents_of(node);
    }

    /// Also for a cap the run meets before a step starts. The log names the visit before then, which
    /// is over, so no visit ends.
    pub(crate) fn step_fails(&mut self, node: &NodePath, failure: &Failure, at: LogPoint) {
        for task in self.tasks_under_way(node) {
            let how = match self.fails_with_its_step(&task, failure) {
                true => StepOutcome::Failed {
                    failure: failure.clone(),
                },
                false => StepOutcome::Stopped,
            };
            self.ends(&task, how, at);
        }
        let failed = StepOutcome::Failed {
            failure: failure.clone(),
        };
        self.ends(&VisitTarget::step(node), failed, at);
        // Nothing goes on inside a workflow that failed.
        self.stops_where(at, |target| target.node().strip_prefix(node).is_some());
        self.forget_the_agents_of(node);
    }

    /// `sent_back` is the option of the decision that sent the run to `to`. Without one, `from`
    /// failed and its route did.
    pub(crate) fn routed(&mut self, from: &NodePath, to: &NodePath, sent_back: Option<OptionId>) {
        let (sender, target) = (VisitTarget::step(from), VisitTarget::step(to));
        if self.of(&sender).last().is_some_and(StepVisit::failed) {
            let after = VisitReason::After { step: to.clone() };
            self.coming.insert(sender.clone(), after);
        }
        let from = from.clone();
        let Some(option) = sent_back else {
            self.coming.insert(target, VisitReason::Routed { from });
            return;
        };
        self.is_sent_back(&sender);
        self.is_sent_back(&target);
        let reason = VisitReason::SentBack { from, option };
        self.coming.insert(target, reason);
    }

    pub(crate) fn agent_opens(
        &mut self,
        session: &SessionId,
        node: &NodePath,
        task: Option<&TaskId>,
    ) {
        let of_the_step = || VisitTarget::step(node);
        let works_on = task.map_or_else(of_the_step, |task| VisitTarget::task(node, task));
        self.agents.insert(session.clone(), works_on);
    }

    /// A task started again in the same visit of its step goes on with its own.
    pub(crate) fn task_starts(&mut self, node: &NodePath, task: &TaskId, at: LogPoint) {
        let target = VisitTarget::task(node, task);
        if !self.is_in_the_visit_of_its_step(&target) {
            self.starts(target.clone(), at);
        } else if let Some(last) = self.made.get_mut(&target).and_then(|made| made.last_mut()) {
            last.end = None;
        }
        self.task_checks.remove(&target);
    }

    /// Whether the last visit to a task is part of the one its step is in.
    fn is_in_the_visit_of_its_step(&self, task: &VisitTarget) -> bool {
        let began = |visits: &[StepVisit]| visits.last().map(|visit| visit.started.seq);
        let step = began(self.of(&VisitTarget::step(task.node())));
        step.is_some() && began(self.of(task)) > step
    }

    pub(crate) fn task_judged(
        &mut self,
        node: &NodePath,
        task: &TaskId,
        results: &[CriterionJudgment],
    ) {
        let of_the_work = |judged: &&CriterionJudgment| judged.phase == CriterionPhase::Head;
        let judged = results.iter().filter(of_the_work);
        let checks = self.task_checks.entry(VisitTarget::task(node, task));
        checks
            .or_default()
            .extend(judged.map(|judged| (judged.name.clone(), judged.verdict.passed())));
    }

    /// The step says why a task did not pass when it fails, so only one that did ends here. An agent
    /// that plans for itself starts none: it works on all of them, and the log names each once it
    /// passes.
    pub(crate) fn task_passes(&mut self, node: &NodePath, task: &TaskId, at: LogPoint) {
        let target = VisitTarget::task(node, task);
        if !self.is_in_the_visit_of_its_step(&target) {
            self.starts(target.clone(), at);
        }
        self.ends(&target, StepOutcome::Done, at);
    }

    /// The agent of `session` stops until somebody answers `decision`. A decision to reopen a gate
    /// is at the gate, so the step that asked is the one of the session. `holds_the_step` tells that
    /// the step starts again with the answer.
    pub(crate) fn asks(
        &mut self,
        decision: &DecisionId,
        session: &SessionId,
        holds_the_step: bool,
    ) {
        if let Some(works_on) = self.agents.get(session) {
            let asker = Asker {
                works_on: works_on.clone(),
                holds_the_step,
            };
            self.askers.insert(decision.clone(), asker);
        }
    }

    /// The answer to an agent that held its step ends the visit of both, because the step starts
    /// again with it. The other agents of the step go on until they end by themselves or the step
    /// starts.
    pub(crate) fn answered(&mut self, decision: &DecisionId, at: LogPoint) {
        let answered = self.askers.remove(decision);
        let Some(asker) = answered.filter(|asker| asker.holds_the_step) else {
            return;
        };
        let asker = asker.works_on;
        let step = VisitTarget::step(asker.node());
        if !self.asks_something(|other| other.works_on == asker) {
            self.ends(&asker, StepOutcome::Asked, at);
        }
        if !self.asks_something(|other| other.holds(asker.node())) {
            self.ends(&step, StepOutcome::Asked, at);
            self.coming.insert(step, VisitReason::Answered);
        }
    }

    /// Somebody answered the failure of a step, or the limit it met, and the run goes on with it.
    pub(crate) fn step_tries_again(&mut self, node: &NodePath, by: Retrier) {
        self.comes_after_a_failure(VisitTarget::step(node), by);
    }

    /// The same for the checks judged last for `at`, where the ones that passed run too.
    pub(crate) fn checks_try_again(&mut self, at: &NodePath, by: Retrier) {
        let judged = self.judged.iter();
        let here = judged.filter(|(_, judged)| judged.at == *at);
        let here = here.map(|(node, _)| VisitTarget::Check { node: node.clone() });
        let mut here: Vec<VisitTarget> = here.collect();
        here.push(VisitTarget::Checks { at: at.clone() });
        for checks in here {
            self.comes_after_a_failure(checks, by);
        }
    }

    /// A stop, a fault or a restart left the run halfway: every visit under way ends, but not one
    /// of the steps that go on with it, nor the one of an agent that waits for an answer.
    pub(crate) fn run_stops(&mut self, at: LogPoint, go_on: &BTreeSet<NodePath>) {
        let askers: Vec<Asker> = self.askers.values().cloned().collect();
        self.stops_where(at, |target| match target {
            VisitTarget::Step { node } => {
                !go_on.contains(node) && !askers.iter().any(|asker| asker.holds(node))
            }
            _ => !askers.iter().any(|asker| asker.works_on == *target),
        });
    }

    /// What failed and nobody took care of since runs again with the run.
    pub(crate) fn run_resumes(&mut self, at: LogPoint, by: Retrier, go_on: &BTreeSet<NodePath>) {
        self.run_stops(at, go_on);
        let tries_again = |target: &&VisitTarget| {
            let brought = self.brought_by_the_run(target);
            !self.coming.contains_key(*target)
                && matches!(brought, Some(VisitReason::TriedAgain { .. }))
        };
        let failed: Vec<VisitTarget> = self.made.keys().filter(tries_again).cloned().collect();
        for target in failed {
            self.comes_after_a_failure(target, by);
        }
    }

    pub(crate) fn run_ends(&mut self, at: LogPoint) {
        self.stops_where(at, |_| true);
        self.askers.clear();
        self.coming.clear();
    }

    /// Each judgment of a delivery visits every check. The next point judges again what this one
    /// did, and there the same result on the same commit is the same visit. A judgment repeated at
    /// one point is always another, because somebody asked for it.
    pub(crate) fn delivery_judged(
        &mut self,
        commit: &str,
        delivery_point: &str,
        results: &[CriterionJudgment],
        at: LogPoint,
    ) {
        if results.is_empty() {
            return;
        }
        let point = path_of_point(delivery_point);
        for result in results {
            let Some(node) = step_of_check(&result.name) else {
                continue;
            };
            let how = match &result.verdict {
                CriterionVerdict::Skipped { .. } => continue,
                CriterionVerdict::Green => StepOutcome::Done,
                CriterionVerdict::Red { exit_code } => StepOutcome::Failed {
                    failure: Failure::Command {
                        exit_code: Some(*exit_code),
                        output: result.output.clone(),
                    },
                },
                CriterionVerdict::NoResult { .. } => StepOutcome::Failed {
                    failure: Failure::Command {
                        exit_code: None,
                        output: result.output.clone(),
                    },
                },
            };
            let check = VisitTarget::Check { node: node.clone() };
            let before = self.of(&check).last();
            let as_before = before.is_some_and(|visit| visit.failed() == how.failure().is_some());
            if !(as_before && self.was_judged_elsewhere(&node, commit, &point)) {
                self.starts(check.clone(), at);
                self.ends(&check, how, at);
            }
            let judged = Judged {
                commit: commit.to_owned(),
                at: point.clone(),
            };
            self.judged.insert(node, judged);
        }
        let red = results.iter().filter(|judged| !judged.verdict.passed());
        let red: Vec<String> = red.map(|judged| judged.name.clone()).collect();
        let how = match red.is_empty() {
            true => StepOutcome::Done,
            false => StepOutcome::Failed {
                failure: Failure::Criteria { red },
            },
        };
        let checks = VisitTarget::Checks { at: point };
        self.starts(checks.clone(), at);
        self.ends(&checks, how, at);
    }

    fn starts(&mut self, target: VisitTarget, at: LogPoint) {
        let coming = self.coming.remove(&target);
        let reason = coming.or_else(|| self.brought_by_the_run(&target));
        // A decision names the workflow it sends back, whose first step is the one with work to redo.
        if matches!(reason, Some(VisitReason::SentBack { .. })) {
            self.is_sent_back(&target);
        }
        self.ends(&target, StepOutcome::Stopped, at);
        let visits = self.made.entry(target).or_default();
        visits.push(StepVisit {
            number: u32::try_from(visits.len())
                .unwrap_or(u32::MAX)
                .saturating_add(1),
            reason,
            started: at,
            end: None,
        });
    }

    fn is_sent_back(&mut self, target: &VisitTarget) {
        let visits = self.made.get_mut(target);
        let last = visits.and_then(|visits| visits.last_mut()?.end.as_mut());
        if let Some(end) = last.filter(|end| end.how == StepOutcome::Done) {
            end.how = StepOutcome::SentBack;
        }
    }

    fn ends(&mut self, target: &VisitTarget, how: StepOutcome, at: LogPoint) {
        let last = self
            .made
            .get_mut(target)
            .and_then(|visits| visits.last_mut());
        if let Some(open) = last.filter(|visit| visit.end.is_none()) {
            open.end = Some(VisitEnd { how, at });
        }
    }

    fn stops_where(&mut self, at: LogPoint, is_over: impl Fn(&VisitTarget) -> bool) {
        for (target, visits) in &mut self.made {
            let open = visits.last_mut().filter(|visit| visit.end.is_none());
            if let Some(visit) = open.filter(|_| is_over(target)) {
                let how = StepOutcome::Stopped;
                visit.end = Some(VisitEnd { how, at });
            }
        }
    }

    /// Why the run comes to `target` when nothing said it. `None` for the first visit.
    fn brought_by_the_run(&self, target: &VisitTarget) -> Option<VisitReason> {
        let before = self.of(target).last()?.clone();
        let ran = |since| {
            let step = self.ran_since(target.node(), since)?;
            Some(VisitReason::After { step })
        };
        // What it is part of came again, so it did not come by itself.
        let around = self.around(target).last();
        if let Some(around) = around.filter(|visit| visit.started.seq > before.started.seq) {
            let in_order = !matches!(target, VisitTarget::Task { .. });
            let ran = in_order.then(|| ran(around.started.seq)).flatten();
            return ran.or_else(|| around.reason.clone());
        }
        let ran = ran(before.started.seq);
        let tried_again = VisitReason::TriedAgain {
            by: Retrier::Engine,
        };
        match before.end.map(|end| end.how) {
            None | Some(StepOutcome::Stopped) => Some(VisitReason::Resumed),
            Some(StepOutcome::Failed { .. }) => match target {
                VisitTarget::Step { .. } | VisitTarget::Task { .. } => Some(tried_again),
                // Nothing routes a check: what repaired it is what ran since.
                VisitTarget::Check { .. } | VisitTarget::Checks { .. } => ran.or(Some(tried_again)),
            },
            Some(StepOutcome::Done | StepOutcome::SentBack | StepOutcome::Asked) => ran,
        }
    }

    /// The visits of what `target` is part of: the step of a task, or the call of a step inside a
    /// workflow.
    fn around(&self, target: &VisitTarget) -> &[StepVisit] {
        let around = match target {
            VisitTarget::Task { node, .. } => Some(node.clone()),
            _ => target.node().parent(),
        };
        around.map_or(&[], |node| self.of(&VisitTarget::Step { node }))
    }

    /// The last step of the same workflow as `here` that did its work after `since`.
    fn ran_since(&self, here: &NodePath, since: Seq) -> Option<NodePath> {
        let is_beside = |step: &NodePath| step != here && step.parent() == here.parent();
        let steps = self.made.iter().filter_map(|(each, visits)| match each {
            VisitTarget::Step { node } => Some((node, visits.last()?.end.as_ref()?)),
            _ => None,
        });
        steps
            .filter(|(node, end)| {
                let worked = matches!(end.how, StepOutcome::Done | StepOutcome::SentBack);
                worked && end.at.seq > since && is_beside(node)
            })
            .max_by_key(|(_, end)| end.at.seq)
            .map(|(node, _)| node.clone())
    }

    fn comes_after_a_failure(&mut self, target: VisitTarget, by: Retrier) {
        if self.of(&target).last().is_some_and(StepVisit::failed) {
            self.coming.insert(target, VisitReason::TriedAgain { by });
        }
    }

    fn asks_something(&self, is_asker: impl Fn(&Asker) -> bool) -> bool {
        self.askers.values().any(is_asker)
    }

    fn tasks_under_way(&self, step: &NodePath) -> Vec<VisitTarget> {
        let of_the_step = self.made.iter().filter(|(target, visits)| {
            matches!(target, VisitTarget::Task { node, .. } if node == step)
                && visits.last().is_some_and(|visit| visit.end.is_none())
        });
        of_the_step.map(|(target, _)| target.clone()).collect()
    }

    fn fails_with_its_step(&self, target: &VisitTarget, failure: &Failure) -> bool {
        let checks = self.task_checks.get(target);
        let passes = checks
            .is_some_and(|checks| !checks.is_empty() && checks.values().all(|passed| *passed));
        matches!(target, VisitTarget::Task { task, .. } if fails_with_its_step(task, passes, failure))
    }

    fn forget_the_agents_of(&mut self, step: &NodePath) {
        self.agents.retain(|_, works_on| works_on.node() != step);
        self.task_checks.retain(|task, _| task.node() != step);
    }
}

/// Whether a task under way is one of those that failed, when the step that builds it fails. A
/// failure that names checks of tasks is of those tasks. Any other is of every task whose checks do
/// not pass: nothing of the rest stays, and they start again with the step.
#[must_use]
pub fn fails_with_its_step(task: &TaskId, passes: bool, failure: &Failure) -> bool {
    let named = match failure {
        Failure::Criteria { red } | Failure::Guards { red } => red.as_slice(),
        Failure::Merge {
            broken_criteria, ..
        } => broken_criteria.as_slice(),
        _ => &[],
    };
    let mut named = named
        .iter()
        .filter_map(|name| task_of_check(name))
        .peekable();
    match named.peek() {
        Some(_) => named.any(|named| named == *task),
        None => !passes,
    }
}

/// The task a check belongs to: `task:cap:c1` and `spec:cap:t1` are of `cap`.
#[must_use]
pub fn task_of_check(check: &str) -> Option<TaskId> {
    let (kind, rest) = check.split_once(':')?;
    let (task, _) = rest.split_once(':')?;
    matches!(kind, "task" | "spec").then(|| TaskId::parse(task).ok())?
}

/// The step that a check of a delivery is, when a workflow declares it for all of them:
/// `invariant:tests` is `tests`.
#[must_use]
pub fn step_of_check(check: &str) -> Option<NodePath> {
    NodePath::parse(check.strip_prefix("invariant:")?).ok()
}

/// The step that asks how to go on when the checks judged at `delivery_point` fail. The end of a
/// called workflow is no step, so its call asks. For the end of the run, [`NodePath::delivery`] does.
#[must_use]
pub fn asks_about_the_checks_at(delivery_point: &str) -> NodePath {
    NodePath::parse(delivery_point).unwrap_or_else(|_| {
        let call = delivery_point.rsplit_once('/');
        let call = call.and_then(|(call, _)| NodePath::parse(call).ok());
        call.unwrap_or_else(NodePath::delivery)
    })
}

/// The step a delivery is judged for. The end of a run is no step.
pub(crate) fn path_of_point(point: &str) -> NodePath {
    let end = NodePath::delivery();
    match point.rsplit_once('/') {
        Some((call, last)) => match (NodePath::parse(point), NodePath::parse(call)) {
            (Ok(step), _) => step,
            (Err(_), Ok(call)) if last == "end" => call.join_path(&end),
            (Err(_), _) => end,
        },
        None => NodePath::parse(point).unwrap_or(end),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::event::{
        Actor, CapKind, DecisionKind, LimitStop, RouteRule, RoutingDecision, Surface, TaskCloser,
        TaskRef,
    };
    use crate::fold::{fold, RunState};
    use crate::grant::cap_stop;
    use crate::id::{Digest, ProviderId, RunId, StepId, StepKind, WorkflowName};
    use crate::launch::SessionLaunch;
    use crate::spend::Prices;

    fn step(node: &str) -> VisitTarget {
        VisitTarget::step(&NodePath::parse(node).unwrap())
    }

    fn check(node: &str) -> VisitTarget {
        let node = NodePath::parse(node).unwrap();
        VisitTarget::Check { node }
    }

    fn checks(at: &str) -> VisitTarget {
        let at = NodePath::parse(at).unwrap();
        VisitTarget::Checks { at }
    }

    fn task(node: &str, task: &str) -> VisitTarget {
        VisitTarget::task(
            &NodePath::parse(node).unwrap(),
            &TaskId::parse(task).unwrap(),
        )
    }

    fn exits(code: i32) -> Failure {
        Failure::Command {
            exit_code: Some(code),
            output: None,
        }
    }

    fn cap(cap: CapKind) -> Failure {
        Failure::Cap(LimitStop::at(cap, 4, 4))
    }

    /// A run told one event at a time, through the `fold` that moves the state of a real one.
    #[derive(Default)]
    struct Run {
        state: RunState,
        events: u64,
    }

    impl Run {
        fn told(tell: impl FnOnce(&mut Self)) -> Self {
            let mut run = Self::default();
            tell(&mut run);
            run
        }

        fn log_by(&mut self, actor: Actor, body: EventBody) {
            self.events += 1;
            let event = Event {
                run: RunId::example(),
                seq: Seq::new(self.events).unwrap(),
                at: Timestamp::from_millis(i64::try_from(self.events).unwrap()),
                actor,
                body,
            };
            let before = self.state.visits.repeats();
            self.state = fold(std::mem::take(&mut self.state), &event);
            let rose = self.state.visits.repeats() != before;
            assert!(
                !rose || RepeatVisits::may_rise_with(&event.body),
                "{event:?}"
            );
        }

        fn log(&mut self, body: EventBody) {
            self.log_by(Actor::engine(), body);
        }

        fn starts(&mut self, node: &str) {
            let node = NodePath::parse(node).unwrap();
            let before = self.state.nodes.get(&node).map_or(0, |step| step.visits);
            self.log(EventBody::NodeStarted {
                node,
                visit: before + 1,
                base_commit: "abc1234".into(),
                reads: Vec::new(),
                run_changed_digest: None,
            });
        }

        fn finishes(&mut self, node: &str) {
            let node = NodePath::parse(node).unwrap();
            self.log(EventBody::NodeFinished {
                visit: self.state.nodes[&node].visits,
                node,
                outputs: BTreeMap::new(),
            });
        }

        fn does(&mut self, node: &str) {
            self.starts(node);
            self.finishes(node);
        }

        fn fails_with(&mut self, node: &str, failure: Failure) {
            let node = NodePath::parse(node).unwrap();
            let visit = self.state.nodes.get(&node).map_or(1, |step| step.visits);
            self.log(EventBody::NodeFailed {
                node,
                visit,
                failure,
            });
        }

        fn fails(&mut self, node: &str) {
            self.starts(node);
            self.fails_with(node, exits(1));
        }

        fn routes(&mut self, from: &str, to: &str, rule: RouteRule) {
            self.log(EventBody::NodeRouted {
                from: NodePath::parse(from).unwrap(),
                to: NodePath::parse(to).unwrap(),
                round: 1,
                rule,
            });
        }

        /// `from` failed, and its `on_failure` names `to`.
        fn repairs(&mut self, from: &str, to: &str) {
            self.routes(from, to, RouteRule::Failure(exits(1).kind()));
        }

        fn opens(&mut self, kind: DecisionKind, node: &str, session: Option<u128>) -> DecisionId {
            self.asks(kind, node, None, session)
        }

        /// The agent that builds `task` asks about it, and the others of `node` go on.
        fn opens_about(&mut self, node: &str, task: &str, session: u128) -> DecisionId {
            let about = TaskRef {
                node: NodePath::parse(node).unwrap(),
                task: TaskId::parse(task).unwrap(),
                plan: Seq::FIRST,
            };
            self.asks(DecisionKind::OutsidePlan, node, Some(about), Some(session))
        }

        fn asks(
            &mut self,
            kind: DecisionKind,
            node: &str,
            about: Option<TaskRef>,
            session: Option<u128>,
        ) -> DecisionId {
            let decision = DecisionId::from_parts(1, u128::from(self.events));
            self.log(EventBody::DecisionOpened {
                decision: decision.clone(),
                decision_kind: kind,
                node: NodePath::parse(node).unwrap(),
                menu: Vec::new(),
                commit: None,
                expires_at: None,
                parked_session: session.map(|number| SessionId::from_parts(1, number)),
                discarded_auto: None,
                allowed_approvers: None,
                about,
            });
            decision
        }

        fn answers(&mut self, decision: DecisionId, option: &str) {
            let person = Actor::person("ana", Surface::Web);
            self.log_by(
                person,
                EventBody::DecisionResolved {
                    decision,
                    option: OptionId::parse(option).unwrap(),
                    text: None,
                    how: DecisionResolutionHow::Person,
                    checked_revision: None,
                    outside_plan: None,
                },
            );
        }

        /// A gate at which somebody sends the work of `to` back.
        fn sends_back(&mut self, gate: &str, to: &str) {
            self.starts(gate);
            let decision = self.opens(DecisionKind::Gate, gate, None);
            self.answers(decision, "adjust");
            self.finishes(gate);
            let option = OptionId::parse("adjust").unwrap();
            let of = RoutingDecision::Gate;
            self.routes(gate, to, RouteRule::Option { of, option });
        }

        fn is_answered(&mut self, kind: DecisionKind, node: &str, option: &str) {
            let decision = self.opens(kind, node, None);
            self.answers(decision, option);
        }

        fn stops(&mut self) {
            let reason = crate::event::StopReason::Person;
            self.log(EventBody::RunStopped { reason });
        }

        fn resumes(&mut self, actor: Actor) {
            self.log_by(
                actor,
                EventBody::RunResumed {
                    agent_profile_override: None,
                    step: None,
                    versions: BTreeMap::new(),
                },
            );
        }

        fn enters(&mut self, call: &str) {
            self.starts(call);
            let node = NodePath::parse(call).unwrap();
            self.log(EventBody::CallEntered {
                visit: self.state.nodes[&node].visits,
                node,
                workflow: WorkflowName::parse("child").unwrap(),
                workflow_digest: Digest::example(),
                call_depth: 1,
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                workflow_pack: None,
                workflow_pack_digest: None,
                input_documents: BTreeMap::new(),
                prompt_files: BTreeMap::new(),
            });
        }

        fn opens_an_agent(&mut self, session: u128, node: &str, task: Option<&str>) {
            self.log(EventBody::SessionOpened {
                session: SessionId::from_parts(1, session),
                task: task.map(|task| TaskId::parse(task).unwrap()),
                node: NodePath::parse(node).unwrap(),
                visit: 1,
                provider: ProviderId::parse("claude").unwrap(),
                model: "auto".into(),
                resume_handle: None,
                model_name: None,
                cli: None,
                effort: None,
                review_role: None,
                agent_profile_name: None,
                goes_on_from: None,
                launch: SessionLaunch::example(),
            });
        }

        fn starts_task(&mut self, node: &str, task: &str) {
            self.log(EventBody::TaskStarted {
                repair: None,
                isolated: false,
                binding_seq: None,
                node: NodePath::parse(node).unwrap(),
                task: TaskId::parse(task).unwrap(),
                visit: 1,
                base_commit: "abc1234".into(),
            });
        }

        fn judges_task(&mut self, node: &str, task: &str, checks: &[(&str, bool)]) {
            let node = NodePath::parse(node).unwrap();
            self.log(EventBody::CriteriaJudged {
                step: StepId::derive(&node, 1, None, StepKind::Judge, 1),
                node,
                task: Some(TaskId::parse(task).unwrap()),
                results: judged(checks),
            });
        }

        fn passes_task(&mut self, node: &str, task: &str) {
            self.log(EventBody::TaskClosed {
                node: NodePath::parse(node).unwrap(),
                task: TaskId::parse(task).unwrap(),
                passed: true,
                commit: None,
                plan_digest: None,
                plan_origin: None,
                spec_digest: None,
                spec_origin: None,
                closed_by: TaskCloser::Engine,
            });
        }

        /// Every task left of the plan `node` builds waits for a person or a day.
        fn rests(&mut self, node: &str) {
            let node = NodePath::parse(node).unwrap();
            let visit = self.state.nodes[&node].visits;
            self.log(EventBody::TasksRested { node, visit });
        }

        fn takes_up(&mut self, node: &str) {
            let node = NodePath::parse(node).unwrap();
            let visit = self.state.nodes[&node].visits;
            self.log(EventBody::TasksTakenUp { node, visit });
        }

        fn judges(&mut self, point: &str, commit: &str, checks: &[(&str, bool)]) {
            self.log(EventBody::DeliveryJudged {
                step: StepId::derive(&NodePath::delivery(), 1, None, StepKind::Judge, 1),
                commit: commit.into(),
                delivery_point: point.into(),
                results: judged(checks),
                includes_enclosing_invariants: false,
            });
        }

        fn says(&self, target: &VisitTarget) -> Option<String> {
            Some(self.state.visits.sign(target)?.sentence())
        }

        fn lines(&self, target: &VisitTarget) -> Vec<String> {
            let line = |visit: &StepVisit| {
                let went = visit.went(target, Mark::Running).to_owned();
                let parts = [ordinal(visit.number), went].into_iter();
                parts.chain(visit.more()).collect::<Vec<_>>().join(" · ")
            };
            self.state.visits.of(target).iter().map(line).collect()
        }

        fn signs(&self) -> Vec<&VisitTarget> {
            let visits = self.state.visits.iter();
            let signed = visits.filter(|(target, visits)| VisitsSign::of(target, visits).is_some());
            signed.map(|(target, _)| target).collect()
        }
    }

    fn judged(checks: &[(&str, bool)]) -> Vec<CriterionJudgment> {
        let checks = checks.iter().map(|(name, passed)| CriterionJudgment {
            name: (*name).to_owned(),
            verdict: match passed {
                true => CriterionVerdict::Green,
                false => CriterionVerdict::Red { exit_code: 1 },
            },
            output: None,
            duration_ms: 1,
            reused: false,
            phase: CriterionPhase::Head,
            red_on_base: false,
        });
        checks.collect()
    }

    /// One visit for each letter: `d`one, `f`ailed, sent `b`ack, `a`sked, `s`topped and `~` for the
    /// one that goes on. What was sent back comes again because of that.
    fn visits(letters: &str) -> Vec<StepVisit> {
        let at = LogPoint {
            seq: Seq::FIRST,
            at: Timestamp::from_millis(1),
        };
        let mut made: Vec<StepVisit> = Vec::new();
        for letter in letters.chars() {
            let how = match letter {
                'd' => Some(StepOutcome::Done),
                'f' => Some(StepOutcome::Failed { failure: exits(1) }),
                'b' => Some(StepOutcome::SentBack),
                'a' => Some(StepOutcome::Asked),
                's' => Some(StepOutcome::Stopped),
                _ => None,
            };
            let before = made.last().and_then(|visit| visit.end.as_ref());
            let sent_back = before.is_some_and(|end| end.how == StepOutcome::SentBack);
            made.push(StepVisit {
                number: u32::try_from(made.len() + 1).unwrap(),
                reason: sent_back.then(|| VisitReason::SentBack {
                    from: NodePath::parse("approve-plan").unwrap(),
                    option: OptionId::parse("adjust").unwrap(),
                }),
                started: at,
                end: how.map(|how| VisitEnd { how, at }),
            });
        }
        made
    }

    fn sentence(target: &VisitTarget, letters: &str) -> Option<String> {
        Some(VisitsSign::of(target, &visits(letters))?.sentence())
    }

    #[test]
    fn the_sentence_says_what_came_of_the_visits_in_the_order_it_first_happened() {
        let build = step("build");
        for (letters, says) in [
            ("fffd", "Visited 4 times: failed 3 times, then done"),
            ("ffff", "Visited 4 times: failed every time"),
            ("ff", "Visited 2 times: failed both times"),
            ("bbd", "Visited 3 times: sent back twice, then done"),
            ("bbb~", "Visit 4: sent back 3 times before"),
            ("bff~", "Visit 4: sent back once, failed twice before"),
            ("bf", "Visited 2 times: sent back once, then failed"),
            ("afd", "Visited 3 times: asked once, failed once, then done"),
            ("fdd", "Visited 3 times: failed once, then done twice"),
            ("dfd", "Visited 3 times: done twice, failed once"),
            ("fdf", "Visited 3 times: failed twice, done once"),
            ("f~", "Visit 2: failed once before"),
            (
                "fsd",
                "Visited 3 times: failed once, stopped once, then done",
            ),
        ] {
            assert_eq!(
                sentence(&build, letters).as_deref(),
                Some(says),
                "{letters}"
            );
        }
        let lint = sentence(&check("lint"), "fd");
        assert_eq!(lint.unwrap(), "Visited 2 times: failed once, then passed");
        let sign = VisitsSign::of(&build, &visits("f~")).unwrap();
        assert_eq!(sign.clause(), "visit 2: failed once before");
    }

    #[test]
    fn nothing_shows_while_the_run_did_not_have_to_come_back() {
        for letters in ["", "~", "d", "f", "dd", "ad", "sd", "aasdd~"] {
            assert_eq!(sentence(&step("build"), letters), None, "{letters}");
        }
    }

    /// A number cut to `9+` would hide how many visits there were.
    #[test]
    fn a_large_number_of_visits_is_whole() {
        for (count, title) in [(10, "10"), (100, "100"), (1000, "1000")] {
            let letters = format!("{}d", "f".repeat(count - 1));
            let sign = VisitsSign::of(&step("build"), &visits(&letters)).unwrap();
            assert_eq!(sign.title, format!("Visited {title} times"));
        }
    }

    #[test]
    fn the_parts_of_every_history_add_up_and_none_says_the_same_as_another() {
        let ways = ['d', 'f', 'b', 'a', 's'];
        let mut histories = vec![String::new()];
        for _ in 0..7 {
            let longer = histories
                .iter()
                .flat_map(|history| ways.map(|way| format!("{history}{way}")));
            histories = longer.collect();
            for history in &histories {
                for goes_on in ["", "~"] {
                    let visits = visits(&format!("{history}{goes_on}"));
                    let comes_back = history.contains('f')
                        && visits.len() > history.find('f').unwrap() + 1
                        || history.contains('b') && visits.len() > history.find('b').unwrap() + 1;
                    let sign = VisitsSign::of(&step("build"), &visits);
                    assert_eq!(sign.is_some(), comes_back, "{history}{goes_on}");
                    let Some(sign) = sign else { continue };
                    let counted: u32 = sign.parts.iter().map(|part| part.count).sum();
                    assert_eq!(counted as usize, history.len(), "{history}{goes_on}");
                    assert_eq!(sign.total as usize, visits.len(), "{history}{goes_on}");
                    let mut marks: Vec<Mark> = sign.parts.iter().map(|part| part.mark).collect();
                    marks.sort_unstable();
                    marks.dedup();
                    assert_eq!(marks.len(), sign.parts.len(), "{history}{goes_on}");
                }
            }
        }
    }

    #[test]
    fn an_automatic_loop_shows_one_sign_at_the_step_that_made_the_run_come_back() {
        let run = Run::told(|run| {
            run.does("build");
            run.fails("review");
            run.repairs("review", "build");
            run.does("build");
            run.does("review");
        });
        assert_eq!(run.signs(), [&step("review")]);
        assert_eq!(
            run.lines(&step("build")),
            ["1st · done", "2nd · done · after review failed"]
        );
        assert_eq!(
            run.lines(&step("review")),
            ["1st · failed · exit 1", "2nd · done · after build"]
        );
    }

    #[test]
    fn a_step_that_repairs_another_says_why_from_its_first_visit() {
        let run = Run::told(|run| {
            run.fails("check");
            run.repairs("check", "fix");
            run.does("fix");
            run.fails("check");
            run.repairs("check", "fix");
            run.does("fix");
            run.does("check");
        });
        assert_eq!(run.signs(), [&step("check")]);
        assert_eq!(
            run.lines(&step("fix")),
            [
                "1st · done · after check failed",
                "2nd · done · after check failed"
            ]
        );
    }

    #[test]
    fn work_that_a_gate_sent_back_shows_the_sign_and_the_gate_does_not() {
        let run = Run::told(|run| {
            run.does("plan");
            run.sends_back("approve-plan", "plan");
            run.does("plan");
            run.sends_back("approve-plan", "plan");
            run.does("plan");
            run.starts("approve-plan");
        });
        assert_eq!(run.signs(), [&step("plan")]);
        assert_eq!(
            run.says(&step("plan")).unwrap(),
            "Visited 3 times: sent back twice, then done"
        );
        assert_eq!(
            run.lines(&step("approve-plan")),
            [
                "1st · sent back",
                "2nd · sent back · after plan",
                "3rd · running · after plan"
            ]
        );
        let sent_back = 2;
        let after_failure = 0;
        assert_eq!(
            run.state.visits.repeats(),
            RepeatVisits {
                after_failure,
                sent_back
            }
        );
    }

    /// Somebody chose where a failure goes, so the work of that step went back. The step that
    /// failed is still one that failed.
    #[test]
    fn a_failure_that_somebody_sends_to_another_step_sends_that_work_back() {
        let run = Run::told(|run| {
            run.does("build");
            run.fails("check");
            run.is_answered(DecisionKind::Failure, "check", "route-build");
            let of = RoutingDecision::Failure;
            let option = OptionId::parse("route-build").unwrap();
            run.routes("check", "build", RouteRule::Option { of, option });
            run.does("build");
            run.does("check");
        });
        assert_eq!(
            run.lines(&step("build")),
            ["1st · sent back", "2nd · done · sent back from check"]
        );
        assert_eq!(
            run.lines(&step("check")),
            ["1st · failed · exit 1", "2nd · done · after build"]
        );
    }

    #[test]
    fn a_step_that_failed_says_who_had_it_run_again() {
        let run = Run::told(|run| {
            run.fails("check");
            run.fails("check");
            run.is_answered(DecisionKind::Failure, "check", "retry");
            run.fails("check");
            run.stops();
            run.resumes(Actor::person("ana", Surface::Web));
            run.fails("check");
            run.resumes(Actor::engine());
            run.does("check");
        });
        assert_eq!(
            run.lines(&step("check")),
            [
                "1st · failed · exit 1",
                "2nd · failed · exit 1 · tried again",
                "3rd · failed · exit 1 · tried again by a person",
                "4th · failed · exit 1 · tried again by a person",
                "5th · done · tried again",
            ]
        );
    }

    #[test]
    fn a_step_that_fails_again_says_how_many_times() {
        let mut run = Run::default();
        let mut said = |tell: fn(&mut Run)| {
            tell(&mut run);
            let sign = run.state.visits.sign(&step("check"));
            sign.and_then(|sign| sign.failed_again())
        };
        assert_eq!(said(|run| run.fails("check")), None);
        let twice = said(|run| run.fails("check"));
        assert_eq!(twice.as_deref(), Some("It has failed twice."));
        let _ = said(|run| run.does("check"));
        let three = said(|run| run.fails("check"));
        assert_eq!(three.as_deref(), Some("It has failed 3 times."));
    }

    /// The step goes on with the answer in another visit, whatever its agent asked. A gate that an
    /// agent asks to reopen is asked at the gate, and the visit that ends is the one of the agent.
    #[test]
    fn whatever_an_agent_asks_its_visit_ends_as_asked() {
        use DecisionKind::{Contest, JudgeChange, OutsidePlan, Questions, Reopen};
        for (kind, at) in [
            (Questions, "build"),
            (OutsidePlan, "build"),
            (Contest, "build"),
            (JudgeChange, "build"),
            (Reopen, "approve-plan"),
        ] {
            let run = Run::told(|run| {
                run.does("approve-plan");
                run.starts("build");
                run.opens_an_agent(1, "build", None);
                let asked = run.opens(kind, at, Some(1));
                run.answers(asked, "keep");
                run.does("build");
            });
            assert_eq!(
                run.lines(&step("build")),
                ["1st · asked", "2nd · done · with an answer"],
                "{kind:?}"
            );
            assert_eq!(run.lines(&step("approve-plan")), ["1st · done"], "{kind:?}");
            assert!(run.signs().is_empty(), "{kind:?}");
        }
    }

    #[test]
    fn a_step_with_two_questions_goes_on_until_both_have_an_answer() {
        let run = Run::told(|run| {
            run.starts("build");
            run.opens_an_agent(1, "build", None);
            let file = run.opens(DecisionKind::OutsidePlan, "build", Some(1));
            let contest = run.opens(DecisionKind::Contest, "build", Some(1));
            run.answers(file, "allow");
            assert_eq!(run.lines(&step("build")), ["1st · running"]);
            run.answers(contest, "uphold");
        });
        assert_eq!(run.lines(&step("build")), ["1st · asked"]);
    }

    /// The log then names the visit before, which is over, or the first of a step that never
    /// started.
    #[test]
    fn a_limit_met_before_a_step_starts_is_no_visit() {
        let run = Run::told(|run| {
            run.fails("check");
            run.fails_with("check", cap(CapKind::Visits));
            run.fails_with("ship", cap(CapKind::Visits));
            assert_eq!(run.lines(&step("check")), ["1st · failed · exit 1"]);
            run.is_answered(DecisionKind::Cap, "check", "grant");
            run.does("check");
        });
        assert_eq!(
            run.lines(&step("check")),
            [
                "1st · failed · exit 1",
                "2nd · done · tried again by a person"
            ]
        );
        assert!(run.lines(&step("ship")).is_empty());
    }

    #[test]
    fn the_limit_of_visits_says_which_steps_made_them() {
        let said = |run: &Run| {
            let used = u64::from(run.state.total_node_visits);
            let next = NodePath::parse("report").unwrap();
            let stop = LimitStop::at(CapKind::Visits, used, used);
            cap_stop(&next, &stop, Prices::Shown, Some(&run.state.visits))
        };
        let mut run = Run::told(|run| {
            run.does("fetch");
            run.does("clean");
            run.fails("report");
            run.fails("report");
        });
        assert_eq!(
            said(&run),
            "The run reached its limit of visits. 4 visits, at the run's limit of 4: 1 to fetch, 1 to clean and 2 to report"
        );
        for step in ["sum", "clean", "tell", "clean"] {
            run.does(step);
        }
        assert_eq!(
            said(&run),
            "The run reached its limit of visits. 8 visits, at the run's limit of 8: 3 to clean, 2 to report, 1 to fetch and 2 to other steps"
        );
    }

    #[test]
    fn a_limit_met_inside_a_visit_ends_it() {
        for kind in [CapKind::WallTime, CapKind::SessionTokens] {
            let run = Run::told(|run| {
                run.starts("build");
                run.fails_with("build", cap(kind));
            });
            assert_eq!(run.lines(&step("build")), ["1st · failed"], "{kind}");
        }
    }

    #[test]
    fn a_stop_ends_what_was_under_way_and_not_what_waits() {
        let run = Run::told(|run| {
            run.enters("ship");
            run.starts("ship/build");
            run.starts("ask");
            run.opens_an_agent(1, "ask", None);
            let asked = run.opens(DecisionKind::Questions, "ask", Some(1));
            run.starts("approve");
            run.opens(DecisionKind::Gate, "approve", None);
            run.stops();
            run.resumes(Actor::person("ana", Surface::Web));
            run.does("ship/build");
            run.answers(asked, "answer");
            run.does("ask");
        });
        assert_eq!(run.lines(&step("ship")), ["1st · running"]);
        assert_eq!(
            run.lines(&step("ship/build")),
            ["1st · stopped", "2nd · done · the run resumed"]
        );
        assert_eq!(
            run.lines(&step("ask")),
            ["1st · asked", "2nd · done · with an answer"]
        );
        assert_eq!(run.lines(&step("approve")), ["1st · running"]);
        assert!(run.signs().is_empty());
    }

    /// The daemon died and nothing told of a stop.
    #[test]
    fn a_restart_ends_what_was_under_way() {
        let run = Run::told(|run| {
            run.starts("build");
            run.resumes(Actor::engine());
            run.does("build");
        });
        assert_eq!(
            run.lines(&step("build")),
            ["1st · stopped", "2nd · done · the run resumed"]
        );
    }

    #[test]
    fn a_run_that_ends_leaves_no_visit_under_way() {
        let run = Run::told(|run| {
            run.starts("approve");
            run.opens(DecisionKind::Gate, "approve", None);
            run.log(EventBody::RunClosed);
        });
        assert_eq!(run.lines(&step("approve")), ["1st · stopped"]);
    }

    #[test]
    fn each_judgment_of_a_delivery_visits_its_checks() {
        let (lint, unit) = ("invariant:lint", "invariant:unit");
        let mut run = Run::told(|run| {
            run.judges("ship", "c1", &[(lint, true), (unit, false)]);
            run.is_answered(DecisionKind::Failure, "ship", "retry");
            run.judges("ship", "c1", &[(lint, true), (unit, false)]);
            run.does("fix");
            run.judges("ship", "c2", &[(lint, true), (unit, true)]);
        });
        assert_eq!(
            run.lines(&check("unit")),
            [
                "1st · failed · exit 1",
                "2nd · failed · exit 1 · tried again by a person",
                "3rd · passed · after fix",
            ]
        );
        assert_eq!(
            run.says(&checks("ship")).unwrap(),
            "Visited 3 times: failed twice, then passed"
        );
        assert_eq!(run.lines(&check("lint")).len(), 3);
        assert_eq!(run.signs(), [&check("unit"), &checks("ship")]);
        // The end of the run judges the same commit again.
        run.judges("end", "c2", &[(lint, true), (unit, true)]);
        assert_eq!(run.lines(&check("unit")).len(), 3);
        assert_eq!(run.lines(&checks("delivery")), ["1st · passed"]);
        run.judges("end", "c3", &[(lint, true), (unit, false)]);
        assert_eq!(run.lines(&check("unit")).len(), 4);
    }

    /// The question about them is at the call, whose own visit goes on.
    #[test]
    fn the_checks_at_the_end_of_a_call_are_tried_again_by_who_answers_there() {
        let run = Run::told(|run| {
            run.starts("outer");
            run.does("outer/write");
            run.judges("outer/end", "c1", &[("invariant:outer/tests", false)]);
            run.is_answered(DecisionKind::Failure, "outer", "retry");
            run.judges("outer/end", "c1", &[("invariant:outer/tests", true)]);
        });
        let tried = [
            "1st · failed · exit 1",
            "2nd · passed · tried again by a person",
        ];
        assert_eq!(run.lines(&check("outer/tests")), tried);
        assert_eq!(run.lines(&step("outer")), ["1st · running"]);
    }

    /// They failed first and could not start later, and the second is what somebody answers.
    #[test]
    fn a_call_whose_checks_cannot_start_is_what_somebody_has_run_again() {
        let run = Run::told(|run| {
            run.starts("outer");
            run.does("outer/write");
            run.judges("outer/end", "c1", &[("invariant:outer/tests", false)]);
            run.is_answered(DecisionKind::Failure, "outer", "retry");
            let issues = Vec::new();
            run.fails_with("outer", Failure::LaunchRefused { issues });
            run.is_answered(DecisionKind::Failure, "outer", "retry");
            run.starts("outer");
        });
        assert_eq!(
            run.lines(&step("outer")),
            ["1st · failed", "2nd · running · tried again by a person"]
        );
    }

    /// The step has started, so its own failure is what somebody has run again.
    #[test]
    fn a_step_that_fails_after_its_checks_passed_is_tried_again_and_they_are_not() {
        let run = Run::told(|run| {
            run.judges("ship", "c1", &[("invariant:unit", false)]);
            run.is_answered(DecisionKind::Failure, "ship", "retry");
            run.judges("ship", "c1", &[("invariant:unit", true)]);
            run.fails("ship");
            run.is_answered(DecisionKind::Failure, "ship", "retry");
            run.does("ship");
        });
        assert_eq!(
            run.lines(&step("ship")),
            [
                "1st · failed · exit 1",
                "2nd · done · tried again by a person"
            ]
        );
        assert_eq!(run.lines(&check("unit")).len(), 2);
    }

    #[test]
    fn two_branches_that_failed_each_show_their_sign() {
        let run = Run::told(|run| {
            run.starts("api");
            run.starts("web");
            run.fails_with("api", exits(1));
            run.fails_with("web", exits(2));
            run.does("api");
            run.does("web");
        });
        assert_eq!(run.signs(), [&step("api"), &step("web")]);
        let after_failure = 2;
        let sent_back = 0;
        assert_eq!(
            run.state.visits.repeats(),
            RepeatVisits {
                after_failure,
                sent_back
            }
        );
    }

    #[test]
    fn the_steps_of_a_workflow_that_came_again_say_why_it_did() {
        let run = Run::told(|run| {
            run.enters("ship");
            run.does("ship/build");
            run.fails("ship/test");
            run.fails_with("ship", exits(1));
            run.is_answered(DecisionKind::Failure, "ship", "retry");
            run.enters("ship");
            run.does("ship/build");
            run.does("ship/test");
            run.finishes("ship");
        });
        assert_eq!(
            run.lines(&step("ship")),
            [
                "1st · failed · exit 1",
                "2nd · done · tried again by a person"
            ]
        );
        assert_eq!(
            run.lines(&step("ship/build")),
            ["1st · done", "2nd · done · tried again by a person"]
        );
        assert_eq!(
            run.lines(&step("ship/test")),
            ["1st · failed · exit 1", "2nd · done · after ship / build"]
        );
        // The run came back once, to `ship`.
        assert_eq!(run.state.visits.repeats().total(), 1);
    }

    /// The answer names the call. What has to be done again is the work of its first step.
    #[test]
    fn a_workflow_sent_back_sends_back_the_step_it_starts_with() {
        let run = Run::told(|run| {
            run.enters("build");
            run.does("build/plan");
            run.does("build/read");
            run.finishes("build");
            run.sends_back("approve", "build");
            run.enters("build");
            run.does("build/plan");
            run.does("build/read");
            run.finishes("build");
        });
        for sent in ["build", "build/plan"] {
            assert_eq!(
                run.says(&step(sent)).unwrap(),
                "Visited 2 times: sent back once, then done"
            );
        }
        assert_eq!(run.signs(), [&step("build"), &step("build/plan")]);
        assert_eq!(
            run.lines(&step("build/read")),
            ["1st · done", "2nd · done · after build / plan"]
        );
        assert_eq!(run.state.visits.repeats().total(), 1);
    }

    #[test]
    fn a_step_sent_back_sends_back_the_tasks_it_built() {
        let run = Run::told(|run| {
            for _ in 0..2 {
                run.starts("build");
                run.starts_task("build", "cap");
                run.passes_task("build", "cap");
                run.finishes("build");
                run.sends_back("approve", "build");
            }
        });
        assert_eq!(
            run.lines(&task("build", "cap")),
            ["1st · sent back", "2nd · done · sent back from approve"]
        );
    }

    #[test]
    fn a_task_fails_with_its_step_when_the_failure_names_its_checks() {
        let run = Run::told(|run| {
            run.starts("build");
            for id in ["api", "web", "docs"] {
                run.starts_task("build", id);
            }
            run.judges_task("build", "api", &[("task:api:c1", true)]);
            run.passes_task("build", "api");
            run.judges_task("build", "web", &[("task:web:c1", false)]);
            let red = vec!["task:web:c1".to_owned()];
            run.fails_with("build", Failure::Criteria { red });
            run.starts("build");
            for id in ["web", "docs"] {
                run.starts_task("build", id);
                run.passes_task("build", id);
            }
            run.finishes("build");
        });
        assert_eq!(run.lines(&task("build", "api")), ["1st · done"]);
        assert_eq!(
            run.lines(&task("build", "web")),
            ["1st · failed", "2nd · done · tried again"]
        );
        assert_eq!(
            run.lines(&task("build", "docs")),
            ["1st · stopped", "2nd · done · tried again"]
        );
        assert_eq!(run.signs(), [&step("build"), &task("build", "web")]);
        // The visit of the step that builds the tasks is the one the run counts.
        assert_eq!(run.state.visits.repeats().total(), 1);
    }

    #[test]
    fn a_failure_that_names_no_check_is_of_each_task_whose_checks_do_not_pass() {
        let run = Run::told(|run| {
            run.starts("build");
            for id in ["api", "web"] {
                run.starts_task("build", id);
            }
            run.judges_task("build", "api", &[("task:api:c1", true)]);
            run.fails_with("build", cap(CapKind::WallTime));
        });
        assert_eq!(run.lines(&task("build", "api")), ["1st · stopped"]);
        assert_eq!(run.lines(&task("build", "web")), ["1st · failed"]);
    }

    #[test]
    fn a_task_that_starts_again_in_the_same_visit_of_its_step_goes_on_with_its_own() {
        let run = Run::told(|run| {
            run.starts("build");
            run.starts_task("build", "api");
            run.judges_task("build", "api", &[("task:api:c1", false)]);
            run.starts_task("build", "api");
            run.passes_task("build", "api");
        });
        assert_eq!(run.lines(&task("build", "api")), ["1st · done"]);
    }

    /// Its agent works on every task at once, so nothing starts one.
    #[test]
    fn a_task_of_a_step_that_plans_for_itself_has_a_visit_once_it_passes() {
        let run = Run::told(|run| {
            run.starts("build");
            assert!(run.lines(&task("build", "api")).is_empty());
            run.passes_task("build", "api");
            run.fails("build");
            run.starts("build");
            run.passes_task("build", "api");
        });
        assert_eq!(
            run.lines(&task("build", "api")),
            ["1st · done", "2nd · done · tried again"]
        );
    }

    /// A gate that the agent of a task asks to reopen holds the step, and the step starts again
    /// with the answer.
    #[test]
    fn a_task_that_holds_its_step_leaves_the_others_at_work() {
        let run = Run::told(|run| {
            run.does("approve-plan");
            run.starts("build");
            for (session, id) in [(1, "api"), (2, "web")] {
                run.starts_task("build", id);
                run.opens_an_agent(session, "build", Some(id));
            }
            let asked = run.opens(DecisionKind::Reopen, "approve-plan", Some(1));
            run.answers(asked, "keep");
            assert_eq!(run.lines(&task("build", "web")), ["1st · running"]);
            run.passes_task("build", "web");
            run.starts("build");
            run.starts_task("build", "api");
        });
        assert_eq!(
            run.lines(&task("build", "api")),
            ["1st · asked", "2nd · running · with an answer"]
        );
        assert_eq!(run.lines(&task("build", "web")), ["1st · done"]);
        assert_eq!(
            run.lines(&step("build")),
            ["1st · asked", "2nd · running · with an answer"]
        );
    }

    /// The other tasks go on meanwhile and the agent that asked goes on with the answer, so a step
    /// that asked about each of its tasks was visited once.
    #[test]
    fn a_question_about_one_task_ends_no_visit() {
        let run = Run::told(|run| {
            run.starts("build");
            for (session, id) in [(1, "api"), (2, "web")] {
                run.starts_task("build", id);
                run.opens_an_agent(session, "build", Some(id));
            }
            let asked = run.opens_about("build", "api", 1);
            let visits = &run.state.visits;
            assert_eq!(visits.waits_for(&task("build", "api")), Some(&asked));
            assert_eq!(visits.waits_for(&task("build", "web")), None);
            run.passes_task("build", "web");
            run.answers(asked, "allow");
            run.passes_task("build", "api");
            run.finishes("build");
        });
        for target in [step("build"), task("build", "api"), task("build", "web")] {
            assert_eq!(run.lines(&target), ["1st · done"], "{target:?}");
        }
    }

    /// Nobody works at it, so a stop finds nothing to cut.
    #[test]
    fn a_step_whose_tasks_all_wait_goes_on_after_a_stop_in_the_same_visit() {
        let run = Run::told(|run| {
            run.starts("build");
            run.starts_task("build", "api");
            run.opens_an_agent(1, "build", Some("api"));
            let asked = run.opens_about("build", "api", 1);
            run.rests("build");
            run.stops();
            run.resumes(Actor::person("ana", Surface::Web));
            run.answers(asked, "allow");
            run.takes_up("build");
            run.passes_task("build", "api");
            run.finishes("build");
        });
        for target in [step("build"), task("build", "api")] {
            assert_eq!(run.lines(&target), ["1st · done"], "{target:?}");
        }
    }

    /// The question goes on without the step, and does not make it look at work.
    #[test]
    fn a_stop_cuts_the_step_that_asks_about_one_task_and_works_on_another() {
        let run = Run::told(|run| {
            run.starts("build");
            for (session, id) in [(1, "api"), (2, "web")] {
                run.starts_task("build", id);
                run.opens_an_agent(session, "build", Some(id));
            }
            let asked = run.opens_about("build", "api", 1);
            run.stops();
            let cut = ["1st · stopped"];
            assert_eq!(run.lines(&step("build")), cut);
            assert_eq!(run.lines(&task("build", "web")), cut);
            assert_eq!(run.lines(&task("build", "api")), ["1st · running"]);
            run.resumes(Actor::person("ana", Surface::Web));
            run.starts("build");
            run.answers(asked, "allow");
            for id in ["api", "web"] {
                run.starts_task("build", id);
                run.passes_task("build", id);
            }
            run.finishes("build");
        });
        for target in [step("build"), task("build", "api"), task("build", "web")] {
            let lines = ["1st · stopped", "2nd · done · the run resumed"];
            assert_eq!(run.lines(&target), lines, "{target:?}");
        }
        assert!(run.signs().is_empty());
    }

    /// The store keeps a snapshot of the state and goes on from it.
    #[test]
    fn a_snapshot_keeps_what_brings_the_run_to_the_next_visit() {
        let mut run = Run::told(|run| {
            run.starts("build");
            run.starts_task("build", "api");
            run.judges_task("build", "api", &[("task:api:c1", false)]);
            run.opens_an_agent(1, "build", Some("api"));
            run.opens(DecisionKind::Questions, "build", Some(1));
            run.fails("check");
            run.repairs("check", "fix");
            run.judges("ship", "c1", &[("invariant:unit", false)]);
        });
        let snapshot = serde_json::to_string(&run.state).unwrap();
        run.state = serde_json::from_str(&snapshot).unwrap();
        run.does("fix");
        run.does("check");
        assert_eq!(run.lines(&step("fix")), ["1st · done · after check failed"]);
        assert_eq!(
            run.lines(&step("check")),
            ["1st · failed · exit 1", "2nd · done · after fix"]
        );
    }

    #[test]
    fn repeat_visits_say_a_total_only_when_both_parts_are_in_it() {
        let said = |after_failure, sent_back| {
            RepeatVisits {
                after_failure,
                sent_back,
            }
            .said()
        };
        assert_eq!(said(0, 0), "0");
        assert_eq!(said(3, 0), "3 after a failure");
        assert_eq!(said(0, 1), "1 sent back");
        assert_eq!(said(25, 5), "30: 25 after a failure, 5 sent back");
        assert_eq!(said(1200, 1), "1,201: 1,200 after a failure, 1 sent back");
    }

    #[test]
    fn an_ordinal_ends_as_it_is_read() {
        let each = [1, 2, 3, 4, 11, 12, 13, 21, 22, 23, 101, 111];
        let read = [
            "1st", "2nd", "3rd", "4th", "11th", "12th", "13th", "21st", "22nd", "23rd", "101st",
            "111th",
        ];
        assert_eq!(each.map(ordinal), read);
    }
}
